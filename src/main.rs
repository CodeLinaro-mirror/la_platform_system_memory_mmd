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

//! mmd is a native daemon managing memory task:
//!
//! * zram

mod service;

use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;
use std::time::Instant;

use binder::BinderFeatures;
use log::error;
use log::info;
use log::warn;
use log::LevelFilter;
use mmd::suspend_history::SuspendHistory;
use mmd::suspend_history::SuspendMonitor;
use mmd::time::TimeApi;
use mmd::time::TimeApiImpl;
use mmd::zram::idle::IdleMarker;
use mmd::zram::idle::TrackedIdleMarker;
use mmd::zram::idle::UntrackedIdleMarker;
use mmd::zram::recompression::get_zram_recompression_status;
use mmd::zram::recompression::ZramRecompression;
use mmd::zram::recompression::ZramRecompressionStatus;
use mmd::zram::setup::is_zram_swap_activated;
use mmd::zram::setup::SetupApiImpl;
use mmd::zram::stats::load_total_zram_size;
use mmd::zram::stats::Error as StatsError;
use mmd::zram::writeback::get_zram_writeback_status;
use mmd::zram::writeback::ZramWriteback;
use mmd::zram::writeback::ZramWritebackStatus;
use mmd::zram::SysfsZramApi;
use mmd::zram::SysfsZramApiImpl;
use mmd_aidl_interface::aidl::android::os::IMmd::BnMmd;
use mmd_android::atom::report_zram_bd_stat;
use mmd_android::atom::report_zram_io_stat;
use mmd_android::atom::report_zram_mm_stat;
use mmd_android::properties::BoolProp;
use mmd_android::properties::SecondsProp;
use mmd_android::properties::U64Prop;
use rustutils::android::system_properties;
use statspull_rust::set_pull_atom_callback;

enum ZramIdleMarker<Z: SysfsZramApi, T: TimeApi> {
    /// When zram is built with idle tracking support via CONFIG_ZRAM_MEMORY_TRACKING or
    /// CONFIG_ZRAM_TRACK_ENTRY_ACTIME, we will mark blocks as idle based on the calculations
    /// performed by mmd.
    Tracked(TrackedIdleMarker<Z>),

    /// If zram does not support tracking our only option for idle, writeback is periodically
    /// marking all blocks in zram as idle. Any blocks remaining after another idle period will
    /// be known to be at least the idle period in age. This approach has the limitation that
    /// we can never writeback more frequently than the idle period.
    Untracked(UntrackedIdleMarker<T>),
}

impl<Z: SysfsZramApi, T: TimeApi> ZramIdleMarker<Z, T> {
    fn as_idle_marker(&self) -> &dyn IdleMarker {
        match self {
            ZramIdleMarker::Tracked(m) => m,
            ZramIdleMarker::Untracked(m) => m,
        }
    }
}

struct ZramContext<Z: SysfsZramApi, T: TimeApi> {
    zram_devices: Vec<Z>,
    zram_writeback: Option<ZramWriteback>,
    zram_recompression: Option<ZramRecompression>,
    suspend_history: Option<SuspendHistory>,
    idle_marker: ZramIdleMarker<Z, T>,
    last_maintenance_at: Instant,
}

const DEFAULT_ZRAM_WRITEBACK_ENABLED: bool = false;
const DEFAULT_ZRAM_RECOMPRESSION_ENABLED: bool = false;

fn main() {
    let cmd = std::env::args().nth(1).unwrap_or_default();
    // "mmd --set-property" command copies the AConfig flag to "mmd.enabled_aconfig" system
    // property as either "true" or "false".
    // This is the workaround for init language which does not support AConfig integration.
    // TODO: b/380365026 - Remove "--set-property" command when init language supports AConfig
    // integration.
    if cmd == "--set-property" {
        let value = if mmd_flags::mmd_enabled() { "true" } else { "false" };
        system_properties::write("mmd.enabled_aconfig", value).expect("set system property");
        return;
    }

    let _init_success = logger::init(
        // TODO: b/376123745 - Update logging level to Info before releasing mmd to avoid logging
        // spams.
        logger::Config::default().with_tag_on_device("mmd").with_max_level(LevelFilter::Trace),
    );

    if !cmd.is_empty() {
        error!("unexpected command {cmd}. mmd only supports either --set-property or no args.");
        return;
    }

    if !mmd_flags::mmd_enabled() {
        // It is mmd.rc responsibility to start mmd process only if AConfig flag is enabled.
        // This is a safe guard to ensure that mmd runs only when AConfig flag is enabled.
        warn!("mmd is disabled");
        return;
    }

    let num_zram_devices = U64Prop::ZramNumDevices.get(mmd_android::DEFAULT_NUM_ZRAM_DEVICES);
    let zram_devices: Vec<_> = (0..num_zram_devices).map(SysfsZramApiImpl::new).collect();
    let zram_size: Result<_, StatsError> = zram_devices.iter().try_fold(None, |acc, zram| {
        let Some(writeback_disk_size) = load_zram_writeback_disk_size(zram)? else {
            return Ok(None);
        };
        let zram_size = load_total_zram_size(zram)?;
        let acc = acc.unwrap_or((0, 0));
        Ok(Some((zram_size + acc.0, writeback_disk_size + acc.1)))
    });
    let zram_writeback = match zram_size {
        Ok(Some((total_zram_size, zram_writeback_disk_size))) => {
            info!("zram writeback is activated");
            Some(ZramWriteback::new(total_zram_size, zram_writeback_disk_size))
        }
        Ok(None) => {
            info!("zram writeback is not activated");
            None
        }
        Err(e) => {
            error!("failed to load zram config: {e:?}");
            None
        }
    };

    let do_recompression: std::io::Result<_> = zram_devices.iter().try_fold(false, |acc, zram| {
        Ok(acc || (get_zram_recompression_status(zram)? == ZramRecompressionStatus::Activated))
    });
    let zram_recompression = match do_recompression {
        Ok(true) => {
            info!("zram recompression is activated");
            Some(ZramRecompression::new())
        }
        Ok(false) => {
            info!("zram recompression is not activated");
            None
        }
        Err(e) => {
            error!("failed to check zram recompression is activated: {e:?}");
            None
        }
    };

    let mut idle_marker = ZramIdleMarker::Tracked(TrackedIdleMarker::new());
    if zram_writeback.is_some() || zram_recompression.is_some() {
        match is_idle_aging_supported(zram_devices.first().expect("wb/recomp with no zram?")) {
            Ok(idle_aging_supported) => {
                if !idle_aging_supported {
                    warn!(
                        "Neither CONFIG_ZRAM_MEMORY_TRACKING nor CONFIG_ZRAM_TRACK_ENTRY_ACTIME \
                        kernel config is enabled. Fallback to untracked idle page marker."
                    );
                    let mut marker = UntrackedIdleMarker::<TimeApiImpl>::new();
                    for zram in zram_devices.iter() {
                        if let Err(e) = marker.refresh(zram) {
                            error!("failed to refresh untracked idle page marker on start: {e:?}");
                        }
                    }
                    idle_marker = ZramIdleMarker::Untracked(marker);
                }
            }
            Err(e) => {
                error!(
                    "failed to check whether idle aging is supported, mmd zram maintenance is \
                    enabled but might not work properly: {e:?}"
                );
            }
        }
    }

    let monitor_suspend_history: bool = !BoolProp::ZramIdlePageSuspendIsIdle.get(false);
    let ctx = Arc::new(Mutex::new(ZramContext {
        zram_devices,
        zram_writeback,
        zram_recompression,
        suspend_history: monitor_suspend_history.then(SuspendHistory::new),
        idle_marker,
        last_maintenance_at: Instant::now(),
    }));

    let mmd_service = service::MmdService::new(ctx.clone());
    let mmd_service_binder = BnMmd::new_binder(mmd_service, BinderFeatures::default());
    binder::add_service("mmd", mmd_service_binder.as_binder()).expect("register service");

    let suspend_monitor_thread_handle = if monitor_suspend_history {
        let ctx_clone = ctx.clone();
        Some(std::thread::spawn(move || {
            let mut suspend_monitor = SuspendMonitor::<TimeApiImpl>::new();
            loop {
                // Storing suspend duration log in 1 hour interval has a good enough resolution to
                // adjust 2 (for zram recompression) ~ 25 (for zram writeback) hours idle duration at
                // SuspendHistory.
                std::thread::sleep(Duration::from_secs(3600));

                let max_idle_duration = std::cmp::max(
                    SecondsProp::ZramWritebackMaxIdle
                        .get(mmd::zram::writeback::Params::default().max_idle),
                    SecondsProp::ZramRecompressionMaxIdle
                        .get(mmd::zram::recompression::Params::default().max_idle),
                );
                let (suspend_duration, now_boot) = suspend_monitor.generate_suspend_duration();
                let mut ctx = ctx_clone.lock().expect("mmd aborts on panics");
                ctx.suspend_history
                    .as_mut()
                    .expect("mmd aborts on panics")
                    .record_suspend_duration(suspend_duration, now_boot, max_idle_duration);
            }
        }))
    } else {
        None
    };

    // mmd sends reports of zram stats if zram is activated on the device regardless of who (mmd or
    // others) manages zram.
    if is_zram_swap_activated::<SetupApiImpl>().unwrap_or(false) {
        let ctx_clone = ctx.clone();
        set_pull_atom_callback(statslog_rust_header::Atoms::ZramMmStatMmd, None, move || {
            report_zram_mm_stat(&ctx_clone.lock().expect("mmd panics on abort").zram_devices)
        });
        let ctx_clone = ctx.clone();
        set_pull_atom_callback(statslog_rust_header::Atoms::ZramBdStatMmd, None, move || {
            report_zram_bd_stat(&ctx_clone.lock().expect("mmd panics on abort").zram_devices)
        });
        set_pull_atom_callback(statslog_rust_header::Atoms::ZramIoStatMmd, None, move || {
            report_zram_io_stat(&ctx.lock().expect("mmd panics on abort").zram_devices)
        });
    }

    info!("mmd started");

    binder::ProcessState::join_thread_pool();

    if let Some(handle) = suspend_monitor_thread_handle {
        handle.join().expect("thread join");
    }
}

/// Whether zram idle aging is supported.
///
/// Idle aging requires either CONFIG_ZRAM_MEMORY_TRACKING or CONFIG_ZRAM_TRACK_ENTRY_ACTIME
/// kernel config enabled to work. If it's not supported by the kernel, -EINVAL will be
/// returned from writing a number to the idle file after the zram device is initialized.
fn is_idle_aging_supported(zram: &SysfsZramApiImpl) -> std::io::Result<bool> {
    match zram.set_idle(&u32::MAX.to_string()) {
        Err(e) => {
            if e.kind() == std::io::ErrorKind::InvalidInput {
                Ok(false)
            } else {
                Err(e)
            }
        }
        _ => Ok(true),
    }
}

/// Loads the zram writeback disk size.
///
/// If zram writeback is not enabled, this returns `Ok(None)`.
pub fn load_zram_writeback_disk_size(zram: &SysfsZramApiImpl) -> std::io::Result<Option<u64>> {
    if get_zram_writeback_status(zram)? == ZramWritebackStatus::Activated {
        Ok(mmdproperties::mmdproperties::actual_zram_backing_device_size().unwrap_or(None))
    } else {
        Ok(None)
    }
}
