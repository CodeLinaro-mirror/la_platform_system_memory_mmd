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
use std::time::Duration;

use mmd::os::MockMeminfoApi;
use mmd::os::MEMINFO_API_MTX;
use mmd::suspend_history::SuspendHistory;
use mmd::time::BootTime;
use mmd::time::MockTimeApi;
use mmd::time::TimeApiImpl;
use mmd::time::TIME_API_MTX;
use mmd::zram::idle::TrackedIdleMarker;
use mmd::zram::idle::UntrackedIdleMarker;
use mmd::zram::recompression::ZramRecompression;
use mmd::zram::writeback::ZramWriteback;
use mmd::zram::MockSysfsZramApi;
use mmd::zram::SysfsZramApiImpl;
use mmd::zram::ZRAM_API_MTX;
use mockall::predicate::*;
use statslog_rust::zram_maintenance_executed::RecompressionResult;
use statslog_rust::zram_maintenance_executed::WritebackResult;

use super::*;

const DEFAULT_TOTAL_ZRAM_SIZE: u64 = 4 << 30;
const DEFAULT_ZRAM_WRITEBACK_SIZE: u64 = 1 << 30;
const INITIAL_TIME: BootTime = BootTime::from_duration(Duration::from_secs(100));

struct MockContext<'a> {
    get_boot_time: mmd::time::__mock_MockTimeApi_TimeApi::__get_boot_time::Context,
    read_meminfo: mmd::os::__mock_MockMeminfoApi_MeminfoApi::__read_meminfo::Context,
    // Lock will be released after mock contexts are dropped.
    _meminfo_lock: LockResult<MutexGuard<'a, ()>>,
    _time_lock: LockResult<MutexGuard<'a, ()>>,
    _zram_lock: LockResult<MutexGuard<'a, ()>>,
}

fn setup_default_bd_stat(zram: &mut MockSysfsZramApi) {
    let bd_stat = "1 2 3";
    zram.expect_read_bd_stat().returning(|| Ok(bd_stat.to_string()));
}

fn setup_default_mm_stat(zram: &mut MockSysfsZramApi) {
    // orig_data_size = 1 GB
    zram.expect_read_mm_stat().returning(|| Ok(format!("{} 2 3 4 5 6 7 8 9", 1024 * 1024 * 1024)));
}

impl MockContext<'_> {
    fn new() -> Self {
        let _zram_lock = ZRAM_API_MTX.lock();
        let _time_lock = TIME_API_MTX.lock();
        let _meminfo_lock = MEMINFO_API_MTX.lock();
        Self {
            get_boot_time: MockTimeApi::get_boot_time_context(),
            read_meminfo: MockMeminfoApi::read_meminfo_context(),
            _meminfo_lock,
            _time_lock,
            _zram_lock,
        }
    }

    fn setup_zram_maintenance(&self, zram: &mut MockSysfsZramApi) {
        self.setup_zram_maintenance_no_bd_stat(zram);
        setup_default_bd_stat(zram);
    }

    fn setup_zram_maintenance_no_bd_stat(&self, zram: &mut MockSysfsZramApi) {
        self.setup_default_meminfo();
        setup_default_mm_stat(zram);
        zram.expect_write_writeback_limit().returning(|_| Ok(()));
        zram.expect_writeback().returning(|_| Ok(()));
        zram.expect_recompress().returning(|_| Ok(()));
    }

    fn setup_default_meminfo(&self) {
        let meminfo = "MemTotal: 8144296 kB
            MemAvailable: 346452 kB";
        self.read_meminfo.expect().returning(|| Ok(meminfo.to_string()));
    }
}

fn create_zram_context_with_untracked_marker() -> ZramContext<MockSysfsZramApi, MockTimeApi> {
    ZramContext {
        zram_devices: vec![MockSysfsZramApi::new()],
        zram_writeback: Some(ZramWriteback::new(
            DEFAULT_TOTAL_ZRAM_SIZE,
            DEFAULT_ZRAM_WRITEBACK_SIZE,
        )),
        zram_recompression: Some(ZramRecompression::new()),
        suspend_history: Some(SuspendHistory::new()),
        idle_marker: ZramIdleMarker::Untracked(UntrackedIdleMarker::new()),
        last_maintenance_at: Instant::now(),
    }
}

fn initialize_untracked_idle_marker(
    idle_marker: &mut ZramIdleMarker<MockSysfsZramApi, MockTimeApi>,
    mock: &MockContext,
    zram: &mut MockSysfsZramApi,
) {
    zram.expect_set_idle().with(eq("all")).times(1).returning(|_| Ok(()));
    mock.get_boot_time.expect().times(1).return_const(INITIAL_TIME);
    let ZramIdleMarker::Untracked(idle_marker) = idle_marker else {
        unreachable!();
    };
    idle_marker.refresh(zram).unwrap();
}

#[test]
fn handle_zram_maintenance_success() {
    let mut zram = MockSysfsZramApi::new();

    let mock = MockContext::new();
    mock.setup_zram_maintenance_no_bd_stat(&mut zram);
    zram.expect_set_idle().returning(|_| Ok(()));
    zram.expect_read_bd_stat().times(2).returning(|| Ok("0 0 0".to_string()));
    zram.expect_read_writeback_limit().times(1).returning(|| Ok("100\n".to_string()));
    zram.expect_read_bd_stat().times(2).returning(|| Ok("1 0 1".to_string()));
    zram.expect_read_writeback_limit().times(1).returning(|| Ok("99\n".to_string()));
    zram.expect_read_bd_stat().times(2).returning(|| Ok("3 0 3".to_string()));
    zram.expect_read_writeback_limit().times(1).returning(|| Ok("97\n".to_string()));
    zram.expect_read_bd_stat().times(1).returning(|| Ok("8 0 8".to_string()));
    zram.expect_read_writeback_limit().times(1).returning(|| Ok("92\n".to_string()));

    let mut ctx = ZramContext {
        zram_devices: vec![zram],
        zram_writeback: Some(ZramWriteback::new(
            DEFAULT_TOTAL_ZRAM_SIZE,
            DEFAULT_ZRAM_WRITEBACK_SIZE,
        )),
        zram_recompression: Some(ZramRecompression::new()),
        suspend_history: Some(SuspendHistory::new()),
        idle_marker: ZramIdleMarker::<_, TimeApiImpl>::Tracked(
            TrackedIdleMarker::<MockSysfsZramApi>::new(),
        ),
        last_maintenance_at: Instant::now(),
    };
    let mut atom = create_default_maintenance_atom();
    let writeback_params = Some(mmd::zram::writeback::Params {
        per_device_params: vec![mmd::zram::writeback::PerDeviceParams {
            huge_idle: true,
            idle: true,
            huge: true,
        }],
        ..Default::default()
    });
    let recompression_params = vec![Some(mmd::zram::recompression::Params::default())];

    handle_zram_maintenance::<_, MockMeminfoApi, _>(
        &mut ctx,
        &mut atom,
        &writeback_params,
        &recompression_params,
    );

    assert_eq!(atom.writeback_result as i32, WritebackResult::WritebackSuccess as i32);
    assert_eq!(atom.writeback_huge_idle_pages, 1);
    assert_eq!(atom.writeback_idle_pages, 2);
    assert_eq!(atom.writeback_huge_pages, 5);
    assert_eq!(atom.recompression_result as i32, RecompressionResult::RecompressionSuccess as i32);
}

#[test]
fn handle_zram_maintenance_untracked_marker() {
    let mut ctx = create_zram_context_with_untracked_marker();
    let mut atom = create_default_maintenance_atom();
    let writeback_params = Some(mmd::zram::writeback::Params {
        per_device_params: vec![mmd::zram::writeback::PerDeviceParams {
            huge_idle: true,
            idle: true,
            huge: true,
        }],
        backoff_duration: Duration::from_secs(1000),
        min_idle: Duration::from_secs(4000),
        max_idle: Duration::from_secs(4000),
        ..Default::default()
    });
    let recompression_params = vec![Some(mmd::zram::recompression::Params {
        backoff_duration: Duration::from_secs(1000),
        min_idle: Duration::from_secs(2000),
        max_idle: Duration::from_secs(2000),
        ..Default::default()
    })];

    {
        let mock = MockContext::new();
        mock.setup_zram_maintenance(&mut ctx.zram_devices[0]);
        initialize_untracked_idle_marker(&mut ctx.idle_marker, &mock, &mut ctx.zram_devices[0]);

        // Just idle duration of recompression has passed, but still waiting for writeback idle
        // duration.
        mock.get_boot_time
            .expect()
            .return_const(INITIAL_TIME.checked_add(Duration::from_secs(2000)).unwrap());
        // Do not refresh idle marker.
        ctx.zram_devices[0].expect_set_idle().with(eq("all")).times(0);
        ctx.zram_devices[0].expect_read_writeback_limit().returning(|| Ok("100\n".to_string()));

        handle_zram_maintenance::<_, MockMeminfoApi, _>(
            &mut ctx,
            &mut atom,
            &writeback_params,
            &recompression_params,
        );

        assert_eq!(atom.writeback_result as i32, WritebackResult::WritebackTryMarkIdleAgain as i32);
        assert_eq!(
            atom.recompression_result as i32,
            RecompressionResult::RecompressionSuccess as i32
        );

        ctx.zram_devices[0].checkpoint();
    }

    {
        let mock = MockContext::new();
        mock.setup_zram_maintenance_no_bd_stat(&mut ctx.zram_devices[0]);
        mock.get_boot_time
            .expect()
            .return_const(INITIAL_TIME.checked_add(Duration::from_secs(4000)).unwrap());
        ctx.zram_devices[0].expect_read_bd_stat().times(2).returning(|| Ok("0 0 0".to_string()));
        ctx.zram_devices[0]
            .expect_read_writeback_limit()
            .times(1)
            .returning(|| Ok("100\n".to_string()));
        ctx.zram_devices[0].expect_read_bd_stat().times(2).returning(|| Ok("1 0 1".to_string()));
        ctx.zram_devices[0]
            .expect_read_writeback_limit()
            .times(1)
            .returning(|| Ok("99\n".to_string()));
        ctx.zram_devices[0].expect_read_bd_stat().times(2).returning(|| Ok("3 0 3".to_string()));
        ctx.zram_devices[0]
            .expect_read_writeback_limit()
            .times(1)
            .returning(|| Ok("97\n".to_string()));
        ctx.zram_devices[0].expect_read_bd_stat().times(1).returning(|| Ok("8 0 8".to_string()));
        ctx.zram_devices[0]
            .expect_read_writeback_limit()
            .times(1)
            .returning(|| Ok("92\n".to_string()));
        // Refresh idle marker again.
        ctx.zram_devices[0].expect_set_idle().with(eq("all")).times(1).returning(|_| Ok(()));

        handle_zram_maintenance::<_, MockMeminfoApi, _>(
            &mut ctx,
            &mut atom,
            &writeback_params,
            &recompression_params,
        );

        assert_eq!(atom.writeback_result as i32, WritebackResult::WritebackSuccess as i32);
        assert_eq!(atom.writeback_huge_idle_pages, 1);
        assert_eq!(atom.writeback_idle_pages, 2);
        assert_eq!(atom.writeback_huge_pages, 5);
        assert_eq!(
            atom.recompression_result as i32,
            RecompressionResult::RecompressionSuccess as i32
        );

        ctx.zram_devices[0].checkpoint();
    }

    {
        // Zram maintenance again should fail due to idle marker.
        let mock = MockContext::new();
        mock.setup_zram_maintenance(&mut ctx.zram_devices[0]);
        // + 1000 seconds to avoid backoff duration failure
        mock.get_boot_time
            .expect()
            .return_const(INITIAL_TIME.checked_add(Duration::from_secs(5000)).unwrap());
        ctx.zram_devices[0].expect_read_writeback_limit().returning(|| Ok("100\n".to_string()));

        handle_zram_maintenance::<_, MockMeminfoApi, _>(
            &mut ctx,
            &mut atom,
            &writeback_params,
            &recompression_params,
        );
        assert_eq!(atom.writeback_result as i32, WritebackResult::WritebackTryMarkIdleAgain as i32);
        assert_eq!(
            atom.recompression_result as i32,
            RecompressionResult::RecompressionTryMarkIdleAgain as i32
        );
    }
}

#[test]
fn handle_zram_maintenance_on_non_initialized_untracked_marker_writeback_only() {
    let mut ctx = create_zram_context_with_untracked_marker();
    let mut atom = create_default_maintenance_atom();
    let writeback_params = Some(mmd::zram::writeback::Params::default());
    let recompression_params = vec![None];

    {
        let ZramIdleMarker::Untracked(ref marker) = ctx.idle_marker else {
            unreachable!();
        };
        assert!(!marker.is_initialized());
    }

    let mock = MockContext::new();
    ctx.zram_devices[0].expect_set_idle().with(eq("all")).times(1).returning(|_| Ok(()));
    mock.get_boot_time.expect().times(1).return_const(INITIAL_TIME);

    handle_zram_maintenance::<_, MockMeminfoApi, _>(
        &mut ctx,
        &mut atom,
        &writeback_params,
        &recompression_params,
    );

    let ZramIdleMarker::Untracked(ref marker) = ctx.idle_marker else {
        unreachable!();
    };
    assert!(marker.is_initialized());
    assert_eq!(atom.writeback_result as i32, WritebackResult::WritebackTryMarkIdleAgain as i32);
}

#[test]
fn handle_zram_maintenance_on_non_initialized_untracked_marker_recompression_only() {
    let mut ctx = create_zram_context_with_untracked_marker();
    let mut atom = create_default_maintenance_atom();
    let writeback_params = None;
    let recompression_params = vec![Some(mmd::zram::recompression::Params::default())];

    {
        let ZramIdleMarker::Untracked(ref marker) = ctx.idle_marker else {
            unreachable!();
        };
        assert!(!marker.is_initialized());
    }

    let mock = MockContext::new();
    ctx.zram_devices[0].expect_set_idle().with(eq("all")).times(1).returning(|_| Ok(()));
    mock.get_boot_time.expect().times(1).return_const(INITIAL_TIME);

    handle_zram_maintenance::<_, MockMeminfoApi, _>(
        &mut ctx,
        &mut atom,
        &writeback_params,
        &recompression_params,
    );

    let ZramIdleMarker::Untracked(ref marker) = ctx.idle_marker else {
        unreachable!();
    };
    assert!(marker.is_initialized());
    assert_eq!(
        atom.recompression_result as i32,
        RecompressionResult::RecompressionTryMarkIdleAgain as i32
    );
}

#[test]
fn handle_zram_maintenance_on_non_initialized_untracked_marker_writeback_and_recompression() {
    let mut ctx = create_zram_context_with_untracked_marker();
    let mut atom = create_default_maintenance_atom();
    let writeback_params = Some(mmd::zram::writeback::Params::default());
    let recompression_params = vec![Some(mmd::zram::recompression::Params::default())];

    {
        let ZramIdleMarker::Untracked(ref marker) = ctx.idle_marker else {
            unreachable!();
        };
        assert!(!marker.is_initialized());
    }

    let mock = MockContext::new();
    ctx.zram_devices[0].expect_set_idle().with(eq("all")).times(1).returning(|_| Ok(()));
    mock.get_boot_time.expect().times(1).return_const(INITIAL_TIME);

    handle_zram_maintenance::<_, MockMeminfoApi, _>(
        &mut ctx,
        &mut atom,
        &writeback_params,
        &recompression_params,
    );

    let ZramIdleMarker::Untracked(ref marker) = ctx.idle_marker else {
        unreachable!();
    };
    assert!(marker.is_initialized());
    assert_eq!(atom.writeback_result as i32, WritebackResult::WritebackTryMarkIdleAgain as i32);
    assert_eq!(
        atom.recompression_result as i32,
        RecompressionResult::RecompressionTryMarkIdleAgain as i32
    );
}

// If there are idle pages, which is applicable for zram writeback, remaining even after zram
// writeback, handle_zram_maintenance() does not refresh idle marker but tries to write back the
// idle pages at the next handle_zram_maintenance().
#[test]
fn handle_zram_maintenance_untracked_marker_remaining_idle_page() {
    let mut ctx = create_zram_context_with_untracked_marker();
    let mut atom = create_default_maintenance_atom();
    let writeback_params = Some(mmd::zram::writeback::Params {
        per_device_params: vec![mmd::zram::writeback::PerDeviceParams {
            huge_idle: true,
            idle: true,
            huge: true,
        }],
        backoff_duration: Duration::from_secs(1000),
        min_idle: Duration::from_secs(4000),
        max_idle: Duration::from_secs(4000),
        ..Default::default()
    });
    let recompression_params = vec![Some(mmd::zram::recompression::Params {
        backoff_duration: Duration::from_secs(1000),
        min_idle: Duration::from_secs(2000),
        max_idle: Duration::from_secs(2000),
        ..Default::default()
    })];

    {
        let mock = MockContext::new();
        mock.setup_zram_maintenance_no_bd_stat(&mut ctx.zram_devices[0]);
        initialize_untracked_idle_marker(&mut ctx.idle_marker, &mock, &mut ctx.zram_devices[0]);

        mock.get_boot_time
            .expect()
            .return_const(INITIAL_TIME.checked_add(Duration::from_secs(4000)).unwrap());
        ctx.zram_devices[0].expect_read_bd_stat().times(2).returning(|| Ok("0 0 0".to_string()));
        ctx.zram_devices[0]
            .expect_read_writeback_limit()
            .times(1)
            .returning(|| Ok("100\n".to_string()));
        ctx.zram_devices[0].expect_read_bd_stat().times(2).returning(|| Ok("30 0 30".to_string()));
        ctx.zram_devices[0]
            .expect_read_writeback_limit()
            .times(1)
            .returning(|| Ok("70\n".to_string()));
        ctx.zram_devices[0]
            .expect_read_bd_stat()
            .times(1)
            .returning(|| Ok("100 0 100".to_string()));
        ctx.zram_devices[0]
            .expect_read_writeback_limit()
            .times(1)
            .returning(|| Ok("0\n".to_string()));
        // Skip huge page writeback if writeback_limit becomes 0 before huge page writeback.
        // Do not refresh idle marker if idle page remains for writeback.
        ctx.zram_devices[0].expect_set_idle().with(eq("all")).times(0);
        handle_zram_maintenance::<_, MockMeminfoApi, _>(
            &mut ctx,
            &mut atom,
            &writeback_params,
            &recompression_params,
        );

        assert_eq!(atom.writeback_result as i32, WritebackResult::WritebackSuccess as i32);
        assert_eq!(atom.writeback_huge_idle_pages, 30);
        assert_eq!(atom.writeback_idle_pages, 70);
        assert_eq!(atom.writeback_huge_pages, 0);
        assert_eq!(
            atom.recompression_result as i32,
            RecompressionResult::RecompressionSuccess as i32
        );

        ctx.zram_devices[0].checkpoint();
    }

    {
        // Zram maintenance again should continue writeback.
        let mock = MockContext::new();
        mock.setup_zram_maintenance_no_bd_stat(&mut ctx.zram_devices[0]);
        // + 1000 seconds to avoid backoff duration failure
        mock.get_boot_time
            .expect()
            .return_const(INITIAL_TIME.checked_add(Duration::from_secs(5000)).unwrap());
        ctx.zram_devices[0].expect_read_bd_stat().times(4).returning(|| Ok("0 0 0".to_string()));
        ctx.zram_devices[0]
            .expect_read_writeback_limit()
            .times(1)
            .returning(|| Ok("100\n".to_string()));
        ctx.zram_devices[0]
            .expect_read_writeback_limit()
            .times(1)
            .returning(|| Ok("100\n".to_string()));
        ctx.zram_devices[0].expect_read_bd_stat().times(2).returning(|| Ok("40 0 40".to_string()));
        ctx.zram_devices[0]
            .expect_read_writeback_limit()
            .times(1)
            .returning(|| Ok("60\n".to_string()));
        ctx.zram_devices[0]
            .expect_read_bd_stat()
            .times(1)
            .returning(|| Ok("100 0 100".to_string()));
        ctx.zram_devices[0]
            .expect_read_writeback_limit()
            .times(1)
            .returning(|| Ok("0\n".to_string()));
        // Refresh idle marker again when huge page writeback starts.
        ctx.zram_devices[0].expect_set_idle().with(eq("all")).times(1).returning(|_| Ok(()));

        handle_zram_maintenance::<_, MockMeminfoApi, _>(
            &mut ctx,
            &mut atom,
            &writeback_params,
            &recompression_params,
        );

        assert_eq!(atom.writeback_result as i32, WritebackResult::WritebackSuccess as i32);
        assert_eq!(atom.writeback_huge_idle_pages, 0);
        assert_eq!(atom.writeback_idle_pages, 40);
        assert_eq!(atom.writeback_huge_pages, 60);
        assert_eq!(
            atom.recompression_result as i32,
            RecompressionResult::RecompressionSuccess as i32
        );

        ctx.zram_devices[0].checkpoint();
    }

    {
        // Zram maintenance again should fail due to idle marker.
        let mock = MockContext::new();
        mock.setup_zram_maintenance(&mut ctx.zram_devices[0]);
        // + 1000 seconds to avoid backoff duration failure
        mock.get_boot_time
            .expect()
            .return_const(INITIAL_TIME.checked_add(Duration::from_secs(6000)).unwrap());
        ctx.zram_devices[0].expect_read_writeback_limit().returning(|| Ok("100\n".to_string()));

        handle_zram_maintenance::<_, MockMeminfoApi, _>(
            &mut ctx,
            &mut atom,
            &writeback_params,
            &recompression_params,
        );
        assert_eq!(atom.writeback_result as i32, WritebackResult::WritebackTryMarkIdleAgain as i32);
        assert_eq!(
            atom.recompression_result as i32,
            RecompressionResult::RecompressionTryMarkIdleAgain as i32
        );
    }
}

#[test]
fn handle_zram_maintenance_untracked_marker_writeback_only() {
    let mut ctx = create_zram_context_with_untracked_marker();
    let mut atom = create_default_maintenance_atom();
    let writeback_params = Some(mmd::zram::writeback::Params {
        per_device_params: vec![mmd::zram::writeback::PerDeviceParams {
            huge_idle: true,
            idle: true,
            huge: true,
        }],
        backoff_duration: Duration::from_secs(1000),
        min_idle: Duration::from_secs(4000),
        max_idle: Duration::from_secs(4000),
        ..Default::default()
    });
    let recompression_params = vec![None];
    {
        let mock = MockContext::new();
        mock.setup_zram_maintenance_no_bd_stat(&mut ctx.zram_devices[0]);
        initialize_untracked_idle_marker(&mut ctx.idle_marker, &mock, &mut ctx.zram_devices[0]);

        mock.get_boot_time
            .expect()
            .return_const(INITIAL_TIME.checked_add(Duration::from_secs(4000)).unwrap());
        ctx.zram_devices[0].expect_read_bd_stat().times(2).returning(|| Ok("0 0 0".to_string()));
        ctx.zram_devices[0]
            .expect_read_writeback_limit()
            .times(1)
            .returning(|| Ok("100\n".to_string()));
        ctx.zram_devices[0]
            .expect_read_bd_stat()
            .times(1)
            .returning(|| Ok("100 0 100".to_string()));
        ctx.zram_devices[0]
            .expect_read_writeback_limit()
            .times(1)
            .returning(|| Ok("0\n".to_string()));
        // Do not refresh idle marker.
        ctx.zram_devices[0].expect_set_idle().with(eq("all")).times(0);
        handle_zram_maintenance::<_, MockMeminfoApi, _>(
            &mut ctx,
            &mut atom,
            &writeback_params,
            &recompression_params,
        );

        assert_eq!(atom.writeback_result as i32, WritebackResult::WritebackSuccess as i32);
        assert_eq!(atom.writeback_huge_idle_pages, 100);
        assert_eq!(atom.writeback_idle_pages, 0);
        assert_eq!(atom.writeback_huge_pages, 0);
        assert_eq!(
            atom.recompression_result as i32,
            RecompressionResult::RecompressionNotSupported as i32
        );

        ctx.zram_devices[0].checkpoint();
    }

    {
        let mock = MockContext::new();
        mock.setup_zram_maintenance_no_bd_stat(&mut ctx.zram_devices[0]);
        mock.get_boot_time
            .expect()
            .return_const(INITIAL_TIME.checked_add(Duration::from_secs(5000)).unwrap());
        ctx.zram_devices[0].expect_read_bd_stat().times(2).returning(|| Ok("0 0 0".to_string()));
        ctx.zram_devices[0]
            .expect_read_writeback_limit()
            .times(1)
            .returning(|| Ok("100\n".to_string()));
        ctx.zram_devices[0].expect_read_bd_stat().times(2).returning(|| Ok("10 0 10".to_string()));
        ctx.zram_devices[0]
            .expect_read_writeback_limit()
            .times(1)
            .returning(|| Ok("90\n".to_string()));
        ctx.zram_devices[0].expect_read_bd_stat().times(2).returning(|| Ok("30 0 30".to_string()));
        ctx.zram_devices[0]
            .expect_read_writeback_limit()
            .times(1)
            .returning(|| Ok("70\n".to_string()));
        ctx.zram_devices[0].expect_read_bd_stat().times(1).returning(|| Ok("60 0 60".to_string()));
        ctx.zram_devices[0]
            .expect_read_writeback_limit()
            .times(1)
            .returning(|| Ok("40\n".to_string()));
        // Refresh idle marker again.
        ctx.zram_devices[0].expect_set_idle().with(eq("all")).times(1).returning(|_| Ok(()));

        handle_zram_maintenance::<_, MockMeminfoApi, _>(
            &mut ctx,
            &mut atom,
            &writeback_params,
            &recompression_params,
        );

        assert_eq!(atom.writeback_result as i32, WritebackResult::WritebackSuccess as i32);
        assert_eq!(atom.writeback_huge_idle_pages, 10);
        assert_eq!(atom.writeback_idle_pages, 20);
        assert_eq!(atom.writeback_huge_pages, 30);
        assert_eq!(
            atom.recompression_result as i32,
            RecompressionResult::RecompressionNotSupported as i32
        );

        ctx.zram_devices[0].checkpoint();
    }

    {
        // Zram maintenance again should fail due to idle marker.
        let mock = MockContext::new();
        mock.setup_zram_maintenance(&mut ctx.zram_devices[0]);
        // + 1000 seconds to avoid backoff duration failure
        mock.get_boot_time
            .expect()
            .return_const(INITIAL_TIME.checked_add(Duration::from_secs(6000)).unwrap());
        ctx.zram_devices[0].expect_read_writeback_limit().returning(|| Ok("100\n".to_string()));

        handle_zram_maintenance::<_, MockMeminfoApi, _>(
            &mut ctx,
            &mut atom,
            &writeback_params,
            &recompression_params,
        );
        assert_eq!(atom.writeback_result as i32, WritebackResult::WritebackTryMarkIdleAgain as i32);
        assert_eq!(
            atom.recompression_result as i32,
            RecompressionResult::RecompressionNotSupported as i32
        );
    }
}

#[test]
fn handle_zram_maintenance_untracked_marker_recompression_only() {
    let mut ctx = create_zram_context_with_untracked_marker();
    let mut atom = create_default_maintenance_atom();
    let writeback_params = None;
    let recompression_params = vec![Some(mmd::zram::recompression::Params {
        backoff_duration: Duration::from_secs(1000),
        min_idle: Duration::from_secs(2000),
        max_idle: Duration::from_secs(2000),
        ..Default::default()
    })];

    {
        let mock = MockContext::new();
        mock.setup_zram_maintenance(&mut ctx.zram_devices[0]);
        initialize_untracked_idle_marker(&mut ctx.idle_marker, &mock, &mut ctx.zram_devices[0]);

        mock.get_boot_time
            .expect()
            .return_const(INITIAL_TIME.checked_add(Duration::from_secs(2000)).unwrap());
        // Refresh idle marker again.
        ctx.zram_devices[0].expect_set_idle().with(eq("all")).times(1).returning(|_| Ok(()));
        handle_zram_maintenance::<_, MockMeminfoApi, _>(
            &mut ctx,
            &mut atom,
            &writeback_params,
            &recompression_params,
        );

        assert_eq!(atom.writeback_result as i32, WritebackResult::WritebackNotSupported as i32);
        assert_eq!(
            atom.recompression_result as i32,
            RecompressionResult::RecompressionSuccess as i32
        );

        ctx.zram_devices[0].checkpoint();
    }

    {
        // Zram maintenance again should fail due to idle marker.
        let mock = MockContext::new();
        mock.setup_zram_maintenance(&mut ctx.zram_devices[0]);
        // + 1000 seconds to avoid backoff duration failure
        mock.get_boot_time
            .expect()
            .return_const(INITIAL_TIME.checked_add(Duration::from_secs(3000)).unwrap());
        ctx.zram_devices[0].expect_set_idle().with(eq("all")).times(0);

        handle_zram_maintenance::<_, MockMeminfoApi, _>(
            &mut ctx,
            &mut atom,
            &writeback_params,
            &recompression_params,
        );

        assert_eq!(atom.writeback_result as i32, WritebackResult::WritebackNotSupported as i32);
        assert_eq!(
            atom.recompression_result as i32,
            RecompressionResult::RecompressionTryMarkIdleAgain as i32
        );

        ctx.zram_devices[0].checkpoint();
    }

    {
        let mock = MockContext::new();
        mock.setup_zram_maintenance(&mut ctx.zram_devices[0]);
        mock.get_boot_time
            .expect()
            .return_const(INITIAL_TIME.checked_add(Duration::from_secs(4000)).unwrap());
        // Refresh idle marker again.
        ctx.zram_devices[0].expect_set_idle().with(eq("all")).times(1).returning(|_| Ok(()));

        handle_zram_maintenance::<_, MockMeminfoApi, _>(
            &mut ctx,
            &mut atom,
            &writeback_params,
            &recompression_params,
        );

        assert_eq!(atom.writeback_result as i32, WritebackResult::WritebackNotSupported as i32);
        assert_eq!(
            atom.recompression_result as i32,
            RecompressionResult::RecompressionSuccess as i32
        );
    }
}

#[test]
fn handle_zram_maintenance_untracked_marker_refresh_regardless_of_writeback_failure() {
    let mut ctx = create_zram_context_with_untracked_marker();
    let mut atom = create_default_maintenance_atom();
    let writeback_params = Some(mmd::zram::writeback::Params {
        per_device_params: vec![mmd::zram::writeback::PerDeviceParams {
            huge_idle: true,
            idle: false,
            huge: false,
        }],
        backoff_duration: Duration::from_secs(1000),
        min_idle: Duration::from_secs(2000),
        max_idle: Duration::from_secs(2000),
        ..Default::default()
    });
    let recompression_params = vec![Some(mmd::zram::recompression::Params {
        backoff_duration: Duration::from_secs(1000),
        min_idle: Duration::from_secs(4000),
        max_idle: Duration::from_secs(4000),
        ..Default::default()
    })];

    {
        let mock = MockContext::new();
        mock.setup_default_meminfo();
        setup_default_mm_stat(&mut ctx.zram_devices[0]);
        setup_default_bd_stat(&mut ctx.zram_devices[0]);
        ctx.zram_devices[0].expect_write_writeback_limit().returning(|_| Ok(()));
        initialize_untracked_idle_marker(&mut ctx.idle_marker, &mock, &mut ctx.zram_devices[0]);

        mock.get_boot_time
            .expect()
            .return_const(INITIAL_TIME.checked_add(Duration::from_secs(4000)).unwrap());
        ctx.zram_devices[0].expect_read_writeback_limit().returning(|| Ok("100\n".to_string()));
        ctx.zram_devices[0].expect_writeback().returning(|_| Err(std::io::Error::other("error")));
        ctx.zram_devices[0].expect_recompress().returning(|_| Ok(()));
        // Refresh idle marker again even if zram writeback fails.
        ctx.zram_devices[0].expect_set_idle().with(eq("all")).times(1).returning(|_| Ok(()));
        handle_zram_maintenance::<_, MockMeminfoApi, _>(
            &mut ctx,
            &mut atom,
            &writeback_params,
            &recompression_params,
        );

        assert_eq!(atom.writeback_result as i32, WritebackResult::WritebackTriggerFail as i32);
        assert_eq!(
            atom.recompression_result as i32,
            RecompressionResult::RecompressionSuccess as i32
        );

        ctx.zram_devices[0].checkpoint();
    }

    {
        let mock = MockContext::new();
        mock.setup_default_meminfo();
        setup_default_mm_stat(&mut ctx.zram_devices[0]);
        setup_default_bd_stat(&mut ctx.zram_devices[0]);
        ctx.zram_devices[0].expect_write_writeback_limit().returning(|_| Ok(()));

        mock.get_boot_time
            .expect()
            .return_const(INITIAL_TIME.checked_add(Duration::from_secs(7000)).unwrap());
        ctx.zram_devices[0].expect_read_writeback_limit().returning(|| Ok("100\n".to_string()));
        ctx.zram_devices[0].expect_writeback().returning(|_| Err(std::io::Error::other("error")));
        // It does not refresh idle marker if zram recompression is waiting for idle duration to
        // pass even if zram writeback fails.
        ctx.zram_devices[0].expect_set_idle().with(eq("all")).times(0);
        handle_zram_maintenance::<_, MockMeminfoApi, _>(
            &mut ctx,
            &mut atom,
            &writeback_params,
            &recompression_params,
        );

        assert_eq!(atom.writeback_result as i32, WritebackResult::WritebackTriggerFail as i32);
        assert_eq!(
            atom.recompression_result as i32,
            RecompressionResult::RecompressionTryMarkIdleAgain as i32
        );
    }
}

#[test]
fn handle_zram_maintenance_untracked_marker_refresh_regardless_of_recompression_failure() {
    let mut ctx = create_zram_context_with_untracked_marker();
    let mut atom = create_default_maintenance_atom();
    let writeback_params = Some(mmd::zram::writeback::Params {
        per_device_params: vec![mmd::zram::writeback::PerDeviceParams {
            huge_idle: true,
            idle: false,
            huge: false,
        }],
        backoff_duration: Duration::from_secs(1000),
        min_idle: Duration::from_secs(4000),
        max_idle: Duration::from_secs(4000),
        ..Default::default()
    });
    let recompression_params = vec![Some(mmd::zram::recompression::Params {
        backoff_duration: Duration::from_secs(1000),
        min_idle: Duration::from_secs(2000),
        max_idle: Duration::from_secs(2000),
        ..Default::default()
    })];

    {
        let mock = MockContext::new();
        mock.setup_default_meminfo();
        setup_default_mm_stat(&mut ctx.zram_devices[0]);
        setup_default_bd_stat(&mut ctx.zram_devices[0]);
        ctx.zram_devices[0].expect_write_writeback_limit().returning(|_| Ok(()));
        initialize_untracked_idle_marker(&mut ctx.idle_marker, &mock, &mut ctx.zram_devices[0]);

        mock.get_boot_time
            .expect()
            .return_const(INITIAL_TIME.checked_add(Duration::from_secs(4000)).unwrap());
        ctx.zram_devices[0].expect_read_writeback_limit().returning(|| Ok("100\n".to_string()));
        ctx.zram_devices[0].expect_writeback().returning(|_| Ok(()));
        ctx.zram_devices[0].expect_recompress().returning(|_| Err(std::io::Error::other("error")));
        // Refresh idle marker again even if zram writeback fails.
        ctx.zram_devices[0].expect_set_idle().with(eq("all")).times(1).returning(|_| Ok(()));
        handle_zram_maintenance::<_, MockMeminfoApi, _>(
            &mut ctx,
            &mut atom,
            &writeback_params,
            &recompression_params,
        );

        assert_eq!(atom.writeback_result as i32, WritebackResult::WritebackSuccess as i32);
        assert_eq!(
            atom.recompression_result as i32,
            RecompressionResult::RecompressionTriggerFail as i32
        );

        ctx.zram_devices[0].checkpoint();
    }

    {
        let mock = MockContext::new();
        mock.setup_default_meminfo();
        setup_default_mm_stat(&mut ctx.zram_devices[0]);
        setup_default_bd_stat(&mut ctx.zram_devices[0]);
        ctx.zram_devices[0].expect_write_writeback_limit().returning(|_| Ok(()));

        mock.get_boot_time
            .expect()
            .return_const(INITIAL_TIME.checked_add(Duration::from_secs(7000)).unwrap());
        ctx.zram_devices[0].expect_read_writeback_limit().returning(|| Ok("100\n".to_string()));
        ctx.zram_devices[0].expect_recompress().returning(|_| Err(std::io::Error::other("error")));
        // It does not refresh idle marker if zram recompression is waiting for idle duration to
        // pass even if zram writeback fails.
        ctx.zram_devices[0].expect_set_idle().with(eq("all")).times(0);
        handle_zram_maintenance::<_, MockMeminfoApi, _>(
            &mut ctx,
            &mut atom,
            &writeback_params,
            &recompression_params,
        );

        assert_eq!(atom.writeback_result as i32, WritebackResult::WritebackTryMarkIdleAgain as i32);
        assert_eq!(
            atom.recompression_result as i32,
            RecompressionResult::RecompressionTriggerFail as i32
        );
    }
}

#[test]
fn handle_zram_maintenance_untracked_marker_skip_if_writeback_and_recompress_disabled() {
    let mut ctx = create_zram_context_with_untracked_marker();
    let mut atom = create_default_maintenance_atom();
    let writeback_params = None;
    let recompression_params = vec![None];

    {
        let mock = MockContext::new();
        initialize_untracked_idle_marker(&mut ctx.idle_marker, &mock, &mut ctx.zram_devices[0]);

        mock.get_boot_time
            .expect()
            .return_const(INITIAL_TIME.checked_add(Duration::from_secs(4000)).unwrap());
        // Skip refreshing idle marker.
        ctx.zram_devices[0].expect_set_idle().with(eq("all")).times(0);
        handle_zram_maintenance::<_, MockMeminfoApi, _>(
            &mut ctx,
            &mut atom,
            &writeback_params,
            &recompression_params,
        );

        assert_eq!(atom.writeback_result as i32, WritebackResult::WritebackNotSupported as i32);
        assert_eq!(
            atom.recompression_result as i32,
            RecompressionResult::RecompressionNotSupported as i32
        );
    }
}

#[test]
fn test_is_zram_maintenance_supported() {
    assert!(!MmdService::new(Arc::new(Mutex::new(ZramContext {
        zram_devices: vec![SysfsZramApiImpl::new(0)],
        zram_writeback: None,
        zram_recompression: None,
        suspend_history: Some(SuspendHistory::new()),
        idle_marker: ZramIdleMarker::<_, TimeApiImpl>::Tracked(
            TrackedIdleMarker::<SysfsZramApiImpl>::new()
        ),
        last_maintenance_at: Instant::now(),
    })))
    .isZramMaintenanceSupported()
    .unwrap());
    assert!(MmdService::new(Arc::new(Mutex::new(ZramContext {
        zram_devices: vec![SysfsZramApiImpl::new(0)],
        zram_writeback: Some(ZramWriteback::new(1024 * 1024, 1024 * 1024)),
        zram_recompression: None,
        suspend_history: Some(SuspendHistory::new()),
        idle_marker: ZramIdleMarker::<_, TimeApiImpl>::Tracked(
            TrackedIdleMarker::<SysfsZramApiImpl>::new()
        ),
        last_maintenance_at: Instant::now(),
    })))
    .isZramMaintenanceSupported()
    .unwrap());
    assert!(MmdService::new(Arc::new(Mutex::new(ZramContext {
        zram_devices: vec![SysfsZramApiImpl::new(0)],
        zram_writeback: None,
        zram_recompression: Some(ZramRecompression::new()),
        suspend_history: Some(SuspendHistory::new()),
        idle_marker: ZramIdleMarker::<_, TimeApiImpl>::Tracked(
            TrackedIdleMarker::<SysfsZramApiImpl>::new()
        ),
        last_maintenance_at: Instant::now(),
    })))
    .isZramMaintenanceSupported()
    .unwrap());
    assert!(MmdService::new(Arc::new(Mutex::new(ZramContext {
        zram_devices: vec![SysfsZramApiImpl::new(0)],
        zram_writeback: Some(ZramWriteback::new(1024 * 1024, 1024 * 1024)),
        zram_recompression: Some(ZramRecompression::new()),
        suspend_history: Some(SuspendHistory::new()),
        idle_marker: ZramIdleMarker::<_, TimeApiImpl>::Tracked(
            TrackedIdleMarker::<SysfsZramApiImpl>::new()
        ),
        last_maintenance_at: Instant::now(),
    })))
    .isZramMaintenanceSupported()
    .unwrap());
}
