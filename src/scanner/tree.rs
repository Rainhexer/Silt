//! Live in-memory directory tree, filled in concurrently by the parallel
//! walker and read by the UI while the scan is still running.
//!
//! Every directory under the scan root becomes a [`DirNode`]. Sizes are
//! atomic and propagate to every ancestor as each directory is listed, so any
//! level of the tree can be viewed (and drilled into) at any time without
//! touching the disk again. Files are stored compactly per directory: one
//! shared name buffer plus a 16-byte record each.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, RwLock, RwLockReadGuard, Weak};

use super::ScanEntry;

pub struct DirNode {
    path: PathBuf,
    parent: Weak<DirNode>,
    /// Device id the walk stays on below this node (same-filesystem rule).
    pub(super) dev: u64,
    /// Total bytes of all files in this subtree found so far.
    size: AtomicU64,
    /// Outstanding work in this subtree: 1 for this directory's own listing
    /// plus 1 per child directory not yet complete. 0 = fully scanned.
    pending: AtomicUsize,
    /// Bumped whenever the child list changes (listed, entry removed,
    /// reset for a rescan). 0 = not listed yet.
    version: AtomicU64,
    children: RwLock<Children>,
}

/// Contents of one directory.
#[derive(Default)]
pub struct Children {
    pub dirs: Vec<Arc<DirNode>>,
    names: Vec<u8>,
    files: Vec<FileRec>,
}

/// A non-directory entry; its name lives in `Children::names`.
struct FileRec {
    off: u32,
    len: u32,
    size: u64,
}

impl Children {
    pub(super) fn push_file(&mut self, name: &OsStr, size: u64) {
        let bytes = name.as_encoded_bytes();
        self.files.push(FileRec {
            off: self.names.len() as u32,
            len: bytes.len() as u32,
            size,
        });
        self.names.extend_from_slice(bytes);
    }

    pub(super) fn shrink(&mut self) {
        self.dirs.shrink_to_fit();
        self.names.shrink_to_fit();
        self.files.shrink_to_fit();
    }

    fn file_name(&self, f: &FileRec) -> &OsStr {
        let bytes = &self.names[f.off as usize..(f.off + f.len) as usize];
        // SAFETY: `names` only ever receives whole `as_encoded_bytes` names
        // (push_file), and each record spans exactly one of them.
        unsafe { OsStr::from_encoded_bytes_unchecked(bytes) }
    }

    /// Non-directory entries as (name, size).
    pub fn files(&self) -> impl Iterator<Item = (&OsStr, u64)> {
        self.files.iter().map(|f| (self.file_name(f), f.size))
    }
}

impl DirNode {
    pub(super) fn new_root(path: PathBuf, dev: u64) -> Arc<DirNode> {
        Arc::new(DirNode::new(path, Weak::new(), dev))
    }

    pub(super) fn new_child(path: PathBuf, parent: &Arc<DirNode>, dev: u64) -> Arc<DirNode> {
        Arc::new(DirNode::new(path, Arc::downgrade(parent), dev))
    }

    fn new(path: PathBuf, parent: Weak<DirNode>, dev: u64) -> DirNode {
        DirNode {
            path,
            parent,
            dev,
            size: AtomicU64::new(0),
            pending: AtomicUsize::new(1),
            version: AtomicU64::new(0),
            children: RwLock::new(Children::default()),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn size(&self) -> u64 {
        self.size.load(Ordering::Relaxed)
    }

    /// True once this directory and everything below it has been walked.
    pub fn is_complete(&self) -> bool {
        self.pending.load(Ordering::Acquire) == 0
    }

    /// Change counter for the child list; compare to detect a new listing.
    pub fn version(&self) -> u64 {
        self.version.load(Ordering::Acquire)
    }

    /// True for the root of a tree (it has no parent).
    pub(super) fn is_tree_root(&self) -> bool {
        self.parent.strong_count() == 0
    }

    pub fn children(&self) -> RwLockReadGuard<'_, Children> {
        self.children.read().unwrap_or_else(|e| e.into_inner())
    }

    /// Current entries of this directory, unsorted. Directory entries carry
    /// their node so the caller can drill in without rescanning.
    pub fn snapshot(&self) -> Vec<ScanEntry> {
        let c = self.children();
        let mut out = Vec::with_capacity(c.dirs.len() + c.files.len());
        out.extend(c.dirs.iter().map(|d| ScanEntry {
            path: d.path.clone(),
            size: d.size(),
            is_dir: true,
            remote: false,
            node: Some(Arc::clone(d)),
        }));
        out.extend(c.files().map(|(name, size)| ScanEntry {
            path: self.path.join(name),
            size,
            is_dir: false,
            remote: false,
            node: None,
        }));
        out
    }

    /// Publish this directory's listing. `pending` must already account for
    /// the child directories.
    pub(super) fn set_children(&self, children: Children) {
        *self.children.write().unwrap_or_else(|e| e.into_inner()) = children;
        self.version.fetch_add(1, Ordering::Release);
    }

    /// Reserve `n` units of outstanding work (one per child directory).
    pub(super) fn add_pending(&self, n: usize) {
        self.pending.fetch_add(n, Ordering::AcqRel);
    }

    /// Add `n` bytes to this node and every ancestor.
    pub(super) fn add_size(&self, n: u64) {
        if n == 0 {
            return;
        }
        self.size.fetch_add(n, Ordering::Relaxed);
        let mut p = self.parent.upgrade();
        while let Some(node) = p {
            node.size.fetch_add(n, Ordering::Relaxed);
            p = node.parent.upgrade();
        }
    }

    /// Subtract `n` bytes from this node and every ancestor.
    fn sub_size(&self, n: u64) {
        if n == 0 {
            return;
        }
        self.size.fetch_sub(n, Ordering::Relaxed);
        let mut p = self.parent.upgrade();
        while let Some(node) = p {
            node.size.fetch_sub(n, Ordering::Relaxed);
            p = node.parent.upgrade();
        }
    }

    /// Mark one unit of work done; completion cascades up the ancestors.
    pub(super) fn finish_one(self: &Arc<Self>) {
        let mut node = Arc::clone(self);
        loop {
            if node.pending.fetch_sub(1, Ordering::AcqRel) != 1 {
                return;
            }
            match node.parent.upgrade() {
                Some(p) => node = p,
                None => return,
            }
        }
    }

    /// Prepare this node to be walked again in place: drop its contents,
    /// take its bytes back out of the ancestors and mark it (and, if it was
    /// complete, its ancestors) outstanding. Must not race a walk of this
    /// subtree.
    pub(super) fn reset(self: &Arc<Self>) {
        let old = self.size.swap(0, Ordering::Relaxed);
        if let Some(p) = self.parent.upgrade() {
            p.sub_size(old);
        }
        // An incomplete node is already counted as outstanding by its
        // ancestors; only a complete one has to re-open the chain.
        if self.pending.swap(1, Ordering::AcqRel) == 0 {
            let mut p = self.parent.upgrade();
            while let Some(node) = p {
                if node.pending.fetch_add(1, Ordering::AcqRel) != 0 {
                    break;
                }
                p = node.parent.upgrade();
            }
        }
        self.set_children(Children::default());
    }
}

/// What a filesystem change means for the tree.
pub enum Invalidation {
    /// Nothing to do: the path isn't in the tree, or the tree is already
    /// up to date (removed / re-stat'ed in place).
    Handled,
    /// This directory still exists but its contents changed; walk it again
    /// with [`super::rescan`].
    Rescan(Arc<DirNode>),
}

/// Bring the tree in line with a change at `path` (deleted, emptied, …)
/// without rewalking anything that didn't change. Must not race a walk.
pub fn invalidate(root: &Arc<DirNode>, path: &Path) -> Invalidation {
    let Ok(rel) = path.strip_prefix(&root.path) else {
        return Invalidation::Handled;
    };
    let comps: Vec<&OsStr> = rel.iter().collect();
    let Some((last, ancestors)) = comps.split_last() else {
        return Invalidation::Rescan(Arc::clone(root));
    };

    let mut node = Arc::clone(root);
    for comp in ancestors {
        let next = node.children().dirs.iter().find(|d| d.path.file_name() == Some(comp)).cloned();
        match next {
            Some(n) => node = n,
            None => return Invalidation::Handled,
        }
    }

    let meta = std::fs::symlink_metadata(path).ok();
    let mut c = node.children.write().unwrap_or_else(|e| e.into_inner());
    if let Some(i) = c.dirs.iter().position(|d| d.path.file_name() == Some(last)) {
        if meta.as_ref().is_some_and(|m| m.is_dir()) {
            return Invalidation::Rescan(Arc::clone(&c.dirs[i]));
        }
        let gone = c.dirs.remove(i);
        drop(c);
        node.sub_size(gone.size());
        node.version.fetch_add(1, Ordering::Release);
        return Invalidation::Handled;
    }
    let target = last.as_encoded_bytes();
    if let Some(i) = c
        .files
        .iter()
        .position(|f| &c.names[f.off as usize..(f.off + f.len) as usize] == target)
    {
        let old = c.files[i].size;
        let new = match &meta {
            Some(m) if m.is_file() => crate::platform::file_size(m),
            Some(_) => old,
            None => {
                c.files.remove(i);
                drop(c);
                node.sub_size(old);
                node.version.fetch_add(1, Ordering::Release);
                return Invalidation::Handled;
            }
        };
        c.files[i].size = new;
        drop(c);
        if new >= old {
            node.add_size(new - old);
        } else {
            node.sub_size(old - new);
        }
        node.version.fetch_add(1, Ordering::Release);
    }
    Invalidation::Handled
}
