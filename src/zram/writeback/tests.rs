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

use std::sync::LockResult;
use std::sync::MutexGuard;

use mockall::predicate::*;
use mockall::Sequence;

use super::*;
use crate::os::MockMeminfoApi;
use crate::os::MEMINFO_API_MTX;
use crate::time::BootTime;
use crate::time::MockTimeApi;
use crate::time::TimeApi;
use crate::time::TimeApiImpl;
use crate::time::TIME_API_MTX;
use crate::zram::idle::TrackedIdleMarker;
use crate::zram::idle::UntrackedIdleMarker;
use crate::zram::MockSysfsZramApi;
use crate::zram::ZRAM_API_MTX;

const DEFAULT_TOTAL_ZRAM_SIZE: u64 = 4 << 30;
const DEFAULT_ZRAM_WRITEBACK_SIZE: u64 = 1 << 30;
const DEFAULT_PAGE_SIZE: u64 = 4096;

struct MockContext<'a> {
    zram: MockSysfsZramApi,
    get_boot_time: crate::time::__mock_MockTimeApi_TimeApi::__get_boot_time::Context,
    read_meminfo: crate::os::__mock_MockMeminfoApi_MeminfoApi::__read_meminfo::Context,
    // Lock will be released after mock contexts are dropped.
    _meminfo_lock: LockResult<MutexGuard<'a, ()>>,
    _time_lock: LockResult<MutexGuard<'a, ()>>,
    _zram_lock: LockResult<MutexGuard<'a, ()>>,
}

impl MockContext<'_> {
    fn new() -> Self {
        let _zram_lock = ZRAM_API_MTX.lock();
        let _time_lock = TIME_API_MTX.lock();
        let _meminfo_lock = MEMINFO_API_MTX.lock();
        Self {
            zram: MockSysfsZramApi::new(),
            get_boot_time: MockTimeApi::get_boot_time_context(),
            read_meminfo: MockMeminfoApi::read_meminfo_context(),
            _meminfo_lock,
            _time_lock,
            _zram_lock,
        }
    }

    fn setup_default_meminfo(&self) {
        let meminfo = "MemTotal: 8144296 kB
            MemAvailable: 346452 kB";
        self.read_meminfo.expect().returning(|| Ok(meminfo.to_string()));
    }

    fn setup_default_writeback_limit_read(&mut self) {
        self.zram.expect_read_writeback_limit().returning(|| Ok("100\n".to_string()));
    }
}

fn default_stats(params: &Params) -> Stats {
    Stats { orig_data_size: params.max_bytes, ..Default::default() }
}

#[test]
fn test_get_zram_writeback_status() {
    let mut mock = MockContext::new();
    mock.zram.expect_read_backing_dev().returning(|| Ok("/dev/dm-1".to_string()));

    assert_eq!(get_zram_writeback_status(&mock.zram).unwrap(), ZramWritebackStatus::Activated);
}

#[test]
fn test_load_zram_writeback_disk_size_writeback_is_not_enabled() {
    let mut mock = MockContext::new();
    mock.zram.expect_read_backing_dev().returning(|| Ok("none".to_string()));

    assert_eq!(get_zram_writeback_status(&mock.zram).unwrap(), ZramWritebackStatus::NotConfigured);
}

#[test]
fn test_get_zram_writeback_status_writeback_is_not_supported() {
    let mut mock = MockContext::new();
    mock.zram
        .expect_read_backing_dev()
        .returning(|| Err(std::io::Error::new(std::io::ErrorKind::NotFound, "not found")));

    assert_eq!(get_zram_writeback_status(&mock.zram).unwrap(), ZramWritebackStatus::Unsupported);
}

#[test]
fn test_get_zram_writeback_status_failure() {
    let mut mock = MockContext::new();
    mock.zram.expect_read_backing_dev().returning(|| Err(std::io::Error::other("error")));

    assert!(get_zram_writeback_status(&mock.zram).is_err());
}

#[test]
fn mark_and_flush_pages() {
    let mut mock = MockContext::new();
    let mut seq = Sequence::new();
    mock.zram.expect_read_bd_stat().returning(|| Ok("0 0 0".to_string()));
    mock.setup_default_meminfo();
    mock.setup_default_writeback_limit_read();
    let params = Params {
        per_device_params: vec![PerDeviceParams { huge_idle: true, idle: true, huge: true }],
        ..Default::default()
    };
    let stats = default_stats(&params);
    let suspend_history = SuspendHistory::new();
    let idle_marker = TrackedIdleMarker::<MockSysfsZramApi>::new();
    let mut zram_writeback =
        ZramWriteback::new(DEFAULT_TOTAL_ZRAM_SIZE, DEFAULT_ZRAM_WRITEBACK_SIZE);

    mock.zram.expect_write_writeback_limit().times(1).in_sequence(&mut seq).returning(|_| Ok(()));
    mock.zram.expect_set_idle().times(1).in_sequence(&mut seq).returning(|_| Ok(()));
    mock.zram.expect_writeback().times(1).in_sequence(&mut seq).returning(|_| Ok(()));
    mock.zram.expect_set_idle().times(1).in_sequence(&mut seq).returning(|_| Ok(()));
    mock.zram.expect_writeback().times(1).in_sequence(&mut seq).returning(|_| Ok(()));
    mock.zram.expect_writeback().times(1).in_sequence(&mut seq).returning(|_| Ok(()));

    assert!(zram_writeback
        .mark_and_flush_pages::<MockSysfsZramApi, MockMeminfoApi>(
            &[&mock.zram],
            &params,
            &stats,
            Some(&suspend_history),
            &idle_marker,
            TimeApiImpl::get_boot_time()
        )
        .is_ok());
}

#[test]
fn mark_and_flush_pages_before_backoff() {
    let mut mock = MockContext::new();
    mock.zram.expect_writeback().returning(|_| Ok(()));
    mock.zram.expect_write_writeback_limit().returning(|_| Ok(()));
    mock.zram.expect_set_idle().returning(|_| Ok(()));
    mock.zram.expect_read_bd_stat().returning(|| Ok("0 0 0".to_string()));
    mock.setup_default_meminfo();
    mock.setup_default_writeback_limit_read();
    let params = Params { backoff_duration: Duration::from_secs(100), ..Default::default() };
    let stats = default_stats(&params);
    let suspend_history = SuspendHistory::new();
    let idle_marker = TrackedIdleMarker::<MockSysfsZramApi>::new();
    let base_time = TimeApiImpl::get_boot_time();
    let mut zram_writeback =
        ZramWriteback::new(DEFAULT_TOTAL_ZRAM_SIZE, DEFAULT_ZRAM_WRITEBACK_SIZE);
    assert!(zram_writeback
        .mark_and_flush_pages::<MockSysfsZramApi, MockMeminfoApi>(
            &[&mock.zram],
            &params,
            &stats,
            Some(&suspend_history),
            &idle_marker,
            base_time
        )
        .is_ok());
    mock.zram.SysfsZramApi_expectations.writeback.checkpoint();

    mock.zram.expect_writeback().times(0);

    assert!(matches!(
        zram_writeback.mark_and_flush_pages::<MockSysfsZramApi, MockMeminfoApi>(
            &[&mock.zram],
            &params,
            &stats,
            Some(&suspend_history),
            &idle_marker,
            base_time.checked_add(Duration::from_secs(99)).unwrap()
        ),
        Err(Error::BackoffTime)
    ));
}

#[test]
fn mark_and_flush_pages_after_backoff() {
    let mut mock = MockContext::new();
    mock.zram.expect_writeback().returning(|_| Ok(()));
    mock.zram.expect_write_writeback_limit().returning(|_| Ok(()));
    mock.zram.expect_set_idle().returning(|_| Ok(()));
    mock.zram.expect_read_bd_stat().returning(|| Ok("0 0 0".to_string()));
    mock.setup_default_meminfo();
    mock.setup_default_writeback_limit_read();
    let params = Params {
        per_device_params: vec![PerDeviceParams { huge_idle: true, idle: true, huge: true }],
        backoff_duration: Duration::from_secs(100),
        ..Default::default()
    };
    let stats = default_stats(&params);
    let suspend_history = SuspendHistory::new();
    let idle_marker = TrackedIdleMarker::<MockSysfsZramApi>::new();
    let base_time = TimeApiImpl::get_boot_time();
    let mut zram_writeback =
        ZramWriteback::new(DEFAULT_TOTAL_ZRAM_SIZE, DEFAULT_ZRAM_WRITEBACK_SIZE);
    assert!(zram_writeback
        .mark_and_flush_pages::<MockSysfsZramApi, MockMeminfoApi>(
            &[&mock.zram],
            &params,
            &stats,
            Some(&suspend_history),
            &idle_marker,
            base_time
        )
        .is_ok());
    mock.zram.SysfsZramApi_expectations.writeback.checkpoint();
    mock.zram.expect_write_writeback_limit().returning(|_| Ok(()));
    mock.zram.expect_set_idle().returning(|_| Ok(()));
    mock.setup_default_meminfo();
    mock.setup_default_writeback_limit_read();

    mock.zram.expect_writeback().times(3).returning(|_| Ok(()));

    assert!(zram_writeback
        .mark_and_flush_pages::<MockSysfsZramApi, MockMeminfoApi>(
            &[&mock.zram],
            &params,
            &stats,
            Some(&suspend_history),
            &idle_marker,
            base_time.checked_add(Duration::from_secs(100)).unwrap()
        )
        .is_ok());
}

#[test]
fn mark_and_flush_pages_idle_time() {
    let mut mock = MockContext::new();
    mock.zram.expect_write_writeback_limit().returning(|_| Ok(()));
    mock.zram.expect_writeback().returning(|_| Ok(()));
    mock.zram.expect_read_bd_stat().returning(|| Ok("0 0 0".to_string()));
    let meminfo = "MemTotal: 10000 kB
        MemAvailable: 8000 kB";
    mock.read_meminfo.expect().returning(|| Ok(meminfo.to_string()));
    mock.setup_default_writeback_limit_read();
    let params = Params {
        per_device_params: vec![PerDeviceParams { huge_idle: true, idle: true, huge: false }],
        min_idle: Duration::from_secs(3600),
        max_idle: Duration::from_secs(4000),
        ..Default::default()
    };
    let stats = default_stats(&params);
    let suspend_history = SuspendHistory::new();
    let idle_marker = TrackedIdleMarker::<MockSysfsZramApi>::new();
    let mut zram_writeback =
        ZramWriteback::new(DEFAULT_TOTAL_ZRAM_SIZE, DEFAULT_ZRAM_WRITEBACK_SIZE);

    mock.zram.expect_set_idle().with(eq("3747")).times(2).returning(|_| Ok(()));

    assert!(zram_writeback
        .mark_and_flush_pages::<MockSysfsZramApi, MockMeminfoApi>(
            &[&mock.zram],
            &params,
            &stats,
            Some(&suspend_history),
            &idle_marker,
            TimeApiImpl::get_boot_time()
        )
        .is_ok());
}

#[test]
fn mark_and_flush_pages_try_mark_idle_again() {
    let mut mock = MockContext::new();
    mock.zram.expect_write_writeback_limit().returning(|_| Ok(()));
    mock.zram.expect_writeback().returning(|_| Ok(()));
    mock.zram.expect_read_bd_stat().returning(|| Ok("0 0 0".to_string()));
    let meminfo = "MemTotal: 10000 kB
        MemAvailable: 8000 kB";
    mock.read_meminfo.expect().returning(|| Ok(meminfo.to_string()));
    mock.setup_default_writeback_limit_read();
    let params = Params {
        min_idle: Duration::from_secs(3600),
        max_idle: Duration::from_secs(4000),
        ..Default::default()
    };
    let stats = default_stats(&params);
    let suspend_history = SuspendHistory::new();
    let mut idle_marker = UntrackedIdleMarker::<MockTimeApi>::new();
    let mut zram_writeback =
        ZramWriteback::new(DEFAULT_TOTAL_ZRAM_SIZE, DEFAULT_ZRAM_WRITEBACK_SIZE);
    const INITIAL_TIME: BootTime = BootTime::from_duration(Duration::from_secs(100));

    mock.zram.expect_set_idle().with(eq("all")).times(1).returning(|_| Ok(()));
    mock.get_boot_time.expect().times(1).return_const(INITIAL_TIME);
    idle_marker.refresh(&mock.zram).unwrap();

    let time_before_threshold = INITIAL_TIME.checked_add(Duration::from_secs(3746)).unwrap();
    mock.get_boot_time.expect().times(1).return_const(time_before_threshold);

    assert!(matches!(
        zram_writeback.mark_and_flush_pages::<MockSysfsZramApi, MockMeminfoApi>(
            &[&mock.zram],
            &params,
            &stats,
            Some(&suspend_history),
            &idle_marker,
            time_before_threshold
        ),
        Err(Error::TryMarkIdleAgain)
    ));

    let time_after_threshold = INITIAL_TIME.checked_add(Duration::from_secs(3747)).unwrap();
    mock.get_boot_time.expect().times(2).return_const(time_after_threshold);

    assert!(zram_writeback
        .mark_and_flush_pages::<MockSysfsZramApi, MockMeminfoApi>(
            &[&mock.zram],
            &params,
            &stats,
            Some(&suspend_history),
            &idle_marker,
            time_after_threshold
        )
        .is_ok());
}

#[test]
fn mark_and_flush_pages_idle_time_adjusted_by_suspend_duration() {
    let mut mock = MockContext::new();
    mock.zram.expect_write_writeback_limit().returning(|_| Ok(()));
    mock.zram.expect_writeback().returning(|_| Ok(()));
    mock.zram.expect_read_bd_stat().returning(|| Ok("0 0 0".to_string()));
    let meminfo = "MemTotal: 10000 kB
        MemAvailable: 8000 kB";
    mock.read_meminfo.expect().returning(|| Ok(meminfo.to_string()));
    mock.setup_default_writeback_limit_read();
    let params = Params {
        per_device_params: vec![PerDeviceParams { huge_idle: true, idle: true, huge: false }],
        min_idle: Duration::from_secs(3600),
        max_idle: Duration::from_secs(4000),
        ..Default::default()
    };
    let stats = default_stats(&params);
    let mut suspend_history = SuspendHistory::new();
    let idle_marker = TrackedIdleMarker::<MockSysfsZramApi>::new();
    let boot_now = BootTime::from_duration(Duration::from_secs(12345));
    suspend_history.record_suspend_duration(Duration::from_secs(1000), boot_now, params.max_idle);
    let mut zram_writeback =
        ZramWriteback::new(DEFAULT_TOTAL_ZRAM_SIZE, DEFAULT_ZRAM_WRITEBACK_SIZE);

    mock.zram.expect_set_idle().with(eq("4747")).times(2).returning(|_| Ok(()));

    assert!(zram_writeback
        .mark_and_flush_pages::<MockSysfsZramApi, MockMeminfoApi>(
            &[&mock.zram],
            &params,
            &stats,
            Some(&suspend_history),
            &idle_marker,
            boot_now
        )
        .is_ok());
}

#[test]
fn mark_and_flush_pages_idle_time_not_adjusted_by_suspend_duration() {
    let mut mock = MockContext::new();
    mock.zram.expect_write_writeback_limit().returning(|_| Ok(()));
    mock.zram.expect_writeback().returning(|_| Ok(()));
    mock.zram.expect_read_bd_stat().returning(|| Ok("0 0 0".to_string()));
    let meminfo = "MemTotal: 10000 kB
        MemAvailable: 8000 kB";
    mock.read_meminfo.expect().returning(|| Ok(meminfo.to_string()));
    mock.setup_default_writeback_limit_read();
    let params = Params {
        per_device_params: vec![PerDeviceParams { huge_idle: true, idle: true, huge: false }],
        min_idle: Duration::from_secs(3600),
        max_idle: Duration::from_secs(4000),
        ..Default::default()
    };
    let stats = default_stats(&params);
    let idle_marker = TrackedIdleMarker::<MockSysfsZramApi>::new();
    let boot_now = BootTime::from_duration(Duration::from_secs(12345));
    let mut zram_writeback =
        ZramWriteback::new(DEFAULT_TOTAL_ZRAM_SIZE, DEFAULT_ZRAM_WRITEBACK_SIZE);

    mock.zram.expect_set_idle().with(eq("3747")).times(2).returning(|_| Ok(()));

    assert!(zram_writeback
        .mark_and_flush_pages::<MockSysfsZramApi, MockMeminfoApi>(
            &[&mock.zram],
            &params,
            &stats,
            None,
            &idle_marker,
            boot_now
        )
        .is_ok());
}

#[test]
fn mark_and_flush_pages_calculate_idle_failure() {
    let mut mock = MockContext::new();
    mock.zram.expect_write_writeback_limit().returning(|_| Ok(()));
    mock.zram.expect_writeback().returning(|_| Ok(()));
    mock.zram.expect_read_bd_stat().returning(|| Ok("0 0 0".to_string()));
    mock.setup_default_writeback_limit_read();
    let params = Params {
        min_idle: Duration::from_secs(4000),
        max_idle: Duration::from_secs(3600),
        ..Default::default()
    };
    let stats = default_stats(&params);
    let suspend_history = SuspendHistory::new();
    let idle_marker = TrackedIdleMarker::<MockSysfsZramApi>::new();
    let mut zram_writeback =
        ZramWriteback::new(DEFAULT_TOTAL_ZRAM_SIZE, DEFAULT_ZRAM_WRITEBACK_SIZE);

    assert!(matches!(
        zram_writeback.mark_and_flush_pages::<MockSysfsZramApi, MockMeminfoApi>(
            &[&mock.zram],
            &params,
            &stats,
            Some(&suspend_history),
            &idle_marker,
            TimeApiImpl::get_boot_time()
        ),
        Err(Error::CalculateIdle(_))
    ));
}

#[test]
fn mark_and_flush_pages_mark_idle_failure() {
    let mut mock = MockContext::new();
    mock.zram.expect_write_writeback_limit().returning(|_| Ok(()));
    mock.zram.expect_writeback().returning(|_| Ok(()));
    mock.zram.expect_read_bd_stat().returning(|| Ok("0 0 0".to_string()));
    mock.setup_default_meminfo();
    mock.setup_default_writeback_limit_read();
    let params = Params::default();
    let stats = default_stats(&params);
    let suspend_history = SuspendHistory::new();
    let idle_marker = TrackedIdleMarker::<MockSysfsZramApi>::new();
    let mut zram_writeback =
        ZramWriteback::new(DEFAULT_TOTAL_ZRAM_SIZE, DEFAULT_ZRAM_WRITEBACK_SIZE);

    mock.zram.expect_set_idle().returning(|_| Err(std::io::Error::other("error")));

    assert!(matches!(
        zram_writeback.mark_and_flush_pages::<MockSysfsZramApi, MockMeminfoApi>(
            &[&mock.zram],
            &params,
            &stats,
            Some(&suspend_history),
            &idle_marker,
            TimeApiImpl::get_boot_time()
        ),
        Err(Error::MarkIdle(_))
    ));
}

#[test]
fn mark_and_flush_pages_skip_huge_idle() {
    let mut mock = MockContext::new();
    mock.zram.expect_write_writeback_limit().returning(|_| Ok(()));
    mock.zram.expect_set_idle().returning(|_| Ok(()));
    mock.zram.expect_read_bd_stat().returning(|| Ok("0 0 0".to_string()));
    mock.setup_default_meminfo();
    mock.setup_default_writeback_limit_read();
    let params = Params {
        per_device_params: vec![PerDeviceParams { huge_idle: false, idle: true, huge: true }],
        ..Default::default()
    };
    let stats = default_stats(&params);
    let suspend_history = SuspendHistory::new();
    let idle_marker = TrackedIdleMarker::<MockSysfsZramApi>::new();
    let mut zram_writeback =
        ZramWriteback::new(DEFAULT_TOTAL_ZRAM_SIZE, DEFAULT_ZRAM_WRITEBACK_SIZE);

    mock.zram.expect_writeback().with(eq("huge_idle")).times(0).returning(|_| Ok(()));
    mock.zram.expect_writeback().with(eq("idle")).times(1).returning(|_| Ok(()));
    mock.zram.expect_writeback().with(eq("huge")).times(1).returning(|_| Ok(()));

    assert!(zram_writeback
        .mark_and_flush_pages::<MockSysfsZramApi, MockMeminfoApi>(
            &[&mock.zram],
            &params,
            &stats,
            Some(&suspend_history),
            &idle_marker,
            TimeApiImpl::get_boot_time()
        )
        .is_ok());
}

#[test]
fn mark_and_flush_pages_skip_idle() {
    let mut mock = MockContext::new();
    mock.zram.expect_write_writeback_limit().returning(|_| Ok(()));
    mock.zram.expect_set_idle().returning(|_| Ok(()));
    mock.zram.expect_read_bd_stat().returning(|| Ok("0 0 0".to_string()));
    mock.setup_default_meminfo();
    mock.setup_default_writeback_limit_read();
    let params = Params {
        per_device_params: vec![PerDeviceParams { huge_idle: true, idle: false, huge: true }],
        ..Default::default()
    };
    let stats = default_stats(&params);
    let suspend_history = SuspendHistory::new();
    let idle_marker = TrackedIdleMarker::<MockSysfsZramApi>::new();
    let mut zram_writeback =
        ZramWriteback::new(DEFAULT_TOTAL_ZRAM_SIZE, DEFAULT_ZRAM_WRITEBACK_SIZE);

    mock.zram.expect_writeback().with(eq("huge_idle")).times(1).returning(|_| Ok(()));
    mock.zram.expect_writeback().with(eq("idle")).times(0).returning(|_| Ok(()));
    mock.zram.expect_writeback().with(eq("huge")).times(1).returning(|_| Ok(()));

    assert!(zram_writeback
        .mark_and_flush_pages::<MockSysfsZramApi, MockMeminfoApi>(
            &[&mock.zram],
            &params,
            &stats,
            Some(&suspend_history),
            &idle_marker,
            TimeApiImpl::get_boot_time()
        )
        .is_ok());
}

#[test]
fn mark_and_flush_pages_skip_huge() {
    let mut mock = MockContext::new();
    mock.zram.expect_write_writeback_limit().returning(|_| Ok(()));
    mock.zram.expect_set_idle().returning(|_| Ok(()));
    mock.zram.expect_read_bd_stat().returning(|| Ok("0 0 0".to_string()));
    mock.setup_default_meminfo();
    mock.setup_default_writeback_limit_read();
    let params = Params {
        per_device_params: vec![PerDeviceParams { huge_idle: true, idle: true, huge: false }],
        ..Default::default()
    };
    let stats = default_stats(&params);
    let suspend_history = SuspendHistory::new();
    let idle_marker = TrackedIdleMarker::<MockSysfsZramApi>::new();
    let mut zram_writeback =
        ZramWriteback::new(DEFAULT_TOTAL_ZRAM_SIZE, DEFAULT_ZRAM_WRITEBACK_SIZE);

    mock.zram.expect_writeback().with(eq("huge_idle")).times(1).returning(|_| Ok(()));
    mock.zram.expect_writeback().with(eq("idle")).times(1).returning(|_| Ok(()));
    mock.zram.expect_writeback().with(eq("huge")).times(0).returning(|_| Ok(()));

    assert!(zram_writeback
        .mark_and_flush_pages::<MockSysfsZramApi, MockMeminfoApi>(
            &[&mock.zram],
            &params,
            &stats,
            Some(&suspend_history),
            &idle_marker,
            TimeApiImpl::get_boot_time()
        )
        .is_ok());
}

#[test]
fn mark_and_flush_pages_write_limit_from_orig_data_size() {
    let mut mock = MockContext::new();
    mock.zram.expect_writeback().returning(|_| Ok(()));
    mock.zram.expect_set_idle().returning(|_| Ok(()));
    mock.zram.expect_read_bd_stat().returning(|| Ok("0 0 0".to_string()));
    mock.setup_default_meminfo();
    mock.setup_default_writeback_limit_read();
    let params = Params {
        max_bytes: 600 * DEFAULT_PAGE_SIZE,
        min_bytes: 10 * DEFAULT_PAGE_SIZE,
        ..Default::default()
    };
    // zram utilization is 25%
    let stats = Stats { orig_data_size: 500 * DEFAULT_PAGE_SIZE, ..Default::default() };
    let suspend_history = SuspendHistory::new();
    let idle_marker = TrackedIdleMarker::<MockSysfsZramApi>::new();
    let mut zram_writeback = ZramWriteback::new(2000 * DEFAULT_PAGE_SIZE, 1000 * DEFAULT_PAGE_SIZE);

    // Writeback limit is 25% of max_bytes.
    mock.zram.expect_write_writeback_limit().with(eq("150")).times(1).returning(|_| Ok(()));

    assert!(zram_writeback
        .mark_and_flush_pages::<MockSysfsZramApi, MockMeminfoApi>(
            &[&mock.zram],
            &params,
            &stats,
            Some(&suspend_history),
            &idle_marker,
            TimeApiImpl::get_boot_time()
        )
        .is_ok());
}

#[test]
fn mark_and_flush_pages_write_limit_capped_by_current_writeback_size() {
    let mut mock = MockContext::new();
    mock.zram.expect_writeback().returning(|_| Ok(()));
    mock.zram.expect_set_idle().returning(|_| Ok(()));
    mock.zram.expect_read_bd_stat().returning(|| Ok("0 0 0".to_string()));
    mock.setup_default_meminfo();
    mock.setup_default_writeback_limit_read();
    let params = Params {
        max_bytes: 600 * DEFAULT_PAGE_SIZE,
        min_bytes: 10 * DEFAULT_PAGE_SIZE,
        ..Default::default()
    };
    // zram utilization is 25%
    let stats =
        Stats { orig_data_size: 500 * DEFAULT_PAGE_SIZE, current_writeback_pages_4k: 1000 - 50 };
    let suspend_history = SuspendHistory::new();
    let idle_marker = TrackedIdleMarker::<MockSysfsZramApi>::new();
    let mut zram_writeback = ZramWriteback::new(2000 * DEFAULT_PAGE_SIZE, 1000 * DEFAULT_PAGE_SIZE);

    // Writeback disk only has 50 pages left.
    mock.zram.expect_write_writeback_limit().with(eq("50")).times(1).returning(|_| Ok(()));

    assert!(zram_writeback
        .mark_and_flush_pages::<MockSysfsZramApi, MockMeminfoApi>(
            &[&mock.zram],
            &params,
            &stats,
            Some(&suspend_history),
            &idle_marker,
            TimeApiImpl::get_boot_time()
        )
        .is_ok());
}

#[test]
fn mark_and_flush_pages_write_limit_capped_by_min_pages() {
    let mut mock = MockContext::new();
    mock.zram.expect_writeback().returning(|_| Ok(()));
    mock.zram.expect_set_idle().returning(|_| Ok(()));
    mock.zram.expect_read_bd_stat().returning(|| Ok("0 0 0".to_string()));
    mock.setup_default_meminfo();
    mock.setup_default_writeback_limit_read();
    let params = Params {
        max_bytes: 500 * DEFAULT_PAGE_SIZE,
        min_bytes: 6 * DEFAULT_PAGE_SIZE,
        ..Default::default()
    };
    // zram utilization is 1%
    let stats = Stats { orig_data_size: 20 * DEFAULT_PAGE_SIZE, ..Default::default() };
    let suspend_history = SuspendHistory::new();
    let idle_marker = TrackedIdleMarker::<MockSysfsZramApi>::new();
    let mut zram_writeback = ZramWriteback::new(2000 * DEFAULT_PAGE_SIZE, 1000 * DEFAULT_PAGE_SIZE);

    // Writeback limit is 5 pages (= 1% of 500 pages). But it is lower than min pages.
    mock.zram.expect_write_writeback_limit().times(0);

    assert!(matches!(
        zram_writeback.mark_and_flush_pages::<MockSysfsZramApi, MockMeminfoApi>(
            &[&mock.zram],
            &params,
            &stats,
            Some(&suspend_history),
            &idle_marker,
            TimeApiImpl::get_boot_time()
        ),
        Err(Error::Limit)
    ));
}

#[test]
fn mark_and_flush_pages_write_limit_capped_by_daily_limit_with_no_log() {
    let mut mock = MockContext::new();
    mock.zram.expect_writeback().returning(|_| Ok(()));
    mock.zram.expect_set_idle().returning(|_| Ok(()));
    mock.zram.expect_read_bd_stat().returning(|| Ok("0 0 0".to_string()));
    mock.setup_default_meminfo();
    mock.setup_default_writeback_limit_read();
    let params = Params {
        max_bytes: 600 * DEFAULT_PAGE_SIZE,
        min_bytes: 10 * DEFAULT_PAGE_SIZE,
        max_bytes_per_day: 100 * DEFAULT_PAGE_SIZE,
        ..Default::default()
    };
    // zram utilization is 25%
    let stats = Stats { orig_data_size: 500 * DEFAULT_PAGE_SIZE, current_writeback_pages_4k: 0 };
    let suspend_history = SuspendHistory::new();
    let idle_marker = TrackedIdleMarker::<MockSysfsZramApi>::new();
    let mut zram_writeback = ZramWriteback::new(2000 * DEFAULT_PAGE_SIZE, 1000 * DEFAULT_PAGE_SIZE);

    // Writeback limit is 25% of max_bytes. But use smaller maxPagesPerDay as the limit.
    mock.zram.expect_write_writeback_limit().with(eq("100")).times(1).returning(|_| Ok(()));

    assert!(zram_writeback
        .mark_and_flush_pages::<MockSysfsZramApi, MockMeminfoApi>(
            &[&mock.zram],
            &params,
            &stats,
            Some(&suspend_history),
            &idle_marker,
            TimeApiImpl::get_boot_time()
        )
        .is_ok());
}

#[test]
fn mark_and_flush_pages_write_limit_capped_by_daily_limit() {
    let mut mock = MockContext::new();
    mock.zram.expect_writeback().returning(|_| Ok(()));
    mock.zram.expect_set_idle().returning(|_| Ok(()));
    mock.setup_default_meminfo();
    let params = Params {
        per_device_params: vec![PerDeviceParams { huge_idle: true, ..Default::default() }],
        max_bytes: 600 * DEFAULT_PAGE_SIZE,
        min_bytes: 10 * DEFAULT_PAGE_SIZE,
        max_bytes_per_day: 100 * DEFAULT_PAGE_SIZE,
        ..Default::default()
    };
    let stats = Stats { orig_data_size: 500 * DEFAULT_PAGE_SIZE, current_writeback_pages_4k: 0 };
    let suspend_history = SuspendHistory::new();
    let idle_marker = TrackedIdleMarker::<MockSysfsZramApi>::new();
    let mut zram_writeback = ZramWriteback::new(2000 * DEFAULT_PAGE_SIZE, 1000 * DEFAULT_PAGE_SIZE);
    let base_point = TimeApiImpl::get_boot_time();

    // Sets 100 as the daily limit for the first time.
    mock.zram.expect_read_bd_stat().times(1).returning(|| Ok("0 0 0".to_string()));
    mock.zram.expect_write_writeback_limit().with(eq("100")).times(1).returning(|_| Ok(()));
    // Load updated writeback_limit as the initial value.
    mock.zram.expect_read_writeback_limit().times(1).returning(|| Ok("100".to_string()));
    // On first writeback, 40 pages are written back.
    mock.zram.expect_read_bd_stat().returning(|| Ok("40 0 40".to_string()));
    mock.zram.expect_read_writeback_limit().returning(|| Ok("60".to_string()));

    assert!(zram_writeback
        .mark_and_flush_pages::<MockSysfsZramApi, MockMeminfoApi>(
            &[&mock.zram],
            &params,
            &stats,
            Some(&suspend_history),
            &idle_marker,
            base_point
        )
        .is_ok());

    // Daily limit with the history is applied on second markAndFlushPages.
    mock.zram.expect_write_writeback_limit().with(eq("60")).times(1).returning(|_| Ok(()));

    assert!(zram_writeback
        .mark_and_flush_pages::<MockSysfsZramApi, MockMeminfoApi>(
            &[&mock.zram],
            &params,
            &stats,
            Some(&suspend_history),
            &idle_marker,
            base_point.checked_add(Duration::from_secs(3600)).unwrap()
        )
        .is_ok());
}

#[test]
fn mark_and_flush_pages_write_limit_capped_by_daily_limit_expired() {
    let mut mock = MockContext::new();
    mock.zram.expect_writeback().returning(|_| Ok(()));
    mock.zram.expect_set_idle().returning(|_| Ok(()));
    mock.zram.expect_read_bd_stat().returning(|| Ok("0 0 0".to_string()));
    mock.setup_default_meminfo();
    let params = Params {
        per_device_params: vec![PerDeviceParams { huge_idle: true, ..Default::default() }],
        max_bytes: 600 * DEFAULT_PAGE_SIZE,
        min_bytes: 10 * DEFAULT_PAGE_SIZE,
        max_bytes_per_day: 100 * DEFAULT_PAGE_SIZE,
        ..Default::default()
    };
    let stats = Stats { orig_data_size: 500 * DEFAULT_PAGE_SIZE, current_writeback_pages_4k: 0 };
    let suspend_history = SuspendHistory::new();
    let idle_marker = TrackedIdleMarker::<MockSysfsZramApi>::new();
    let mut zram_writeback = ZramWriteback::new(2000 * DEFAULT_PAGE_SIZE, 1000 * DEFAULT_PAGE_SIZE);
    let base_point = TimeApiImpl::get_boot_time();

    // Sets 100 as the daily limit for the first time.
    mock.zram.expect_write_writeback_limit().with(eq("100")).times(1).returning(|_| Ok(()));
    // Load updated writeback_limit as the initial value.
    mock.zram.expect_read_writeback_limit().times(1).returning(|| Ok("100\n".to_string()));
    // On first writeback, 40 pages are written back.
    mock.zram.expect_read_writeback_limit().returning(|| Ok("60\n".to_string()));

    assert!(zram_writeback
        .mark_and_flush_pages::<MockSysfsZramApi, MockMeminfoApi>(
            &[&mock.zram],
            &params,
            &stats,
            Some(&suspend_history),
            &idle_marker,
            base_point
        )
        .is_ok());

    // On second time, the history is expired after 24 hours.
    mock.zram.expect_write_writeback_limit().with(eq("100")).times(1).returning(|_| Ok(()));
    assert!(zram_writeback
        .mark_and_flush_pages::<MockSysfsZramApi, MockMeminfoApi>(
            &[&mock.zram],
            &params,
            &stats,
            Some(&suspend_history),
            &idle_marker,
            base_point.checked_add(Duration::from_secs(24 * 3600)).unwrap()
        )
        .is_ok());
}

#[test]
fn mark_and_flush_pages_skip_on_write_limit() {
    let mut mock = MockContext::new();
    mock.zram.expect_write_writeback_limit().returning(|_| Ok(()));
    mock.zram.expect_set_idle().returning(|_| Ok(()));
    mock.zram.expect_read_bd_stat().returning(|| Ok("0 0 0".to_string()));
    mock.setup_default_meminfo();
    let params = Params {
        per_device_params: vec![PerDeviceParams { huge_idle: true, idle: true, huge: true }],
        ..Default::default()
    };
    let stats = default_stats(&params);
    let suspend_history = SuspendHistory::new();
    let idle_marker = TrackedIdleMarker::<MockSysfsZramApi>::new();
    let mut zram_writeback =
        ZramWriteback::new(DEFAULT_TOTAL_ZRAM_SIZE, DEFAULT_ZRAM_WRITEBACK_SIZE);

    // Load updated writeback_limit as the initial value.
    mock.zram.expect_read_writeback_limit().times(1).returning(|| Ok("100\n".to_string()));
    // On first writeback, writeback limit becomes zero and skip following writeback.
    mock.zram.expect_read_writeback_limit().returning(|| Ok("0\n".to_string()));
    mock.zram.expect_writeback().with(eq("huge_idle")).times(1).returning(|_| Ok(()));
    mock.zram.expect_writeback().with(eq("idle")).times(0);
    mock.zram.expect_writeback().with(eq("huge")).times(0);

    assert!(zram_writeback
        .mark_and_flush_pages::<MockSysfsZramApi, MockMeminfoApi>(
            &[&mock.zram],
            &params,
            &stats,
            Some(&suspend_history),
            &idle_marker,
            TimeApiImpl::get_boot_time()
        )
        .is_ok());
}

#[test]
fn mark_and_flush_pages_skip_next_by_daily_limit() {
    let mut mock = MockContext::new();
    mock.zram.expect_writeback().returning(|_| Ok(()));
    mock.zram.expect_write_writeback_limit().returning(|_| Ok(()));
    mock.zram.expect_set_idle().returning(|_| Ok(()));
    mock.setup_default_meminfo();
    let params = Params {
        per_device_params: vec![PerDeviceParams { huge_idle: true, ..Default::default() }],
        max_bytes_per_day: 100 * DEFAULT_PAGE_SIZE,
        ..Default::default()
    };
    let stats = default_stats(&params);
    let suspend_history = SuspendHistory::new();
    let idle_marker = TrackedIdleMarker::<MockSysfsZramApi>::new();
    let mut zram_writeback =
        ZramWriteback::new(DEFAULT_TOTAL_ZRAM_SIZE, DEFAULT_ZRAM_WRITEBACK_SIZE);
    let base_point = TimeApiImpl::get_boot_time();

    // Load updated writeback_limit as the initial value.
    mock.zram.expect_read_bd_stat().times(1).returning(|| Ok("0 0 0".to_string()));
    mock.zram.expect_read_writeback_limit().times(1).returning(|| Ok("100\n".to_string()));
    mock.zram.expect_read_bd_stat().times(1).returning(|| Ok("100 0 100".to_string()));
    // On first writeback, writeback limit becomes zero and skip following writeback.
    mock.zram.expect_read_writeback_limit().returning(|| Ok("0\n".to_string()));
    assert!(zram_writeback
        .mark_and_flush_pages::<MockSysfsZramApi, MockMeminfoApi>(
            &[&mock.zram],
            &params,
            &stats,
            Some(&suspend_history),
            &idle_marker,
            base_point
        )
        .is_ok());

    mock.zram.SysfsZramApi_expectations.write_writeback_limit.checkpoint();
    mock.zram.expect_write_writeback_limit().times(0);
    assert!(matches!(
        zram_writeback.mark_and_flush_pages::<MockSysfsZramApi, MockMeminfoApi>(
            &[&mock.zram],
            &params,
            &stats,
            Some(&suspend_history),
            &idle_marker,
            base_point.checked_add(params.backoff_duration).unwrap()
        ),
        Err(Error::Limit)
    ));

    mock.zram.SysfsZramApi_expectations.write_writeback_limit.checkpoint();
    mock.zram.expect_writeback().returning(|_| Ok(()));
    mock.zram.expect_set_idle().returning(|_| Ok(()));
    mock.setup_default_meminfo();
    mock.setup_default_writeback_limit_read();
    mock.zram.expect_write_writeback_limit().returning(|_| Ok(()));
    // writeback succeeds 24 hours after.
    assert!(zram_writeback
        .mark_and_flush_pages::<MockSysfsZramApi, MockMeminfoApi>(
            &[&mock.zram],
            &params,
            &stats,
            Some(&suspend_history),
            &idle_marker,
            base_point.checked_add(Duration::from_secs(24 * 3600)).unwrap()
        )
        .is_ok());
}

#[test]
fn mark_and_flush_pages_fails_to_record_history_by_writeback_error() {
    let mut mock = MockContext::new();
    mock.zram.expect_set_idle().returning(|_| Ok(()));
    mock.setup_default_meminfo();
    let params = Params {
        per_device_params: vec![PerDeviceParams { huge_idle: true, ..Default::default() }],
        max_bytes_per_day: 100 * DEFAULT_PAGE_SIZE,
        ..Default::default()
    };
    let stats = default_stats(&params);
    let suspend_history = SuspendHistory::new();
    let idle_marker = TrackedIdleMarker::<MockSysfsZramApi>::new();
    let mut zram_writeback =
        ZramWriteback::new(DEFAULT_TOTAL_ZRAM_SIZE, DEFAULT_ZRAM_WRITEBACK_SIZE);
    let base_point = TimeApiImpl::get_boot_time();

    mock.zram.expect_write_writeback_limit().with(eq("100")).times(1).returning(|_| Ok(()));
    mock.zram.expect_read_bd_stat().times(1).returning(|| Ok("0 0 0".to_string()));
    mock.zram.expect_read_writeback_limit().times(1).returning(|| Ok("100\n".to_string()));
    mock.zram.expect_read_bd_stat().times(2).returning(|| Ok("70 0 70".to_string()));
    mock.zram.expect_read_writeback_limit().times(1).returning(|| Ok("30\n".to_string()));
    mock.zram.expect_writeback().times(1).returning(|_| Err(std::io::Error::other("error")));
    assert!(zram_writeback
        .mark_and_flush_pages::<MockSysfsZramApi, MockMeminfoApi>(
            &[&mock.zram],
            &params,
            &stats,
            Some(&suspend_history),
            &idle_marker,
            base_point
        )
        .is_err());

    mock.zram.SysfsZramApi_expectations.write_writeback_limit.checkpoint();
    // 70 pages of previous writeback is discounted.
    mock.zram.expect_read_bd_stat().returning(|| Ok("70 0 70".to_string()));
    mock.zram.expect_write_writeback_limit().with(eq("30")).times(1).returning(|_| Ok(()));
    mock.zram.expect_read_writeback_limit().returning(|| Ok("30\n".to_string()));
    mock.zram.expect_writeback().returning(|_| Ok(()));
    zram_writeback
        .mark_and_flush_pages::<MockSysfsZramApi, MockMeminfoApi>(
            &[&mock.zram],
            &params,
            &stats,
            Some(&suspend_history),
            &idle_marker,
            base_point.checked_add(params.backoff_duration).unwrap(),
        )
        .unwrap();
}

#[test]
fn mark_and_flush_pages_fails_to_record_history_by_limit_load_error() {
    let mut mock = MockContext::new();
    mock.zram.expect_writeback().returning(|_| Ok(()));
    mock.zram.expect_write_writeback_limit().returning(|_| Ok(()));
    mock.zram.expect_set_idle().returning(|_| Ok(()));
    mock.setup_default_meminfo();
    let params = Params {
        per_device_params: vec![PerDeviceParams { huge_idle: true, ..Default::default() }],
        max_bytes_per_day: 100 * DEFAULT_PAGE_SIZE,
        ..Default::default()
    };
    let stats = default_stats(&params);
    let suspend_history = SuspendHistory::new();
    let idle_marker = TrackedIdleMarker::<MockSysfsZramApi>::new();
    let mut zram_writeback =
        ZramWriteback::new(DEFAULT_TOTAL_ZRAM_SIZE, DEFAULT_ZRAM_WRITEBACK_SIZE);
    let base_point = TimeApiImpl::get_boot_time();

    mock.zram.expect_read_bd_stat().times(1).returning(|| Ok("0 0 0".to_string()));
    mock.zram.expect_read_writeback_limit().times(1).returning(|| Ok("100\n".to_string()));
    mock.zram.expect_read_bd_stat().times(1).returning(|| Ok("100 0 100".to_string()));
    // read writeback_limit fails just after writeback.
    mock.zram.expect_read_writeback_limit().returning(|| Err(std::io::Error::other("error")));
    assert!(zram_writeback
        .mark_and_flush_pages::<MockSysfsZramApi, MockMeminfoApi>(
            &[&mock.zram],
            &params,
            &stats,
            Some(&suspend_history),
            &idle_marker,
            base_point
        )
        .is_ok());

    mock.zram.SysfsZramApi_expectations.write_writeback_limit.checkpoint();
    mock.zram.expect_write_writeback_limit().times(0);
    assert!(matches!(
        zram_writeback.mark_and_flush_pages::<MockSysfsZramApi, MockMeminfoApi>(
            &[&mock.zram],
            &params,
            &stats,
            Some(&suspend_history),
            &idle_marker,
            base_point.checked_add(params.backoff_duration).unwrap()
        ),
        Err(Error::Limit)
    ));
}

#[test]
fn mark_and_flush_pages_eio_due_consuming_writeback_limit() {
    let mut mock = MockContext::new();
    mock.zram.expect_write_writeback_limit().returning(|_| Ok(()));
    mock.zram.expect_set_idle().returning(|_| Ok(()));
    mock.setup_default_meminfo();
    let params = Params {
        per_device_params: vec![PerDeviceParams { huge_idle: true, ..Default::default() }],
        max_bytes_per_day: 100 * DEFAULT_PAGE_SIZE,
        ..Default::default()
    };
    let stats = default_stats(&params);
    let suspend_history = SuspendHistory::new();
    let idle_marker = TrackedIdleMarker::<MockSysfsZramApi>::new();
    let mut zram_writeback =
        ZramWriteback::new(DEFAULT_TOTAL_ZRAM_SIZE, DEFAULT_ZRAM_WRITEBACK_SIZE);
    let base_point = TimeApiImpl::get_boot_time();

    mock.zram.expect_read_bd_stat().times(1).returning(|| Ok("0 0 0".to_string()));
    mock.zram.expect_read_writeback_limit().times(1).returning(|| Ok("100\n".to_string()));
    mock.zram.expect_read_bd_stat().times(1).returning(|| Ok("100 0 100".to_string()));
    mock.zram.expect_read_writeback_limit().times(1).returning(|| Ok("0\n".to_string()));
    mock.zram.expect_writeback().returning(|_| Err(std::io::Error::from_raw_os_error(libc::EIO)));
    // EIO with zero writeback limit is not considered as an error.
    assert!(zram_writeback
        .mark_and_flush_pages::<MockSysfsZramApi, MockMeminfoApi>(
            &[&mock.zram],
            &params,
            &stats,
            Some(&suspend_history),
            &idle_marker,
            base_point
        )
        .is_ok());

    mock.zram.SysfsZramApi_expectations.write_writeback_limit.checkpoint();
    mock.zram.expect_write_writeback_limit().times(0);
    assert!(matches!(
        zram_writeback.mark_and_flush_pages::<MockSysfsZramApi, MockMeminfoApi>(
            &[&mock.zram],
            &params,
            &stats,
            Some(&suspend_history),
            &idle_marker,
            base_point.checked_add(params.backoff_duration).unwrap()
        ),
        Err(Error::Limit)
    ));
}

#[test]
fn mark_and_flush_pages_output_details() {
    let mut mock = MockContext::new();
    mock.zram.expect_writeback().returning(|_| Ok(()));
    mock.zram.expect_set_idle().returning(|_| Ok(()));
    mock.setup_default_meminfo();
    let params = Params {
        per_device_params: vec![PerDeviceParams { huge_idle: true, idle: true, huge: true }],
        max_bytes: 600 * DEFAULT_PAGE_SIZE,
        min_bytes: 10 * DEFAULT_PAGE_SIZE,
        max_bytes_per_day: 100 * DEFAULT_PAGE_SIZE,
        ..Default::default()
    };
    // zram utilization is 25%
    let stats = Stats { orig_data_size: 500 * DEFAULT_PAGE_SIZE, ..Default::default() };
    let suspend_history = SuspendHistory::new();
    let idle_marker = TrackedIdleMarker::<MockSysfsZramApi>::new();
    let mut zram_writeback = ZramWriteback::new(2000 * DEFAULT_PAGE_SIZE, 1000 * DEFAULT_PAGE_SIZE);

    mock.zram.expect_write_writeback_limit().with(eq("100")).times(1).returning(|_| Ok(()));
    mock.zram.expect_read_bd_stat().times(1).returning(|| Ok("0 0 0".to_string()));
    mock.zram.expect_read_writeback_limit().times(1).returning(|| Ok("90\n".to_string()));
    // 10 huge_idle pages were written back.
    mock.zram.expect_read_bd_stat().times(2).returning(|| Ok("10 0 10".to_string()));
    mock.zram.expect_read_writeback_limit().times(1).returning(|| Ok("80\n".to_string()));
    // 20 idle pages were written back.
    mock.zram.expect_read_bd_stat().times(2).returning(|| Ok("30 0 30".to_string()));
    mock.zram.expect_read_writeback_limit().times(1).returning(|| Ok("60\n".to_string()));
    // 25 huge pages were written back.
    mock.zram.expect_read_bd_stat().times(1).returning(|| Ok("55 0 55".to_string()));
    mock.zram.expect_read_writeback_limit().times(1).returning(|| Ok("35\n".to_string()));

    let result = zram_writeback.mark_and_flush_pages::<MockSysfsZramApi, MockMeminfoApi>(
        &[&mock.zram],
        &params,
        &stats,
        Some(&suspend_history),
        &idle_marker,
        TimeApiImpl::get_boot_time(),
    );
    assert!(result.is_ok());
    let details = result.unwrap();
    assert_eq!(details.limit.as_ref().unwrap().pages_4k, 150);
    assert_eq!(details.limit.as_ref().unwrap().daily_pages_4k, 100);
    assert_eq!(details.limit.as_ref().unwrap().actual_pages_4k, 90);
    assert_eq!(details.huge_idle.written_pages_4k, 10);
    assert_eq!(details.idle.written_pages_4k, 20);
    assert_eq!(details.huge.written_pages_4k, 25);
}

#[test]
fn mark_and_flush_pages_multiple_devices() {
    let mut mock = MockContext::new();
    mock.zram.expect_writeback().returning(|_| Ok(()));
    mock.zram.expect_set_idle().returning(|_| Ok(()));
    let mut zram2 = MockSysfsZramApi::new();
    zram2.expect_writeback().returning(|_| Ok(()));
    zram2.expect_set_idle().returning(|_| Ok(()));
    mock.setup_default_meminfo();
    let params = Params {
        max_bytes_per_day: 100 * DEFAULT_PAGE_SIZE,
        max_bytes: 100 * DEFAULT_PAGE_SIZE,
        min_bytes: 100 * DEFAULT_PAGE_SIZE,
        per_device_params: vec![
            PerDeviceParams { huge_idle: true, idle: false, huge: false },
            PerDeviceParams { huge_idle: true, idle: true, huge: false },
        ],
        ..Default::default()
    };
    let stats = Stats { orig_data_size: 500 * DEFAULT_PAGE_SIZE, ..Default::default() };
    let suspend_history = SuspendHistory::new();
    let idle_marker = TrackedIdleMarker::<MockSysfsZramApi>::new();
    let mut zram_writeback = ZramWriteback::new(500 * DEFAULT_PAGE_SIZE, 100 * DEFAULT_PAGE_SIZE);

    // Start writeback on first device
    mock.zram.expect_write_writeback_limit().with(eq("100")).times(1).returning(|_| Ok(()));
    mock.zram.expect_read_writeback_limit().times(1).returning(|| Ok("100\n".to_string()));

    // 75 huge_idle pages were written back.
    mock.zram.expect_read_bd_stat().times(1).returning(|| Ok("0 0 0".to_string()));
    mock.zram.expect_read_writeback_limit().times(1).returning(|| Ok("25\n".to_string()));
    mock.zram.expect_read_bd_stat().times(1).returning(|| Ok("75 0 75".to_string()));

    // Start writeback on second device
    zram2.expect_write_writeback_limit().with(eq("25")).times(1).returning(|_| Ok(()));
    zram2.expect_read_writeback_limit().times(1).returning(|| Ok("25\n".to_string()));

    // 10 huge_idle pages were written back.
    zram2.expect_read_bd_stat().times(1).returning(|| Ok("0 0 0".to_string()));
    zram2.expect_read_writeback_limit().times(1).returning(|| Ok("15\n".to_string()));
    zram2.expect_read_bd_stat().times(1).returning(|| Ok("10 0 10".to_string()));

    // 10 idle pages were written back.
    zram2.expect_read_bd_stat().times(1).returning(|| Ok("10 10 10".to_string()));
    zram2.expect_read_writeback_limit().times(1).returning(|| Ok("5\n".to_string()));
    zram2.expect_read_bd_stat().times(1).returning(|| Ok("20 0 20".to_string()));

    let result = zram_writeback.mark_and_flush_pages::<MockSysfsZramApi, MockMeminfoApi>(
        &[&mock.zram, &zram2],
        &params,
        &stats,
        Some(&suspend_history),
        &idle_marker,
        TimeApiImpl::get_boot_time(),
    );
    assert!(result.is_ok());
    let details = result.unwrap();
    assert_eq!(details.limit.as_ref().unwrap().pages_4k, 100);
    assert_eq!(details.limit.as_ref().unwrap().daily_pages_4k, 100);
    assert_eq!(details.limit.as_ref().unwrap().actual_pages_4k, 100);
    assert_eq!(details.huge_idle.written_pages_4k, 85);
    assert_eq!(details.idle.written_pages_4k, 10);
    assert_eq!(details.huge.written_pages_4k, 0);
}

#[test]
fn mark_and_flush_pages_multiple_devices_limit() {
    let mut mock = MockContext::new();
    mock.zram.expect_writeback().returning(|_| Ok(()));
    mock.zram.expect_set_idle().returning(|_| Ok(()));
    let mut zram2 = MockSysfsZramApi::new();
    zram2.expect_writeback().returning(|_| Ok(()));
    zram2.expect_set_idle().returning(|_| Ok(()));
    mock.setup_default_meminfo();
    let params = Params {
        max_bytes_per_day: 100 * DEFAULT_PAGE_SIZE,
        max_bytes: 90 * DEFAULT_PAGE_SIZE,
        min_bytes: 90 * DEFAULT_PAGE_SIZE,
        per_device_params: vec![
            PerDeviceParams { huge_idle: true, idle: false, huge: false },
            PerDeviceParams { huge_idle: true, idle: true, huge: false },
        ],
        ..Default::default()
    };
    let stats = Stats { orig_data_size: 500 * DEFAULT_PAGE_SIZE, ..Default::default() };
    let suspend_history = SuspendHistory::new();
    let idle_marker = TrackedIdleMarker::<MockSysfsZramApi>::new();
    let mut zram_writeback = ZramWriteback::new(500 * DEFAULT_PAGE_SIZE, 100 * DEFAULT_PAGE_SIZE);

    // Start writeback on first device
    mock.zram.expect_write_writeback_limit().with(eq("90")).times(1).returning(|_| Ok(()));
    mock.zram.expect_read_writeback_limit().times(1).returning(|| Ok("90\n".to_string()));

    // 75 huge_idle pages were written back.
    mock.zram.expect_read_bd_stat().times(1).returning(|| Ok("0 0 0".to_string()));
    mock.zram.expect_read_writeback_limit().times(1).returning(|| Ok("25\n".to_string()));
    mock.zram.expect_read_bd_stat().times(1).returning(|| Ok("75 0 75".to_string()));

    // Start writeback on second device
    zram2.expect_write_writeback_limit().with(eq("15")).times(1).returning(|_| Ok(()));
    zram2.expect_read_writeback_limit().times(1).returning(|| Ok("15\n".to_string()));

    // 10 huge_idle pages were written back.
    zram2.expect_read_bd_stat().times(1).returning(|| Ok("0 0 0".to_string()));
    zram2.expect_read_writeback_limit().times(1).returning(|| Ok("5\n".to_string()));
    zram2.expect_read_bd_stat().times(1).returning(|| Ok("10 0 10".to_string()));

    // 5 idle pages were written back.
    zram2.expect_read_bd_stat().times(1).returning(|| Ok("10 10 10".to_string()));
    zram2.expect_read_writeback_limit().times(1).returning(|| Ok("0\n".to_string()));
    zram2.expect_read_bd_stat().times(1).returning(|| Ok("15 0 15".to_string()));

    let result = zram_writeback.mark_and_flush_pages::<MockSysfsZramApi, MockMeminfoApi>(
        &[&mock.zram, &zram2],
        &params,
        &stats,
        Some(&suspend_history),
        &idle_marker,
        TimeApiImpl::get_boot_time(),
    );
    println!("{:?}", result);
    assert!(result.is_ok());
    let details = result.unwrap();
    assert_eq!(details.limit.as_ref().unwrap().pages_4k, 90);
    assert_eq!(details.limit.as_ref().unwrap().daily_pages_4k, 100);
    assert_eq!(details.limit.as_ref().unwrap().actual_pages_4k, 90);
    assert_eq!(details.huge_idle.written_pages_4k, 85);
    assert_eq!(details.idle.written_pages_4k, 5);
    assert_eq!(details.huge.written_pages_4k, 0);
}
