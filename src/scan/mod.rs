//! Scanning front end: picks the fastest available method for a path.

#[cfg(windows)]
pub mod mft;
pub mod walk;

use crate::tree::{SortKey, Tree};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

#[derive(Default)]
pub struct Progress {
    pub files: AtomicU64,
    pub dirs: AtomicU64,
    pub bytes: AtomicU64,
    pub errors: AtomicU64,
    pub cancel: AtomicBool,
    /// MFT mode: records processed / total records.
    pub mft_done: AtomicU64,
    pub mft_total: AtomicU64,
    /// The directory walk has started: the shared tree now grows live.
    pub walking: AtomicBool,
}

impl Progress {
    pub fn cancelled(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Method {
    #[cfg_attr(not(windows), allow(dead_code))]
    Mft,
    Walk,
}

/// Result of a finished scan. The tree itself is in the `Mutex<Tree>` passed to [`scan`].
pub struct ScanOutput {
    pub method: Method,
    pub elapsed: Duration,
    pub errors: u64,
    /// Why the MFT reader was not used, if it was attempted.
    pub mft_fallback: Option<String>,
}

pub struct Options {
    pub allow_mft: bool,
    /// Unix: do not cross into other mounted file systems.
    pub one_file_system: bool,
}

impl Default for Options {
    fn default() -> Self {
        Options { allow_mft: true, one_file_system: true }
    }
}

/// Scans `path` into `tree`. In walk mode the tree is filled while the scan runs
/// (see [`Progress::walking`]); in MFT mode it is replaced once at the end.
pub fn scan(path: &Path, opts: &Options, progress: &Progress, tree: &Mutex<Tree>) -> Result<ScanOutput, String> {
    let start = Instant::now();
    let path = normalize(path)?;
    let network = crate::platform::is_network_path(&path);

    #[cfg_attr(not(windows), allow(unused_mut))]
    let mut mft_fallback = None;
    #[cfg(windows)]
    if opts.allow_mft && !network {
        match mft::scan(&path, progress) {
            Ok(mut t) => {
                t.aggregate();
                t.sort(SortKey::Size, true);
                *tree.lock().unwrap() = t;
                return Ok(ScanOutput {
                    method: Method::Mft,
                    elapsed: start.elapsed(),
                    errors: 0,
                    mft_fallback: None,
                });
            }
            Err(e) => mft_fallback = Some(e),
        }
    }
    if progress.cancelled() {
        return Err("cancelled".into());
    }
    progress.walking.store(true, Ordering::Relaxed);
    walk::scan(&path, opts, progress, tree, network)?;
    if progress.cancelled() {
        return Err("cancelled".into());
    }
    tree.lock().unwrap().sort(SortKey::Size, true);
    Ok(ScanOutput {
        method: Method::Walk,
        elapsed: start.elapsed(),
        errors: progress.errors.load(Ordering::Relaxed),
        mft_fallback,
    })
}

fn normalize(path: &Path) -> Result<PathBuf, String> {
    let s = path.to_string_lossy();
    if s.trim().is_empty() {
        return Err("no path given".into());
    }
    // "C:" alone means the current directory on that drive; users mean the root.
    #[cfg(windows)]
    if s.len() == 2 && s.ends_with(':') {
        return Ok(PathBuf::from(format!("{s}\\")));
    }
    let abs = std::path::absolute(path).map_err(|e| e.to_string())?;
    let meta = std::fs::metadata(&abs).map_err(|e| format!("{}: {e}", abs.display()))?;
    if !meta.is_dir() {
        return Err(format!("{} is not a directory", abs.display()));
    }
    Ok(abs)
}
