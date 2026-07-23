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

use std::sync::LockResult;
use std::sync::MutexGuard;

use mockall::predicate::*;

use super::*;
use crate::os::MockMeminfoApi;
use crate::os::MEMINFO_API_MTX;
use crate::time::BootTime;
use crate::time::MockTimeApi;
use crate::time::TIME_API_MTX;
use crate::zram::MockSysfsZramApi;
use crate::zram::ZRAM_API_MTX;

struct MockContext<'a> {
    zram: MockSysfsZramApi,
    get_boot_time: crate::time::__mock_MockTimeApi_TimeApi::__get_boot_time::Context,
    // Lock will be released after mock contexts are dropped.
    _time_lock: LockResult<MutexGuard<'a, ()>>,
    _zram_lock: LockResult<MutexGuard<'a, ()>>,
}

impl MockContext<'_> {
    fn new() -> Self {
        let _zram_lock = ZRAM_API_MTX.lock();
        let _time_lock = TIME_API_MTX.lock();
        Self {
            zram: MockSysfsZramApi::new(),
            get_boot_time: MockTimeApi::get_boot_time_context(),
            _time_lock,
            _zram_lock,
        }
    }
}

#[test]
fn test_tracked_idle_marker_ensure_idle_pages_marked() {
    let mut mock = MockContext::new();
    let idle_marker = TrackedIdleMarker::<MockSysfsZramApi>::new();

    mock.zram.expect_set_idle().with(eq("3600")).returning(|_| Ok(()));

    assert!(idle_marker.ensure_idle_pages_marked(&mock.zram, Duration::from_secs(3600)).unwrap());
}

#[test]
fn test_tracked_idle_marker_is_initialized() {
    let idle_marker = TrackedIdleMarker::<MockSysfsZramApi>::new();
    assert!(idle_marker.is_initialized());
}

#[test]
fn test_untracked_idle_marker_is_initialized() {
    let mut mock = MockContext::new();
    let mut idle_marker = UntrackedIdleMarker::<MockTimeApi>::new();
    assert!(!idle_marker.is_initialized());

    mock.zram.expect_set_idle().with(eq("all")).times(1).returning(|_| Ok(()));
    mock.get_boot_time
        .expect()
        .times(1)
        .return_const(BootTime::from_duration(Duration::from_secs(100)));

    idle_marker.refresh(&mock.zram).unwrap();
    assert!(idle_marker.is_initialized());
}

#[test]
fn test_tracked_idle_marker_ensure_idle_pages_marked_in_seconds() {
    let mut mock = MockContext::new();
    let idle_marker = TrackedIdleMarker::<MockSysfsZramApi>::new();

    mock.zram.expect_set_idle().with(eq("3600")).returning(|_| Ok(()));

    assert!(idle_marker
        .ensure_idle_pages_marked(&mock.zram, Duration::from_millis(3600567))
        .unwrap());
}

#[test]
fn test_untracked_idle_marker_refresh() {
    let mut mock = MockContext::new();
    let mut idle_marker = UntrackedIdleMarker::<MockTimeApi>::new();

    mock.zram.expect_set_idle().with(eq("all")).times(1).returning(|_| Ok(()));
    mock.get_boot_time
        .expect()
        .times(1)
        .return_const(BootTime::from_duration(Duration::from_secs(100)));

    idle_marker.refresh(&mock.zram).unwrap();
}

#[test]
fn test_untracked_idle_marker_ensure_idle_pages_marked() {
    let mut mock = MockContext::new();
    let mut idle_marker = UntrackedIdleMarker::<MockTimeApi>::new();
    const INITIAL_TIME: BootTime = BootTime::from_duration(Duration::from_secs(100));

    mock.zram.expect_set_idle().with(eq("all")).times(1).returning(|_| Ok(()));
    mock.get_boot_time.expect().times(1).return_const(INITIAL_TIME);
    idle_marker.refresh(&mock.zram).unwrap();

    mock.get_boot_time
        .expect()
        .times(1)
        .return_const(INITIAL_TIME.checked_add(Duration::from_secs(3599)).unwrap());
    assert!(!idle_marker.ensure_idle_pages_marked(&mock.zram, Duration::from_secs(3600)).unwrap());

    mock.get_boot_time
        .expect()
        .times(1)
        .return_const(INITIAL_TIME.checked_add(Duration::from_secs(3600)).unwrap());
    assert!(idle_marker.ensure_idle_pages_marked(&mock.zram, Duration::from_secs(3600)).unwrap());

    mock.zram.expect_set_idle().with(eq("all")).times(1).returning(|_| Ok(()));
    mock.get_boot_time
        .expect()
        .times(1)
        .return_const(INITIAL_TIME.checked_add(Duration::from_secs(3600)).unwrap());
    idle_marker.refresh(&mock.zram).unwrap();

    mock.get_boot_time
        .expect()
        .times(1)
        .return_const(INITIAL_TIME.checked_add(Duration::from_secs(3600)).unwrap());
    assert!(!idle_marker.ensure_idle_pages_marked(&mock.zram, Duration::from_secs(3600)).unwrap());
}

#[test]
fn test_untracked_idle_marker_ensure_idle_pages_marked_without_refresh() {
    let idle_marker = UntrackedIdleMarker::<MockTimeApi>::new();
    let mock = MockSysfsZramApi::new();

    assert!(idle_marker.ensure_idle_pages_marked(&mock, Duration::from_secs(3600)).is_err());
}

#[test]
fn test_parse_meminfo() {
    let content = "MemTotal:       123456789 kB
MemFree:        12345 kB
MemAvailable:   67890 kB
";
    assert_eq!(parse_meminfo(content).unwrap(), (123456789, 67890));
}

#[test]
fn test_parse_meminfo_invalid_format() {
    // empty
    assert!(parse_meminfo("").is_none());
    // no number
    let content = "MemTotal:
MemFree:        12345 kB
MemAvailable:   67890 kB
";
    assert!(parse_meminfo(content).is_none());
    // no number
    let content = "MemTotal:       kB
MemFree:        12345 kB
MemAvailable:   67890 kB
";
    assert!(parse_meminfo(content).is_none());
    // total memory missing
    let content = "MemFree:        12345 kB
MemAvailable:   67890 kB
";
    assert!(parse_meminfo(content).is_none());
    // available memory missing
    let content = "MemTotal:       123456789 kB
MemFree:        12345 kB
";
    assert!(parse_meminfo(content).is_none());
}

#[test]
fn test_calculate_idle_time() {
    let _m = MEMINFO_API_MTX.lock();
    let mock = MockMeminfoApi::read_meminfo_context();
    let meminfo = "MemTotal: 8144296 kB
MemAvailable: 346452 kB";
    mock.expect().returning(|| Ok(meminfo.to_string()));

    assert_eq!(
        calculate_idle_time::<MockMeminfoApi>(
            Duration::from_secs(72000),
            Duration::from_secs(90000)
        )
        .unwrap(),
        Duration::from_secs(72150)
    );
}

#[test]
fn test_calculate_idle_time_same_min_max() {
    let _m = MEMINFO_API_MTX.lock();
    let mock = MockMeminfoApi::read_meminfo_context();
    let meminfo = "MemTotal: 8144296 kB
MemAvailable: 346452 kB";
    mock.expect().returning(|| Ok(meminfo.to_string()));

    assert_eq!(
        calculate_idle_time::<MockMeminfoApi>(
            Duration::from_secs(90000),
            Duration::from_secs(90000)
        )
        .unwrap(),
        Duration::from_secs(90000)
    );
}

#[test]
fn test_calculate_idle_time_min_is_bigger_than_max() {
    assert!(matches!(
        calculate_idle_time::<MockMeminfoApi>(
            Duration::from_secs(90000),
            Duration::from_secs(72000)
        ),
        Err(CalculateError::InvalidMinAndMax)
    ));
}

#[test]
fn test_calculate_idle_time_no_available() {
    let _m = MEMINFO_API_MTX.lock();
    let mock = MockMeminfoApi::read_meminfo_context();
    let meminfo = "MemTotal: 8144296 kB
MemAvailable: 0 kB";
    mock.expect().returning(|| Ok(meminfo.to_string()));

    assert_eq!(
        calculate_idle_time::<MockMeminfoApi>(
            Duration::from_secs(72000),
            Duration::from_secs(90000)
        )
        .unwrap(),
        Duration::from_secs(72121)
    );
}

#[test]
fn test_calculate_idle_time_meminfo_fail() {
    let _m = MEMINFO_API_MTX.lock();
    let mock = MockMeminfoApi::read_meminfo_context();
    mock.expect().returning(|| Err(std::io::Error::other("error")));

    assert!(matches!(
        calculate_idle_time::<MockMeminfoApi>(
            Duration::from_secs(72000),
            Duration::from_secs(90000)
        ),
        Err(CalculateError::ReadMeminfo(_))
    ));
}

#[test]
fn test_calculate_idle_time_invalid_meminfo() {
    let _m = MEMINFO_API_MTX.lock();
    let mock = MockMeminfoApi::read_meminfo_context();
    let meminfo = "";
    mock.expect().returning(|| Ok(meminfo.to_string()));

    assert!(matches!(
        calculate_idle_time::<MockMeminfoApi>(
            Duration::from_secs(72000),
            Duration::from_secs(90000)
        ),
        Err(CalculateError::InvalidMeminfo)
    ));
}

#[test]
fn test_calculate_idle_time_zero_total_memory() {
    let _m = MEMINFO_API_MTX.lock();
    let mock = MockMeminfoApi::read_meminfo_context();
    let meminfo = "MemTotal: 0 kB
MemAvailable: 346452 kB";
    mock.expect().returning(|| Ok(meminfo.to_string()));

    assert!(matches!(
        calculate_idle_time::<MockMeminfoApi>(
            Duration::from_secs(72000),
            Duration::from_secs(90000)
        ),
        Err(CalculateError::InvalidMeminfo)
    ));
}
