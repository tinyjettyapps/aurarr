//! Free space on the filesystem holding a path.
use std::path::Path;

/// Bytes an unprivileged process can still write. None where the platform or path cannot tell.
#[cfg(unix)]
pub fn available_space(path: &Path) -> Option<u64> {
    use std::os::unix::ffi::OsStrExt;
    let c_path = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
    // SAFETY: statvfs only writes into the zeroed struct we own and reads the NUL-terminated path.
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::statvfs(c_path.as_ptr(), &mut st) };
    // The field types differ by platform (u32 on macOS, u64 on Linux).
    #[allow(clippy::useless_conversion)]
    (rc == 0).then(|| u64::from(st.f_bavail).saturating_mul(u64::from(st.f_frsize)))
}

#[cfg(not(unix))]
pub fn available_space(_path: &Path) -> Option<u64> {
    None
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    #[test]
    fn reports_space_for_existing_paths_only() {
        let dir = tempfile::tempdir().unwrap();
        assert!(super::available_space(dir.path()).is_some_and(|b| b > 0));
        assert_eq!(super::available_space(&dir.path().join("missing")), None);
    }
}
