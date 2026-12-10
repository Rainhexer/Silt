//! Scan orchestration: builds a live [`tree::DirNode`] tree on the parallel
//! walker and streams warnings / completion to the UI.
//!
//! The tree is the single source of truth for disk usage: every directory
//! below the scan root is recorded once, so drilling down, going back, or
//! viewing a folder mid-scan never touches the disk again. Changed subtrees
//! are refreshed in place with [`rescan`].

pub mod mounts;
pub mod tree;
pub mod walker;

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::Receiver;
use std::sync::Arc;

pub use tree::DirNode;

#[derive(Debug, Clone)]
pub enum ScanEvent {
    /// Non-fatal error (permission denied etc.), reported and skipped.
    Warning(String),
    /// The walk finished (or was cancelled).
    Done,
}

#[derive(Debug, Clone)]
pub struct ScanEntry {
    pub path: PathBuf,
    pub size: u64,
    pub is_dir: bool,
    /// Entry is a remote (cloud/network) mount point. Its `size` is what the
    /// remote reports as used, not local disk usage, and it is never walked —
    /// walking a FUSE cloud mount can download every file.
    pub remote: bool,
    /// The scanned subtree for a directory entry; drilling in reads it
    /// directly instead of walking again.
    pub node: Option<Arc<DirNode>>,
}

impl std::fmt::Debug for DirNode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DirNode")
            .field("path", &self.path())
            .field("size", &self.size())
            .field("complete", &self.is_complete())
            .finish()
    }
}

#[derive(Debug, Clone, Default)]
pub struct ScanOptions {
    pub exclude: Vec<PathBuf>,
    pub follow_symlinks: bool,
}

/// Handle to a running walk. Dropping does not stop it; call `cancel`.
pub struct ScanHandle {
    pub receiver: Receiver<ScanEvent>,
    /// The subtree this walk fills in, readable live.
    pub node: Arc<DirNode>,
    cancel: Arc<AtomicBool>,
    visited: Arc<AtomicU64>,
}

impl ScanHandle {
    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::Relaxed);
    }

    /// Entries listed so far by this walk.
    pub fn entries_visited(&self) -> u64 {
        self.visited.load(Ordering::Relaxed)
    }
}

/// Start scanning `root` into a fresh tree on a background thread.
pub fn start_scan(root: PathBuf, opts: ScanOptions) -> ScanHandle {
    let dev = std::fs::metadata(&root).map(|m| crate::platform::device_id(&m)).unwrap_or(0);
    let node = DirNode::new_root(root, dev);
    spawn_walk(node, opts)
}

/// Walk `node` again in place (its contents changed on disk). Ancestor sizes
/// adjust automatically. Use the same options the tree was scanned with.
/// Must not be called while another walk is running in this tree.
pub fn rescan(node: &Arc<DirNode>, opts: ScanOptions) -> ScanHandle {
    node.reset();
    spawn_walk(Arc::clone(node), opts)
}

fn spawn_walk(node: Arc<DirNode>, opts: ScanOptions) -> ScanHandle {
    let (tx, rx) = std::sync::mpsc::channel();
    let cancel = Arc::new(AtomicBool::new(false));
    let visited = Arc::new(AtomicU64::new(0));
    let walk = walker::Walk::new(
        &opts.exclude,
        opts.follow_symlinks,
        tx.clone(),
        Arc::clone(&cancel),
        Arc::clone(&visited),
    );
    let walk_node = Arc::clone(&node);
    std::thread::Builder::new()
        .name("silt-scanner".into())
        .spawn(move || {
            walk.run(walk_node);
            let _ = tx.send(ScanEvent::Done);
        })
        .expect("failed to spawn scanner thread");

    ScanHandle { receiver: rx, node, cancel, visited }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::Path;

    fn wait(h: &ScanHandle) {
        for e in h.receiver.iter() {
            if matches!(e, ScanEvent::Done) {
                break;
            }
        }
    }

    fn write(p: &Path, n: usize) {
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, vec![0u8; n]).unwrap();
    }

    fn child(node: &Arc<DirNode>, name: &str) -> Arc<DirNode> {
        node.children()
            .dirs
            .iter()
            .find(|d| d.path().file_name() == Some(name.as_ref()))
            .cloned()
            .unwrap()
    }

    /// A directory link the walker must list but not enter.
    #[cfg(unix)]
    fn link(target: &Path, at: &Path) {
        std::os::unix::fs::symlink(target, at).unwrap();
    }

    /// A junction: Windows' unprivileged directory link (symlinks need
    /// Developer Mode).
    #[cfg(windows)]
    fn link(target: &Path, at: &Path) {
        let ok = std::process::Command::new("cmd")
            .arg("/C")
            .arg("mklink")
            .arg("/J")
            .arg(at)
            .arg(target)
            .output()
            .unwrap()
            .status
            .success();
        assert!(ok, "mklink /J failed");
    }

    fn fixture(tag: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!("silt-scan-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        write(&root.join("a/x.bin"), 100);
        write(&root.join("a/deep/y.bin"), 50);
        write(&root.join("b/z.bin"), 7);
        write(&root.join("skip/big.bin"), 1000);
        write(&root.join("top.txt"), 3);
        link(&root.join("a"), &root.join("link"));
        root
    }

    #[test]
    fn builds_full_tree_and_matches_path_size() {
        let root = fixture("tree");
        let opts = ScanOptions { exclude: vec![root.join("skip")], follow_symlinks: false };
        let h = start_scan(root.clone(), opts);
        wait(&h);
        let t = &h.node;
        assert!(t.is_complete());
        assert_eq!(t.size(), 160);
        let a = child(t, "a");
        assert_eq!(a.size(), 150);
        assert!(a.is_complete());
        assert_eq!(child(&a, "deep").size(), 50);
        assert!(t.children().dirs.iter().all(|d| d.path().file_name() != Some("skip".as_ref())));
        let snap = t.snapshot();
        assert!(snap.iter().any(|e| e.path == root.join("link") && !e.is_dir && e.size == 0));
        assert_eq!(walker::path_size(&root.join("a")), 150);
        assert_eq!(walker::path_size(&root), 1160);
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn invalidate_removes_and_rescans_in_place() {
        let root = fixture("inval");
        let opts = ScanOptions { exclude: vec![], follow_symlinks: false };
        let h = start_scan(root.clone(), opts.clone());
        wait(&h);
        let t = Arc::clone(&h.node);
        assert_eq!(t.size(), 1160);

        // Deleted file: dropped, sizes subtracted up the chain.
        fs::remove_file(root.join("a/deep/y.bin")).unwrap();
        assert!(matches!(tree::invalidate(&t, &root.join("a/deep/y.bin")), tree::Invalidation::Handled));
        assert_eq!(t.size(), 1110);
        assert_eq!(child(&t, "a").size(), 100);

        // Deleted directory.
        fs::remove_dir_all(root.join("skip")).unwrap();
        tree::invalidate(&t, &root.join("skip"));
        assert_eq!(t.size(), 110);

        // Folder that still exists but changed: re-walked in place, and the
        // ancestors (already complete) go pending and complete again.
        write(&root.join("b/new.bin"), 40);
        let tree::Invalidation::Rescan(b) = tree::invalidate(&t, &root.join("b")) else {
            panic!("expected rescan");
        };
        let r = rescan(&b, opts);
        wait(&r);
        assert!(t.is_complete());
        assert_eq!(b.size(), 47);
        assert_eq!(t.size(), 150);
        assert!(Arc::ptr_eq(&child(&t, "b"), &b));
        fs::remove_dir_all(&root).unwrap();
    }
}
