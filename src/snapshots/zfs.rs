//! ZFS snapshots (zfs-auto-snapshot, sanoid, zsys, manual).

use std::collections::BTreeMap;
use std::sync::atomic::AtomicBool;

use super::{cancelled, capture_priv, Listing, RunErr, Snapshot};
use crate::targets::CommandSpec;

/// Above this many snapshots, skip the per-snapshot dry runs and keep the
/// (lower-bound) `used` figures.
const MAX_DRY_RUNS: usize = 400;

pub fn list() -> Result<Listing, RunErr> {
    let out = capture_priv(
        "zfs",
        &["list", "-H", "-p", "-t", "snapshot", "-o", "name,creation,used,userrefs,clones"],
    )?;
    Ok(Listing {
        snaps: parse_list(&out),
        exact: false,
        note: Some(
            "Exact figures come from `zfs destroy -n` dry runs; until they finish, \
             sizes are each snapshot's unique usage (a lower bound)."
                .into(),
        ),
    })
}

fn parse_list(out: &str) -> Vec<Snapshot> {
    out.lines()
        .filter_map(|line| {
            let f: Vec<&str> = line.split('\t').collect();
            if f.len() < 3 {
                return None;
            }
            let (dataset, short) = f[0].split_once('@')?;
            let holds: u64 = f.get(3).and_then(|v| v.parse().ok()).unwrap_or(0);
            let clones = f.get(4).map(|v| v.trim()).filter(|v| !v.is_empty() && *v != "-");
            let keep = if holds > 0 {
                Some(format!("{holds} hold(s)"))
            } else {
                clones.map(|c| format!("has clones ({c})"))
            };
            Some(Snapshot {
                key: f[0].to_string(),
                group: dataset.to_string(),
                created: f[1].parse().ok()?,
                label: format!("{dataset}@{short}"),
                keep,
                freed: f[2].parse().ok(),
            })
        })
        .collect()
}

/// Per dataset, dry-run destroying its oldest 1, 2, … k snapshots; each
/// snapshot's figure is how much its step added. Age cutoffs always take
/// such a prefix, so the sums are exact.
pub fn measure(listing: &Listing, cancel: &AtomicBool, report: &mut dyn FnMut(usize, u64)) -> bool {
    if listing.deletable().count() > MAX_DRY_RUNS {
        return false;
    }
    let mut by_dataset: BTreeMap<&str, Vec<usize>> = BTreeMap::new();
    for (i, s) in listing.snaps.iter().enumerate() {
        if s.keep.is_none() {
            by_dataset.entry(&s.group).or_default().push(i);
        }
    }
    for (dataset, idxs) in by_dataset {
        let mut names: Vec<&str> = Vec::new();
        let mut prev = 0u64;
        for i in idxs {
            if cancelled(cancel) {
                return false;
            }
            let s = &listing.snaps[i];
            names.push(s.key.split_once('@').map(|(_, n)| n).unwrap_or(&s.key));
            let spec = format!("{dataset}@{}", names.join(","));
            let Ok(out) = capture_priv("zfs", &["destroy", "-n", "-v", "-p", &spec]) else {
                return false;
            };
            let Some(total) = parse_reclaim(&out) else { return false };
            report(i, total.saturating_sub(prev));
            prev = total;
        }
    }
    true
}

/// `reclaim\t123456` line of `zfs destroy -nvp`.
fn parse_reclaim(out: &str) -> Option<u64> {
    out.lines().find_map(|l| {
        let mut f = l.split_whitespace();
        (f.next()? == "reclaim").then(|| f.next()?.parse().ok())?
    })
}

pub fn delete_commands(doomed: &[&Snapshot]) -> Vec<CommandSpec> {
    let mut by_dataset: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for s in doomed {
        if let Some((ds, name)) = s.key.split_once('@') {
            by_dataset.entry(ds).or_default().push(name);
        }
    }
    by_dataset
        .into_iter()
        .map(|(ds, names)| CommandSpec {
            cmd: "zfs".into(),
            args: vec!["destroy".into(), format!("{ds}@{}", names.join(","))],
            needs_root: true,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_zfs_list_and_builds_commands() {
        let out = "tank/home@a\t1700000000\t1024\t0\t\n\
                   tank/home@b\t1700100000\t2048\t1\t\n\
                   tank@c\t1700200000\t4096\t0\t-\n\
                   tank/home@d\t1700300000\t0\t0\ttank/clone\n";
        let s = parse_list(out);
        assert_eq!(s.len(), 4);
        assert_eq!(s[0].group, "tank/home");
        assert!(s[1].keep.is_some(), "held");
        assert!(s[3].keep.is_some(), "cloned");
        assert!(s[2].keep.is_none());
        let doomed: Vec<&Snapshot> = s.iter().filter(|x| x.keep.is_none()).collect();
        let cmds = delete_commands(&doomed);
        let args: Vec<_> = cmds.iter().map(|c| c.args[1].clone()).collect();
        assert_eq!(args, ["tank@c", "tank/home@a"]);
    }

    #[test]
    fn reclaim_line() {
        assert_eq!(parse_reclaim("destroy\ttank@a\nreclaim\t12345\n"), Some(12345));
        assert_eq!(parse_reclaim("nothing"), None);
    }
}
