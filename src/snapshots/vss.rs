//! Windows shadow copies: System Restore points and other Volume Shadow
//! Copy snapshots. Listing needs Administrator rights.
//!
//! Windows only reports how much space all shadow copies of a volume use
//! together, never per copy, so per-snapshot sizes stay unknown and the
//! total goes in the listing note. The newest copy of each volume is always
//! kept, like Disk Cleanup's "all but the most recent restore point".

use std::collections::BTreeMap;

use serde::Deserialize;

use super::{capture_priv, Listing, RunErr, Snapshot};
use crate::targets::CommandSpec;

/// Shadow copies with their drive letter, plus per-volume storage use, as
/// one JSON object. CIM, not `vssadmin`, so the output isn't localized.
const LIST_SCRIPT: &str = r#"
$ErrorActionPreference = 'Stop'
[Console]::OutputEncoding = [Text.Encoding]::UTF8
try {
  $letters = @{}
  Get-CimInstance Win32_Volume | ForEach-Object { $letters[$_.DeviceID] = $_.DriveLetter }
  $shadows = @(Get-CimInstance Win32_ShadowCopy | ForEach-Object {
    [pscustomobject]@{
      id = $_.ID
      drive = $letters[$_.VolumeName]
      volume = $_.VolumeName
      created = [DateTimeOffset]::new($_.InstallDate).ToUnixTimeSeconds()
    }
  })
  $storage = @(Get-CimInstance Win32_ShadowStorage | ForEach-Object {
    [pscustomobject]@{ volume = $_.Volume.DeviceID; used = [int64]$_.UsedSpace }
  })
  [pscustomobject]@{ shadows = $shadows; storage = $storage } | ConvertTo-Json -Compress -Depth 4
} catch {
  [Console]::Error.WriteLine($_.Exception.Message)
  exit 5
}
"#;

#[derive(Deserialize)]
struct Report {
    #[serde(default)]
    shadows: Vec<Shadow>,
    #[serde(default)]
    storage: Vec<Storage>,
}

#[derive(Deserialize)]
struct Shadow {
    id: String,
    drive: Option<String>,
    volume: String,
    created: i64,
}

#[derive(Deserialize)]
struct Storage {
    volume: Option<String>,
    used: u64,
}

pub fn list() -> Result<Listing, RunErr> {
    let out = capture_priv(
        "powershell",
        &["-NoProfile", "-NonInteractive", "-Command", LIST_SCRIPT],
    )?;
    parse(&out).ok_or_else(|| RunErr::Failed("unexpected output from Get-CimInstance".into()))
}

fn parse(json: &str) -> Option<Listing> {
    let report: Report = serde_json::from_str(json.trim()).ok()?;
    let name = |s: &Shadow| {
        s.drive
            .clone()
            .filter(|d| !d.is_empty())
            .unwrap_or_else(|| s.volume.clone())
    };
    let newest: BTreeMap<&str, i64> = report.shadows.iter().fold(BTreeMap::new(), |mut m, s| {
        let e = m.entry(s.volume.as_str()).or_insert(s.created);
        *e = (*e).max(s.created);
        m
    });
    let snaps = report
        .shadows
        .iter()
        .map(|s| Snapshot {
            key: s.id.clone(),
            group: name(s),
            created: s.created,
            label: format!("{} restore point", name(s)),
            keep: (newest.get(s.volume.as_str()) == Some(&s.created))
                .then(|| "newest restore point of this drive".into()),
            freed: None,
        })
        .collect();
    let mut usage: Vec<String> = report
        .storage
        .iter()
        .filter(|st| st.used > 0)
        .map(|st| {
            let drive = report
                .shadows
                .iter()
                .find(|s| st.volume.as_deref() == Some(s.volume.as_str()))
                .map(name)
                .unwrap_or_else(|| "a volume".into());
            format!("{drive} {}", crate::ui::human(st.used))
        })
        .collect();
    usage.sort();
    let note = if usage.is_empty() {
        "Windows doesn't report sizes per restore point.".to_string()
    } else {
        format!(
            "Windows doesn't report sizes per restore point; all of them together use {}.",
            usage.join(", ")
        )
    };
    Some(Listing { snaps, exact: false, note: Some(note) })
}

pub fn delete_commands(doomed: &[&Snapshot]) -> Vec<CommandSpec> {
    doomed
        .iter()
        .map(|s| CommandSpec {
            cmd: "vssadmin".into(),
            args: vec![
                "delete".into(),
                "shadows".into(),
                format!("/shadow={}", s.key),
                "/quiet".into(),
            ],
            needs_root: true,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_shadows_and_keeps_newest_per_drive() {
        let json = r#"{"shadows":[
            {"id":"{A}","drive":"C:","volume":"\\\\?\\Volume{1}\\","created":100},
            {"id":"{B}","drive":"C:","volume":"\\\\?\\Volume{1}\\","created":300},
            {"id":"{C}","drive":null,"volume":"\\\\?\\Volume{2}\\","created":200}],
            "storage":[{"volume":"\\\\?\\Volume{1}\\","used":1073741824}]}"#;
        let l = parse(json).unwrap();
        assert_eq!(l.snaps.len(), 3);
        let kept: Vec<_> = l.snaps.iter().filter(|s| s.keep.is_some()).map(|s| s.key.as_str()).collect();
        assert_eq!(kept, ["{B}", "{C}"]);
        assert_eq!(l.snaps[0].group, "C:");
        assert!(l.note.unwrap().contains("C: 1"));
        let cmds = delete_commands(&[&l.snaps[0]]);
        assert_eq!(cmds[0].args[2], "/shadow={A}");
        assert!(cmds[0].needs_root);
    }

    #[test]
    fn empty_report() {
        let l = parse(r#"{"shadows":[],"storage":[]}"#).unwrap();
        assert!(l.snaps.is_empty());
    }
}
