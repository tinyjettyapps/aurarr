//! Filesystem facts: staging/trash locations that cannot be renamed or hard-linked into a
//! library, and files with other hard links.
use std::path::{Path, PathBuf};

/// Number of hard links to a file. None where the platform does not report it.
pub fn link_count(path: &Path) -> Option<u64> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        std::fs::metadata(path).ok().map(|m| m.nlink())
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        None
    }
}

/// Logs a warning when replacing files would need full copies: `dir` is on another filesystem
/// than `library`, or on Linux on another mount point of the same filesystem (Docker bind mounts
/// of one disk still fail rename and link across mounts).
pub fn warn_if_other_device(library: &Path, dir: &Path) {
    if let Some(reason) = mismatch(library, dir) {
        tracing::warn!(
            library = %library.display(),
            dir = %dir.display(),
            "{reason} than the library: files will be copied instead of renamed or hard-linked; \
             put staging_dir/trash_dir under the same mount as the library"
        );
    }
}

fn mismatch(library: &Path, dir: &Path) -> Option<&'static str> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let dev = |p: &Path| std::fs::metadata(p).map(|m| m.dev()).ok();
        if let (Some(a), Some(b)) = (dev(library), dev(dir))
            && a != b
        {
            return Some("on another filesystem");
        }
    }
    #[cfg(target_os = "linux")]
    if let (Ok(info), Ok(a), Ok(b)) =
        (std::fs::read_to_string("/proc/self/mountinfo"), library.canonicalize(), dir.canonicalize())
        && mount_point(&info, &a) != mount_point(&info, &b)
    {
        return Some("on another mount point");
    }
    let _ = (library, dir);
    None
}

/// The longest mount point in a mountinfo table that contains `path`.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn mount_point(mountinfo: &str, path: &Path) -> Option<PathBuf> {
    mountinfo
        .lines()
        .filter_map(|l| l.split(' ').nth(4))
        .map(unescape)
        .filter(|m| path.starts_with(m))
        .max_by_key(|m| m.as_os_str().len())
}

/// Decodes mountinfo octal escapes such as `\040` for a space.
fn unescape(s: &str) -> PathBuf {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        let octal = b.get(i + 1..i + 4).and_then(|d| std::str::from_utf8(d).ok()).and_then(|d| u8::from_str_radix(d, 8).ok());
        match (b[i], octal) {
            (b'\\', Some(c)) => {
                out.push(c);
                i += 4;
            }
            (c, _) => {
                out.push(c);
                i += 1;
            }
        }
    }
    PathBuf::from(String::from_utf8_lossy(&out).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn counts_hard_links() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.mkv");
        std::fs::write(&a, b"x").unwrap();
        assert_eq!(link_count(&a), Some(1));
        std::fs::hard_link(&a, dir.path().join("b.mkv")).unwrap();
        assert_eq!(link_count(&a), Some(2));
    }

    const INFO: &str = "\
22 1 8:1 / / rw - ext4 /dev/sda1 rw
40 22 8:17 /srv/data /data rw - ext4 /dev/sdb1 rw
41 22 8:17 /srv/app /config rw - ext4 /dev/sdb1 rw
42 22 8:17 /srv/my\\040media /my\\040media rw - ext4 /dev/sdb1 rw
";

    #[test]
    fn bind_mounts_of_one_disk_are_different_mount_points() {
        let mp = |p: &str| mount_point(INFO, Path::new(p));
        assert_eq!(mp("/data/media/movies/a.mkv"), Some(PathBuf::from("/data")));
        assert_eq!(mp("/data/.staging"), Some(PathBuf::from("/data")));
        assert_eq!(mp("/config/data/staging"), Some(PathBuf::from("/config")));
        assert_eq!(mp("/my media/tv"), Some(PathBuf::from("/my media")));
        assert_eq!(mp("/database"), Some(PathBuf::from("/")), "prefix match is per path component");
    }
}
