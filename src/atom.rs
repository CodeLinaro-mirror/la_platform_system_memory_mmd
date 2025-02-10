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

use mmd::os::get_page_size;
use mmd::zram::recompression::Error as ZramRecompressionError;
use mmd::zram::writeback::Error as ZramWritebackError;
use mmd::zram::writeback::WritebackDetails;
use statslog_rust::zram_maintenance_executed::RecompressionResult;
use statslog_rust::zram_maintenance_executed::WritebackResult;
use statslog_rust::zram_maintenance_executed::ZramMaintenanceExecuted;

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
        Err(ZramWritebackError::Writeback(_)) => WritebackResult::WritebackTriggerFail,
        Err(ZramWritebackError::WritebackLimit(_)) => {
            WritebackResult::WritebackAccessWritebackLimitFail
        }
    };

    if let Ok(details) = result {
        let kb_per_page = get_page_size() / KB;
        atom.writeback_huge_idle_pages = u64_to_i64(details.huge_idle.written_pages);
        atom.writeback_idle_pages = u64_to_i64(details.idle.written_pages);
        atom.writeback_huge_pages = u64_to_i64(details.huge.written_pages);
        atom.writeback_limit_kb = u64_to_i64(details.limit_pages.saturating_mul(kb_per_page));
        atom.writeback_daily_limit_kb =
            u64_to_i64(details.daily_limit_pages.saturating_mul(kb_per_page));
        atom.writeback_actual_limit_kb =
            u64_to_i64(details.actual_limit_pages.saturating_mul(kb_per_page));
        atom.writeback_total_kb = u64_to_i64(
            (details
                .huge_idle
                .written_pages
                .saturating_add(details.idle.written_pages)
                .saturating_add(details.huge.written_pages))
            .saturating_mul(kb_per_page),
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
        Err(ZramRecompressionError::Recompress(_)) => RecompressionResult::RecompressionTriggerFail,
    };
}

#[cfg(test)]
mod tests {
    use mmd::zram::writeback::WritebackModeDetails;

    use super::*;

    #[test]
    fn test_update_writeback_metrics_success() {
        let mut atom = create_default_maintenance_atom();

        update_writeback_metrics(
            &mut atom,
            &Ok(WritebackDetails {
                huge_idle: WritebackModeDetails { written_pages: 1 },
                idle: WritebackModeDetails { written_pages: 12345 },
                huge: WritebackModeDetails { written_pages: u64::MAX },
                limit_pages: 1,
                daily_limit_pages: 6789,
                actual_limit_pages: u64::MAX,
            }),
        );

        assert!(matches!(atom.writeback_result, WritebackResult::WritebackSuccess));
        assert_eq!(atom.writeback_huge_idle_pages, 1);
        assert_eq!(atom.writeback_idle_pages, 12345);
        assert_eq!(atom.writeback_huge_pages, i64::MAX);
        let kb_per_page = get_page_size() as i64 / 1024;
        assert_eq!(atom.writeback_limit_kb, kb_per_page);
        assert_eq!(atom.writeback_daily_limit_kb, 6789 * kb_per_page);
        assert_eq!(atom.writeback_actual_limit_kb, i64::MAX);
        assert_eq!(atom.writeback_total_kb, i64::MAX);
    }

    #[test]
    fn test_update_writeback_metrics_writeback_total_kb() {
        let mut atom = create_default_maintenance_atom();

        update_writeback_metrics(
            &mut atom,
            &Ok(WritebackDetails {
                huge_idle: WritebackModeDetails { written_pages: 10 },
                idle: WritebackModeDetails { written_pages: 200 },
                huge: WritebackModeDetails { written_pages: 3000 },
                ..Default::default()
            }),
        );

        let kb_per_page = get_page_size() as i64 / 1024;
        assert_eq!(atom.writeback_total_kb, 3210 * kb_per_page);
    }

    #[test]
    fn test_update_writeback_metrics_on_failure() {
        let mut atom = create_default_maintenance_atom();
        update_writeback_metrics(&mut atom, &Err(ZramWritebackError::BackoffTime));
        assert!(matches!(atom.writeback_result, WritebackResult::WritebackBackoffTime));
    }

    #[test]
    fn test_update_recompress_metrics_success() {
        let mut atom = create_default_maintenance_atom();
        update_recompress_metrics(&mut atom, &Ok(()));
        assert!(matches!(atom.recompression_result, RecompressionResult::RecompressionSuccess));
    }

    #[test]
    fn test_update_recompress_metrics_on_failure() {
        let mut atom = create_default_maintenance_atom();
        update_recompress_metrics(&mut atom, &Err(ZramRecompressionError::BackoffTime));
        assert!(matches!(atom.recompression_result, RecompressionResult::RecompressionBackoffTime));
    }
}
