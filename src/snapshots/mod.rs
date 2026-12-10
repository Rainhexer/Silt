//! System restore points: filesystem snapshots made by Snapper, Timeshift,
//! ZFS and LVM, and Windows shadow copies (System Restore).
//!
//! Each detected snapshot set (one per Snapper config, one each for the
//! others) becomes a single Caution-tier cleanup target. Which snapshots it
//! deletes is never fixed up front: the user picks an "older than" cutoff and
//! the target's commands are rebuilt from that choice. Snapshots a tool needs
//! (Snapper's booted/default snapshot, held or cloned ZFS snapshots, an LVM
//! snapshot mid-merge) are never part of any choice.

// Every OS compiles every tool's parser; each platform backend only
// constructs the sources it has (`Platform::snapshot_sources`).
#![allow(dead_code)]

mod btrfs;
mod lvm;
mod snapper;
pub mod time;
mod timeshift;
mod vss;
mod zfs;

use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::OnceLock;

use crate::targets::{Category, CleanupAction, CleanupTarget, CommandSpec, RiskTier};

/// One snapshot set Silt can manage.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Source {
    Snapper { config: String, subvolume: PathBuf },
    Timeshift,
    Zfs,
    Lvm,
    /// Windows Volume Shadow Copies (System Restore points), all drives.
    Vss,
}

impl Source {
    pub fn target_id(&self) -> String {
        match self {
            Source::Snapper { config, .. } => format!("snapshots-snapper-{config}"),
            Source::Timeshift => "snapshots-timeshift".into(),
            Source::Zfs => "snapshots-zfs".into(),
            Source::Lvm => "snapshots-lvm".into(),
            Source::Vss => "snapshots-restore-points".into(),
        }
    }

    /// Short name for lists: `Snapper (root)`.
    pub fn title(&self) -> String {
        match self {
            Source::Snapper { config, subvolume } => {
                format!("Snapper ({config}, {})", subvolume.display())
            }
            Source::Timeshift => "Timeshift".into(),
            Source::Zfs => "ZFS".into(),
            Source::Lvm => "LVM".into(),
            Source::Vss => "System Restore".into(),
        }
    }

    /// Read the snapshot list. Cheap: whatever size information the tool
    /// reports instantly is filled in; the rest waits for [`measure`].
    pub fn list(&self) -> Result<Listing, RunErr> {
        let mut listing = match self {
            Source::Snapper { config, subvolume } => snapper::list(config, subvolume),
            Source::Timeshift => timeshift::list(),
            Source::Zfs => zfs::list(),
            Source::Lvm => lvm::list(),
            Source::Vss => vss::list(),
        }?;
        listing.snaps.sort_by(|a, b| a.created.cmp(&b.created).then_with(|| a.key.cmp(&b.key)));
        Ok(listing)
    }

    /// Fill in the space each snapshot frees (slow: may walk whole
    /// snapshots). `report(index, bytes)` is called as each value lands;
    /// returns true when the values are now exact for any age cutoff.
    pub fn measure(
        &self,
        listing: &Listing,
        cancel: &AtomicBool,
        report: &mut dyn FnMut(usize, u64),
    ) -> bool {
        match self {
            Source::Snapper { subvolume, .. } => snapper::measure(subvolume, listing, cancel, report),
            Source::Timeshift => timeshift::measure(listing, cancel, report),
            Source::Zfs => zfs::measure(listing, cancel, report),
            Source::Lvm | Source::Vss => listing.exact,
        }
    }

    fn delete_commands(&self, doomed: &[&Snapshot]) -> Vec<CommandSpec> {
        match self {
            Source::Snapper { config, .. } => snapper::delete_commands(config, doomed),
            Source::Timeshift => timeshift::delete_commands(doomed),
            Source::Zfs => zfs::delete_commands(doomed),
            Source::Lvm => lvm::delete_commands(doomed),
            Source::Vss => vss::delete_commands(doomed),
        }
    }
}

/// One snapshot as the managing tool reports it.
#[derive(Debug, Clone)]
pub struct Snapshot {
    /// What the delete command takes: Snapper number, Timeshift name, full
    /// ZFS `dataset@snap`, LVM `vg/lv`, shadow copy `{GUID}`.
    pub key: String,
    /// Snapper config, ZFS dataset, LVM volume group, drive (empty for
    /// Timeshift).
    pub group: String,
    /// Creation time, Unix seconds.
    pub created: i64,
    pub label: String,
    /// Why this snapshot is never deleted, if it isn't.
    pub keep: Option<String>,
    /// Bytes deleting this snapshot frees, given every older (unkept)
    /// snapshot of its group goes too. None = not measured / unknowable.
    pub freed: Option<u64>,
}

#[derive(Debug, Clone, Default)]
pub struct Listing {
    /// Oldest first.
    pub snaps: Vec<Snapshot>,
    /// True when summing `freed` over an age cutoff gives the real figure;
    /// false when it's a lower bound (blocks shared only among the deleted
    /// snapshots are freed too, but aren't attributed to any one of them).
    pub exact: bool,
    /// Caveat shown under the estimates.
    pub note: Option<String>,
}

impl Listing {
    pub fn deletable(&self) -> impl Iterator<Item = &Snapshot> {
        self.snaps.iter().filter(|s| s.keep.is_none())
    }

    /// Snapshots an age cutoff would delete.
    pub fn doomed(&self, cutoff_ts: i64) -> Vec<&Snapshot> {
        self.deletable().filter(|s| s.created < cutoff_ts).collect()
    }

    pub fn estimate(&self, cutoff_ts: i64) -> Estimate {
        let doomed = self.doomed(cutoff_ts);
        Estimate {
            count: doomed.len(),
            bytes: doomed.iter().filter_map(|s| s.freed).sum(),
            unknown: doomed.iter().filter(|s| s.freed.is_none()).count(),
            exact: self.exact,
        }
    }
}

/// What an age cutoff would free.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Estimate {
    pub count: usize,
    pub bytes: u64,
    /// Doomed snapshots whose size isn't known (yet).
    pub unknown: usize,
    pub exact: bool,
}

impl Estimate {
    /// `3.1 GiB`, `≥ 3.1 GiB` (lower bound or partly unmeasured), `?`.
    pub fn display(&self) -> String {
        if self.count == 0 {
            return "—".into();
        }
        if self.unknown == self.count {
            return "?".into();
        }
        let size = crate::ui::human(self.bytes);
        if self.exact && self.unknown == 0 {
            size
        } else {
            format!("≥ {size}")
        }
    }
}

/// A chosen "older than" point.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cutoff {
    /// Snapshots created strictly before this Unix time are deleted.
    pub ts: i64,
    /// `older than 7 days`, `before 2026-10-01`.
    pub label: String,
}

/// The fixed choices the picker offers, in days.
pub const PRESET_DAYS: [u32; 6] = [1, 3, 7, 14, 30, 90];

impl Cutoff {
    pub fn days(n: u32, now: i64) -> Cutoff {
        Cutoff {
            ts: now - i64::from(n) * 86_400,
            label: format!("older than {n} day{}", if n == 1 { "" } else { "s" }),
        }
    }

    /// `7d`, `2w`, `3m` (30-day months), `1y`, or a date `2026-10-01`
    /// (local midnight: snapshots from before that day go).
    pub fn parse(s: &str, now: i64) -> Option<Cutoff> {
        let s = s.trim();
        if let Some(ts) = time::parse_local(s) {
            if ts > now {
                return None;
            }
            return Some(Cutoff { ts, label: format!("before {}", time::fmt_date(ts)) });
        }
        let unit = s.chars().last()?;
        let n: u32 = s[..s.len() - unit.len_utf8()].parse().ok()?;
        let days = match unit {
            'd' | 'D' => n,
            'w' | 'W' => n.checked_mul(7)?,
            'm' | 'M' => n.checked_mul(30)?,
            'y' | 'Y' => n.checked_mul(365)?,
            _ => return None,
        };
        (days > 0).then(|| Cutoff::days(days, now))
    }
}

// ---- detection + registry ----

/// Snapshot sets present on this system. Cheap (no root, no walking) and
/// memoized: the registry and the app both ask.
pub fn sources() -> &'static [Source] {
    static SOURCES: OnceLock<Vec<Source>> = OnceLock::new();
    SOURCES.get_or_init(crate::platform::snapshot_sources)
}

/// The Linux snapshot tools that are installed and in use.
pub fn linux_sources() -> Vec<Source> {
    use crate::platform::binary_exists;
    let mut out: Vec<Source> = Vec::new();
    if binary_exists("snapper") {
        out.extend(
            snapper::configs()
                .into_iter()
                .map(|(config, subvolume)| Source::Snapper { config, subvolume }),
        );
    }
    if binary_exists("timeshift") && std::path::Path::new("/etc/timeshift/timeshift.json").exists() {
        out.push(Source::Timeshift);
    }
    if binary_exists("zfs") && std::path::Path::new("/sys/module/zfs").exists() {
        out.push(Source::Zfs);
    }
    if binary_exists("lvs") && lvm::in_use() {
        out.push(Source::Lvm);
    }
    out
}

pub fn source_for(target_id: &str) -> Option<&'static Source> {
    sources().iter().find(|s| s.target_id() == target_id)
}

/// The not-yet-chosen target for a source: deletes nothing until a cutoff is
/// picked.
pub fn placeholder(src: &Source) -> CleanupTarget {
    CleanupTarget {
        id: src.target_id(),
        label: format!("{} snapshots", src.title()),
        category: Category::Snapshots,
        risk: RiskTier::Caution,
        paths: Vec::new(),
        size_bytes: None,
        action: CleanupAction::RunCommands(Vec::new()),
        description: format!(
            "System restore points made by {}. Choose an \"older than\" point to delete \
             every snapshot from before it.",
            src.title()
        ),
    }
}

pub fn placeholder_targets() -> Vec<CleanupTarget> {
    sources().iter().map(placeholder).collect()
}

/// The target for a chosen cutoff: exactly the snapshots it covers.
pub fn chosen_target(src: &Source, listing: &Listing, cutoff: &Cutoff) -> CleanupTarget {
    let doomed = listing.doomed(cutoff.ts);
    let est = listing.estimate(cutoff.ts);
    let keys: Vec<String> = doomed.iter().map(|s| short_key(s)).collect();
    let mut description = format!(
        "Delete {} {} snapshot(s) {} (frees {}): {}",
        doomed.len(),
        src.title(),
        cutoff.label,
        est.display(),
        keys.join(", ")
    );
    if let Some(oldest) = doomed.first() {
        description.push_str(&format!(" — oldest from {}", time::fmt_datetime(oldest.created)));
    }
    CleanupTarget {
        id: src.target_id(),
        label: format!("{} snapshots {} ({})", src.title(), cutoff.label, doomed.len()),
        category: Category::Snapshots,
        risk: RiskTier::Caution,
        paths: Vec::new(),
        size_bytes: Some(est.bytes),
        action: CleanupAction::RunCommands(src.delete_commands(&doomed)),
        description,
    }
}

/// Headless: list (prompting for sudo on the terminal if needed), measure,
/// and build the target for `cutoff`. None when nothing is that old.
pub fn resolve_headless(target_id: &str, cutoff: &Cutoff) -> anyhow::Result<Option<CleanupTarget>> {
    let src = source_for(target_id)
        .ok_or_else(|| anyhow::anyhow!("'{target_id}' is not a snapshot target"))?;
    let mut listing = match src.list() {
        Err(RunErr::NeedsAuth) if crate::platform::ELEVATES_INLINE => {
            eprintln!("Listing {} snapshots needs sudo.", src.title());
            if !crate::platform::admin_authenticate() {
                anyhow::bail!("sudo authentication failed");
            }
            src.list()
        }
        Err(RunErr::NeedsAuth) => {
            anyhow::bail!(
                "listing {} snapshots needs {}: run Silt as Administrator",
                src.title(),
                crate::platform::ADMIN_NAME
            )
        }
        r => r,
    }
    .map_err(|e| anyhow::anyhow!("listing {} snapshots: {e}", src.title()))?;
    if listing.doomed(cutoff.ts).is_empty() {
        return Ok(None);
    }
    eprintln!("Measuring {} snapshots…", src.title());
    let mut sizes: Vec<(usize, u64)> = Vec::new();
    let exact = src.measure(&listing, &AtomicBool::new(false), &mut |i, b| sizes.push((i, b)));
    for (i, b) in sizes {
        listing.snaps[i].freed = Some(b);
    }
    listing.exact |= exact;
    Ok(Some(chosen_target(src, &listing, cutoff)))
}

fn short_key(s: &Snapshot) -> String {
    match s.key.parse::<u64>() {
        Ok(n) => format!("#{n}"),
        Err(_) => s.key.clone(),
    }
}

// ---- privileged capture ----

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunErr {
    /// Reading the list needs root and sudo has no cached credentials.
    NeedsAuth,
    Failed(String),
}

impl std::fmt::Display for RunErr {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RunErr::NeedsAuth => write!(f, "needs {}", crate::platform::ADMIN_NAME),
            RunErr::Failed(e) => f.write_str(e),
        }
    }
}

/// Run a read-only command and capture stdout: as ourselves first, then
/// elevated without prompting (`sudo -n` — the TUI asks for credentials
/// separately). Where the OS can't elevate one command (Windows), a failure
/// as a regular user means Silt must be restarted as Administrator.
pub(crate) fn capture_priv(cmd: &str, args: &[&str]) -> Result<String, RunErr> {
    let direct = Command::new(cmd).args(args).env("LC_ALL", "C").output();
    let first_err = match direct {
        Ok(o) if o.status.success() => return Ok(String::from_utf8_lossy(&o.stdout).into_owned()),
        Ok(o) => last_line(&o.stderr).unwrap_or_else(|| format!("{cmd} exited with {}", o.status)),
        Err(e) => return Err(RunErr::Failed(format!("running {cmd}: {e}"))),
    };
    if crate::targets::is_root() {
        return Err(RunErr::Failed(first_err));
    }
    let mut env_args: Vec<String> = vec!["LC_ALL=C".into(), cmd.into()];
    env_args.extend(args.iter().map(|a| a.to_string()));
    let Some((program, full_args)) = crate::platform::elevated("env", &env_args, false) else {
        return Err(RunErr::NeedsAuth);
    };
    let out = Command::new(&program)
        .args(&full_args)
        .output()
        .map_err(|e| RunErr::Failed(format!("running {program}: {e}")))?;
    if out.status.success() {
        return Ok(String::from_utf8_lossy(&out.stdout).into_owned());
    }
    let stderr = String::from_utf8_lossy(&out.stderr);
    if crate::targets::is_sudo_auth_failure(&stderr) {
        return Err(RunErr::NeedsAuth);
    }
    Err(RunErr::Failed(last_line(&out.stderr).unwrap_or(first_err)))
}

fn last_line(bytes: &[u8]) -> Option<String> {
    String::from_utf8_lossy(bytes)
        .lines()
        .rev()
        .find(|l| !l.trim().is_empty())
        .map(|l| l.trim().to_string())
}

/// `btrfs filesystem du -s --raw <path>` → exclusive bytes.
pub(crate) fn btrfs_exclusive(path: &std::path::Path) -> Option<u64> {
    let p = path.to_string_lossy();
    let out = capture_priv("btrfs", &["filesystem", "du", "-s", "--raw", &p]).ok()?;
    parse_btrfs_du(&out)
}

fn parse_btrfs_du(out: &str) -> Option<u64> {
    // "     Total   Exclusive  Set shared  Filename"
    // "123456789     4096000   119000000  /path"
    out.lines()
        .skip_while(|l| !l.contains("Exclusive"))
        .nth(1)?
        .split_whitespace()
        .nth(1)?
        .parse()
        .ok()
}

pub(crate) fn cancelled(c: &AtomicBool) -> bool {
    c.load(Ordering::Relaxed)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snap(key: &str, created: i64, freed: Option<u64>, keep: bool) -> Snapshot {
        Snapshot {
            key: key.into(),
            group: "g".into(),
            created,
            label: key.into(),
            keep: keep.then(|| "kept".into()),
            freed,
        }
    }

    #[test]
    fn estimate_counts_only_older_unkept() {
        let l = Listing {
            snaps: vec![
                snap("1", 100, Some(10), false),
                snap("2", 200, Some(20), true),
                snap("3", 300, None, false),
                snap("4", 400, Some(40), false),
            ],
            exact: true,
            note: None,
        };
        let e = l.estimate(350);
        assert_eq!((e.count, e.bytes, e.unknown), (2, 10, 1));
        assert_eq!(e.display(), format!("≥ {}", crate::ui::human(10)));
        assert_eq!(l.estimate(150).display(), crate::ui::human(10));
        assert_eq!(l.estimate(50).display(), "—");
        let keys: Vec<_> = l.doomed(1000).iter().map(|s| s.key.clone()).collect();
        assert_eq!(keys, ["1", "3", "4"]);
    }

    #[test]
    fn cutoff_parsing() {
        let now = time::parse_local("2026-12-09 12:00:00").unwrap();
        assert_eq!(Cutoff::parse("7d", now).unwrap().ts, now - 7 * 86_400);
        assert_eq!(Cutoff::parse("2w", now).unwrap().ts, now - 14 * 86_400);
        let c = Cutoff::parse("2026-10-01", now).unwrap();
        assert_eq!(c.label, "before 2026-10-01");
        assert_eq!(c.ts, time::parse_local("2026-10-01").unwrap());
        assert!(Cutoff::parse("2027-01-01", now).is_none(), "future dates refused");
        assert!(Cutoff::parse("0d", now).is_none());
        assert!(Cutoff::parse("abc", now).is_none());
        assert!(Cutoff::parse("", now).is_none());
    }

    #[test]
    fn btrfs_du_parse() {
        let out = "     Total   Exclusive  Set shared  Filename\n\
                   1234567890    4096000  1200000000  /.snapshots/5/snapshot\n";
        assert_eq!(parse_btrfs_du(out), Some(4_096_000));
        assert_eq!(parse_btrfs_du("garbage"), None);
    }
}
