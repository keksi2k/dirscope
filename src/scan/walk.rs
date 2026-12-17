//! Portable parallel directory walk.
//!
//! Each directory is read on a rayon worker; subdirectories are fanned out with
//! work stealing. Every finished directory is sent as one message to a collector
//! thread, which appends it to the shared tree and adds its totals to all of its
//! ancestors. The tree is therefore complete and aggregated at every moment, so
//! the GUI can show it while the scan is still running.

use super::{Options, Progress};
use crate::tree::{NO_PARENT, Node, Tree};
use rayon::prelude::*;
use std::path::Path;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};

/// How many messages the collector applies per lock of the tree.
const BATCH: usize = 4096;

/// One finished directory.
struct DirMsg {
    /// Token of this directory (0 is the root).
    token: u32,
    files: Vec<(Box<str>, u64)>,
    /// Subdirectories that will be scanned; they get tokens `first_token..`.
    subdirs: Vec<Box<str>>,
    first_token: u32,
    /// Subdirectories that are listed but not entered (junctions, mount points).
    leaves: Vec<Box<str>>,
    error: bool,
}

/// State shared by all workers of one scan.
struct Shared<'a> {
    progress: &'a Progress,
    tx: Sender<DirMsg>,
    next_token: AtomicU32,
}

impl Shared<'_> {
    /// Records progress and hands one directory to the collector.
    /// Returns the token of its first subdirectory.
    fn send(
        &self,
        token: u32,
        files: Vec<(Box<str>, u64)>,
        subdirs: Vec<Box<str>>,
        leaves: Vec<Box<str>>,
        error: bool,
    ) -> u32 {
        let p = self.progress;
        p.files.fetch_add(files.len() as u64, Ordering::Relaxed);
        p.bytes.fetch_add(files.iter().map(|f| f.1).sum(), Ordering::Relaxed);
        p.dirs.fetch_add(1, Ordering::Relaxed);
        if error {
            p.errors.fetch_add(1, Ordering::Relaxed);
        }
        let first_token =
            if subdirs.is_empty() { 0 } else { self.next_token.fetch_add(subdirs.len() as u32, Ordering::Relaxed) };
        // The collector only stops once every sender is gone, so this cannot fail.
        let _ = self.tx.send(DirMsg { token, files, subdirs, first_token, leaves, error });
        first_token
    }
}

/// Scans `path` into `tree`, which is replaced by a fresh tree first.
/// `network` raises the default thread count, since remote scans wait on latency, not CPU.
pub fn scan(path: &Path, opts: &Options, progress: &Progress, tree: &Mutex<Tree>, network: bool) -> Result<(), String> {
    let default_threads = if network {
        32
    } else {
        std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4).clamp(4, 8)
    };
    let threads = std::env::var("DIRSCOPE_THREADS").ok().and_then(|v| v.parse().ok()).unwrap_or(default_threads);
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(threads)
        .stack_size(16 << 20)
        .thread_name(|i| format!("scan-{i}"))
        .build()
        .map_err(|e| e.to_string())?;

    *tree.lock().unwrap() = Tree::new(path.to_path_buf());
    let (tx, rx) = channel();
    let shared = Shared { progress, tx, next_token: AtomicU32::new(1) };
    std::thread::scope(|s| {
        let collector = s.spawn(|| collect(rx, tree));
        // `shared` (and with it the last sender) is dropped when the walk returns,
        // which lets the collector finish.
        let result = pool.install(move || imp::scan_root(path, opts, shared));
        collector.join().map_err(|_| "collector thread panicked".to_string())?;
        result
    })
}

fn collect(rx: Receiver<DirMsg>, tree: &Mutex<Tree>) {
    // Token -> node index. A directory's message always arrives after its parent's,
    // because the parent sends before its children are scanned.
    let mut map: Vec<u32> = vec![0];
    while let Ok(first) = rx.recv() {
        let mut t = tree.lock().unwrap();
        apply(&mut t, &mut map, first);
        for msg in rx.try_iter().take(BATCH) {
            apply(&mut t, &mut map, msg);
        }
    }
}

fn apply(t: &mut Tree, map: &mut Vec<u32>, m: DirMsg) {
    let idx = map[m.token as usize];
    let bytes: u64 = m.files.iter().map(|f| f.1).sum();
    let files = m.files.len() as u64;
    let dirs = (m.subdirs.len() + m.leaves.len()) as u64;

    t.nodes[idx as usize].error |= m.error;
    for (name, size) in m.files {
        t.push(Node::file(name, idx, size));
    }
    for name in m.leaves {
        t.push(Node::dir(name, idx));
    }
    let end = m.first_token as usize + m.subdirs.len();
    if map.len() < end {
        map.resize(end, NO_PARENT);
    }
    for (i, name) in m.subdirs.into_iter().enumerate() {
        map[m.first_token as usize + i] = t.push(Node::dir(name, idx));
    }

    let mut p = idx;
    while p != NO_PARENT {
        let n = &mut t.nodes[p as usize];
        n.size += bytes;
        n.files += files;
        n.dirs += dirs;
        p = n.parent;
    }
}

#[cfg(windows)]
mod imp {
    use super::*;
    use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
    use windows_sys::Win32::Storage::FileSystem::{
        FIND_FIRST_EX_LARGE_FETCH, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT,
        FindClose, FindExInfoBasic, FindExSearchNameMatch, FindFirstFileExW, FindNextFileW,
        WIN32_FIND_DATAW,
    };

    pub fn scan_root(path: &Path, _opts: &Options, shared: Shared) -> Result<(), String> {
        let s = path.to_string_lossy();
        // Extended-length prefix lifts the 260 character MAX_PATH limit.
        let prefixed = if s.starts_with(r"\\?\") {
            s.to_string()
        } else if let Some(unc) = s.strip_prefix(r"\\") {
            format!(r"\\?\UNC\{unc}")
        } else {
            format!(r"\\?\{s}")
        };
        let mut wide: Vec<u16> = prefixed.encode_utf16().collect();
        while wide.len() > 1 && wide.last() == Some(&(b'\\' as u16)) {
            wide.pop();
        }
        scan_dir(&shared, wide, 0);
        Ok(())
    }

    fn scan_dir(shared: &Shared, path: Vec<u16>, token: u32) {
        if shared.progress.cancelled() {
            return;
        }
        let mut pattern = path.clone();
        pattern.extend_from_slice(&[b'\\' as u16, b'*' as u16, 0]);

        let mut files = Vec::new();
        let mut subdirs: Vec<Box<str>> = Vec::new();
        let mut leaves = Vec::new();
        let mut error = false;
        unsafe {
            let mut data: WIN32_FIND_DATAW = std::mem::zeroed();
            let h = FindFirstFileExW(
                pattern.as_ptr(),
                FindExInfoBasic,
                &mut data as *mut _ as *mut _,
                FindExSearchNameMatch,
                std::ptr::null(),
                FIND_FIRST_EX_LARGE_FETCH,
            );
            if h == INVALID_HANDLE_VALUE {
                error = true;
            } else {
                loop {
                    let len = data.cFileName.iter().position(|&c| c == 0).unwrap_or(data.cFileName.len());
                    let fname = &data.cFileName[..len];
                    let is_dot = fname == [b'.' as u16] || fname == [b'.' as u16, b'.' as u16];
                    if !is_dot {
                        let name: Box<str> = String::from_utf16_lossy(fname).into();
                        let attrs = data.dwFileAttributes;
                        if attrs & FILE_ATTRIBUTE_DIRECTORY != 0 {
                            if attrs & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
                                // Junction / directory symlink: list it, but do not follow.
                                leaves.push(name);
                            } else {
                                subdirs.push(name);
                            }
                        } else {
                            let size = ((data.nFileSizeHigh as u64) << 32) | data.nFileSizeLow as u64;
                            files.push((name, size));
                        }
                    }
                    if FindNextFileW(h, &mut data) == 0 {
                        break;
                    }
                }
                FindClose(h);
            }
        }

        let child_paths: Vec<Vec<u16>> = subdirs
            .iter()
            .map(|name| {
                let mut p = Vec::with_capacity(path.len() + 1 + name.len());
                p.extend_from_slice(&path);
                p.push(b'\\' as u16);
                p.extend(name.encode_utf16());
                p
            })
            .collect();
        drop(path);
        let first = shared.send(token, files, subdirs, leaves, error);
        child_paths
            .into_par_iter()
            .enumerate()
            .for_each(|(i, p)| scan_dir(shared, p, first + i as u32));
    }
}

#[cfg(unix)]
mod imp {
    use super::*;
    use std::collections::HashSet;
    use std::os::unix::fs::MetadataExt;
    use std::path::PathBuf;

    struct Ctx<'a> {
        shared: Shared<'a>,
        /// Device of the root, when staying on one file system.
        dev: Option<u64>,
        /// (dev, inode) of files with several hard links, so each is counted once.
        seen_links: Mutex<HashSet<(u64, u64)>>,
    }

    pub fn scan_root(path: &Path, opts: &Options, shared: Shared) -> Result<(), String> {
        let meta = std::fs::metadata(path).map_err(|e| e.to_string())?;
        let ctx = Ctx { shared, dev: opts.one_file_system.then(|| meta.dev()), seen_links: Mutex::new(HashSet::new()) };
        scan_dir(&ctx, path.to_path_buf(), 0);
        Ok(())
    }

    fn scan_dir(ctx: &Ctx, path: PathBuf, token: u32) {
        if ctx.shared.progress.cancelled() {
            return;
        }
        let mut files = Vec::new();
        let mut subdirs: Vec<Box<str>> = Vec::new();
        let mut leaves = Vec::new();
        let mut error = false;
        match std::fs::read_dir(&path) {
            Err(_) => error = true,
            Ok(rd) => {
                for entry in rd {
                    let Ok(entry) = entry else {
                        error = true;
                        continue;
                    };
                    let name: Box<str> = entry.file_name().to_string_lossy().into();
                    let Ok(ft) = entry.file_type() else {
                        error = true;
                        continue;
                    };
                    if ft.is_dir() {
                        if let Some(dev) = ctx.dev {
                            match entry.metadata() {
                                Ok(m) if m.dev() != dev => {
                                    // Mount point of another file system: list, don't enter.
                                    leaves.push(name);
                                    continue;
                                }
                                Ok(_) => {}
                                Err(_) => {
                                    error = true;
                                    continue;
                                }
                            }
                        }
                        subdirs.push(name);
                    } else {
                        let size = match entry.metadata() {
                            Ok(m) => {
                                if m.nlink() > 1 && !ft.is_symlink() {
                                    let first = ctx.seen_links.lock().unwrap().insert((m.dev(), m.ino()));
                                    if !first {
                                        continue;
                                    }
                                }
                                m.len()
                            }
                            Err(_) => 0,
                        };
                        files.push((name, size));
                    }
                }
            }
        }

        let child_paths: Vec<PathBuf> = subdirs.iter().map(|name| path.join(&**name)).collect();
        let first = ctx.shared.send(token, files, subdirs, leaves, error);
        child_paths
            .into_par_iter()
            .enumerate()
            .for_each(|(i, p)| scan_dir(ctx, p, first + i as u32));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The collector's running totals must match a full bottom-up aggregation.
    #[test]
    fn live_totals_match_aggregate() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let tree = Mutex::new(Tree::new(root.clone()));
        scan(&root, &Options::default(), &Progress::default(), &tree, false).unwrap();
        let mut t = tree.into_inner().unwrap();
        let live: Vec<(u64, u64, u64)> = t.nodes.iter().map(|n| (n.size, n.files, n.dirs)).collect();
        for n in t.nodes.iter_mut().filter(|n| n.is_dir) {
            (n.size, n.files, n.dirs) = (0, 0, 0);
        }
        t.aggregate();
        let fresh: Vec<(u64, u64, u64)> = t.nodes.iter().map(|n| (n.size, n.files, n.dirs)).collect();
        assert_eq!(live, fresh);
        assert!(t.nodes[0].files >= 9, "expected the source files to be found");
        assert!(t.nodes.iter().enumerate().skip(1).all(|(i, n)| (n.parent as usize) < i));
    }
}
