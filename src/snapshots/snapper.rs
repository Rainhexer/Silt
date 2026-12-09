//! Snapper (openSUSE, Arch, Fedora with btrfs): one source per config.

use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

use serde_json::Value;

use super::{capture_priv, time, Listing, RunErr, Snapshot};
use crate::platform::run_capture;
use crate::targets::CommandSpec;

/// (config name, snapshotted subvolume). `list-configs` works unprivileged;
/// fall back to reading the config files.
pub fn configs() -> Vec<(String, PathBuf)> {
    if let Some(out) = run_capture("snapper", &["--jsonout", "list-configs"]) {
        if let Ok(v) = serde_json::from_str::<Value>(&out) {
            if let Some(arr) = v.get("configs").and_then(Value::as_array) {
                return arr
                    .iter()
                    .filter_map(|c| {
                        Some((
                            c.get("config")?.as_str()?.to_string(),
                            PathBuf::from(c.get("subvolume")?.as_str()?),
                        ))
                    })
                    .collect();
            }
        }
    }
    let Ok(rd) = std::fs::read_dir("/etc/snapper/configs") else { return Vec::new() };
    rd.flatten()
        .filter_map(|e| {
            let text = std::fs::read_to_string(e.path()).ok()?;
            let sub = text.lines().find_map(|l| {
                l.trim().strip_prefix("SUBVOLUME=").map(|v| v.trim_matches('"').to_string())
            })?;
            Some((e.file_name().to_string_lossy().into_owned(), PathBuf::from(sub)))
        })
        .collect()
}

pub fn list(config: &str, _subvolume: &Path) -> Result<Listing, RunErr> {
    const COLS: &str = "number,default,active,date,used-space,cleanup,description";
    let out = match capture_priv("snapper", &["--jsonout", "-c", config, "list", "--columns", COLS]) {
        Err(RunErr::Failed(_)) => capture_priv("snapper", &["--jsonout", "-c", config, "list"])?,
        r => r?,
    };
    let snaps = parse_list(&out, config).map_err(RunErr::Failed)?;
    Ok(Listing {
        snaps,
        exact: false,
        note: Some(
            "Sizes are each snapshot's btrfs exclusive usage — a lower bound: data shared only \
             by the deleted snapshots is freed too."
                .into(),
        ),
    })
}

fn parse_list(out: &str, config: &str) -> Result<Vec<Snapshot>, String> {
    let v: Value = serde_json::from_str(out).map_err(|e| format!("snapper output: {e}"))?;
    let arr = v
        .get(config)
        .or_else(|| v.as_object().and_then(|o| o.values().next()))
        .and_then(Value::as_array)
        .ok_or("snapper output: no snapshot list")?;
    let mut snaps = Vec::new();
    for s in arr {
        let Some(num) = s.get("number").and_then(Value::as_u64) else { continue };
        if num == 0 {
            continue; // "current": the live filesystem, not a snapshot
        }
        let Some(created) = s.get("date").and_then(Value::as_str).and_then(time::parse_local) else {
            continue;
        };
        let flag = |k: &str| s.get(k).and_then(Value::as_bool).unwrap_or(false);
        let keep = if flag("active") {
            Some("booted from (active)".to_string())
        } else if flag("default") {
            Some("default boot snapshot".to_string())
        } else {
            None
        };
        let text = |k: &str| s.get(k).and_then(Value::as_str).unwrap_or("").trim().to_string();
        let (desc, cleanup) = (text("description"), text("cleanup"));
        let mut label = format!("#{num}");
        if !desc.is_empty() {
            label.push_str(&format!(" {desc}"));
        }
        if !cleanup.is_empty() {
            label.push_str(&format!(" [{cleanup}]"));
        }
        snaps.push(Snapshot {
            key: num.to_string(),
            group: config.to_string(),
            created,
            label,
            keep,
            freed: s.get("used-space").and_then(Value::as_u64),
        });
    }
    Ok(snaps)
}

/// Exclusive usage via `btrfs filesystem du` for snapshots qgroups didn't
/// size. Oldest first: those are the ones an age cutoff takes.
pub fn measure(
    subvolume: &Path,
    listing: &Listing,
    cancel: &AtomicBool,
    report: &mut dyn FnMut(usize, u64),
) -> bool {
    let fs = run_capture("findmnt", &["-n", "-o", "FSTYPE", "--target", &subvolume.to_string_lossy()]);
    if fs.as_deref().map(str::trim) != Some("btrfs") {
        return false;
    }
    // Snapper already reported qgroup sizes for everything that matters.
    if listing.deletable().all(|s| s.freed.is_some()) {
        return false;
    }
    let base = subvolume.join(".snapshots");
    let paths: Vec<_> =
        listing.snaps.iter().map(|s| base.join(&s.key).join("snapshot")).collect();
    super::btrfs::measure_series(&paths, cancel, report);
    false
}

pub fn delete_commands(config: &str, doomed: &[&Snapshot]) -> Vec<CommandSpec> {
    if doomed.is_empty() {
        return Vec::new();
    }
    let mut args: Vec<String> = vec!["-c".into(), config.into(), "delete".into(), "--sync".into()];
    args.extend(doomed.iter().map(|s| s.key.clone()));
    vec![CommandSpec { cmd: "snapper".into(), args, needs_root: true }]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_snapper_json() {
        let out = r#"{"root":[
          {"number":0,"default":false,"active":false,"date":"","used-space":null,"cleanup":"","description":"current"},
          {"number":1,"default":false,"active":false,"date":"2026-10-01 10:00:00","used-space":1048576,"cleanup":"number","description":"pre pacman"},
          {"number":2,"default":true,"active":true,"date":"2026-11-01 10:00:00","used-space":null,"cleanup":"","description":""}
        ]}"#;
        let s = parse_list(out, "root").unwrap();
        assert_eq!(s.len(), 2);
        assert_eq!(s[0].key, "1");
        assert_eq!(s[0].freed, Some(1_048_576));
        assert_eq!(s[0].label, "#1 pre pacman [number]");
        assert!(s[0].keep.is_none());
        assert!(s[1].keep.is_some(), "the booted snapshot is never deleted");
        let doomed: Vec<&Snapshot> = s.iter().take(1).collect();
        let cmds = delete_commands("root", &doomed);
        assert_eq!(cmds[0].args, ["-c", "root", "delete", "--sync", "1"]);
    }
}
