//! Crash-safe replacement of a library file with a verified output.
//!
//! Order: link the original into trash, move the output next to the target as a hidden temp
//! file and fsync it, re-check the source, then atomically rename over the target. Every step
//! can be re-run after a crash.
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

use super::db::Fingerprint;

/// Ends every temp file next to library files, so the arrs never take one for media.
pub const TMP_SUFFIX: &str = ".aurarr-tmp";

#[derive(Debug, Clone)]
pub struct SwapPaths {
    pub source: PathBuf,
    pub final_path: PathBuf,
    pub tmp: PathBuf,
    pub trash_dir: PathBuf,
    pub trash_file: PathBuf,
}

impl SwapPaths {
    /// `claim` (job id and lease) must be unique per claim: it names the trash folder, so stale
    /// trash from an old database is never reused, and the temp file, so jobs for same-stem
    /// siblings (`X.mp4`, `X.avi`) never share one.
    pub fn new(source: &Path, ext: &str, trash_root: &Path, claim: &str) -> Self {
        let dir = source.parent().unwrap_or(Path::new("."));
        let trash_dir = trash_root.join(claim);
        Self {
            source: source.to_path_buf(),
            final_path: final_path(source, ext),
            tmp: dir.join(format!(".{claim}.{ext}{TMP_SUFFIX}")),
            trash_file: trash_dir.join(source.file_name().unwrap_or_default()),
            trash_dir,
        }
    }

    pub fn path_changed(&self) -> bool {
        self.final_path != self.source
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum SwapOutcome {
    Swapped,
    SourceChanged,
}

/// Where the output ends up. Keeps the source name when only the extension's case differs,
/// so case-insensitive filesystems never see two names for one file.
pub fn final_path(source: &Path, ext: &str) -> PathBuf {
    let same = source.extension().is_some_and(|e| e.to_string_lossy().eq_ignore_ascii_case(ext));
    match same {
        true => source.to_path_buf(),
        false => source.with_extension(ext),
    }
}

/// Copies to a sibling temp name, fsyncs, then renames, so `to` never exists half-written.
fn durable_copy(from: &Path, to: &Path) -> Result<()> {
    let mut partial = to.as_os_str().to_owned();
    partial.push(".partial");
    let partial = PathBuf::from(partial);
    fs::copy(from, &partial).with_context(|| format!("copying {} to {}", from.display(), partial.display()))?;
    fs::File::open(&partial)?.sync_all()?;
    fs::rename(&partial, to).with_context(|| format!("renaming into {}", to.display()))?;
    Ok(())
}

/// Renames, or copies durably then deletes the source when crossing filesystems.
fn move_file(from: &Path, to: &Path) -> Result<()> {
    match fs::rename(from, to) {
        Ok(()) => fs::File::open(to)?.sync_all()?,
        Err(e) if e.kind() == io::ErrorKind::CrossesDevices => {
            durable_copy(from, to)?;
            fs::remove_file(from).with_context(|| format!("removing {}", from.display()))?;
        }
        Err(e) => return Err(e).with_context(|| format!("moving {} to {}", from.display(), to.display())),
    }
    Ok(())
}

/// Hard-links (or copies) the original into trash. Skipped if already there.
fn keep_original(p: &SwapPaths) -> Result<()> {
    fs::create_dir_all(&p.trash_dir).with_context(|| format!("creating {}", p.trash_dir.display()))?;
    if p.trash_file.exists() {
        return Ok(());
    }
    if fs::hard_link(&p.source, &p.trash_file).is_err() {
        durable_copy(&p.source, &p.trash_file).context("keeping the original")?;
    }
    sync_dir(&p.trash_dir);
    Ok(())
}

/// Gives the new file the original's permissions and, where allowed, its owner.
/// Best effort: some filesystems (FAT, some SMB mounts) reject permission changes.
fn copy_ownership(from: &Path, to: &Path) {
    let Ok(meta) = fs::metadata(from) else { return };
    if let Err(e) = fs::set_permissions(to, meta.permissions()) {
        tracing::warn!(path = %to.display(), "copying permissions: {e}");
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let _ = std::os::unix::fs::chown(to, Some(meta.uid()), Some(meta.gid()));
    }
}

fn sync_dir(dir: &Path) {
    #[cfg(unix)]
    if let Ok(d) = fs::File::open(dir) {
        let _ = d.sync_all();
    }
    #[cfg(not(unix))]
    let _ = dir;
}

/// Replaces `p.source` with `output`. `expected` is the source fingerprint the job was planned on.
pub fn swap(p: &SwapPaths, output: &Path, expected: Fingerprint) -> Result<SwapOutcome> {
    if p.path_changed() && p.final_path.exists() {
        bail!("{} already exists; refusing to overwrite", p.final_path.display());
    }
    keep_original(p)?;
    if output != p.tmp {
        move_file(output, &p.tmp)?;
    }
    copy_ownership(&p.source, &p.tmp);
    if Fingerprint::of(&p.source).ok() != Some(expected) {
        discard(p, &p.tmp);
        return Ok(SwapOutcome::SourceChanged);
    }
    fs::rename(&p.tmp, &p.final_path).with_context(|| format!("renaming into {}", p.final_path.display()))?;
    // The new file is in place: from here on the swap has happened, whatever else fails.
    remove_replaced(p);
    if let Some(dir) = p.final_path.parent() {
        sync_dir(dir);
    }
    Ok(SwapOutcome::Swapped)
}

/// Removes the old file after an extension-changing swap. A failure is logged, not returned:
/// the original is safe in trash and the new file is already in place.
pub fn remove_replaced(p: &SwapPaths) {
    if !(p.path_changed() && p.final_path.exists() && p.source.exists()) {
        return;
    }
    if let Err(e) = fs::remove_file(&p.source) {
        tracing::warn!(path = %p.source.display(), "removing the replaced file failed; delete it by hand: {e}");
    }
}

/// True when the output was already renamed into place (used to resume after a crash).
/// `original` is the source fingerprint the job was planned on.
pub fn already_swapped(p: &SwapPaths, original: Fingerprint) -> bool {
    match p.path_changed() {
        true => p.final_path.exists(),
        false => Fingerprint::of(&p.final_path).is_ok_and(|fp| fp != original),
    }
}

/// Removes an unswapped output and the hidden temp file.
pub fn remove_output(p: &SwapPaths, output: &Path) {
    let _ = fs::remove_file(output);
    let _ = fs::remove_file(&p.tmp);
}

/// Removes an unswapped output, the hidden temp file and the trash copy.
/// Only call while the original is still in place (before the final rename).
pub fn discard(p: &SwapPaths, output: &Path) {
    remove_output(p, output);
    if !(p.path_changed() && p.final_path.exists()) {
        let _ = fs::remove_dir_all(&p.trash_dir);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn swaps_and_keeps_original() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("Movie.mkv");
        let out = dir.path().join("staged.mp4");
        fs::write(&src, b"original").unwrap();
        fs::write(&out, b"new").unwrap();
        let p = SwapPaths::new(&src, "mp4", &dir.path().join("trash"), "7");
        let fp = Fingerprint::of(&src).unwrap();
        assert_eq!(swap(&p, &out, fp).unwrap(), SwapOutcome::Swapped);
        assert_eq!(fs::read(dir.path().join("Movie.mp4")).unwrap(), b"new");
        assert!(!src.exists() && !out.exists() && !p.tmp.exists());
        assert_eq!(fs::read(dir.path().join("trash/7/Movie.mkv")).unwrap(), b"original");
    }

    #[test]
    fn aborts_when_source_changed() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("Movie.mkv");
        let out = dir.path().join("staged.mkv");
        fs::write(&src, b"original").unwrap();
        fs::write(&out, b"new").unwrap();
        let p = SwapPaths::new(&src, "mkv", &dir.path().join("trash"), "1");
        let stale = Fingerprint { size: 1, mtime: 0 };
        assert_eq!(swap(&p, &out, stale).unwrap(), SwapOutcome::SourceChanged);
        assert_eq!(fs::read(&src).unwrap(), b"original");
        assert!(!p.tmp.exists() && !p.trash_dir.exists());
    }

    #[test]
    fn same_stem_jobs_get_distinct_temp_files() {
        let trash = Path::new("/t");
        let a = SwapPaths::new(Path::new("/m/X.mp4"), "mkv", trash, "1-aa");
        let b = SwapPaths::new(Path::new("/m/X.avi"), "mkv", trash, "2-bb");
        assert_eq!(a.final_path, b.final_path);
        assert_ne!(a.tmp, b.tmp);
        assert!(a.tmp.to_string_lossy().ends_with(TMP_SUFFIX));
    }

    #[test]
    fn detects_completed_swap_for_recovery() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("Movie.mkv");
        fs::write(&src, b"original").unwrap();
        let fp = Fingerprint::of(&src).unwrap();
        let p = SwapPaths::new(&src, "mkv", &dir.path().join("trash"), "3");
        assert!(!already_swapped(&p, fp), "original still in place");
        fs::write(&src, b"replaced output").unwrap();
        assert!(already_swapped(&p, fp));
    }

    #[test]
    fn keeps_name_when_only_extension_case_differs() {
        assert_eq!(final_path(Path::new("/m/A.MKV"), "mkv"), Path::new("/m/A.MKV"));
        assert_eq!(final_path(Path::new("/m/A.avi"), "mkv"), Path::new("/m/A.mkv"));
    }
}
