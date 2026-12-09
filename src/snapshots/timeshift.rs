//! Timeshift (Mint, Ubuntu, Manjaro…): rsync or btrfs mode.

use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

use super::{cancelled, capture_priv, time, Listing, RunErr, Snapshot};
use crate::targets::CommandSpec;

pub fn list() -> Result<Listing, RunErr> {
    let out = capture_priv("timeshift", &["--list"])?;
    let snaps = parse_list(&out);
    let btrfs = is_btrfs_mode(&out);
    let note = match (snapshot_dir(btrfs), btrfs) {
        (None, _) => {
            "The backup device isn't mounted, so sizes can't be measured; deleting still works."
        }
        (Some(_), true) => {
            "Sizes are btrfs exclusive usage: a lower bound, since data shared only by deleted \
             snapshots is freed too."
        }
        (Some(_), false) => "Sizes count hard-linked files once: what deleting really frees.",
    };
    Ok(Listing { snaps, exact: false, note: Some(note.into()) })
}

fn is_btrfs_mode(list_out: &str) -> bool {
    if let Some(line) = list_out.lines().find(|l| l.trim_start().starts_with("Mode")) {
        return line.to_ascii_uppercase().contains("BTRFS");
    }
    std::fs::read_to_string("/etc/timeshift/timeshift.json")
        .map(|t| t.contains("\"btrfs_mode\" : \"true\"") || t.contains("\"btrfs_mode\":\"true\""))
        .unwrap_or(false)
}

/// Rows look like `3    >  2026-11-04_13-05-01  D     before upgrade`.
fn parse_list(out: &str) -> Vec<Snapshot> {
    let mut snaps = Vec::new();
    for line in out.lines() {
        let tokens: Vec<&str> = line.split_whitespace().collect();
        if tokens.len() < 3 || tokens[0].parse::<u32>().is_err() || tokens[1] != ">" {
            continue;
        }
        let name = tokens[2];
        let Some(created) = time::parse_local(name) else { continue };
        let rest = &tokens[3..];
        let (tags, desc) = match rest.first() {
            Some(t) if t.chars().all(|c| "OBHDWM".contains(c)) => (*t, &rest[1..]),
            _ => ("", rest),
        };
        let mut label = name.to_string();
        if !tags.is_empty() {
            label.push_str(&format!(" [{tags}]"));
        }
        if !desc.is_empty() {
            label.push_str(&format!(" {}", desc.join(" ")));
        }
        snaps.push(Snapshot {
            key: name.to_string(),
            group: String::new(),
            created,
            label,
            keep: None,
            freed: None,
        });
    }
    snaps
}

/// Where the snapshots are visible right now, if anywhere. Timeshift only
/// mounts an external backup device while it works, so this is usually the
/// root device's own `/timeshift` or a mount Timeshift left behind.
fn snapshot_dir(btrfs: bool) -> Option<PathBuf> {
    let leaf = if btrfs { "timeshift-btrfs/snapshots" } else { "timeshift/snapshots" };
    let mut candidates = vec![PathBuf::from("/").join(leaf), Path::new("/run/timeshift/backup").join(leaf)];
    if let Ok(rd) = std::fs::read_dir("/run/timeshift") {
        candidates.extend(rd.flatten().map(|e| e.path().join("backup").join(leaf)));
    }
    candidates.into_iter().find(|p| p.is_dir() || exists_as_root(p))
}

fn exists_as_root(p: &Path) -> bool {
    capture_priv("test", &["-d", &p.to_string_lossy()]).is_ok()
}

pub fn measure(listing: &Listing, cancel: &AtomicBool, report: &mut dyn FnMut(usize, u64)) -> bool {
    let btrfs = is_btrfs_mode("");
    let Some(dir) = snapshot_dir(btrfs) else { return false };
    if btrfs {
        // `@` and `@home` are separate subvolume series; a snapshot's
        // figure is the sum of both.
        let n = listing.snaps.len();
        let mut vals = [vec![0u64; n], vec![0u64; n]];
        for (k, sub) in ["@", "@home"].iter().enumerate() {
            if cancelled(cancel) {
                break;
            }
            let paths: Vec<_> = listing.snaps.iter().map(|s| dir.join(&s.key).join(sub)).collect();
            super::btrfs::measure_series(&paths, cancel, &mut |i, b| {
                vals[k][i] = b;
                report(i, vals[0][i] + vals[1][i]);
            });
        }
        return false;
    }
    // rsync mode: snapshots are hard-linked to each other. `du` counts each
    // inode once, at the first argument that holds it — so listing newest
    // first attributes to every snapshot exactly the blocks no newer one
    // shares. An age cutoff deletes the oldest snapshots, so summing their
    // figures is precisely what gets freed.
    let paths: Vec<String> = listing
        .snaps
        .iter()
        .rev()
        .map(|s| dir.join(&s.key).to_string_lossy().into_owned())
        .collect();
    let mut args = vec!["-s", "--block-size=1"];
    args.extend(paths.iter().map(String::as_str));
    let Ok(out) = capture_priv("du", &args) else { return false };
    for line in out.lines() {
        let Some((bytes, path)) = line.split_once('\t') else { continue };
        let Ok(bytes) = bytes.trim().parse::<u64>() else { continue };
        if let Some(i) = paths.iter().position(|p| p == path) {
            report(listing.snaps.len() - 1 - i, bytes);
        }
    }
    true
}

pub fn delete_commands(doomed: &[&Snapshot]) -> Vec<CommandSpec> {
    doomed
        .iter()
        .map(|s| CommandSpec {
            cmd: "timeshift".into(),
            args: vec!["--delete".into(), "--snapshot".into(), s.key.clone(), "--scripted".into()],
            needs_root: true,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_timeshift_list() {
        let out = "Mounted '/dev/sda2' at '/run/timeshift/1234/backup'\n\
                   Device : /dev/sda2\n\
                   Mode   : BTRFS\n\
                   Status : OK\n\
                   2 snapshots, 40.0 GB free\n\n\
                   Num     Name                 Tags  Description\n\
                   ------------------------------------------------\n\
                   0    >  2026-11-01_10-00-01  D     \n\
                   1    >  2026-11-02_10-00-01  O     before upgrade\n";
        assert!(is_btrfs_mode(out));
        let s = parse_list(out);
        assert_eq!(s.len(), 2);
        assert_eq!(s[0].key, "2026-11-01_10-00-01");
        assert_eq!(s[1].label, "2026-11-02_10-00-01 [O] before upgrade");
        assert!(s[0].created < s[1].created);
        let doomed: Vec<&Snapshot> = s.iter().collect();
        assert_eq!(delete_commands(&doomed).len(), 2);
    }
}
