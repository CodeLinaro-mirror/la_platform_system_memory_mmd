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

//! This module provides utilities to report Atoms for mmd managed resources.

use log::error;
use mmd::os::get_page_size;
use mmd::zram::recompression::Error as ZramRecompressionError;
use mmd::zram::setup::ZramActivationError;
use mmd::zram::stats::ZramBdStat;
use mmd::zram::stats::ZramIoStat;
use mmd::zram::stats::ZramMmStat;
use mmd::zram::writeback::Error as ZramWritebackError;
use mmd::zram::writeback::WritebackDetails;
use mmd::zram::writeback::WRITEBACK_PAGE_SIZE;
use mmd::zram::SysfsZramApi;
use mmd::zram::SysfsZramApiImpl;
use statslog_rust::zram_bd_stat_mmd::ZramBdStatMmd;
use statslog_rust::zram_io_stat_mmd::ZramIoStatMmd;
use statslog_rust::zram_maintenance_executed::RecompressionResult;
use statslog_rust::zram_maintenance_executed::WritebackResult;
use statslog_rust::zram_maintenance_executed::ZramMaintenanceExecuted;
use statslog_rust::zram_mm_stat_mmd::ZramMmStatMmd;
use statslog_rust::zram_setup_executed::CompAlgorithmSetupResult;
use statslog_rust::zram_setup_executed::RecompressionSetupResult;
use statslog_rust::zram_setup_executed::WritebackSetupResult;
use statslog_rust::zram_setup_executed::ZramSetupExecuted;
use statslog_rust::zram_setup_executed::ZramSetupResult;
use statspull_rust::StatsPullResult;

const KB: u64 = 1024;

/// Converts u64 number to i64
///
/// If the value is more than i64::MAX, i64::MAX is returned.
fn u64_to_i64(v: u64) -> i64 {
    // The try_into() conversion fails only if the value is more than i64::MAX.
    v.try_into().unwrap_or(i64::MAX)
}

/// Create the default ZramMaintenanceExecuted
pub fn create_default_maintenance_atom() -> ZramMaintenanceExecuted {
    ZramMaintenanceExecuted {
        writeback_result: WritebackResult::WritebackNotSupported,
        writeback_huge_idle_pages: 0,
        writeback_huge_pages: 0,
        writeback_idle_pages: 0,
        writeback_latency_millis: 0,
        writeback_limit_kb: 0,
        writeback_daily_limit_kb: 0,
        writeback_actual_limit_kb: 0,
        writeback_total_kb: 0,
        recompression_result: RecompressionResult::RecompressionNotSupported,
        recompress_latency_millis: 0,
        interval_from_previous_seconds: 0,
    }
}

/// Update [ZramMaintenanceExecuted] based on the result of zram writeback.
pub fn update_writeback_metrics(
    atom: &mut ZramMaintenanceExecuted,
    result: &Result<WritebackDetails, ZramWritebackError>,
) {
    atom.writeback_result = match result {
        Ok(_) => WritebackResult::WritebackSuccess,
        Err(ZramWritebackError::BackoffTime) => WritebackResult::WritebackBackoffTime,
        Err(ZramWritebackError::Limit) => WritebackResult::WritebackLimit,
        Err(ZramWritebackError::InvalidWritebackLimit) => WritebackResult::WritebackInvalidLimit,
        Err(ZramWritebackError::CalculateIdle(_)) => WritebackResult::WritebackCalculateIdleFail,
        Err(ZramWritebackError::MarkIdle(_)) => WritebackResult::WritebackMarkIdleFail,
        Err(ZramWritebackError::TryMarkIdleAgain) => WritebackResult::WritebackTryMarkIdleAgain,
        Err(ZramWritebackError::Writeback(_)) => WritebackResult::WritebackTriggerFail,
        Err(ZramWritebackError::WritebackLimit(_)) => {
            WritebackResult::WritebackAccessWritebackLimitFail
        }
        Err(ZramWritebackError::LoadStatsError(_)) => WritebackResult::WritebackLoadStatsFail,
        Err(ZramWritebackError::WritebackDailyLimitExceeded) => WritebackResult::WritebackSuccess,
        Err(ZramWritebackError::WritebackNoSpace) => WritebackResult::WritebackSuccess,
    };

    if let Ok(details) = result {
        let kb_per_wb_page = WRITEBACK_PAGE_SIZE / KB;
        atom.writeback_huge_idle_pages = u64_to_i64(details.huge_idle.written_pages_4k);
        atom.writeback_idle_pages = u64_to_i64(details.idle.written_pages_4k);
        atom.writeback_huge_pages = u64_to_i64(details.huge.written_pages_4k);
        if let Some(limit) = &details.limit {
            atom.writeback_limit_kb = u64_to_i64(limit.pages_4k.saturating_mul(kb_per_wb_page));
            atom.writeback_daily_limit_kb =
                u64_to_i64(limit.daily_pages_4k.saturating_mul(kb_per_wb_page));
            atom.writeback_actual_limit_kb =
                u64_to_i64(limit.actual_pages_4k.saturating_mul(kb_per_wb_page));
        }
        atom.writeback_total_kb = u64_to_i64(
            (details
                .huge_idle
                .written_pages_4k
                .saturating_add(details.idle.written_pages_4k)
                .saturating_add(details.huge.written_pages_4k))
            .saturating_mul(kb_per_wb_page),
        );
    }
}

/// Update [ZramMaintenanceExecuted] based on the result of zram recompression.
pub fn update_recompress_metrics(
    atom: &mut ZramMaintenanceExecuted,
    result: &Result<(), ZramRecompressionError>,
) {
    atom.recompression_result = match result {
        Ok(_) => RecompressionResult::RecompressionSuccess,
        Err(ZramRecompressionError::BackoffTime) => RecompressionResult::RecompressionBackoffTime,
        Err(ZramRecompressionError::CalculateIdle(_)) => {
            RecompressionResult::RecompressionCalculateIdleFail
        }
        Err(ZramRecompressionError::MarkIdle(_)) => RecompressionResult::RecompressionMarkIdleFail,
        Err(ZramRecompressionError::TryMarkIdleAgain) => {
            RecompressionResult::RecompressionTryMarkIdleAgain
        }
        Err(ZramRecompressionError::Recompress(_)) => RecompressionResult::RecompressionTriggerFail,
    };
}

/// Reports ZramMmStatMmd atom.
pub fn report_zram_mm_stat(zram: &[SysfsZramApiImpl]) -> StatsPullResult {
    let atoms = match zram.iter().map(generate_zram_mm_stat_atom).collect() {
        Ok(atoms) => atoms,
        Err(e) => {
            error!("failed to load mm stat atom: {e:?}");
            vec![]
        }
    };
    atoms.into_iter().reduce(add_zram_mm_stat_atoms).map_or(vec![], |a| vec![Box::new(a)])
}

fn add_zram_mm_stat_atoms(a: ZramMmStatMmd, b: ZramMmStatMmd) -> ZramMmStatMmd {
    ZramMmStatMmd {
        orig_data_kb: a.orig_data_kb + b.orig_data_kb,
        compr_data_kb: a.compr_data_kb + b.compr_data_kb,
        mem_used_total_kb: a.mem_used_total_kb + b.mem_used_total_kb,
        mem_limit_kb: a.mem_limit_kb + b.mem_limit_kb,
        mem_used_max_kb: a.mem_used_max_kb + b.mem_used_max_kb,
        same_pages_kb: a.same_pages_kb + b.same_pages_kb,
        pages_compacted_kb: a.pages_compacted_kb + b.pages_compacted_kb,
        huge_pages_kb: a.huge_pages_kb + b.huge_pages_kb,
        huge_pages_since_kb: a.huge_pages_since_kb + b.huge_pages_since_kb,
        huge_pages_removed_since_kb: a.huge_pages_removed_since_kb + b.huge_pages_removed_since_kb,
    }
}

fn generate_zram_mm_stat_atom<Z: SysfsZramApi>(
    zram: &Z,
) -> Result<ZramMmStatMmd, mmd::zram::stats::Error> {
    let stat = ZramMmStat::load(zram)?;
    let kb_per_page = get_page_size() / KB;
    let huge_pages_kb = stat.huge_pages.unwrap_or(0).saturating_mul(kb_per_page);
    let huge_pages_since_kb = stat.huge_pages_since.unwrap_or(0).saturating_mul(kb_per_page);
    let huge_pages_removed_since_kb = huge_pages_since_kb.saturating_sub(huge_pages_kb);
    Ok(ZramMmStatMmd {
        orig_data_kb: u64_to_i64(stat.orig_data_size / KB),
        compr_data_kb: u64_to_i64(stat.compr_data_size / KB),
        mem_used_total_kb: u64_to_i64(stat.mem_used_total / KB),
        mem_limit_kb: (stat.mem_limit / (KB as u32)).into(),
        mem_used_max_kb: stat.mem_used_max / (KB as i64),
        same_pages_kb: u64_to_i64(stat.same_pages.saturating_mul(kb_per_page)),
        pages_compacted_kb: (stat.pages_compacted as i64).saturating_mul(kb_per_page as i64),
        huge_pages_kb: u64_to_i64(huge_pages_kb),
        huge_pages_since_kb: u64_to_i64(huge_pages_since_kb),
        huge_pages_removed_since_kb: u64_to_i64(huge_pages_removed_since_kb),
    })
}

/// Reports ZramBdStatMmd atom.
pub fn report_zram_bd_stat(zram: &[SysfsZramApiImpl]) -> StatsPullResult {
    let atoms = match zram.iter().map(generate_zram_bd_stat_atom).collect() {
        Ok(atoms) => atoms,
        Err(e) => {
            error!("failed to load bd stat atom: {e:?}");
            vec![]
        }
    };
    atoms.into_iter().reduce(add_zram_bd_stat_atoms).map_or(vec![], |a| vec![Box::new(a)])
}

fn add_zram_bd_stat_atoms(a: ZramBdStatMmd, b: ZramBdStatMmd) -> ZramBdStatMmd {
    ZramBdStatMmd {
        bd_count_kb: a.bd_count_kb + b.bd_count_kb,
        bd_reads_kb: a.bd_reads_kb + b.bd_reads_kb,
        bd_writes_kb: a.bd_writes_kb + b.bd_writes_kb,
    }
}

fn generate_zram_bd_stat_atom<Z: SysfsZramApi>(
    zram: &Z,
) -> Result<ZramBdStatMmd, mmd::zram::stats::Error> {
    let stat = ZramBdStat::load(zram)?;
    let kb_per_wb_page = WRITEBACK_PAGE_SIZE / KB;
    Ok(ZramBdStatMmd {
        bd_count_kb: u64_to_i64(stat.bd_count_pages_4k.saturating_mul(kb_per_wb_page)),
        bd_reads_kb: u64_to_i64(stat.bd_reads_pages_4k.saturating_mul(kb_per_wb_page)),
        bd_writes_kb: u64_to_i64(stat.bd_writes_pages_4k.saturating_mul(kb_per_wb_page)),
    })
}

/// Reports ZramIoStatMmd atom.
pub fn report_zram_io_stat(zram: &[SysfsZramApiImpl]) -> StatsPullResult {
    let atoms = match zram.iter().map(generate_zram_io_stat_atom).collect() {
        Ok(atoms) => atoms,
        Err(e) => {
            error!("failed to load io stat atom: {e:?}");
            vec![]
        }
    };
    atoms.into_iter().reduce(add_zram_io_stat_atoms).map_or(vec![], |a| vec![Box::new(a)])
}

fn add_zram_io_stat_atoms(a: ZramIoStatMmd, b: ZramIoStatMmd) -> ZramIoStatMmd {
    ZramIoStatMmd {
        failed_reads: a.failed_reads + b.failed_reads,
        failed_writes: a.failed_writes + b.failed_writes,
        invalid_io: a.invalid_io + b.invalid_io,
        notify_free: a.notify_free + b.notify_free,
    }
}

fn generate_zram_io_stat_atom<Z: SysfsZramApi>(
    zram: &Z,
) -> Result<ZramIoStatMmd, mmd::zram::stats::Error> {
    let stat = ZramIoStat::load(zram)?;
    Ok(ZramIoStatMmd {
        failed_reads: u64_to_i64(stat.failed_reads),
        failed_writes: u64_to_i64(stat.failed_writes),
        invalid_io: u64_to_i64(stat.invalid_io),
        notify_free: u64_to_i64(stat.notify_free),
    })
}

/// Update [ZramSetupExecuted] based on the result of zram activation.
pub fn update_zram_setup_metrics(
    atom: &mut ZramSetupExecuted,
    result: &Result<(), ZramActivationError>,
) {
    atom.zram_setup_result = match result {
        Ok(_) => ZramSetupResult::ZramSetupSuccess,
        Err(ZramActivationError::UpdateZramDiskSize(_)) => {
            ZramSetupResult::ZramSetupUpdateDiskSizeFail
        }
        Err(ZramActivationError::SwapOn(_)) => ZramSetupResult::ZramSetupSwapOnFail,
        Err(ZramActivationError::ExecuteMkSwap(_)) | Err(ZramActivationError::MkSwap(_)) => {
            ZramSetupResult::ZramSetupMkSwapFail
        }
    };
}

/// Create the default ZramSetupExecuted atom.
pub fn create_default_setup_atom() -> ZramSetupExecuted {
    ZramSetupExecuted {
        zram_setup_result: ZramSetupResult::ZramSetupUnspecified,
        comp_algorithm_setup_result: CompAlgorithmSetupResult::CompAlgorithmSetupUnspecified,
        writeback_setup_result: WritebackSetupResult::WritebackSetupUnspecified,
        recompression_setup_result: RecompressionSetupResult::RecompressionSetupUnspecified,
        zram_size_mb: 0,
        writeback_size_mb: 0,
    }
}

#[cfg(test)]
mod tests {
    use mmd::zram::writeback::WritebackLimitDetails;
    use mmd::zram::writeback::WritebackModeDetails;
    use mmd::zram::MockSysfsZramApi;
    use mmd::zram::ZRAM_API_MTX;

    use super::*;

    #[test]
    fn test_update_writeback_metrics_success() {
        let mut atom = create_default_maintenance_atom();

        update_writeback_metrics(
            &mut atom,
            &Ok(WritebackDetails {
                huge_idle: WritebackModeDetails { written_pages_4k: 1 },
                idle: WritebackModeDetails { written_pages_4k: 12345 },
                huge: WritebackModeDetails { written_pages_4k: u64::MAX },
                limit: Some(WritebackLimitDetails {
                    pages_4k: 1,
                    daily_pages_4k: 6789,
                    actual_pages_4k: u64::MAX,
                }),
            }),
        );

        assert_eq!(atom.writeback_result as i32, WritebackResult::WritebackSuccess as i32);
        assert_eq!(atom.writeback_huge_idle_pages, 1);
        assert_eq!(atom.writeback_idle_pages, 12345);
        assert_eq!(atom.writeback_huge_pages, i64::MAX);
        let kb_per_wb_page = WRITEBACK_PAGE_SIZE as i64 / 1024;
        assert_eq!(atom.writeback_limit_kb, kb_per_wb_page);
        assert_eq!(atom.writeback_daily_limit_kb, 6789 * kb_per_wb_page);
        assert_eq!(atom.writeback_actual_limit_kb, i64::MAX);
        assert_eq!(atom.writeback_total_kb, i64::MAX);
    }

    #[test]
    fn test_update_writeback_metrics_writeback_total_kb() {
        let mut atom = create_default_maintenance_atom();

        update_writeback_metrics(
            &mut atom,
            &Ok(WritebackDetails {
                huge_idle: WritebackModeDetails { written_pages_4k: 10 },
                idle: WritebackModeDetails { written_pages_4k: 200 },
                huge: WritebackModeDetails { written_pages_4k: 3000 },
                ..Default::default()
            }),
        );

        let kb_per_wb_page = WRITEBACK_PAGE_SIZE as i64 / 1024;
        assert_eq!(atom.writeback_total_kb, 3210 * kb_per_wb_page);
    }

    #[test]
    fn test_update_writeback_metrics_on_failure() {
        let mut atom = create_default_maintenance_atom();
        update_writeback_metrics(&mut atom, &Err(ZramWritebackError::BackoffTime));
        assert_eq!(atom.writeback_result as i32, WritebackResult::WritebackBackoffTime as i32);
    }

    #[test]
    fn test_update_recompress_metrics_success() {
        let mut atom = create_default_maintenance_atom();
        update_recompress_metrics(&mut atom, &Ok(()));
        assert_eq!(
            atom.recompression_result as i32,
            RecompressionResult::RecompressionSuccess as i32
        );
    }

    #[test]
    fn test_update_recompress_metrics_on_failure() {
        let mut atom = create_default_maintenance_atom();
        update_recompress_metrics(&mut atom, &Err(ZramRecompressionError::BackoffTime));
        assert_eq!(
            atom.recompression_result as i32,
            RecompressionResult::RecompressionBackoffTime as i32
        );
    }

    #[test]
    fn test_generate_zram_mm_stat_atom() {
        let _m = ZRAM_API_MTX.lock();
        let mut mock = MockSysfsZramApi::new();
        mock.expect_read_mm_stat().returning(move || {
            Ok(format!("123456 {} 1023 1024 1235 1 {} 12345 23456", u64::MAX, u32::MAX))
        });

        let result = generate_zram_mm_stat_atom(&mock);

        assert!(result.is_ok());
        let kb_per_page = get_page_size() as i64 / 1024;
        let atom = result.unwrap();
        assert_eq!(atom.orig_data_kb, 120);
        assert_eq!(atom.compr_data_kb, (u64::MAX / KB) as i64);
        assert_eq!(atom.mem_used_total_kb, 0);
        assert_eq!(atom.mem_limit_kb, 1);
        assert_eq!(atom.mem_used_max_kb, 1);
        assert_eq!(atom.same_pages_kb, kb_per_page);
        assert_eq!(atom.pages_compacted_kb, u32::MAX as i64 * kb_per_page);
        assert_eq!(atom.huge_pages_kb, 12345 * kb_per_page);
        assert_eq!(atom.huge_pages_since_kb, 23456 * kb_per_page);
        assert_eq!(atom.huge_pages_removed_since_kb, 11111 * kb_per_page);
    }

    #[test]
    fn test_generate_zram_mm_stat_atom_without_huge_pages() {
        let _m = ZRAM_API_MTX.lock();
        let mut mock = MockSysfsZramApi::new();
        mock.expect_read_mm_stat().returning(|| Ok("12345 2 3 4 5 6 7".to_string()));

        let result = generate_zram_mm_stat_atom(&mock);

        assert!(result.is_ok());
        let kb_per_page = get_page_size() as i64 / 1024;
        let atom = result.unwrap();
        assert_eq!(atom.orig_data_kb, 12);
        assert_eq!(atom.pages_compacted_kb, 7 * kb_per_page);
        assert_eq!(atom.huge_pages_kb, 0);
        assert_eq!(atom.huge_pages_since_kb, 0);
        assert_eq!(atom.huge_pages_removed_since_kb, 0);
    }

    #[test]
    fn test_generate_zram_bd_stat_atom() {
        let _m = ZRAM_API_MTX.lock();
        let mut mock = MockSysfsZramApi::new();
        mock.expect_read_bd_stat().returning(move || Ok(format!("1 12345 {}", u64::MAX)));

        let result = generate_zram_bd_stat_atom(&mock);

        assert!(result.is_ok());
        let kb_per_wb_page = WRITEBACK_PAGE_SIZE as i64 / 1024;
        let atom = result.unwrap();
        assert_eq!(atom.bd_count_kb, kb_per_wb_page);
        assert_eq!(atom.bd_reads_kb, 12345 * kb_per_wb_page);
        assert_eq!(atom.bd_writes_kb, i64::MAX);
    }
}
