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
use std::os::fd::OwnedFd;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::sync::Condvar;
use std::sync::Mutex;
use std::thread;
use std::time::Instant;

use anyhow::Context;
use binder::Interface;
use binder::ParcelFileDescriptor;
use binder::Result as BinderResult;
use either::Either;
use log::error;
use log::info;
use log::warn;
use mmd::os::MeminfoApi;
use mmd::os::MeminfoApiImpl;
use mmd::suspend_history::SuspendHistory;
use mmd::time::TimeApi;
use mmd::zram::idle::IdleMarker;
use mmd::zram::per_process_ioctls::PerProcessIoctls;
use mmd::zram::recompression::Error as ZramRecompressionError;
use mmd::zram::recompression::ZramRecompression;
use mmd::zram::writeback::Error as ZramWritebackError;
use mmd::zram::writeback::PerProcessWbState;
use mmd::zram::writeback::ZramWriteback;
use mmd::zram::SysfsZramApi;
use mmd_aidl_interface::aidl::android::os::IMmd::IMmd;
use mmd_aidl_interface::aidl::android::os::IMmdProcessWritebackCallback::IMmdProcessWritebackCallback;
use mmd_aidl_interface::aidl::android::os::IMmdProcessWritebackCallback::WritebackStatus::WritebackStatus;
use mmd_android::atom::create_default_maintenance_atom;
use mmd_android::atom::update_recompress_metrics;
use mmd_android::atom::update_writeback_metrics;
use mmd_android::pidfd;
use mmd_android::properties::BoolProp;
use mmd_android::properties::PerDeviceBoolProp;
use mmd_android::properties::PerDeviceU64Prop;
use mmd_android::properties::SecondsProp;
use mmd_android::properties::U64Prop;
use statslog_rust::zram_maintenance_executed::ZramMaintenanceExecuted;

use crate::ZramContext;
use crate::ZramIdleMarker;
use crate::DEFAULT_ZRAM_RECOMPRESSION_ENABLED;
use crate::DEFAULT_ZRAM_WRITEBACK_ENABLED;

enum LowPrioWorkItem {
    ZramMaintenance,
    Writeback {
        pidfd: OwnedFd,
        writeback_continuation: PerProcessWbState,
        prev_bytes_written: u64,
        cb: binder::Strong<dyn IMmdProcessWritebackCallback>,
    },
}

struct WorkQueueItems {
    prefetch_work: VecDeque<OwnedFd>,
    other_work: VecDeque<LowPrioWorkItem>,
}

struct WorkQueue {
    work: Mutex<WorkQueueItems>,
    cvar: Condvar,
    high_prio_signal: AtomicBool,
}

fn complete_process_writeback_match(prefetch_pid: &OwnedFd, work: &LowPrioWorkItem) -> bool {
    let LowPrioWorkItem::Writeback { pidfd, prev_bytes_written, cb, .. } = work else {
        return false;
    };
    // False positives due to pid recycling on GKI pre-6.12 kernels are in
    // practice impossible due to the delay between a process being spawned
    // and becoming eligible for prefetch/writeback. Even if it were to happen,
    // it's not a correctness problem, just a minor perf issue.
    match pidfd::pidfds_likely_equals(prefetch_pid, pidfd) {
        Ok(true) => {
            invoke_process_writeback_callback(cb, WritebackStatus::SUCCESS, *prev_bytes_written);
            true
        }
        Ok(false) => false,
        Err(err) => {
            error!("Failed to compare pidfds: {:?}", err);
            false
        }
    }
}

impl WorkQueue {
    fn send_prefetch_work(&self, pidfd: OwnedFd) {
        let mut queue = self.work.lock().expect("mmd aborts on panic");
        queue.other_work.retain(|other_work| {
            // Prefetch on a process cancels any pending writeback
            // requests. Retain anything that doesn't match.
            !complete_process_writeback_match(&pidfd, other_work)
        });
        queue.prefetch_work.push_back(pidfd);
        self.high_prio_signal.store(true, Ordering::Relaxed);
        self.cvar.notify_one();
    }

    fn send_low_prio_work(&self, item: LowPrioWorkItem) {
        let mut queue = self.work.lock().expect("mmd aborts on panic");
        queue.other_work.push_back(item);
        self.cvar.notify_one();
    }

    fn reoffer_low_prio_work(&self, item: LowPrioWorkItem) {
        let mut queue = self.work.lock().expect("mmd aborts on panic");
        for prefetch_pid in queue.prefetch_work.iter() {
            // If we're re-offering a per-process writeback request but there
            // is prefetch for that process pending, then the re-offered
            // request is cancelled. Complete it and don't re-add it.
            if complete_process_writeback_match(prefetch_pid, &item) {
                return;
            }
        }
        queue.other_work.push_front(item);
    }

    fn pop_work(&self) -> Either<OwnedFd, LowPrioWorkItem> {
        let mut queue = self.work.lock().expect("mmd aborts on panic");
        loop {
            if let Some(pidfd) = queue.prefetch_work.pop_front() {
                self.high_prio_signal.store(!queue.prefetch_work.is_empty(), Ordering::Relaxed);
                return Either::Left(pidfd);
            }
            if let Some(work) = queue.other_work.pop_front() {
                return Either::Right(work);
            }
            queue = self.cvar.wait(queue).expect("mmd aborts on panic");
        }
    }
}

pub struct MmdService<Z: SysfsZramApi, T: TimeApi> {
    ctx: Arc<Mutex<ZramContext<Z, T>>>,
    work_queue: Option<Arc<WorkQueue>>,
    supports_process_memory_ops: bool,
}

fn invoke_process_writeback_callback(
    cb: &binder::Strong<dyn IMmdProcessWritebackCallback>,
    status: WritebackStatus,
    bytes_written: u64,
) {
    if let Err(err) = cb.onProcessMemoryWritebackComplete(status, bytes_written as i64) {
        warn!("Process memory writeback complete callback failed {:?}", err);
    }
}

#[derive(Debug)]
enum PerProcessOpPreambleError {
    Unsupported,
    Other,
}

impl<Z: SysfsZramApi + 'static, T: TimeApi + 'static> MmdService<Z, T> {
    pub fn new(ctx: Arc<Mutex<ZramContext<Z, T>>>) -> Self {
        let (work_queue, supports_process_memory_ops) = if am_flags::enable_zram_writeback() {
            let ctx_ref = ctx.clone();
            let ctx = ctx.lock().expect("mmd aborts on panics");
            let work_queue = Arc::new(WorkQueue {
                work: Mutex::new(WorkQueueItems {
                    prefetch_work: VecDeque::new(),
                    other_work: VecDeque::new(),
                }),
                cvar: Condvar::new(),
                high_prio_signal: AtomicBool::new(false),
            });
            let per_process_ioctls: Option<Vec<_>> = ctx
                .zram_devices
                .iter()
                .map(|zram| match PerProcessIoctls::try_new(zram.idx()) {
                    Ok(per_process_ioctls) => per_process_ioctls,
                    Err(err) => {
                        warn!("Failed to initialize per-process ioctls {:?}", err);
                        None
                    }
                })
                .collect();
            let supports_process_memory_ops = per_process_ioctls.is_some();

            // Performance characteristics of per-process writeback and prefetch
            // are generally worse when compressed writeback is disabled (higher
            // CPU usage for writeback, higher memory cost for unaccessed memory
            // for prefetch). Current users of the API assume the lower cost of
            // compressed writeback, so don't advertise per-process writeback
            // when compressed writeback isn't enabled.
            let compressed_writeback_enabled = ctx.zram_devices.iter().all(|zram| {
                zram.read_compressed_writeback().unwrap_or("0".to_string()).trim() == "1"
            });

            // Spawn and detach a worker thread. The service will live for the
            // duration of the process, so joining isn't necessary.
            let work_queue_clone = work_queue.clone();
            let _ = thread::spawn(|| do_work(ctx_ref, work_queue_clone, per_process_ioctls));

            (Some(work_queue), supports_process_memory_ops && compressed_writeback_enabled)
        } else {
            (None, false)
        };

        Self { ctx, work_queue, supports_process_memory_ops }
    }

    fn per_process_op_preamble(
        &self,
        pidfd: &ParcelFileDescriptor,
    ) -> Result<(OwnedFd, &Arc<WorkQueue>), PerProcessOpPreambleError> {
        if !self.supports_process_memory_ops
            || !BoolProp::ZramWritebackEnabled.get(DEFAULT_ZRAM_WRITEBACK_ENABLED)
        {
            return Err(PerProcessOpPreambleError::Unsupported);
        };
        let Some(work_queue) = &self.work_queue else {
            return Err(PerProcessOpPreambleError::Unsupported);
        };
        // The rust bindings don't give us ownership of the pidfd, so we
        // need to clone it before queuing the async work.
        let pidfd = match pidfd.as_ref().try_clone() {
            Ok(pidfd) => pidfd,
            Err(err) => {
                warn!("failed to clone pidfd {:?}", err);
                return Err(PerProcessOpPreambleError::Other);
            }
        };

        Ok((pidfd, work_queue))
    }
}

impl<Z: SysfsZramApi + 'static, T: TimeApi + 'static> Interface for MmdService<Z, T> {}

impl<Z: SysfsZramApi + 'static, T: TimeApi + 'static> IMmd for MmdService<Z, T> {
    fn doZramMaintenanceAsync(&self) -> BinderResult<()> {
        if let Some(work_queue) = &self.work_queue {
            work_queue.send_low_prio_work(LowPrioWorkItem::ZramMaintenance);
        } else {
            do_zram_maintenance_and_stats::<Z, T>(&self.ctx);
        }
        Ok(())
    }

    fn isZramMaintenanceSupported(&self) -> BinderResult<bool> {
        let ctx = self.ctx.lock().expect("mmd aborts on panics");
        Ok(ctx.zram_writeback.is_some() || ctx.zram_recompression.is_some())
    }

    fn supportsProcessMemoryZramOps(&self) -> BinderResult<bool> {
        Ok(self.supports_process_memory_ops)
    }

    fn asyncWritebackProcessZramMemory(
        &self,
        pidfd: &ParcelFileDescriptor,
        cb: &binder::Strong<dyn IMmdProcessWritebackCallback>,
    ) -> BinderResult<()> {
        match self.per_process_op_preamble(pidfd) {
            Ok((pidfd, work_queue)) => {
                work_queue.send_low_prio_work(LowPrioWorkItem::Writeback {
                    pidfd,
                    writeback_continuation: PerProcessWbState::default(),
                    prev_bytes_written: 0,
                    cb: cb.clone(),
                });
            }
            Err(err) => {
                let err = match err {
                    PerProcessOpPreambleError::Unsupported => WritebackStatus::FAILURE_UNSUPPORTED,
                    PerProcessOpPreambleError::Other => WritebackStatus::FAILURE_OTHER,
                };
                invoke_process_writeback_callback(cb, err, 0);
            }
        }
        Ok(())
    }

    fn asyncPrefetchProcessZramMemory(&self, pidfd: &ParcelFileDescriptor) -> BinderResult<()> {
        match self.per_process_op_preamble(pidfd) {
            Ok((pidfd, work_queue)) => {
                work_queue.send_prefetch_work(pidfd);
            }
            Err(err) => warn!("Prefetch failed: {:?}", err),
        }
        Ok(())
    }
}

fn do_work<Z: SysfsZramApi, T: TimeApi>(
    ctx: Arc<Mutex<ZramContext<Z, T>>>,
    work_queue: Arc<WorkQueue>,
    per_process_ioctls: Option<Vec<PerProcessIoctls>>,
) {
    loop {
        let work_item = work_queue.pop_work();
        match work_item {
            Either::Right(LowPrioWorkItem::ZramMaintenance) => {
                do_zram_maintenance_and_stats::<Z, T>(&ctx)
            }
            Either::Right(LowPrioWorkItem::Writeback {
                pidfd,
                cb,
                writeback_continuation,
                prev_bytes_written,
            }) => {
                let per_process_ioctls =
                    per_process_ioctls.as_ref().expect("inconsistent check before work dispatch");
                let (status, bytes_written) = match handle_zram_process_writeback::<Z, T>(
                    &ctx,
                    per_process_ioctls,
                    &pidfd,
                    writeback_continuation,
                    &work_queue.high_prio_signal,
                ) {
                    Ok((bytes_written, None)) => {
                        (WritebackStatus::SUCCESS, prev_bytes_written + bytes_written)
                    }
                    Ok((bytes_written, Some(new_continuation))) => {
                        work_queue.reoffer_low_prio_work(LowPrioWorkItem::Writeback {
                            pidfd,
                            cb,
                            writeback_continuation: new_continuation,
                            prev_bytes_written: prev_bytes_written + bytes_written,
                        });
                        continue;
                    }
                    Err(Some(ZramWritebackError::WritebackNoSpace)) => {
                        (WritebackStatus::FAILURE_DEVICE_FULL, 0)
                    }
                    // For errors other than WritebackNoSpace, there's no particular actions
                    // the client can take, so just log and propagate a generic failure.
                    Err(err) => {
                        if err.is_some() {
                            info!("Process writeback failed due to {:?}", err);
                        }
                        (WritebackStatus::FAILURE_OTHER, 0)
                    }
                };
                invoke_process_writeback_callback(&cb, status, bytes_written)
            }
            Either::Left(pidfd) => {
                let per_process_ioctls =
                    per_process_ioctls.as_ref().expect("inconsistent check before work dispatch");
                for device_per_process_ioctls in per_process_ioctls.iter() {
                    if let Err(err) = device_per_process_ioctls.prefetch(&pidfd) {
                        info!("Process prefetch failed due to {:?}", err);
                    }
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
    let num_devices = ctx.zram_devices.len() as u64;
    handle_zram_maintenance::<Z, MeminfoApiImpl, T>(
        ctx.deref_mut(),
        &mut atom,
        &load_zram_writeback_params(num_devices),
        &load_zram_recompression_params(num_devices),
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
    recompression_params: &[Option<mmd::zram::recompression::Params>],
) {
    let ZramContext {
        zram_devices,
        zram_writeback,
        zram_recompression,
        suspend_history,
        idle_marker,
        ..
    } = ctx;

    let mut refresh_idle_pages = true;
    let mut zram_maintenance_active = false;

    // Execute writeback before recompression. Current kernel decompresses
    // pages in zram before writing it back to disk.
    if let (Some(zram_writeback), Some(params)) =
        (zram_writeback.as_mut(), writeback_params.as_ref())
    {
        if !handle_zram_writeback::<Z, M, T>(
            zram_devices,
            zram_writeback,
            params,
            suspend_history.as_ref(),
            idle_marker.as_idle_marker(),
            atom,
        ) {
            refresh_idle_pages = false;
        }
        zram_maintenance_active = true;
    }

    if let Some(zram_recompression) = zram_recompression.as_mut() {
        recompression_params.iter().zip(zram_devices.iter()).for_each(|(params, zram)| {
            let Some(params) = params else {
                return;
            };
            if !handle_zram_recompression::<Z, M, T>(
                zram,
                zram_recompression,
                params,
                suspend_history.as_ref(),
                idle_marker.as_idle_marker(),
                atom,
            ) {
                refresh_idle_pages = false;
            }
            zram_maintenance_active = true;
        })
    }

    if refresh_idle_pages && zram_maintenance_active {
        if let ZramIdleMarker::Untracked(marker) = idle_marker {
            for zram in zram_devices.iter() {
                if let Err(e) = marker.refresh(zram) {
                    error!("failed to refresh untracked idle marker: {e:?}");
                }
            }
        }
    }
}

/// Return whether it is okay to refresh IdleMarker.
fn handle_zram_recompression<Z: SysfsZramApi, M: MeminfoApi, T: TimeApi>(
    zram: &Z,
    zram_recompression: &mut ZramRecompression,
    params: &mmd::zram::recompression::Params,
    suspend_history: Option<&SuspendHistory>,
    idle_marker: &dyn IdleMarker,
    atom: &mut ZramMaintenanceExecuted,
) -> bool {
    if !idle_marker.is_initialized() {
        atom.recompression_result = statslog_rust::zram_maintenance_executed::RecompressionResult::RecompressionTryMarkIdleAgain;
        return true;
    }

    let start = Instant::now();
    let result = zram_recompression.mark_and_recompress::<Z, M>(
        zram,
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
    zram_devices: &[Z],
    zram_writeback: &mut ZramWriteback,
    params: &mmd::zram::writeback::Params,
    suspend_history: Option<&SuspendHistory>,
    idle_marker: &dyn IdleMarker,
    atom: &mut ZramMaintenanceExecuted,
) -> bool {
    if !idle_marker.is_initialized() {
        atom.writeback_result =
            statslog_rust::zram_maintenance_executed::WritebackResult::WritebackTryMarkIdleAgain;
        return true;
    }

    let stats = match load_zram_writeback_stats(zram_devices) {
        Ok(v) => v,
        Err(e) => {
            error!("failed to load zram writeback stats: {e:?}");
            atom.writeback_result =
                statslog_rust::zram_maintenance_executed::WritebackResult::WritebackLoadStatsFail;
            return false;
        }
    };

    let start = Instant::now();
    let zram_device: Vec<&Z> = zram_devices.iter().collect();
    let result = zram_writeback.mark_and_flush_pages::<Z, M>(
        &zram_device,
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
            let total_written_pages_4k = details
                .huge_idle
                .written_pages_4k
                .saturating_add(details.idle.written_pages_4k)
                .saturating_add(details.huge.written_pages_4k);
            if total_written_pages_4k > 0 {
                info!(
                    "zram writeback: huge_idle: {} pages, idle: {} pages, huge: {} pages",
                    details.huge_idle.written_pages_4k,
                    details.idle.written_pages_4k,
                    details.huge.written_pages_4k
                );
            }
            // If there is no limit or if we managed to write everything without hitting the
            // limit, it means there are no idle pages left in zram. If we did hit the limit,
            // it means there is no idle pages remaining because mmd always write back huge pages last.
            details.limit.is_none_or(|limit| limit.actual_pages_4k != total_written_pages_4k)
                || details.huge.written_pages_4k > 0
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
    per_process_ioctls: &[PerProcessIoctls],
    pidfd: &OwnedFd,
    cur_state: PerProcessWbState,
    stop_signal: &AtomicBool,
) -> Result<(u64, Option<PerProcessWbState>), Option<ZramWritebackError>> {
    let mut ctx = ctx.lock().expect("mmd aborts on panics");
    let ZramContext { zram_devices, zram_writeback, .. } = ctx.deref_mut();

    let Some(params) = load_zram_writeback_params(zram_devices.len() as u64) else {
        info!("writeback disabled mid-operation");
        return Err(None);
    };

    let zram_devices = zram_devices.iter().zip(per_process_ioctls.iter());
    zram_writeback
        .as_mut()
        .expect("writeback disappeared")
        .writeback_process_zram_memory(
            zram_devices,
            &params,
            T::get_boot_time(),
            pidfd,
            cur_state,
            stop_signal,
        )
        .map_err(Some)
}

fn load_zram_writeback_params(num_devices: u64) -> Option<mmd::zram::writeback::Params> {
    if !BoolProp::ZramWritebackEnabled.get(DEFAULT_ZRAM_WRITEBACK_ENABLED) {
        return None;
    }
    let mut params = mmd::zram::writeback::Params::default();
    params.limit_enabled = BoolProp::ZramWritebackLimitEnabled.get(params.limit_enabled);
    params.backoff_duration = SecondsProp::ZramWritebackBackoff.get(params.backoff_duration);
    params.min_idle = SecondsProp::ZramWritebackMinIdle.get(params.min_idle);
    params.max_idle = SecondsProp::ZramWritebackMaxIdle.get(params.max_idle);
    params.min_bytes = U64Prop::ZramWritebackMinBytes.get(params.min_bytes);
    params.max_bytes = U64Prop::ZramWritebackMaxBytes.get(params.max_bytes);
    params.max_bytes_per_day = U64Prop::ZramWritebackMaxBytesPerDay.get(params.max_bytes_per_day);
    for idx in 0..num_devices {
        let mut pdp = mmd::zram::writeback::PerDeviceParams::default();
        pdp.huge_idle = PerDeviceBoolProp::ZramWritebackHugeIdleEnabled.get(idx, pdp.huge_idle);
        pdp.idle = PerDeviceBoolProp::ZramWritebackIdleEnabled.get(idx, pdp.idle);
        pdp.huge = PerDeviceBoolProp::ZramWritebackHugeEnabled.get(idx, pdp.huge);
        params.per_device_params.push(pdp)
    }
    Some(params)
}

fn load_zram_writeback_stats<Z: SysfsZramApi>(
    zram_devices: &[Z],
) -> anyhow::Result<mmd::zram::writeback::Stats> {
    let mut orig_data_size = 0;
    let mut current_writeback_pages_4k = 0;
    for zram in zram_devices {
        let mm_stat = mmd::zram::stats::ZramMmStat::load(zram).context("load mm_stat")?;
        let bd_stat = mmd::zram::stats::ZramBdStat::load(zram).context("load bd_stat")?;
        orig_data_size += mm_stat.orig_data_size;
        current_writeback_pages_4k += bd_stat.bd_count_pages_4k;
    }
    Ok(mmd::zram::writeback::Stats { orig_data_size, current_writeback_pages_4k })
}

fn load_zram_recompression_params(
    num_devices: u64,
) -> Vec<Option<mmd::zram::recompression::Params>> {
    (0..num_devices)
        .map(|idx| {
            if !PerDeviceBoolProp::ZramRecompressionEnabled
                .get(idx, DEFAULT_ZRAM_RECOMPRESSION_ENABLED)
            {
                return None;
            }
            let mut params = mmd::zram::recompression::Params::default();
            params.backoff_duration =
                SecondsProp::ZramRecompressionBackoff.get(params.backoff_duration);
            params.min_idle = SecondsProp::ZramRecompressionMinIdle.get(params.min_idle);
            params.max_idle = SecondsProp::ZramRecompressionMaxIdle.get(params.max_idle);
            params.huge_idle =
                PerDeviceBoolProp::ZramRecompressionHugeIdleEnabled.get(idx, params.huge_idle);
            params.idle = PerDeviceBoolProp::ZramRecompressionIdleEnabled.get(idx, params.idle);
            params.huge = PerDeviceBoolProp::ZramRecompressionHugeEnabled.get(idx, params.huge);
            params.threshold_bytes =
                PerDeviceU64Prop::ZramRecompressionThresholdBytes.get(idx, params.threshold_bytes);
            Some(params)
        })
        .collect()
}
