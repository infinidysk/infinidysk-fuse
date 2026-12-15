//! Linux mount table checks shared by the direct and helper unmount tests.

use std::os::unix::ffi::OsStrExt;
use std::path::Path;

/// Escapes a path the way Linux `fs/seq_file.c` (`seq_path` / `mangle_path`) formats mountpoint
/// fields in `/proc/self/mountinfo`.
pub(super) fn escape_mountinfo_path(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len());
    for &b in bytes {
        match b {
            b' ' => out.extend_from_slice(b"\\040"),
            b'\t' => out.extend_from_slice(b"\\011"),
            b'\n' => out.extend_from_slice(b"\\012"),
            b'\\' => out.extend_from_slice(b"\\134"),
            other => out.push(other),
        }
    }
    out
}

pub(super) fn mountinfo_contains(mountinfo: &[u8], canonical_path: &Path) -> bool {
    let expected = escape_mountinfo_path(canonical_path.as_os_str().as_bytes());
    mountinfo
        .split(|&b| b == b'\n')
        .any(|line| line.split(|&b| b == b' ').nth(4) == Some(expected.as_slice()))
}

pub(super) fn try_is_mounted(canonical_path: &Path) -> std::io::Result<bool> {
    let mountinfo = std::fs::read("/proc/self/mountinfo")?;
    Ok(mountinfo_contains(&mountinfo, canonical_path))
}

pub(super) fn is_mounted(canonical_path: &Path) -> bool {
    try_is_mounted(canonical_path).expect("read /proc/self/mountinfo")
}
