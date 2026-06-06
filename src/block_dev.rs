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

//! This module defines block device utilities used for mmd.

use std::fs;
use std::path::Path;

use rustutils::android::rootdev;

/// Error from block device operations.
#[derive(Debug, thiserror::Error)]
pub enum BlockDeviceError {
    /// Failed to perform an IO operation on some block device file
    #[error("failed to perform IOs on a block device file: {0}")]
    DeviceFileIo(#[from] std::io::Error),
    /// Failed to parse device queue depth
    #[error("failed to parse device queue depth: {0}")]
    ParseDeviceQueueDepth(#[from] std::num::ParseIntError),
    /// Failed to determine rootdev
    #[error("failed to determine rootdev: {0}")]
    Rootdev(#[from] rootdev::Error),
}

type Result<T> = std::result::Result<T, BlockDeviceError>;

/// Clear device IO scheduler by setting the scheduler to none.
///
/// Only works for Kernels version v4.1 and after. Kernels before v4.1 only support 'noop'.
/// However, Android does not need to support kernels lower than v4.1 because v6.1 is the minimum
/// version on Android 15.
pub fn clear_block_device_scheduler(device_name: &str) -> std::io::Result<()> {
    fs::write(format!("/sys/block/{device_name}/queue/scheduler"), "none")
}

/// Configure block device `nr_requests` to be the same as the queue depth of the block device backing `file_path`.
pub fn configure_block_device_queue_depth<P: AsRef<Path>>(
    device_name: &str,
    file_path: P,
) -> Result<()> {
    configure_block_device_queue_depth_with_sysfs(device_name, file_path.as_ref(), "/sys")
}

// Using `&str` type instead of `&Path` for `sysfs_path` to make it easier for formatting block
// device paths. It should be fince since this is a private method introduced for testability only.
fn configure_block_device_queue_depth_with_sysfs(
    device_name: &str,
    file_path: &Path,
    sysfs_path: &str,
) -> Result<()> {
    let file_backing_device = rootdev::find_backing_block_device(file_path, sysfs_path, true)?;

    let backing_device_queue_depth =
        fs::read_to_string(format!("{sysfs_path}/class/block/{file_backing_device}/mq/0/nr_tags"))?;
    let backing_device_queue_depth = backing_device_queue_depth.trim().parse::<u64>()?;

    configure_block_device_queue_depth_from_value_with_sysfs(
        device_name,
        backing_device_queue_depth,
        sysfs_path,
    )
}

/// Configures the given device's queue depth.
pub fn configure_block_device_queue_depth_from_value(
    device_name: &str,
    backing_device_queue_depth: u64,
) -> Result<()> {
    configure_block_device_queue_depth_from_value_with_sysfs(
        device_name,
        backing_device_queue_depth,
        "/sys",
    )
}

fn configure_block_device_queue_depth_from_value_with_sysfs(
    device_name: &str,
    backing_device_queue_depth: u64,
    sysfs_path: &str,
) -> Result<()> {
    let nr_tags =
        fs::read_to_string(format!("{sysfs_path}/class/block/{device_name}/mq/0/nr_tags"))?;
    let nr_tags = nr_tags.trim().parse::<u64>()?;
    // Loop devices by default don't use an I/O scheduler, so we can't set a
    // queue depth greater than the size of their driver queue. The size of that
    // queue is a module param for the loop driver, so it can't be changed now.
    if nr_tags <= backing_device_queue_depth {
        return Ok(());
    }
    Ok(fs::write(
        format!("{sysfs_path}/class/block/{device_name}/queue/nr_requests"),
        backing_device_queue_depth.to_string(),
    )?)
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::symlink;
    use std::os::unix::fs::MetadataExt;

    use tempfile::tempdir;
    use tempfile::TempDir;

    use super::*;

    enum FakeFs<'a> {
        Symlink(&'a str, &'a str),
        File(&'a str, &'a str),
        Dir(&'a str),
        BackingDevice(&'a Path, &'a str),
    }

    impl FakeFs<'_> {
        fn build(entries: &[Self]) -> TempDir {
            let tempdir = tempdir().unwrap();
            let root = tempdir.path();
            for entry in entries {
                match entry {
                    Self::Symlink(link, original) => {
                        let link = root.join(link.trim_start_matches("/"));
                        let original = root.join(original.trim_start_matches("/"));
                        fs::create_dir_all(link.parent().unwrap()).unwrap();
                        symlink(original, link).unwrap();
                    }
                    Self::File(path, content) => {
                        let path = root.join(path.trim_start_matches("/"));
                        fs::create_dir_all(path.parent().unwrap()).unwrap();
                        fs::write(path, content).unwrap();
                    }
                    Self::Dir(path) => {
                        fs::create_dir_all(root.join(path.trim_start_matches("/"))).unwrap();
                    }
                    Self::BackingDevice(file_path, device_path) => {
                        let device_path = root.join(device_path.trim_start_matches("/"));
                        let devnum = fs::metadata(file_path).unwrap().dev() as libc::dev_t;
                        // TODO: b/388993276 - Use nix::sys::stat::major|minor once they are configured to be built for Android.
                        let (major, minor) = (libc::major(devnum), libc::minor(devnum));
                        let link = root.join(format!("sys/dev/block/{major}:{minor}"));
                        fs::create_dir_all(link.parent().unwrap()).unwrap();
                        symlink(device_path, link).unwrap();
                    }
                }
            }
            tempdir
        }
    }

    #[test]
    fn configure_block_device_queue_depth() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let fake_fs = FakeFs::build(&[
            FakeFs::File("/sys/devices/platform/block/vda/mq/0/nr_tags", "31"),
            FakeFs::File("/sys/devices/virtual/block/loop97/queue/nr_requests", "128"),
            FakeFs::File("/sys/devices/virtual/block/loop97/mq/0/nr_tags", "128"),
            FakeFs::Symlink("/sys/class/block/vda", "/sys/devices/platform/block/vda"),
            FakeFs::Symlink("/sys/class/block/loop97", "/sys/devices/virtual/block/loop97"),
            FakeFs::BackingDevice(file.path(), "/sys/devices/platform/block/vda/"),
        ]);

        configure_block_device_queue_depth_with_sysfs(
            "loop97",
            file.path(),
            fake_fs.path().join("sys").to_str().unwrap(),
        )
        .unwrap();

        assert_eq!(
            fs::read_to_string(fake_fs.path().join("sys/class/block/loop97/queue/nr_requests"))
                .unwrap(),
            "31"
        );
    }

    #[test]
    fn configure_block_device_queue_depth_error() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let fake_fs = FakeFs::build(&[
            FakeFs::Dir("/sys/devices/platform/block/vda/"),
            FakeFs::File("/sys/devices/virtual/block/loop97/queue/nr_requests", "128"),
            FakeFs::Symlink("/sys/class/block/vda", "/sys/devices/platform/block/vda"),
            FakeFs::Symlink("/sys/class/block/loop97", "/sys/devices/virtual/block/loop97"),
            FakeFs::BackingDevice(file.path(), "/sys/devices/platform/block/vda/"),
        ]);

        assert!(matches!(
            configure_block_device_queue_depth_with_sysfs(
                "loop97",
                file.path(),
                fake_fs.path().join("sys").to_str().unwrap()
            ),
            Err(BlockDeviceError::DeviceFileIo(_))
        ));
    }
}
