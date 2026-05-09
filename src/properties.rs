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

//! This module defines system properties used for mmd.
//!
//! System properties "mmd.<flag_name>" are defined per OEM.
//!
//! Server configrations "persist.device_config.mmd_native.<flag_name>" overrides the corresponding
//! system properties for in-field experiment on a small population.

use std::str::FromStr;
use std::time::Duration;

use flags_rust::GetServerConfigurableFlag;
use log::error;
use log::warn;
use rustutils::android::system_properties;

const SERVER_CONFIG_NAMESPACE: &str = "mmd_native";

fn generate_property_name(flag_name: &str) -> String {
    format!("mmd.{flag_name}")
}

/// Returns whether mmd manages zram or not.
///
/// If this is false, zram is managed by other system (e.g. swapon_all) or zram
/// is disabled on the device.
///
/// Mmd checks mmd.zram.enabled without the overlay of DeviceConfig because we
/// don't plan any experiments toggling zram enabled/disabled. Taking
/// DeviceConfig into account rather makes the logic to switch zram management
/// system complex.
pub fn is_zram_enabled() -> bool {
    match mmdproperties::mmdproperties::mmd_zram_enabled() {
        Ok(v) => v.unwrap_or(false),
        Err(e) => {
            error!("failed to load mmd.zram.enabled: {e:?}");
            false
        }
    }
}

macro_rules! define_flag_enum {
    (
        $(#[$enum_attr:meta])*
        pub enum $enum_name:ident {
            Output = $out_type:ty;
            DefaultType = $default_type:ty;
            Raw = $raw_type:ty;
            Map = $mapper:expr_2021;
            PropClass = $style:ident;
            variants {
                $(
                    $(#[$variant_attr:meta])*
                    $variant:ident => $flag_str:literal
                ),* $(,)?
            }
        }
    ) => {
        $(#[$enum_attr])*
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        pub enum $enum_name {
            $(
                $(#[$variant_attr])*
                $variant,
            )*
        }

        impl $enum_name {
            /// Returns the string flag name associated with the enum variant.
            pub fn flag_name(&self) -> &'static str {
                match self {
                    $(
                        Self::$variant => $flag_str,
                    )*
                }
            }

            define_flag_enum!(@impl_get $style, $out_type, $default_type, $raw_type, $mapper);
        }
    };
    (@impl_get SingleValue, $out_type:ty, $default_type: ty, $raw_type:ty, $mapper:expr_2021) => {
        /// Gets the value of the property using the implied `read` function.
        pub fn get(&self, default: $default_type) -> $out_type {
            if let Some(v) = read::<$raw_type>(self.flag_name(), None) {
                let mapper = $mapper;
                mapper(v)
            } else {
                default.into()
            }
        }
    };
    (@impl_get PerDevice, $out_type:ty, $default_type: ty, $raw_type:ty, $mapper:expr_2021) => {
        /// Gets the value of the property using the implied `read` function.
        pub fn get(&self, idx: u64, default: $default_type) -> $out_type {
            if let Some(v) = read::<$raw_type>(self.flag_name(), Some(idx)) {
                let mapper = $mapper;
                mapper(v)
            } else {
                default.into()
            }
        }
    };
}

define_flag_enum! {
    /// bool system properties for mmd.
    pub enum BoolProp {
        Output = bool;
        DefaultType = bool;
        Raw = bool;
        Map = std::convert::identity;
        PropClass = SingleValue;
        variants {
            /// Whether zram writeback should be enabled.
            ZramWritebackEnabled => "zram.writeback.enabled",
            /// Whether zram writeback limit should be enabled.
            ZramWritebackLimitEnabled => "zram.writeback.limit.enabled",
            /// Whether to use the mmd.zram.writeback.nr_tags to initialize the
            /// writeback device's queue depth.
            ZramWritebackUseNrTagsProp => "zram.writeback.use_nr_tags_prop",
            /// Whether zram idle page age calculation considers suspend
            /// duration as idle.
            ZramIdlePageSuspendIsIdle => "zram.idle_page.suspend_is_idle",
        }
    }
}

define_flag_enum! {
    /// bool system properties for mmd.
    pub enum PerDeviceBoolProp {
        Output = bool;
        DefaultType = bool;
        Raw = bool;
        Map = std::convert::identity;
        PropClass = PerDevice;
        variants {
            /// Whether zram huge idle page writeback should be enabled.
            ZramWritebackHugeIdleEnabled => "zram.writeback.huge_idle.enabled",
            /// Whether zram idle page writeback should be enabled.
            ZramWritebackIdleEnabled => "zram.writeback.idle.enabled",
            /// Whether zram huge page writeback should be enabled.
            ZramWritebackHugeEnabled => "zram.writeback.huge.enabled",
            /// Whether zram recompression should be enabled.
            ZramRecompressionEnabled => "zram.recompression.enabled",
            /// Whether zram recompression of huge idle pages should be enabled.
            ZramRecompressionHugeIdleEnabled => "zram.recompression.huge_idle.enabled",
            /// Whether zram recompression of idle pages should be enabled.
            ZramRecompressionIdleEnabled => "zram.recompression.idle.enabled",
            /// Whether zram recompression of huge pages should be enabled.
            ZramRecompressionHugeEnabled => "zram.recompression.huge.enabled",
        }
    }
}

define_flag_enum! {
    /// u64 system properties for mmd.
    pub enum U64Prop {
        Output = u64;
        DefaultType = u64;
        Raw = u64;
        Map = std::convert::identity;
        PropClass = SingleValue;
        variants {
            /// Number of zram devices to initialize.
            ZramNumDevices =>"zram.num_devices",
            /// Minimum bytes to write back in 1 round.
            ZramWritebackMinBytes => "zram.writeback.min_bytes",
            /// Maximum bytes to write back in 1 round.
            ZramWritebackMaxBytes => "zram.writeback.max_bytes",
            /// Maximum bytes to write back in 1 day.
            ZramWritebackMaxBytesPerDay => "zram.writeback.max_bytes_per_day",
            /// Minimum free disk space in MiB required to set up the
            /// writeback device.
            ZramWritebackMinFreeSpaceMib => "zram.writeback.min_free_space_mib",
            /// The vendor configured nr_tags of the block device backing
            /// zram writeback.
            ZramWritebackNrTags => "zram.writeback.nr_tags",
        }
    }
}

define_flag_enum! {
    /// u64 system properties for mmd.
    pub enum PerDeviceU64Prop {
        Output = u64;
        DefaultType = u64;
        Raw = u64;
        Map = std::convert::identity;
        PropClass = PerDevice;
        variants {
            /// Priority value to pass to swapon.
            ZramDevicePriority => "zram.device_priority",
            /// Minimum size in bytes of a compresed page in zram to be
            /// eligible for recompression.
            ZramRecompressionThresholdBytes => "zram.recompression.threshold_bytes",
        }
    }
}

define_flag_enum! {
    /// Duration system properties for mmd in seconds.
    pub enum SecondsProp {
        Output = Duration;
        DefaultType = Duration;
        Raw = u64;
        Map = Duration::from_secs;
        PropClass = SingleValue;
        variants {
            /// Minimum interval between writeback attempts.
            ZramWritebackBackoff => "zram.writeback.backoff_seconds",
            /// Minimum seconds to use for calculating idle page age for
            /// writeback based on memory utilization.
            ZramWritebackMinIdle => "zram.writeback.min_idle_seconds",
            /// Maximum seconds to use for calculating idle page age for
            /// writeback based on memory utilization.
            ZramWritebackMaxIdle => "zram.writeback.max_idle_seconds",
            /// Minimum interval between recompression attempts.
            ZramRecompressionBackoff => "zram.recompression.backoff_seconds",
            /// Minimum seconds to use for calculating idle page age for
            /// recompression based on memory utilization.
            ZramRecompressionMinIdle => "zram.recompression.min_idle_seconds",
            /// Maximum seconds to use for calculating idle page age for
            /// recompression based on memory utilization.
            ZramRecompressionMaxIdle => "zram.recompression.max_idle_seconds",
        }
    }
}

define_flag_enum! {
    /// String system properties for mmd.
    pub enum PerDeviceStringProp {
        Output = String;
        DefaultType = &str;
        Raw = String;
        Map = std::convert::identity;
        PropClass = PerDevice;
        variants {
            /// Zram device size in bytes, or a percentage of device memory.
            ZramSize => "zram.size",
            /// Zram compression algorithm to use.
            ZramCompAlgorithm => "zram.comp_algorithm",
            /// The size of the writeback device in bytes or as a percentage of
            /// the data partition.
            ZramWritebackDeviceSize => "zram.writeback.device_size",
            /// Zram recompression algorithm to use.
            ZramRecompressionAlgorithm => "zram.recompression.algorithm",
            /// The name of the partition to use for the writeback device.
            ZramWritebackPartitionName => "zram.writeback.partition_name",
        }
    }
}

fn parse_property_string<T: FromStr>(flag: &str, val: &str, idx: Option<u64>) -> Option<T> {
    let vals: Vec<&str> = val.split(',').collect();
    if vals.len() == 1 {
        return vals[0].parse().ok();
    }
    if idx.is_none() && vals.len() != 1 {
        warn!("Multiple values specified for single value {flag}, defaulting to first value");
    }
    let mut idx = idx.unwrap_or(0) as usize;
    if idx >= vals.len() {
        warn!("Insufficient number of values for {flag}, defaulting to first value");
        idx = 0;
    }
    vals[idx].parse().ok()
}

fn read<T: FromStr>(flag_name: &str, idx: Option<u64>) -> Option<T> {
    let value = GetServerConfigurableFlag(SERVER_CONFIG_NAMESPACE, flag_name, "");
    if !value.is_empty() {
        if let Some(v) = parse_property_string(flag_name, &value, idx) {
            return Some(v);
        }
        error!("failed to parse server config flag: {flag_name}={value}");
    }

    // fallback if server flag is not set or broken.
    let property_name = generate_property_name(flag_name);
    match system_properties::read(&property_name) {
        Ok(Some(v)) => match parse_property_string(flag_name, &v, idx) {
            Some(v) => {
                return Some(v);
            }
            _ => {
                error!("failed to parse system property: {property_name}={v}");
            }
        },
        Ok(None) => {}
        Err(e) => {
            error!("failed to read system property: {property_name} {e:?}");
        }
    }

    None
}

#[cfg(test)]
mod tests {
    use super::*;

    // We don't know what device these tests will run on, so we can't say what the
    // properties will be. Just check they don't crash.

    #[test]
    fn bool_prop() {
        BoolProp::ZramWritebackEnabled.get(true);
    }

    #[test]
    fn u64_prop() {
        U64Prop::ZramWritebackMinBytes.get(12345);
    }

    #[test]
    fn seconds_prop() {
        SecondsProp::ZramWritebackBackoff.get(Duration::from_secs(12345));
    }

    #[test]
    fn string_prop() {
        PerDeviceStringProp::ZramSize.get(0, "1%");
    }
}
