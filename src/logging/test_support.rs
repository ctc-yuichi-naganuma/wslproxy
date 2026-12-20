use std::path::{Path, PathBuf};

use crate::logging::RotationPolicy;

#[cfg(unix)]
pub(super) fn try_symlink_file(target: &Path, link: &Path) -> bool {
    std::os::unix::fs::symlink(target, link).is_ok()
}
#[cfg(windows)]
pub(super) fn try_symlink_file(target: &Path, link: &Path) -> bool {
    std::os::windows::fs::symlink_file(target, link).is_ok()
}
#[cfg(not(any(unix, windows)))]
pub(super) fn try_symlink_file(_t: &Path, _l: &Path) -> bool {
    false
}

pub(super) fn rot_policy(max_bytes: u64, max_files: usize) -> RotationPolicy {
    RotationPolicy::size(max_bytes, max_files).unwrap()
}

/// 各テスト専用の空ディレクトリ (rotated sibling 探索のため独立させる)。
pub(super) fn rot_dir(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("wnp-rot-{tag}-{:?}", std::thread::current().id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}
