//! Fast exclusive-usage sizing for a series of btrfs snapshots of one
//! subvolume (Snapper, Timeshift btrfs mode).
//!
//! `btrfs filesystem du` on a whole snapshot inspects every file in it, so
//! sizing N snapshots of a root filesystem meant N full walks. Instead:
//!
//! 1. Quotas on: read every snapshot's exclusive bytes from `btrfs qgroup
//!    show` in one call.
//! 2. Otherwise, a block can only be exclusive to snapshot k if it was
//!    written after snapshot k-1 was taken (older blocks are still
//!    referenced by k-1). `btrfs subvolume find-new` lists exactly those
//!    files from the btree without walking the tree of files, and only they
//!    get passed to `btrfs filesystem du`. Snapshots are sized in parallel.
//! 3. The oldest snapshot has no predecessor. It first gets a quick figure
//!    (its files that changed in the next snapshot), then one full walk
//!    refines it, since files deleted later are missed by the quick pass.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use super::{btrfs_exclusive, cancelled};

/// Files handed to one `btrfs filesystem du` invocation.
const DU_BATCH: usize = 256;

/// Size each snapshot in `paths` (oldest first, all of one subvolume) and
/// report `(index, exclusive bytes)`. An index may be reported twice; the
/// second figure is the better one.
pub fn measure_series(paths: &[PathBuf], cancel: &AtomicBool, report: &mut dyn FnMut(usize, u64)) {
    if paths.is_empty() {
        return;
    }
    let infos: Vec<Option<SubvolInfo>> = paths.iter().map(|p| subvol_info(p)).collect();

    if let Some(excl) = qgroup_exclusive(&paths[0]) {
        let mut all = true;
        for (i, info) in infos.iter().enumerate() {
            match info.as_ref().and_then(|s| excl.get(&s.id)) {
                Some(&b) => report(i, b),
                None => all = false,
            }
        }
        if all {
            return;
        }
    }

    let workers = std::thread::available_parallelism().map_or(2, |n| n.get()).clamp(2, 4);
    let next = AtomicUsize::new(0);
    let (tx, rx) = std::sync::mpsc::channel::<(usize, u64)>();
    let mut oldest_quick = 0u64;
    std::thread::scope(|scope| {
        for _ in 0..workers.min(paths.len()) {
            let tx = tx.clone();
            let (next, infos) = (&next, &infos);
            scope.spawn(move || loop {
                let i = next.fetch_add(1, Ordering::Relaxed);
                if i >= paths.len() || cancelled(cancel) {
                    return;
                }
                if let Some(bytes) = quick_exclusive(paths, infos, i) {
                    if tx.send((i, bytes)).is_err() {
                        return;
                    }
                }
            });
        }
        drop(tx);
        for (i, bytes) in rx {
            if i == 0 {
                oldest_quick = bytes;
            }
            report(i, bytes);
        }
    });

    if paths.len() > 1 && !cancelled(cancel) {
        if let Some(full) = btrfs_exclusive(&paths[0]) {
            report(0, full.max(oldest_quick));
        }
    }
}

/// Exclusive bytes of snapshot `i`, looking only at files that can hold
/// exclusive blocks. Falls back to a full walk when the btree can't be read.
fn quick_exclusive(paths: &[PathBuf], infos: &[Option<SubvolInfo>], i: usize) -> Option<u64> {
    let here = &paths[i];
    let candidates = if i > 0 {
        let gen = infos[i - 1].as_ref()?.gen_at_creation;
        find_new(here, gen)
    } else if paths.len() > 1 {
        // Oldest: its versions of files the next snapshot rewrote.
        let gen = infos[0].as_ref()?.gen_at_creation;
        find_new(&paths[1], gen)
    } else {
        None
    };
    match candidates {
        Some(files) => Some(du_files(here, &files)),
        None if i == 0 && paths.len() > 1 => None, // the full walk follows anyway
        None => btrfs_exclusive(here),
    }
}

/// Run as root: directly when we are, else `sudo -n` (never prompts).
fn run_root(cmd: &str, args: &[&str]) -> Option<std::process::Output> {
    let out = if crate::targets::is_root() {
        Command::new(cmd).args(args).env("LC_ALL", "C").output()
    } else {
        Command::new("sudo").args(["-n", "env", "LC_ALL=C", cmd]).args(args).output()
    };
    out.ok()
}

struct SubvolInfo {
    id: u64,
    gen_at_creation: u64,
}

fn subvol_info(path: &Path) -> Option<SubvolInfo> {
    let out = run_root("btrfs", &["subvolume", "show", &path.to_string_lossy()])?;
    if !out.status.success() {
        return None;
    }
    parse_subvol_show(&String::from_utf8_lossy(&out.stdout))
}

fn parse_subvol_show(text: &str) -> Option<SubvolInfo> {
    let field = |name: &str| {
        text.lines().find_map(|l| l.trim().strip_prefix(name)?.trim().parse::<u64>().ok())
    };
    Some(SubvolInfo { id: field("Subvolume ID:")?, gen_at_creation: field("Gen at creation:")? })
}

/// Subvolume id → exclusive bytes, when quotas are enabled.
fn qgroup_exclusive(any_path: &Path) -> Option<HashMap<u64, u64>> {
    let out = run_root("btrfs", &["qgroup", "show", "--raw", &any_path.to_string_lossy()])?;
    if !out.status.success() {
        return None;
    }
    let map = parse_qgroups(&String::from_utf8_lossy(&out.stdout));
    (!map.is_empty()).then_some(map)
}

fn parse_qgroups(text: &str) -> HashMap<u64, u64> {
    text.lines()
        .filter_map(|l| {
            let mut f = l.split_whitespace();
            let id = f.next()?.strip_prefix("0/")?.parse().ok()?;
            let _referenced = f.next()?;
            Some((id, f.next()?.parse().ok()?))
        })
        .collect()
}

/// Paths (relative to the snapshot) of files with data written after
/// generation `gen`. None when find-new can't run.
fn find_new(snapshot: &Path, gen: u64) -> Option<Vec<String>> {
    let out = run_root(
        "btrfs",
        &["subvolume", "find-new", &snapshot.to_string_lossy(), &gen.to_string()],
    )?;
    if !out.status.success() {
        return None;
    }
    Some(parse_find_new(&String::from_utf8_lossy(&out.stdout)))
}

/// `inode 257 file offset 0 len 4096 disk start 0 offset 0 gen 12 flags NONE usr/lib/x`
fn parse_find_new(text: &str) -> Vec<String> {
    let mut seen = HashSet::new();
    text.lines()
        .filter(|l| l.starts_with("inode "))
        .filter_map(|l| {
            let rest = &l[l.find(" flags ")? + 7..];
            let path = rest.split_once(' ')?.1;
            (!path.is_empty()).then(|| path.to_string())
        })
        .filter(|p| seen.insert(p.clone()))
        .collect()
}

/// Sum of exclusive bytes of `files` (relative to `root`), batched.
fn du_files(root: &Path, files: &[String]) -> u64 {
    files
        .chunks(DU_BATCH)
        .map(|chunk| {
            let paths: Vec<String> =
                chunk.iter().map(|f| root.join(f).to_string_lossy().into_owned()).collect();
            let mut args = vec!["filesystem", "du", "-s", "--raw"];
            args.extend(paths.iter().map(String::as_str));
            // A file that vanished makes du exit nonzero but still print the
            // rest, so read stdout regardless.
            run_root("btrfs", &args)
                .map(|o| sum_exclusive(&String::from_utf8_lossy(&o.stdout)))
                .unwrap_or(0)
        })
        .sum()
}

fn sum_exclusive(du_out: &str) -> u64 {
    du_out
        .lines()
        .filter_map(|l| l.split_whitespace().nth(1)?.parse::<u64>().ok())
        .sum()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_subvolume_show() {
        let text = "@/.snapshots/12/snapshot\n\tName: \t\t\tsnapshot\n\
                    \tSubvolume ID: \t\t412\n\tGeneration: \t\t9001\n\
                    \tGen at creation: \t8800\n";
        let s = parse_subvol_show(text).unwrap();
        assert_eq!((s.id, s.gen_at_creation), (412, 8800));
    }

    #[test]
    fn parses_qgroup_show() {
        let text = "Qgroupid    Referenced    Exclusive   Path\n--------    ----------    ---------   ----\n\
                    0/5              16384        16384   <toplevel>\n\
                    0/412       9000000000    123456789   @/.snapshots/12/snapshot\n";
        let m = parse_qgroups(text);
        assert_eq!(m.get(&412), Some(&123_456_789));
        assert_eq!(m.len(), 2);
    }

    #[test]
    fn parses_find_new_and_dedupes() {
        let text = "inode 300 file offset 0 len 4096 disk start 1 offset 0 gen 9 flags NONE usr/lib/a b.so\n\
                    inode 300 file offset 4096 len 4096 disk start 2 offset 0 gen 9 flags COMPRESS usr/lib/a b.so\n\
                    inode 301 file offset 0 len 10 disk start 0 offset 0 gen 9 flags INLINE etc/x\n\
                    transid marker was 9001\n";
        assert_eq!(parse_find_new(text), ["usr/lib/a b.so", "etc/x"]);
    }

    #[test]
    fn sums_du_lines() {
        let out = "     Total   Exclusive  Set shared  Filename\n100 40 60 /a\n200 0 200 /b c\n";
        assert_eq!(sum_exclusive(out), 40);
    }
}
