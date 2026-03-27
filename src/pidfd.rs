// Copyright 2026, The Android Open Source Project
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

//! This module defines pidfd related utility functions.

use std::fs;
use std::os::fd::AsRawFd;
use std::os::fd::OwnedFd;
use std::sync::OnceLock;

use nix::sys::stat::fstat;
use rustutils::android::system_properties;

static KERNEL_VERSION: OnceLock<(u32, u32)> = OnceLock::new();

// On GKI 6.12+ kernels, pidfds have unique inodes in pidfdfs
fn pidfd_equals_fstat(pidfd1: &OwnedFd, pidfd2: &OwnedFd) -> std::io::Result<bool> {
    Ok(fstat(pidfd1.as_raw_fd())?.st_ino == fstat(pidfd2.as_raw_fd())?.st_ino)
}

// On GKI 6.6 and earlier, pidfds share the same anon inode, so
// unfortunately there is no foolproof way to compare pidfds for
// equality. We can pull their pids out of procfs, but there is
// always a small chance that the pid gets recycled.
fn pidfd_likely_equals_procfs(pidfd1: &OwnedFd, pidfd2: &OwnedFd) -> std::io::Result<bool> {
    Ok(get_pid_from_fdinfo(pidfd1)? == get_pid_from_fdinfo(pidfd2)?)
}

fn get_pid_from_fdinfo(pidfd: &OwnedFd) -> std::io::Result<u32> {
    let path = format!("/proc/self/fdinfo/{}", pidfd.as_raw_fd());
    let content = fs::read_to_string(&path)?;

    for line in content.lines() {
        // The fdinfo file for a pidfd contains a line like: "Pid:\t12345"
        if line.starts_with("Pid:") {
            // Split by whitespace (handles both spaces and tabs)
            let parts: Vec<&str> = line.split_whitespace().collect();

            if parts.len() >= 2 {
                if let Ok(pid) = parts[1].parse::<u32>() {
                    return Ok(pid);
                }
            }
        }
    }

    Err(std::io::Error::new(
        std::io::ErrorKind::InvalidData,
        format!("Could not find or parse 'Pid:' in {}", path),
    ))
}

/// Returns whether two pidfs refer to the same process. On GKI pre-6.12
/// kernels, there is a remote chance of false positives due to pid recycling.
pub fn pidfds_likely_equals(pidfd1: &OwnedFd, pidfd2: &OwnedFd) -> std::io::Result<bool> {
    let kernel_version = *KERNEL_VERSION.get_or_init(|| {
        // If this fails for some bizarre reason, report (0, 0) to be
        // as compatible as possible.
        let version_parts = system_properties::read("ro.kernel.version")
            .unwrap_or(Some("".to_string()))
            .unwrap_or_default()
            .split(".")
            .map(|s| s.parse::<u32>())
            .collect::<Result<Vec<_>, _>>()
            .unwrap_or_default();
        if version_parts.len() == 2 {
            (version_parts[0], version_parts[1])
        } else {
            (0, 0)
        }
    });
    if kernel_version.0 >= 7 || kernel_version.0 == 6 && kernel_version.1 >= 12 {
        pidfd_equals_fstat(pidfd1, pidfd2)
    } else {
        pidfd_likely_equals_procfs(pidfd1, pidfd2)
    }
}
