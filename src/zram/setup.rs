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

//! This module implements zram setup functionality.
//!
//! The setup implemented in this module assumes that the zram kernel module has been loaded early on init with only 1 zram device (`zram0`).
//!
//! zram kernel documentation https://docs.kernel.org/admin-guide/blockdev/zram.html

#[cfg(test)]
mod tests;

use std::fs::File;
use std::fs::OpenOptions;
use std::io;
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::io::AsRawFd;
use std::path::Path;

use dm::loopdevice;
use dm::loopdevice::LoopDevice;

use crate::os::fallocate;
use crate::zram::SysfsZramApi;

const MKSWAP_BIN_PATH: &str = "/system/bin/mkswap";
const PROC_SWAPS_PATH: &str = "/proc/swaps";

// Constants not defined in rust's libc, copied from bionic instead.
const SWAP_FLAG_PREFER: i32 = 0x8000;
const SWAP_FLAG_PRIO_MASK: i32 = 0x7fff;
const SWAP_FLAG_PRIO_SHIFT: i32 = 0;

/// [SetupApi] is the mockable interface for swap operations.
#[cfg_attr(any(test, feature = "test_utils"), mockall::automock)]
pub trait SetupApi {
    /// Set up zram swap device, returning whether the command succeeded and its output.
    fn mkswap(device_path: &str) -> io::Result<std::process::Output>;
    /// Specify the zram swap device.
    fn swapon(device_path: &std::ffi::CStr, priority: Option<u64>) -> io::Result<()>;
    /// Read swaps areas in use.
    fn read_swap_areas() -> io::Result<String>;
    /// Set up a new loop device for a backing file with size.
    fn attach_loop_device(file: &File, device_size: u64) -> anyhow::Result<loopdevice::LoopDevice>;
}

mod internal {
    const BLK_IOC_MAGIC: u8 = 0x12;
    const BLK_IOC_GETSIZE64: u8 = 114;
    nix::ioctl_read!(blk_ioc_getsize64, BLK_IOC_MAGIC, BLK_IOC_GETSIZE64, u64);
}

/// The implementation of [SetupApi].
pub struct SetupApiImpl;

impl SetupApi for SetupApiImpl {
    fn mkswap(device_path: &str) -> io::Result<std::process::Output> {
        std::process::Command::new(MKSWAP_BIN_PATH).arg(device_path).output()
    }

    fn swapon(device_path: &std::ffi::CStr, priority: Option<u64>) -> io::Result<()> {
        let flags = priority.map_or(0, |p| {
            SWAP_FLAG_PREFER | (((p as i32) & SWAP_FLAG_PRIO_MASK) << SWAP_FLAG_PRIO_SHIFT)
        });
        // SAFETY: device_path is a nul-terminated string.
        let res = unsafe { libc::swapon(device_path.as_ptr(), flags) };
        if res == 0 {
            Ok(())
        } else {
            Err(std::io::Error::last_os_error())
        }
    }

    fn read_swap_areas() -> io::Result<String> {
        std::fs::read_to_string(PROC_SWAPS_PATH)
    }

    fn attach_loop_device(file: &File, device_size: u64) -> anyhow::Result<loopdevice::LoopDevice> {
        loopdevice::attach_file(
            file,
            0,
            device_size,
            &loopdevice::LoopConfigOptions { direct_io: true, writable: true, autoclear: true },
        )
    }
}

/// Gets the size of a block device in bytes
pub fn get_block_device_size(path: &str) -> io::Result<u64> {
    let file = File::open(path)?;
    let fd = file.as_raw_fd();
    let mut size: u64 = 0;

    // SAFETY: fd is a valid file descriptor and size is a valid stack variable.
    let _ = unsafe { internal::blk_ioc_getsize64(fd, &mut size) }?;
    Ok(size)
}

/// Mutex to synchronize tests using [MockSetupApi].
///
/// mockall for static functions requires synchronization.
///
/// https://docs.rs/mockall/latest/mockall/#static-methods
#[cfg(any(test, feature = "test_utils"))]
pub static SETUP_API_MTX: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Whether or not zram is already set up on the device.
pub fn is_zram_swap_activated<S: SetupApi>() -> io::Result<bool> {
    let swaps = S::read_swap_areas()?;
    // Skip the first line which is header.
    let swap_lines = swaps.lines().skip(1);
    // Swap is turned on if swap file contains entry with zram keyword.
    for line in swap_lines {
        if line.contains("zram") {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Error from [activate].
#[derive(Debug, thiserror::Error)]
pub enum ZramActivationError {
    /// Failed to update zram disk size
    #[error("failed to write zram disk size: {0}")]
    UpdateZramDiskSize(std::io::Error),
    /// Failed to swapon
    #[error("swapon failed: {0}")]
    SwapOn(std::io::Error),
    /// Mkswap command failed
    #[error("failed to execute mkswap: {0}")]
    ExecuteMkSwap(std::io::Error),
    /// Mkswap command failed
    #[error("mkswap failed: {0:?}")]
    MkSwap(std::process::Output),
}

/// Set up a zram device with provided parameters.
pub fn activate_zram<Z: SysfsZramApi, S: SetupApi>(
    zram: &Z,
    zram_size: u64,
    priority: Option<u64>,
) -> Result<(), ZramActivationError> {
    zram.write_disksize(&zram_size.to_string()).map_err(ZramActivationError::UpdateZramDiskSize)?;
    let path = format!("/dev/block/zram{}", zram.idx());
    let output = S::mkswap(&path).map_err(ZramActivationError::ExecuteMkSwap)?;
    if !output.status.success() {
        return Err(ZramActivationError::MkSwap(output));
    }

    let zram_device_path_cstring =
        std::ffi::CString::new(path).expect("device path should have no nul characters");
    S::swapon(&zram_device_path_cstring, priority).map_err(ZramActivationError::SwapOn)?;

    Ok(())
}

/// Error from [create_zram_writeback_device].
#[derive(Debug, thiserror::Error)]
pub enum WritebackDeviceSetupError {
    /// Failed to create backing file
    #[error("failed to create backing file: {0}")]
    CreateBackingFile(std::io::Error),
    /// Failed to create the backing device
    #[error("failed to create backing device: {0}")]
    CreateBackingDevice(anyhow::Error),
}

/// Create a zram backing loop device with provided file path and size.
pub fn create_zram_writeback_device<S: SetupApi>(
    file_path: &Path,
    device_size: u64,
) -> std::result::Result<LoopDevice, WritebackDeviceSetupError> {
    let swap_file = OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_DIRECT | libc::O_TMPFILE)
        .mode(0o000)
        .open(file_path)
        .map_err(WritebackDeviceSetupError::CreateBackingFile)?;

    fallocate(&swap_file, device_size).map_err(WritebackDeviceSetupError::CreateBackingFile)?;

    let loop_device = S::attach_loop_device(&swap_file, device_size)
        .map_err(WritebackDeviceSetupError::CreateBackingDevice)?;

    Ok(loop_device)
}

/// Enables zram writeback limit.
pub fn enable_zram_writeback_limit<Z: SysfsZramApi>(zram: &Z) -> std::io::Result<()> {
    zram.write_writeback_limit_enable("1")
}

/// Gets supported compression algorithms
pub fn get_supported_compression_algorithms<Z: SysfsZramApi>(
    zram: &Z,
) -> std::io::Result<Vec<String>> {
    let contents = zram.read_comp_algorithm()?;
    let supported_algorithms = contents.split_whitespace().map(|s|
        // Selected algorithm is in square brackets
        if s.starts_with("[") && s.ends_with("]") {
            s[1..s.len() - 1].to_string()
        } else {
            s.to_string()
        }
    ).collect();
    Ok(supported_algorithms)
}
