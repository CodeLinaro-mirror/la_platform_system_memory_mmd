// Copyright 2025, The Android Open Source Project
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

use std::fmt;
use std::path::Path;
use std::path::PathBuf;
use std::thread::JoinHandle;

use anyhow::anyhow;
use anyhow::Context;
use dm::loopdevice::LoopDevice;
use log::error;
use log::info;
use log::warn;
use log::LevelFilter;
use mmd::os::get_page_count;
use mmd::os::get_page_size;
use mmd::size_spec::parse_size_spec;
use mmd::zram::recompression::get_zram_recompression_status;
use mmd::zram::recompression::ZramRecompressionStatus;
use mmd::zram::setup::activate_zram;
use mmd::zram::setup::create_zram_writeback_device;
use mmd::zram::setup::enable_zram_writeback_limit;
use mmd::zram::setup::get_block_device_size;
use mmd::zram::setup::get_supported_compression_algorithms;
use mmd::zram::setup::is_zram_swap_activated;
use mmd::zram::setup::SetupApiImpl;
use mmd::zram::setup::WritebackDeviceSetupError;
use mmd::zram::writeback::get_zram_writeback_status;
use mmd::zram::writeback::ZramWritebackStatus;
use mmd::zram::SysfsZramApi;
use mmd::zram::SysfsZramApiImpl;
use mmd_android::atom::create_default_setup_atom;
use mmd_android::atom::update_zram_setup_metrics;
use mmd_android::block_dev::clear_block_device_scheduler;
use mmd_android::block_dev::configure_block_device_queue_depth;
use mmd_android::block_dev::configure_block_device_queue_depth_from_value;
use mmd_android::properties::is_zram_enabled;
use mmd_android::properties::BoolProp;
use mmd_android::properties::PerDeviceBoolProp;
use mmd_android::properties::PerDeviceStringProp;
use mmd_android::properties::PerDeviceU64Prop;
use mmd_android::properties::U64Prop;
use nix::sys::statvfs::statvfs;
use rustutils::android::system_properties;
use statslog_rust::zram_setup_executed::CompAlgorithmSetupResult;
use statslog_rust::zram_setup_executed::RecompressionSetupResult;
use statslog_rust::zram_setup_executed::WritebackSetupResult;
use statslog_rust::zram_setup_executed::ZramSetupExecuted;
use statslog_rust::zram_setup_executed::ZramSetupResult;

// This is the hardcoded output path where vold initializes a per-boot
// encrypted partition aliased on top of the physical partition specified
// by mmd.zram.writeback.partition_name.
const PRECREATED_ZRAM_WB_PATH: &str = "/dev/block/mapper/zram_wb";

const DEFAULT_ZRAM_WRITEBACK_ENABLED: bool = false;

// In Android zram writeback file is an O_TMPFILE in "/data/per_boot/zram".
const ZRAM_WRITEBACK_FILE_PATH: &str = "/data/per_boot/zram";

// Default writeback device size of 1G.
const DEFAULT_WRITEBACK_DEVICE_SIZE: &str = "1073741824";

// Default minimum freespace for writeback file setup is 1.5G.
const DEFAULT_WRITEBACK_MIN_FREE_SPACE_MIB: u64 = 1536;

const DEFAULT_ZRAM_RECOMPRESSION_ENABLED: bool = false;
const DEFAULT_ZRAM_RECOMPRESSION_ALGORITHM: &str = "zstd";

const MAX_ZRAM_PERCENTAGE_ALLOWED: u64 = 500;
const MAX_WRITEBACK_SIZE_PERCENTAGE_ALLOWED: u64 = 100;

// MiB in bytes.
const MIB: u64 = 1 << 20;

#[derive(thiserror::Error)]
#[error("{source}")]
struct WritebackSetupError {
    source: anyhow::Error,
    reason: WritebackSetupResult,
}

impl fmt::Debug for WritebackSetupError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{0:?}", self.source)
    }
}

fn setup_zram_writeback(
    zram: &SysfsZramApiImpl,
) -> Result<
    (u64, Option<JoinHandle<()>>, WritebackSetupResult, Option<LoopDevice>),
    WritebackSetupError,
> {
    let zram_writeback_status =
        get_zram_writeback_status(zram).map_err(|e| WritebackSetupError {
            source: e.into(),
            reason: WritebackSetupResult::WritebackSetupCheckStatus,
        })?;
    match zram_writeback_status {
        ZramWritebackStatus::Unsupported => {
            return Err(WritebackSetupError {
                source: anyhow!(
                    "zram writeback is not supported by the kernel, skipping zram \
                    writeback device setup"
                ),
                reason: WritebackSetupResult::WritebackSetupNotSupported,
            });
        }
        ZramWritebackStatus::Activated => {
            return Err(WritebackSetupError {
                source: anyhow!(
                    "zram writeback is already activated, skipping zram writeback device setup"
                ),
                reason: WritebackSetupResult::WritebackSetupActivated,
            });
        }
        ZramWritebackStatus::NotConfigured => {
            // Do nothing, we should proceed to set up the writeback device.
        }
    };

    if BoolProp::ZramWritebackLimitEnabled.get(true) {
        enable_zram_writeback_limit(zram)
            .context("failed to enable zram writeback limit")
            .map_err(|e| WritebackSetupError {
                source: e,
                reason: WritebackSetupResult::WritebackSetupWritebackLimitEnableFail,
            })?;
    }

    let (device_path, backing_device_size, join_handle, success_result, loop_device): (
        PathBuf,
        u64,
        Option<std::thread::JoinHandle<()>>,
        WritebackSetupResult,
        Option<LoopDevice>,
    ) = setup_zram_writeback_backing_device(zram)?;
    if backing_device_size == 0 {
        return Ok((0, None, success_result, None));
    }

    mmdproperties::mmdproperties::set_actual_zram_backing_device_size(backing_device_size)
        .context("failed to update actual zram writeback device size")
        .map_err(|e| WritebackSetupError {
            source: e,
            reason: WritebackSetupResult::WritebackSetupSetActualDeviceSizeFail,
        })?;

    if am_flags::enable_zram_writeback() {
        // See comment in MmdService::new() for why we enable compressed writeback here.
        if zram.read_compressed_writeback().is_ok() {
            if let Err(e) = zram.write_compressed_writeback("1") {
                error!("error enabling compressed writeback: {e:?}");
            }
        }
    }

    let device_path_str = device_path
        .to_str()
        .context("failed to get backing device path")
        .map_err(|e| WritebackSetupError {
            source: e,
            reason: WritebackSetupResult::WritebackSetupCreateBackingDeviceFail,
        })?;
    zram.write_backing_dev(device_path_str).context("failed to set zram backing device").map_err(
        |e| WritebackSetupError {
            source: e,
            reason: WritebackSetupResult::WritebackSetupSetWritebackDeviceFail,
        },
    )?;
    Ok((backing_device_size, join_handle, success_result, loop_device))
}

fn setup_zram_writeback_backing_device(
    zram: &SysfsZramApiImpl,
) -> Result<
    (PathBuf, u64, Option<std::thread::JoinHandle<()>>, WritebackSetupResult, Option<LoopDevice>),
    WritebackSetupError,
> {
    let partition_name = PerDeviceStringProp::ZramWritebackPartitionName.get(zram.idx(), "");
    let is_partition_configured = !partition_name.is_empty();

    if is_partition_configured {
        let dev_path = PathBuf::from(PRECREATED_ZRAM_WB_PATH);
        info!("Checking if pre-created zram writeback DM device exists: {:?}", dev_path);

        if dev_path.exists() {
            if let Ok(size) = get_block_device_size(PRECREATED_ZRAM_WB_PATH) {
                info!("Attached pre-created zram writeback DM device, size: {}", size);
                return Ok((
                    dev_path,
                    size,
                    None,
                    WritebackSetupResult::WritebackSetupSuccessPartition,
                    None,
                ));
            } else {
                warn!("Failed to get size of pre-created zram writeback DM device");
            }
        } else {
            warn!("Pre-created zram writeback DM device not found, skipping to Loopback");
        }
    }

    let backing_device_size_spec =
        PerDeviceStringProp::ZramWritebackDeviceSize.get(zram.idx(), DEFAULT_WRITEBACK_DEVICE_SIZE);

    let partition_stat =
        statvfs("/data").context("failed to get /data partition stats").map_err(|e| {
            WritebackSetupError { source: e, reason: WritebackSetupResult::WritebackSetupParseSpec }
        })?;

    #[allow(clippy::useless_conversion)]
    let partition_block_size = u64::from(partition_stat.fragment_size());

    let requested_device_size = parse_size_spec(
        &backing_device_size_spec,
        partition_block_size,
        #[allow(clippy::useless_conversion)]
        u64::from(partition_stat.blocks()),
        MAX_WRITEBACK_SIZE_PERCENTAGE_ALLOWED,
    )
    .context("failed to parse device size spec")
    .map_err(|e| WritebackSetupError {
        source: e,
        reason: WritebackSetupResult::WritebackSetupParseSpec,
    })?;

    #[allow(clippy::useless_conversion)]
    let loop_size = mmd::zram::adjust_writeback_device_size(
        requested_device_size,
        U64Prop::ZramWritebackMinFreeSpaceMib.get(DEFAULT_WRITEBACK_MIN_FREE_SPACE_MIB) * MIB,
        partition_block_size * u64::from(partition_stat.blocks_free()),
        partition_block_size,
    );

    if loop_size == 0 {
        warn!("zram writeback is enabled but backing device size is 0, skipping zram writeback device setup");
        return Ok((
            PathBuf::new(),
            0,
            None,
            WritebackSetupResult::WritebackSetupDeviceSizeZero,
            None,
        ));
    }

    let loop_device = create_zram_writeback_device::<SetupApiImpl>(
        Path::new(ZRAM_WRITEBACK_FILE_PATH),
        loop_size,
    )
    .map_err(|e| match e {
        WritebackDeviceSetupError::CreateBackingFile(_) => WritebackSetupError {
            source: e.into(),
            reason: WritebackSetupResult::WritebackSetupCreateBackingFileFail,
        },
        WritebackDeviceSetupError::CreateBackingDevice(_) => WritebackSetupError {
            source: e.into(),
            reason: WritebackSetupResult::WritebackSetupCreateBackingDeviceFail,
        },
    })?;

    let path = PathBuf::from(&loop_device.path);

    let device_name = path
        .file_name()
        .and_then(std::ffi::OsStr::to_str)
        .context("failed to get backing device name")
        .map_err(|e| WritebackSetupError {
            source: e,
            reason: WritebackSetupResult::WritebackSetupCreateBackingDeviceFail,
        })?;

    if let Err(e) = clear_block_device_scheduler(device_name) {
        warn!("failed to clear writeback device scheduler: {e:?}");
    }

    let device_name_string = device_name.to_string();
    let handle = if !BoolProp::ZramWritebackUseNrTagsProp.get(false) {
        Some(std::thread::spawn(move || {
            if let Err(e) = configure_block_device_queue_depth(&device_name_string, "/") {
                warn!("failed to configure device queue depth: {e:?}");
            }
        }))
    } else {
        None
    };

    let success_result = if is_partition_configured {
        WritebackSetupResult::WritebackSetupSuccessLoopbackFallback
    } else {
        WritebackSetupResult::WritebackSetupSuccess
    };
    Ok((path, loop_size, handle, success_result, Some(loop_device)))
}

#[derive(thiserror::Error)]
#[error("{source}")]
struct RecompressionError {
    source: anyhow::Error,
    reason: RecompressionSetupResult,
}

impl fmt::Debug for RecompressionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{0:?}", self.source)
    }
}

fn setup_zram_recompression(zram: &SysfsZramApiImpl) -> Result<(), RecompressionError> {
    match get_zram_recompression_status(zram).map_err(|e| RecompressionError {
        source: e.into(),
        reason: RecompressionSetupResult::RecompressionSetupCheckStatus,
    })? {
        ZramRecompressionStatus::Unsupported => {
            return Err(RecompressionError {
                source: anyhow!(
                    "zram recompression is not supported by the kernel, skipping zram \
                    recompression setup"
                ),
                reason: RecompressionSetupResult::RecompressionSetupNotSupported,
            });
        }
        ZramRecompressionStatus::Activated => {
            return Err(RecompressionError {
                source: anyhow!(
                    "zram recompression is already activated, skipping zram recompression setup"
                ),
                reason: RecompressionSetupResult::RecompressionSetupActivated,
            });
        }
        ZramRecompressionStatus::NotConfigured => {
            // Do nothing, we should proceed to set up recompression algorithm.
        }
    };

    let recompression_algorithm = PerDeviceStringProp::ZramRecompressionAlgorithm
        .get(zram.idx(), DEFAULT_ZRAM_RECOMPRESSION_ALGORITHM);
    let supported_algorithms = get_supported_compression_algorithms(zram)
        .context("failed to get supported zram compression algorithms")
        .map_err(|e| RecompressionError {
            source: e,
            // TODO: b/402163036 - Add ReadSupportedAlgorithms error code for recompression setup result.
            reason: RecompressionSetupResult::RecompressionSetupUnspecified,
        })?;
    if !supported_algorithms.contains(&recompression_algorithm) {
        return Err(RecompressionError {
            source: anyhow!(
                "zram recompression algorithm {recompression_algorithm} is not supported by the \
                kernel, please use one of the following algorithms: {supported_algorithms:?}"
            ),
            // TODO: b/402163036 - Add InvalidInput error code for recompression setup result.
            reason: RecompressionSetupResult::RecompressionSetupUnspecified,
        });
    }

    let recomp_algo_config = format!("algo={recompression_algorithm}");
    zram.write_recomp_algorithm(&recomp_algo_config)
        .context(format!(
            "Failed to set up recompression algorithm with config {recomp_algo_config}"
        ))
        .map_err(|e| RecompressionError {
            source: e,
            reason: RecompressionSetupResult::RecompressionSetupSetRecompAlgorithmFail,
        })?;

    Ok(())
}

#[derive(thiserror::Error)]
#[error("{source}")]
struct CompressionAlgoSetupError {
    source: anyhow::Error,
    reason: CompAlgorithmSetupResult,
}

impl std::fmt::Debug for CompressionAlgoSetupError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{0:?}", self.source)
    }
}

fn setup_zram_comp_algorithm(
    zram: &SysfsZramApiImpl,
    comp_algorithm: String,
) -> Result<(), CompressionAlgoSetupError> {
    let supported_algorithms = get_supported_compression_algorithms(zram)
        .context("failed to get supported zram compression algorithms")
        .map_err(|e| CompressionAlgoSetupError {
            source: e,
            // TODO: b/402163036 - Add ReadSupportedAlgorithms error code for compression algo setup
            // result.
            reason: CompAlgorithmSetupResult::CompAlgorithmSetupUnspecified,
        })?;
    if !supported_algorithms.contains(&comp_algorithm) {
        return Err(CompressionAlgoSetupError {
            source: anyhow!(
                "zram compression algorithm {comp_algorithm} is not supported by the \
                kernel, please use one of the following algorithms: {supported_algorithms:?}"
            ),
            // TODO: b/402163036 - Add InvalidInput error code for compression algo setup result.
            reason: CompAlgorithmSetupResult::CompAlgorithmSetupUnspecified,
        });
    }
    zram.write_comp_algorithm(&comp_algorithm)
        .context(format!("Failed to set up compression algorithm with config {comp_algorithm}"))
        .map_err(|e| CompressionAlgoSetupError {
            source: e,
            reason: CompAlgorithmSetupResult::CompAlgorithmSetupFail,
        })?;
    Ok(())
}

fn setup_zram(
    zram: &SysfsZramApiImpl,
    zram_setup_atom: &mut ZramSetupExecuted,
) -> anyhow::Result<(Option<JoinHandle<()>>, Option<LoopDevice>)> {
    zram_setup_atom.zram_setup_result = ZramSetupResult::ZramSetupCheckStatus;

    zram.setup_permissions()?;

    let mut _loop_device = None;
    let join_handle = if BoolProp::ZramWritebackEnabled.get(DEFAULT_ZRAM_WRITEBACK_ENABLED) {
        match setup_zram_writeback(zram) {
            Ok((device_size, join_handle, success_result, loop_device)) => {
                if device_size > 0 {
                    // u64 bytes in MiB should fit int64.
                    zram_setup_atom.writeback_size_mb = (device_size / MIB) as i64;
                    zram_setup_atom.writeback_setup_result = success_result;
                } else {
                    zram_setup_atom.writeback_setup_result =
                        WritebackSetupResult::WritebackSetupDeviceSizeZero;
                }
                _loop_device = loop_device;
                join_handle
            }
            Err(e) => {
                error!(
                    "failed to set up zram writeback: {e:?}, zram device will be set up with no \
                    backing device"
                );
                zram_setup_atom.writeback_setup_result = e.reason;
                None
            }
        }
    } else {
        None
    };

    if PerDeviceBoolProp::ZramRecompressionEnabled
        .get(zram.idx(), DEFAULT_ZRAM_RECOMPRESSION_ENABLED)
    {
        match setup_zram_recompression(zram) {
            Ok(()) => {
                zram_setup_atom.recompression_setup_result =
                    RecompressionSetupResult::RecompressionSetupSuccess;
            }
            Err(e) => {
                error!(
                    "failed to set up zram recompression: {e:?}, zram device will be set up \
                    without recompression feature"
                );
                zram_setup_atom.recompression_setup_result = e.reason;
            }
        }
    }

    zram_setup_atom.zram_setup_result = ZramSetupResult::ZramSetupParseSpec;
    let zram_size_spec = PerDeviceStringProp::ZramSize.get(zram.idx(), "50%");
    let zram_size = parse_size_spec(
        &zram_size_spec,
        get_page_size(),
        get_page_count(),
        MAX_ZRAM_PERCENTAGE_ALLOWED,
    )?;
    let comp_algorithm = PerDeviceStringProp::ZramCompAlgorithm.get(zram.idx(), "");
    if !comp_algorithm.is_empty() {
        match setup_zram_comp_algorithm(zram, comp_algorithm) {
            Ok(_) => {
                zram_setup_atom.comp_algorithm_setup_result =
                    CompAlgorithmSetupResult::CompAlgorithmSetupSuccess;
            }
            Err(e) => {
                // Continue to utilize zram with default algorithm if specifying algorithm fails.
                error!("failed to update zram comp algorithm: {e:?}");
                zram_setup_atom.comp_algorithm_setup_result = e.reason;
            }
        }
    }

    let priority = PerDeviceU64Prop::ZramDevicePriority.get(zram.idx(), u64::MAX);
    let priority = if priority != u64::MAX { Some(priority) } else { None };

    let activate_result =
        activate_zram::<SysfsZramApiImpl, SetupApiImpl>(zram, zram_size, priority);
    update_zram_setup_metrics(zram_setup_atom, &activate_result);
    activate_result?;
    // u64 bytes in MiB should fit int64.
    zram_setup_atom.zram_size_mb = (zram_size / MIB) as i64;
    Ok((join_handle, _loop_device))
}

fn configure_queue_depth(zram: &SysfsZramApiImpl) -> anyhow::Result<()> {
    let backing_dev = zram.read_backing_dev().context("failed to read backing_dev")?;
    let dev_name = backing_dev.trim().split('/').next_back().context("no device name")?;
    let queue_depth = U64Prop::ZramWritebackNrTags.get(0);
    Ok(configure_block_device_queue_depth_from_value(dev_name, queue_depth)?)
}

fn main() {
    let _init_success = logger::init(
        // TODO: b/376123745 - Update logging level to Info before releasing mmd to avoid logging
        // spams.
        logger::Config::default().with_tag_on_device("mmd").with_max_level(LevelFilter::Trace),
    );

    let num_zram_devices = U64Prop::ZramNumDevices.get(mmd_android::DEFAULT_NUM_ZRAM_DEVICES);

    let cmd = std::env::args().nth(1);
    if cmd == Some("--configure-queue-depth".to_string()) {
        for i in 0..num_zram_devices {
            let zram = SysfsZramApiImpl::new(i);
            if let Err(e) = configure_queue_depth(&zram) {
                error!("Failed to configure queue depth {:?}", e);
            }
        }
        return;
    } else if let Some(cmd) = cmd {
        error!("unknown command {cmd}");
        return;
    }

    if !mmd_flags::mmd_enabled() {
        // It is mmd.rc responsibility to start mmd process only if AConfig flag is enabled.
        // This is a safe guard to ensure that mmd runs only when AConfig flag is enabled.
        warn!("mmd is disabled");
        return;
    }

    if !is_zram_enabled() {
        warn!("mmd zram setup is disabled");
        return;
    }

    let mut join_handles = Vec::new();
    let mut _loop_devices = Vec::new();
    let zram_activated = is_zram_swap_activated::<SetupApiImpl>();
    if *zram_activated.as_ref().unwrap_or(&true) {
        let mut zram_setup_atom = create_default_setup_atom();
        zram_setup_atom.zram_setup_result = if zram_activated.is_ok() {
            ZramSetupResult::ZramSetupActivated
        } else {
            ZramSetupResult::ZramSetupCheckStatus
        };
        if let Err(e) = zram_setup_atom.stats_write() {
            error!("failed to submit ZramSetupExecuted atom: {e:?}");
        }

        zram_activated.expect("zram setup");
        info!("zram is already on, skipping zram setup");
    } else {
        let mut setup_error = None;
        join_handles.reserve_exact(num_zram_devices as usize);
        for i in 0..num_zram_devices {
            let mut zram_setup_atom = create_default_setup_atom();
            let zram = SysfsZramApiImpl::new(i);
            let setup_zram_result = setup_zram(&zram, &mut zram_setup_atom);
            if let Err(e) = zram_setup_atom.stats_write() {
                error!("failed to submit ZramSetupExecuted atom: {e:?}");
            }

            match setup_zram_result {
                Ok((join_handle, loop_device)) => {
                    join_handles.extend(join_handle);
                    _loop_devices.extend(loop_device);
                }
                Err(err) => setup_error = Some(err),
            };
        }

        if let Some(setup_error) = setup_error {
            // Early setup failures can cause zram initialization to completely
            // fail, which can have catastrophic performance consequences. To
            // avoid that, fall back to a simple 50% memory size zram config.
            if !is_zram_swap_activated::<SetupApiImpl>().unwrap_or_default() {
                error!("Zram setup failed, falling back to simple configuration");

                let zram = SysfsZramApiImpl::new(0);
                let zram_size = get_page_size() * get_page_count() / 2;
                if let Err(err) = activate_zram::<_, SetupApiImpl>(&zram, zram_size, None) {
                    error!("Fallback zram setup failed: {:?}", err);
                }
            }
            // We've logged the error to statsd, but also panic so that the
            // failure is very visible in logs.
            panic!("zram setup failed: {:?}", setup_error);
        }
    }

    system_properties::write("mmd.setup_complete", "true").expect("failed to set setup_complete");
    for join_handle in join_handles {
        let _ = join_handle.join();
    }
}
