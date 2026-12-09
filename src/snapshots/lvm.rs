//! LVM snapshots: classic copy-on-write and thin.

use serde_json::Value;

use super::{capture_priv, time, Listing, RunErr, Snapshot};
use crate::targets::CommandSpec;

/// True when device-mapper holds any LVM volume (cheap sysfs check, no root).
pub fn in_use() -> bool {
    let Ok(rd) = std::fs::read_dir("/sys/block") else { return false };
    rd.flatten().any(|e| {
        std::fs::read_to_string(e.path().join("dm/uuid"))
            .map(|u| u.starts_with("LVM-"))
            .unwrap_or(false)
    })
}

pub fn list() -> Result<Listing, RunErr> {
    let out = capture_priv(
        "lvs",
        &[
            "--reportformat", "json", "--units", "b", "--nosuffix",
            "-o", "lv_name,vg_name,lv_attr,lv_size,origin,lv_time",
        ],
    )?;
    let snaps = parse_list(&out).map_err(RunErr::Failed)?;
    let thin = snaps.iter().any(|s| s.keep.is_none() && s.freed.is_none());
    Ok(Listing {
        snaps,
        exact: true,
        note: Some(if thin {
            "Classic snapshots free their full allocated size; thin snapshots' space \
             can't be estimated (it returns to the thin pool)."
                .into()
        } else {
            "Classic snapshots free their full allocated size.".into()
        }),
    })
}

fn parse_list(out: &str) -> Result<Vec<Snapshot>, String> {
    let v: Value = serde_json::from_str(out).map_err(|e| format!("lvs output: {e}"))?;
    let lvs = v
        .pointer("/report/0/lv")
        .and_then(Value::as_array)
        .ok_or("lvs output: no report")?;
    let mut snaps = Vec::new();
    for lv in lvs {
        let field = |k: &str| lv.get(k).and_then(Value::as_str).unwrap_or("").trim();
        let origin = field("origin");
        if origin.is_empty() {
            continue;
        }
        let (name, vg, attr) = (field("lv_name"), field("vg_name"), field("lv_attr"));
        let Some(created) = parse_lv_time(field("lv_time")) else { continue };
        let size: Option<u64> = field("lv_size").parse().ok();
        let (keep, freed) = match attr.chars().next() {
            Some('s') => (None, size),
            Some('S') => (Some("merging into its origin".to_string()), None),
            Some('V') => (None, None), // thin snapshot
            _ => continue,
        };
        snaps.push(Snapshot {
            key: format!("{vg}/{name}"),
            group: vg.to_string(),
            created,
            label: format!("{vg}/{name} (of {origin})"),
            keep,
            freed,
        });
    }
    Ok(snaps)
}

/// `2026-11-04 13:05:01 +0100`
fn parse_lv_time(s: &str) -> Option<i64> {
    let mut parts = s.split_whitespace();
    let (date, clock) = (parts.next()?, parts.next()?);
    let Some(zone) = parts.next() else {
        return time::parse_local(&format!("{date} {clock}"));
    };
    let d: Vec<u32> = date.split('-').map(|p| p.parse().ok()).collect::<Option<_>>()?;
    let c: Vec<u32> = clock.split(':').map(|p| p.parse().ok()).collect::<Option<_>>()?;
    if d.len() != 3 || c.len() != 3 || zone.len() != 5 {
        return None;
    }
    let sign = if zone.starts_with('-') { -1 } else { 1 };
    let hh: i64 = zone[1..3].parse().ok()?;
    let mm: i64 = zone[3..5].parse().ok()?;
    let utc = time::utc_ts(d[0] as i32, d[1], d[2], c[0], c[1], c[2]);
    Some(utc - sign * (hh * 3600 + mm * 60))
}

pub fn delete_commands(doomed: &[&Snapshot]) -> Vec<CommandSpec> {
    if doomed.is_empty() {
        return Vec::new();
    }
    let mut args = vec!["-y".to_string()];
    args.extend(doomed.iter().map(|s| s.key.clone()));
    vec![CommandSpec { cmd: "lvremove".into(), args, needs_root: true }]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_lvs_json() {
        let out = r#"{"report":[{"lv":[
          {"lv_name":"root","vg_name":"vg0","lv_attr":"-wi-ao----","lv_size":"10737418240","origin":"","lv_time":"2026-01-01 00:00:00 +0000"},
          {"lv_name":"root_snap","vg_name":"vg0","lv_attr":"swi-a-s---","lv_size":"1073741824","origin":"root","lv_time":"2026-11-01 10:00:00 +0100"},
          {"lv_name":"thin_snap","vg_name":"vg0","lv_attr":"Vwi---tz-k","lv_size":"5368709120","origin":"data","lv_time":"2026-11-02 10:00:00 +0000"},
          {"lv_name":"merging","vg_name":"vg0","lv_attr":"Swi-a-s---","lv_size":"1073741824","origin":"root","lv_time":"2026-11-03 10:00:00 +0000"}
        ]}]}"#;
        let s = parse_list(out).unwrap();
        assert_eq!(s.len(), 3);
        assert_eq!(s[0].key, "vg0/root_snap");
        assert_eq!(s[0].freed, Some(1_073_741_824));
        assert_eq!(s[0].created, time::utc_ts(2026, 11, 1, 9, 0, 0));
        assert_eq!(s[1].freed, None);
        assert!(s[2].keep.is_some());
        let doomed: Vec<&Snapshot> = s.iter().take(2).collect();
        assert_eq!(delete_commands(&doomed)[0].args, ["-y", "vg0/root_snap", "vg0/thin_snap"]);
    }
}
