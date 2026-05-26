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

use std::os::unix::process::ExitStatusExt;
use std::path::PathBuf;
use std::sync::LockResult;
use std::sync::MutexGuard;

use mockall::predicate::*;
use mockall::Sequence;

use super::*;
use crate::zram::MockSysfsZramApi;
use crate::zram::ZRAM_API_MTX;

const PROC_SWAP_HEADER: &str = "Filename                                Type            Size            Used            Priority\n";
const DEFAULT_ZRAM_SIZE: u64 = 1000000;
const DEFAULT_WRITEBACK_DEVICE_SIZE: u64 = 1 << 20;

fn success_command_output() -> std::process::Output {
    std::process::Output {
        status: std::process::ExitStatus::from_raw(0),
        stderr: "".to_owned().into_bytes(),
        stdout: "".to_owned().into_bytes(),
    }
}

fn failure_command_output() -> std::process::Output {
    std::process::Output {
        status: std::process::ExitStatus::from_raw(1),
        stderr: "".to_owned().into_bytes(),
        stdout: "".to_owned().into_bytes(),
    }
}

struct MockContext<'a> {
    zram: MockSysfsZramApi,
    read_swap_areas: crate::zram::setup::__mock_MockSetupApi_SetupApi::__read_swap_areas::Context,
    mkswap: crate::zram::setup::__mock_MockSetupApi_SetupApi::__mkswap::Context,
    swapon: crate::zram::setup::__mock_MockSetupApi_SetupApi::__swapon::Context,
    attach_loop_device:
        crate::zram::setup::__mock_MockSetupApi_SetupApi::__attach_loop_device::Context,
    // Lock will be released after mock contexts are dropped.
    _setup_lock: LockResult<MutexGuard<'a, ()>>,
    _zram_lock: LockResult<MutexGuard<'a, ()>>,
}

impl MockContext<'_> {
    fn new() -> Self {
        let _zram_lock = ZRAM_API_MTX.lock();
        let _setup_lock = SETUP_API_MTX.lock();
        Self {
            zram: MockSysfsZramApi::new(),
            read_swap_areas: MockSetupApi::read_swap_areas_context(),
            mkswap: MockSetupApi::mkswap_context(),
            swapon: MockSetupApi::swapon_context(),
            attach_loop_device: MockSetupApi::attach_loop_device_context(),
            _setup_lock,
            _zram_lock,
        }
    }
}

#[test]
fn is_zram_swap_activated_zram_off() {
    let mock = MockContext::new();
    mock.read_swap_areas.expect().returning(|| Ok(PROC_SWAP_HEADER.to_string()));

    assert!(!is_zram_swap_activated::<MockSetupApi>().unwrap());
}

#[test]
fn is_zram_swap_activated_zram_on() {
    let mock = MockContext::new();
    let zram_area = "/dev/block/zram0                        partition       7990996         87040           -2\n";
    mock.read_swap_areas.expect().returning(|| Ok(PROC_SWAP_HEADER.to_owned() + zram_area));

    assert!(is_zram_swap_activated::<MockSetupApi>().unwrap());
}

#[test]
fn activate_success() {
    let mut mock = MockContext::new();
    mock.zram.expect_idx().returning(|| 0);
    let zram_size = 123456;
    let mut seq = Sequence::new();
    mock.zram
        .expect_write_disksize()
        .with(eq("123456"))
        .times(1)
        .returning(|_| Ok(()))
        .in_sequence(&mut seq);
    mock.mkswap
        .expect()
        .with(eq("/dev/block/zram0"))
        .times(1)
        .returning(|_| Ok(success_command_output()))
        .in_sequence(&mut seq);
    mock.swapon
        .expect()
        .with(eq(std::ffi::CString::new("/dev/block/zram0").unwrap()), eq(None))
        .times(1)
        .returning(|_, _| Ok(()))
        .in_sequence(&mut seq);

    assert!(activate_zram::<MockSysfsZramApi, MockSetupApi>(&mock.zram, zram_size, None).is_ok());
}

#[test]
fn activate_failed_update_size() {
    let mut mock = MockContext::new();
    mock.zram.expect_idx().returning(|| 0);
    mock.zram.expect_write_disksize().returning(|_| Err(std::io::Error::other("error")));

    assert!(matches!(
        activate_zram::<MockSysfsZramApi, MockSetupApi>(&mock.zram, DEFAULT_ZRAM_SIZE, None),
        Err(ZramActivationError::UpdateZramDiskSize(_))
    ));
}

#[test]
fn activate_failed_mkswap() {
    let mut mock = MockContext::new();
    mock.zram.expect_idx().returning(|| 0);
    mock.zram.expect_write_disksize().returning(|_| Ok(()));
    mock.mkswap.expect().returning(|_| Ok(failure_command_output()));

    assert!(matches!(
        activate_zram::<MockSysfsZramApi, MockSetupApi>(&mock.zram, DEFAULT_ZRAM_SIZE, None),
        Err(ZramActivationError::MkSwap(_))
    ));
}

#[test]
fn activate_failed_swapon() {
    let mut mock = MockContext::new();
    mock.zram.expect_idx().returning(|| 0);
    mock.zram.expect_write_disksize().returning(|_| Ok(()));
    mock.mkswap.expect().returning(|_| Ok(success_command_output()));
    mock.swapon.expect().returning(|_, _| Err(std::io::Error::other("error")));

    assert!(matches!(
        activate_zram::<MockSysfsZramApi, MockSetupApi>(&mock.zram, DEFAULT_ZRAM_SIZE, None),
        Err(ZramActivationError::SwapOn(_))
    ));
}

#[test]
fn set_up_zram_backing_device_success() {
    let mock = MockContext::new();
    let backing_file_dir = tempfile::tempdir().unwrap();
    let loop_file_path = "/dev/block/loop97";
    let writeback_device_size = 2 << 20;

    // Verify the backing file is on the same fs as the backing file dir
    mock.attach_loop_device
        .expect()
        .withf(move |file, size| {
            file.metadata().unwrap().len() == writeback_device_size
                && *size == writeback_device_size
        })
        .returning(move |_, _| {
            Ok(loopdevice::LoopDevice {
                file: tempfile::tempfile().unwrap(),
                path: PathBuf::from(loop_file_path),
            })
        });
    assert!(create_zram_writeback_device::<MockSetupApi>(
        backing_file_dir.path(),
        writeback_device_size
    )
    .is_ok());
    assert!(std::fs::read_dir(backing_file_dir.path()).unwrap().next().is_none());
}

#[test]
fn set_up_zram_backing_device_failed_to_create_backing_file() {
    let mut mock = MockContext::new();
    let backing_file_path = Path::new("/dev/null");

    mock.attach_loop_device.expect().times(0);
    mock.zram.expect_write_backing_dev().times(0);

    assert!(matches!(
        create_zram_writeback_device::<MockSetupApi>(
            backing_file_path,
            DEFAULT_WRITEBACK_DEVICE_SIZE
        ),
        Err(WritebackDeviceSetupError::CreateBackingFile(_))
    ));
}

#[test]
fn set_up_zram_backing_device_failed_to_create_backing_device() {
    let mut mock = MockContext::new();
    let backing_file_dir = tempfile::tempdir().unwrap();

    mock.attach_loop_device
        .expect()
        .returning(|_, _| Err(anyhow::anyhow!("failed to create loop device")));
    mock.zram.expect_write_backing_dev().times(0);

    assert!(matches!(
        create_zram_writeback_device::<MockSetupApi>(
            backing_file_dir.path(),
            DEFAULT_WRITEBACK_DEVICE_SIZE
        ),
        Err(WritebackDeviceSetupError::CreateBackingDevice(_))
    ));
    assert!(std::fs::read_dir(backing_file_dir.path()).unwrap().next().is_none());
}

#[test]
fn enable_zram_writeback_limit_success() {
    let _m = ZRAM_API_MTX.lock();
    let mut mock = MockSysfsZramApi::new();

    mock.expect_write_writeback_limit_enable().with(eq("1")).times(1).returning(|_| Ok(()));

    assert!(enable_zram_writeback_limit(&mock).is_ok());
}

#[test]
fn get_supported_compression_algorithms_multiple() {
    let mut mock = MockContext::new();
    mock.zram.expect_read_comp_algorithm().returning(|| Ok("[lzo] lz4 zstd lzo-rle".to_string()));

    let algorithms = get_supported_compression_algorithms(&mock.zram).unwrap();
    assert_eq!(algorithms, vec!["lzo", "lz4", "zstd", "lzo-rle"]);
}

#[test]
fn get_supported_compression_algorithms_single() {
    let mut mock = MockContext::new();
    mock.zram.expect_read_comp_algorithm().returning(|| Ok("[zstd]".to_string()));

    let algorithms = get_supported_compression_algorithms(&mock.zram).unwrap();
    assert_eq!(algorithms, vec!["zstd"]);
}

#[test]
fn get_supported_compression_algorithms_empty() {
    let mut mock = MockContext::new();
    mock.zram.expect_read_comp_algorithm().returning(|| Ok("".to_string()));

    let algorithms = get_supported_compression_algorithms(&mock.zram).unwrap();
    assert!(algorithms.is_empty());
}

#[test]
fn get_supported_compression_algorithms_read_error() {
    let mut mock = MockContext::new();
    mock.zram.expect_read_comp_algorithm().returning(|| Err(io::Error::other("read failed")));

    let result = get_supported_compression_algorithms(&mock.zram);
    assert!(result.is_err());
}
