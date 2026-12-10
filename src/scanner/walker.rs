//! Parallel, work-stealing directory walker.
//!
//! Every directory is one task on a shared rayon pool: a worker lists the
//! directory, sizes its files and spawns one task per subdirectory, so idle
//! workers steal whole subtrees and all cores (and the drive's command queue)
//! stay busy regardless of how lopsided the tree is.
//!
//! Syscall budget per entry is kept minimal (Linux shown; Windows gets
//! type and size straight from the directory listing):
//! - the entry type comes from `getdents` (`d_type`), no stat needed;
//! - regular files get one `statx`, issued relative to the already-open
//!   directory fd (`DirEntry::metadata`), so the kernel never re-resolves the
//!   full path;
//! - directories get the same fd-relative `statx`, for the same-filesystem
//!   check (`st_dev`, like `du -x`). Mount tables can't replace it: btrfs
//!   subvolumes (snapshots!) change `st_dev` without being mounted;
//! - symlinks, sockets, fifos and devices are never stat'ed.

use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex, OnceLock};

use super::tree::{Children, DirNode};
use crate::platform;
use super::ScanEvent;

/// Shared pool for every walk (scans, rescans, target sizing).
fn pool() -> &'static rayon::ThreadPool {
    static POOL: OnceLock<rayon::ThreadPool> = OnceLock::new();
    POOL.get_or_init(|| {
        rayon::ThreadPoolBuilder::new()
            .num_threads(thread_count())
            .thread_name(|i| format!("silt-walk-{i}"))
            .build()
            .expect("failed to build scanner thread pool")
    })
}

/// Requested pool size (config `scan.threads`; `SILT_SCAN_THREADS`
/// overrides); 0 = auto. Must be set before the first walk.
static THREADS: AtomicU64 = AtomicU64::new(0);

pub fn set_thread_count(n: usize) {
    THREADS.store(n as u64, Ordering::Relaxed);
}

/// Walking is latency-bound (each stat/getdents waits on the filesystem), so
/// more threads than cores keeps fast SSDs and network filesystems saturated;
/// on spinning disks the kernel's I/O scheduler merges the extra requests.
fn thread_count() -> usize {
    let env = std::env::var("SILT_SCAN_THREADS").ok().and_then(|v| v.parse::<u64>().ok());
    match env.unwrap_or_else(|| THREADS.load(Ordering::Relaxed)) {
        0 => {
            let cores = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4);
            (cores * 2).clamp(4, 32)
        }
        n => n as usize,
    }
}

/// Per-run walk settings, shared by every task.
pub(super) struct Walk {
    pub tx: Sender<ScanEvent>,
    pub cancel: Arc<AtomicBool>,
    pub visited: Arc<AtomicU64>,
    /// Excluded entries keyed by their parent directory, so a directory
    /// costs one hash lookup instead of a prefix test per entry.
    excludes: HashMap<PathBuf, Vec<OsString>>,
    follow_symlinks: bool,
    /// (dev, inode) of every directory entered, for symlink-loop protection.
    /// Only used when following symlinks.
    seen: Mutex<HashSet<(u64, u64)>>,
}

impl Walk {
    pub fn new(
        exclude: &[PathBuf],
        follow_symlinks: bool,
        tx: Sender<ScanEvent>,
        cancel: Arc<AtomicBool>,
        visited: Arc<AtomicU64>,
    ) -> Walk {
        let mut excludes: HashMap<PathBuf, Vec<OsString>> = HashMap::new();
        for ex in exclude {
            if let (Some(parent), Some(name)) = (ex.parent(), ex.file_name()) {
                excludes.entry(parent.to_path_buf()).or_default().push(name.to_owned());
            }
        }
        Walk {
            tx,
            cancel,
            visited,
            excludes,
            follow_symlinks,
            seen: Mutex::new(HashSet::new()),
        }
    }

    fn warn(&self, path: &Path, e: std::io::Error) {
        let _ = self.tx.send(ScanEvent::Warning(format!("{}: {e}", path.display())));
    }

    /// Walk `node` (already reset/fresh) and everything below it. Blocks
    /// until done or cancelled.
    pub fn run(&self, node: Arc<DirNode>) {
        pool().scope(|s| walk_dir(self, s, node));
    }

    /// Decide whether to descend into a subdirectory; returns its device id.
    fn enter_dir(&self, parent: &DirNode, path: &Path, entry: &std::fs::DirEntry) -> Option<u64> {
        // Direct children of the tree root may live on other filesystems
        // (e.g. /home under /); deeper mount points are not crossed.
        let may_cross = parent.is_tree_root();
        let md = match entry.metadata() {
            Ok(m) => m,
            Err(e) => {
                self.warn(path, e);
                return None;
            }
        };
        self.accept_dir_meta(parent, may_cross, path, &md)
    }

    fn accept_dir_meta(
        &self,
        parent: &DirNode,
        may_cross: bool,
        path: &Path,
        md: &std::fs::Metadata,
    ) -> Option<u64> {
        let dev = platform::device_id(md);
        if !may_cross && dev != parent.dev {
            return None;
        }
        if self.follow_symlinks {
            let mut seen = self.seen.lock().unwrap_or_else(|e| e.into_inner());
            if !seen.insert(platform::dir_key(path, md)) {
                return None;
            }
        }
        Some(dev)
    }
}

fn walk_dir<'s>(w: &'s Walk, s: &rayon::Scope<'s>, node: Arc<DirNode>) {
    if w.cancel.load(Ordering::Relaxed) {
        return; // Leaves the node incomplete: the UI shows it as partial.
    }
    let rd = match std::fs::read_dir(node.path()) {
        Ok(rd) => rd,
        Err(e) => {
            w.warn(node.path(), e);
            node.set_children(Children::default());
            node.finish_one();
            return;
        }
    };
    let excluded: &[OsString] = w.excludes.get(node.path()).map_or(&[], Vec::as_slice);

    let mut children = Children::default();
    let mut bytes: u64 = 0;
    let mut count: u64 = 0;
    for entry in rd {
        let entry = match entry {
            Ok(e) => e,
            Err(e) => {
                w.warn(node.path(), e);
                continue;
            }
        };
        count += 1;
        let name = entry.file_name();
        if !excluded.is_empty() && excluded.contains(&name) {
            continue;
        }
        let Ok(ft) = entry.file_type() else { continue };

        if ft.is_dir() {
            let path = node.path().join(&name);
            if let Some(dev) = w.enter_dir(&node, &path, &entry) {
                children.dirs.push(DirNode::new_child(path, &node, dev));
            }
        } else if ft.is_file() {
            let size = match entry.metadata() {
                Ok(m) => platform::file_size(&m),
                Err(e) => {
                    w.warn(&entry.path(), e);
                    0
                }
            };
            bytes += size;
            children.push_file(&name, size);
        } else if ft.is_symlink() && w.follow_symlinks {
            let path = node.path().join(&name);
            match std::fs::metadata(&path) {
                Ok(md) if md.is_dir() => {
                    if let Some(dev) = w.accept_dir_meta(&node, node.is_tree_root(), &path, &md) {
                        children.dirs.push(DirNode::new_child(path, &node, dev));
                    }
                }
                Ok(md) => {
                    let size = platform::file_size(&md);
                    bytes += size;
                    children.push_file(&name, size);
                }
                // Dangling link: list it, it occupies (next to) nothing.
                Err(_) => children.push_file(&name, 0),
            }
        } else {
            // Symlinks (not followed), sockets, fifos, devices: listed,
            // never stat'ed — their apparent size is negligible.
            children.push_file(&name, 0);
        }
    }

    children.shrink();
    let subdirs = children.dirs.clone();
    // Reserve the subdirectories before publishing, so completion can't
    // cascade up early.
    node.add_pending(subdirs.len());
    node.set_children(children);
    node.add_size(bytes);
    w.visited.fetch_add(count, Ordering::Relaxed);

    for sub in subdirs {
        s.spawn(move |s| walk_dir(w, s, sub));
    }
    node.finish_one();
}

/// One-shot blocking size of a path (file or directory), walked in parallel
/// without building a tree. Used by target sizing where streaming isn't
/// needed. A symlinked root is followed; nothing below it is.
pub fn path_size(path: &Path) -> u64 {
    let Ok(md) = std::fs::metadata(path) else { return 0 };
    if md.is_file() {
        return platform::file_size(&md);
    }
    if !md.is_dir() {
        return 0;
    }
    let total = AtomicU64::new(0);
    pool().scope(|s| sum_dir(s, path.to_path_buf(), &total));
    total.into_inner()
}

fn sum_dir<'s>(s: &rayon::Scope<'s>, dir: PathBuf, total: &'s AtomicU64) {
    let Ok(rd) = std::fs::read_dir(&dir) else { return };
    let mut bytes = 0;
    for entry in rd.flatten() {
        let Ok(ft) = entry.file_type() else { continue };
        if ft.is_dir() {
            let sub = entry.path();
            s.spawn(move |s| sum_dir(s, sub, total));
        } else if ft.is_file() {
            bytes += entry.metadata().map(|m| platform::file_size(&m)).unwrap_or(0);
        }
    }
    total.fetch_add(bytes, Ordering::Relaxed);
}
