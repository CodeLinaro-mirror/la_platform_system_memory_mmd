// Copyright 2024, The Android Open Source Project
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

#[cfg(test)]
mod tests;

use std::collections::VecDeque;
use std::ops::DerefMut;
use std::os::fd::AsRawFd;
use std::os::fd::OwnedFd;
use std::sync::Arc;
use std::sync::Condvar;
use std::sync::Mutex;
use std::thread;
use std::time::Instant;

use anyhow::Context;
use binder::DeathRecipient;
use binder::IBinder;
use binder::Interface;
use binder::ParcelFileDescriptor;
use binder::Result as BinderResult;
use binder::Status as BinderStatus;
use log::error;
use log::info;
use log::warn;
use mmd::os::MeminfoApi;
use mmd::os::MeminfoApiImpl;
use mmd::suspend_history::SuspendHistory;
use mmd::time::TimeApi;
use mmd::zram::idle::IdleMarker;
use mmd::zram::recompression::Error as ZramRecompressionError;
use mmd::zram::recompression::ZramRecompression;
use mmd::zram::writeback::Error as ZramWritebackError;
use mmd::zram::writeback::ZramWriteback;
use mmd::zram::SysfsZramApi;
use mmd_aidl_interface::aidl::android::os::IMmd::IMmd;
use mmd_aidl_interface::aidl::android::os::IMmdCallback::IMmdCallback;
use mmd_aidl_interface::aidl::android::os::IMmdCallback::WritebackStatus::WritebackStatus;
use mmd_android::atom::create_default_maintenance_atom;
use mmd_android::atom::update_recompress_metrics;
use mmd_android::atom::update_writeback_metrics;
use mmd_android::properties::BoolProp;
use mmd_android::properties::SecondsProp;
use mmd_android::properties::U64Prop;
use nix::sys::stat::fstat;
use statslog_rust::zram_maintenance_executed::ZramMaintenanceExecuted;

use crate::ZramContext;
use crate::ZramIdleMarker;
use crate::DEFAULT_ZRAM_RECOMPRESSION_ENABLED;
use crate::DEFAULT_ZRAM_WRITEBACK_ENABLED;

enum WorkItem {
    ZramMaintenance,
    Writeback { pidfd: OwnedFd },
}

pub struct MmdServiceCallbackState {
    cb: binder::Strong<dyn IMmdCallback>,
    death_recipient: DeathRecipient,
}

pub struct MmdService<Z: SysfsZramApi, T: TimeApi> {
    ctx: Arc<Mutex<ZramContext<Z, T>>>,
    pending_work: Arc<(Mutex<VecDeque<WorkItem>>, Condvar)>,
    supports_process_memory_ops: bool,
    cb_state: Arc<Mutex<Option<MmdServiceCallbackState>>>,
}

impl<Z: SysfsZramApi + 'static, T: TimeApi + 'static> MmdService<Z, T> {
    pub fn new(ctx: Arc<Mutex<ZramContext<Z, T>>>) -> Self {
        let pending_work = Arc::new((Mutex::new(VecDeque::new()), Condvar::new()));
        let cb_state = Arc::new(Mutex::new(None));

        if mmd_flags::mmd_per_process_writeback() {
            // Spawn and detach a worker thread. The service will live for the
            // duration of the process, so joining isn't necessary.
            let ctx_ref = ctx.clone();
            let pending_work_ref = pending_work.clone();
            let cb_state_ref = cb_state.clone();
            let _ = thread::spawn(|| do_work(ctx_ref, pending_work_ref, cb_state_ref));
        }

        let supports_process_memory_ops = ctx
            .lock()
            .expect("mmd aborts on panics")
            .zram_writeback
            .as_ref()
            .is_some_and(|z| z.supports_process_memory_ops());
        Self { ctx, pending_work, supports_process_memory_ops, cb_state }
    }
}

impl<Z: SysfsZramApi + 'static, T: TimeApi + 'static> Interface for MmdService<Z, T> {}

fn pidfd_equality(pidfd1: &OwnedFd, pidfd2: &OwnedFd) -> bool {
    let stat1 = fstat(pidfd1.as_raw_fd());
    let stat2 = fstat(pidfd2.as_raw_fd());
    match (stat1, stat2) {
        (Ok(stat1), Ok(stat2)) => stat1.st_dev == stat2.st_dev && stat1.st_ino == stat2.st_ino,
        (e1, e2) => {
            error!("Failed to identify pidfd {:?} {:?}", e1, e2);
            false
        }
    }
}

impl<Z: SysfsZramApi + 'static, T: TimeApi + 'static> IMmd for MmdService<Z, T> {
    fn doZramMaintenanceAsync(&self) -> BinderResult<()> {
        if mmd_flags::mmd_per_process_writeback() {
            let mut work_items = self.pending_work.0.lock().expect("mmd aborts on panics");
            work_items.push_back(WorkItem::ZramMaintenance);
            self.pending_work.1.notify_one();
        } else {
            do_zram_maintenance_and_stats::<Z, T>(&self.ctx);
        }
        Ok(())
    }

    fn isZramMaintenanceSupported(&self) -> BinderResult<bool> {
        let ctx = self.ctx.lock().expect("mmd aborts on panics");
        Ok(ctx.zram_writeback.is_some() || ctx.zram_recompression.is_some())
    }

    fn registerCallback(&self, cb: &binder::Strong<dyn IMmdCallback>) -> BinderResult<()> {
        let mut cb_state = self.cb_state.lock().expect("mmd aborts on panics");

        // Handle the case where the new registration shows up
        // before the death recipient executes.
        if let Some(cb_state) = cb_state.as_mut() {
            if cb_state.cb.as_binder().ping_binder().is_ok() {
                return Err(BinderStatus::new_exception_str(
                    binder::ExceptionCode::ILLEGAL_STATE,
                    Some("callback already registered"),
                ));
            }
            if let Err(e) = cb_state.cb.as_binder().unlink_to_death(&mut cb_state.death_recipient) {
                error!("Failed to unlink binder: {:?}", e);
            }
        };

        let cb_state_ref = self.cb_state.clone();
        let cb_ref = cb.clone();
        let mut new_cb_state = MmdServiceCallbackState {
            cb: cb.clone(),
            death_recipient: DeathRecipient::new(move || {
                let mut cb_state = cb_state_ref.lock().expect("mmd aborts on panics");
                // Clear state if this death recipient's callback is still the
                // state's current callback. The extra check is done to prevent
                // races with new callback registration.
                if cb_state.as_ref().is_some_and(|cb_state| cb_state.cb == cb_ref) {
                    *cb_state = None
                }
            }),
        };
        cb.as_binder().link_to_death(&mut new_cb_state.death_recipient)?;
        *cb_state = Some(new_cb_state);
        Ok(())
    }

    fn supportsProcessMemoryZramOps(&self) -> BinderResult<bool> {
        Ok(self.supports_process_memory_ops)
    }

    fn asyncWritebackProcessZramMemory(&self, pidfd: &ParcelFileDescriptor) -> BinderResult<bool> {
        if !self.supports_process_memory_ops
            || !BoolProp::ZramWritebackEnabled.get(DEFAULT_ZRAM_WRITEBACK_ENABLED)
        {
            return Err(BinderStatus::new_exception_str(
                binder::ExceptionCode::UNSUPPORTED_OPERATION,
                Some("writeback not supported"),
            ));
        };
        // The rust bindings don't give us ownership of the pidfd, so we
        // need to clone it before queuing the async work.
        let pidfd = match pidfd.as_ref().try_clone() {
            Ok(pidfd) => pidfd,
            Err(err) => {
                error!("Failed to clone pidfd: {:?}", err);
                return Ok(false);
            }
        };

        let mut work_items = self.pending_work.0.lock().expect("mmd aborts on panic");
        for work_item in work_items.iter() {
            if let WorkItem::Writeback { pidfd: pending } = work_item {
                if pidfd_equality(&pidfd, pending) {
                    return Ok(false);
                }
            }
        }

        work_items.push_back(WorkItem::Writeback { pidfd });
        self.pending_work.1.notify_one();

        Ok(true)
    }
}

fn do_work<Z: SysfsZramApi, T: TimeApi>(
    ctx: Arc<Mutex<ZramContext<Z, T>>>,
    pending_work: Arc<(Mutex<VecDeque<WorkItem>>, Condvar)>,
    cb_state: Arc<Mutex<Option<MmdServiceCallbackState>>>,
) {
    loop {
        let mut work_items = pending_work.0.lock().expect("mmd aborts on panics");
        while work_items.is_empty() {
            work_items = pending_work.1.wait(work_items).expect("mmd aborts on panics");
        }
        let work_item = work_items.pop_front().expect("work disappeared");
        match work_item {
            WorkItem::ZramMaintenance => do_zram_maintenance_and_stats::<Z, T>(&ctx),
            WorkItem::Writeback { pidfd } => {
                let status = match handle_zram_process_writeback::<Z, T>(&ctx, &pidfd) {
                    Ok(()) => WritebackStatus::SUCCESS,
                    Err(Some(ZramWritebackError::WritebackNoSpace)) => {
                        WritebackStatus::FAILURE_DEVICE_FULL
                    }
                    // For errors other than WritebackNoSpace, there's no particular actions
                    // the client can take, so just log and propagate a generic failure.
                    Err(err) => {
                        if err.is_some() {
                            info!("Process writeback failed due to {:?}", err);
                        }
                        WritebackStatus::FAILURE_OTHER
                    }
                };
                let Some(ref cb_state) = *cb_state.lock().expect("mmd aborts on panics") else {
                    info!("process memory writeback with no callback");
                    continue;
                };
                if let Err(e) = cb_state
                    .cb
                    .onProcessMemoryWritebackComplete(&ParcelFileDescriptor::new(pidfd), status)
                {
                    warn!("Process memory writeback complete callback failed {:?}", e);
                }
            }
        }
    }
}

fn do_zram_maintenance_and_stats<Z: SysfsZramApi, T: TimeApi>(ctx: &Arc<Mutex<ZramContext<Z, T>>>) {
    let mut atom = create_default_maintenance_atom();
    let mut ctx = ctx.lock().expect("mmd aborts on panics");

    let now = Instant::now();
    atom.interval_from_previous_seconds =
        now.duration_since(ctx.last_maintenance_at).as_secs().try_into().unwrap_or(i64::MAX);
    ctx.last_maintenance_at = now;

    // Pass the loaded system properties here for the testability of
    // `handle_zram_maintenance()`. Loading parameters may be useless if
    // the zram maintenance context (i.e. ZramWriteback or
    // ZramRecompression) is none. However it is rare when the feature
    // system prop (i.e. BoolProp::ZramWritebackEnabled,
    // BoolProp::ZramRecompressionEnabled) is enabled.
    handle_zram_maintenance::<Z, MeminfoApiImpl, T>(
        ctx.deref_mut(),
        &mut atom,
        &load_zram_writeback_params(),
        &load_zram_recompression_params(),
    );

    if let Err(e) = atom.stats_write() {
        error!("failed to submit ZramMaintenanceExecuted atom: {e:?}");
    }
}

/// This function executes zram writeback and zram recompression if possible and update passed
/// [ZramMaintenanceExecuted] with the results.
///
/// This handles any errors from zram writeback/recompression within this function and does not
/// return anything.
fn handle_zram_maintenance<Z: SysfsZramApi, M: MeminfoApi, T: TimeApi>(
    ctx: &mut ZramContext<Z, T>,
    atom: &mut ZramMaintenanceExecuted,
    writeback_params: &Option<mmd::zram::writeback::Params>,
    recompression_params: &Option<mmd::zram::recompression::Params>,
) {
    let ZramContext { zram_writeback, zram_recompression, suspend_history, idle_marker, .. } = ctx;

    let mut refresh_idle_pages = true;
    let mut zram_maintenance_active = false;

    // Execute writeback before recompression. Current kernel decompresses
    // pages in zram before writing it back to disk.
    if let (Some(zram_writeback), Some(params)) =
        (zram_writeback.as_mut(), writeback_params.as_ref())
    {
        if !handle_zram_writeback::<Z, M, T>(
            zram_writeback,
            params,
            suspend_history,
            idle_marker.as_idle_marker(),
            atom,
        ) {
            refresh_idle_pages = false;
        }
        zram_maintenance_active = true;
    }

    if let (Some(zram_recompression), Some(params)) =
        (zram_recompression.as_mut(), recompression_params.as_ref())
    {
        if !handle_zram_recompression::<Z, M, T>(
            zram_recompression,
            params,
            suspend_history,
            idle_marker.as_idle_marker(),
            atom,
        ) {
            refresh_idle_pages = false;
        }
        zram_maintenance_active = true;
    }

    if refresh_idle_pages && zram_maintenance_active {
        if let ZramIdleMarker::Untracked(marker) = idle_marker {
            if let Err(e) = marker.refresh::<Z>() {
                error!("failed to refresh untracked idle marker: {e:?}");
            }
        }
    }
}

/// Return whether it is okay to refresh IdleMarker.
fn handle_zram_recompression<Z: SysfsZramApi, M: MeminfoApi, T: TimeApi>(
    zram_recompression: &mut ZramRecompression,
    params: &mmd::zram::recompression::Params,
    suspend_history: &SuspendHistory,
    idle_marker: &dyn IdleMarker,
    atom: &mut ZramMaintenanceExecuted,
) -> bool {
    let start = Instant::now();
    let result = zram_recompression.mark_and_recompress::<Z, M>(
        params,
        suspend_history,
        idle_marker,
        T::get_boot_time(),
    );
    atom.recompress_latency_millis = start.elapsed().as_millis().try_into().unwrap_or(i64::MAX);

    update_recompress_metrics(atom, &result);

    match result {
        Ok(_) => true,
        Err(ZramRecompressionError::BackoffTime)
        | Err(ZramRecompressionError::TryMarkIdleAgain) => false,
        Err(e) => {
            error!("failed to zram recompress: {e:?}");
            // If zram recompression feature is broken, this allows to refresh idle marker so that
            // zram writeback can continue to work. Note that zram writeback don't want to refresh
            // (e.g. there are idle pages remaining), it does refresh IdleMarker.
            true
        }
    }
}

/// Return whether it is okay to refresh IdleMarker.
fn handle_zram_writeback<Z: SysfsZramApi, M: MeminfoApi, T: TimeApi>(
    zram_writeback: &mut ZramWriteback,
    params: &mmd::zram::writeback::Params,
    suspend_history: &SuspendHistory,
    idle_marker: &dyn IdleMarker,
    atom: &mut ZramMaintenanceExecuted,
) -> bool {
    let stats = match load_zram_writeback_stats::<Z>() {
        Ok(v) => v,
        Err(e) => {
            error!("failed to load zram writeback stats: {e:?}");
            atom.writeback_result =
                statslog_rust::zram_maintenance_executed::WritebackResult::WritebackLoadStatsFail;
            return false;
        }
    };

    let start = Instant::now();
    let result = zram_writeback.mark_and_flush_pages::<Z, M>(
        params,
        &stats,
        suspend_history,
        idle_marker,
        T::get_boot_time(),
    );
    atom.writeback_latency_millis = start.elapsed().as_millis().try_into().unwrap_or(i64::MAX);

    update_writeback_metrics(atom, &result);

    match result {
        Ok(details) => {
            let total_written_pages = details
                .huge_idle
                .written_pages
                .saturating_add(details.idle.written_pages)
                .saturating_add(details.huge.written_pages);
            if total_written_pages > 0 {
                info!(
                    "zram writeback: huge_idle: {} pages, idle: {} pages, huge: {} pages",
                    details.huge_idle.written_pages,
                    details.idle.written_pages,
                    details.huge.written_pages
                );
            }
            // If there is no limit or if we managed to write everything without hitting the
            // limit, it means there are no idle pages left in zram. If we did hit the limit,
            // it means there is no idle pages remaining because mmd always write back huge pages last.
            details.limit.is_none_or(|limit| limit.actual_pages != total_written_pages)
                || details.huge.written_pages > 0
        }
        Err(ZramWritebackError::BackoffTime)
        | Err(ZramWritebackError::Limit)
        | Err(ZramWritebackError::TryMarkIdleAgain) => false,
        Err(e) => {
            error!("failed to zram writeback: {e:?}");
            // If zram writeback feature is broken, this allows to refresh idle marker so that zram
            // recompression can continue to work.
            true
        }
    }
}

fn handle_zram_process_writeback<Z: SysfsZramApi, T: TimeApi>(
    ctx: &Arc<Mutex<ZramContext<Z, T>>>,
    pidfd: &OwnedFd,
) -> Result<(), Option<ZramWritebackError>> {
    let Some(params) = load_zram_writeback_params() else {
        info!("writeback disabled mid-operation");
        return Err(None);
    };

    let stats = match load_zram_writeback_stats::<Z>() {
        Ok(v) => v,
        Err(e) => {
            error!("failed to load zram writeback stats: {:?}", e);
            return Err(None);
        }
    };

    let mut ctx = ctx.lock().expect("mmd aborts on panics");
    ctx.zram_writeback
        .as_mut()
        .expect("writeback disappeared")
        .writeback_process_zram_memory::<Z>(&params, &stats, T::get_boot_time(), pidfd)
        .map_err(Some)
}

fn load_zram_writeback_params() -> Option<mmd::zram::writeback::Params> {
    if !BoolProp::ZramWritebackEnabled.get(DEFAULT_ZRAM_WRITEBACK_ENABLED) {
        return None;
    }
    let mut params = mmd::zram::writeback::Params::default();
    params.limit_enabled = BoolProp::ZramWritebackLimitEnabled.get(params.limit_enabled);
    params.backoff_duration = SecondsProp::ZramWritebackBackoff.get(params.backoff_duration);
    params.min_idle = SecondsProp::ZramWritebackMinIdle.get(params.min_idle);
    params.max_idle = SecondsProp::ZramWritebackMaxIdle.get(params.max_idle);
    params.huge_idle = BoolProp::ZramWritebackHugeIdleEnabled.get(params.huge_idle);
    params.idle = BoolProp::ZramWritebackIdleEnabled.get(params.idle);
    params.huge = BoolProp::ZramWritebackHugeEnabled.get(params.huge);
    params.min_bytes = U64Prop::ZramWritebackMinBytes.get(params.min_bytes);
    params.max_bytes = U64Prop::ZramWritebackMaxBytes.get(params.max_bytes);
    params.max_bytes_per_day = U64Prop::ZramWritebackMaxBytesPerDay.get(params.max_bytes_per_day);
    Some(params)
}

fn load_zram_writeback_stats<Z: SysfsZramApi>() -> anyhow::Result<mmd::zram::writeback::Stats> {
    let mm_stat = mmd::zram::stats::ZramMmStat::load::<Z>().context("load mm_stat")?;
    let bd_stat = mmd::zram::stats::ZramBdStat::load::<Z>().context("load bd_stat")?;
    Ok(mmd::zram::writeback::Stats {
        orig_data_size: mm_stat.orig_data_size,
        current_writeback_pages: bd_stat.bd_count_pages,
    })
}

fn load_zram_recompression_params() -> Option<mmd::zram::recompression::Params> {
    if !BoolProp::ZramRecompressionEnabled.get(DEFAULT_ZRAM_RECOMPRESSION_ENABLED) {
        return None;
    }
    let mut params = mmd::zram::recompression::Params::default();
    params.backoff_duration = SecondsProp::ZramRecompressionBackoff.get(params.backoff_duration);
    params.min_idle = SecondsProp::ZramRecompressionMinIdle.get(params.min_idle);
    params.max_idle = SecondsProp::ZramRecompressionMaxIdle.get(params.max_idle);
    params.huge_idle = BoolProp::ZramRecompressionHugeIdleEnabled.get(params.huge_idle);
    params.idle = BoolProp::ZramRecompressionIdleEnabled.get(params.idle);
    params.huge = BoolProp::ZramRecompressionHugeEnabled.get(params.huge);
    params.threshold_bytes = U64Prop::ZramRecompressionThresholdBytes.get(params.threshold_bytes);
    Some(params)
}
