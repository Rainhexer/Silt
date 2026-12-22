//! Health findings for the System tab: things on this machine worth a look,
//! each with an optional jump to where it can be fixed.
//!
//! Two sources feed the list:
//! - [`from_state`]: derived on every render from data Silt already holds
//!   (mount usage, sized cleanup targets). Instant, always current.
//! - `platform::health_checks`: OS probes (failed services, pending reboot)
//!   that spawn commands, so they run on a background thread at startup and
//!   on refresh.

use crate::scanner::mounts::MountInfo;
use crate::targets::{Category, CleanupTarget};
use crate::ui::human;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Severity {
    Critical,
    Warning,
    Info,
}

/// Where a finding can be dealt with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Jump {
    /// The Targets tab, cursor on this target id.
    Target(String),
    /// The Targets tab, cursor left where it is.
    Targets,
}

#[derive(Debug, Clone)]
pub struct Finding {
    pub severity: Severity,
    pub title: String,
    /// Second line: what to do about it, or more detail.
    pub hint: Option<String>,
    pub jump: Option<Jump>,
}

impl Finding {
    pub fn new(severity: Severity, title: impl Into<String>) -> Self {
        Finding { severity, title: title.into(), hint: None, jump: None }
    }

    pub fn hint(mut self, hint: impl Into<String>) -> Self {
        self.hint = Some(hint.into());
        self
    }

    pub fn jump(mut self, jump: Jump) -> Self {
        self.jump = Some(jump);
        self
    }
}

const GIB: u64 = 1 << 30;

/// Disk-full thresholds (fraction used).
const DISK_CRITICAL: f64 = 0.95;
const DISK_WARNING: f64 = 0.85;
const INODE_CRITICAL: f64 = 0.95;
const INODE_WARNING: f64 = 0.85;

/// Findings derived from mounts and cleanup targets.
pub fn from_state(mounts: &[MountInfo], targets: &[CleanupTarget]) -> Vec<Finding> {
    let mut out = Vec::new();
    out.extend(disk_findings(mounts));
    out.extend(target_findings(targets));
    out
}

fn disk_findings(mounts: &[MountInfo]) -> Vec<Finding> {
    let mut out = Vec::new();
    for m in mounts.iter().filter(|m| !m.is_remote()) {
        let path = m.mount_point.display();
        let frac = m.used_fraction();
        let severity = if frac >= DISK_CRITICAL {
            Some(Severity::Critical)
        } else if frac >= DISK_WARNING {
            Some(Severity::Warning)
        } else {
            None
        };
        if let Some(severity) = severity {
            out.push(
                Finding::new(
                    severity,
                    format!(
                        "{path} is {:.0}% full — {} free",
                        frac * 100.0,
                        human(m.available_bytes)
                    ),
                )
                .hint("Review what can go in Targets")
                .jump(Jump::Targets),
            );
        }
        if let Some(ifrac) = m.inode_fraction() {
            let severity = if ifrac >= INODE_CRITICAL {
                Some(Severity::Critical)
            } else if ifrac >= INODE_WARNING {
                Some(Severity::Warning)
            } else {
                None
            };
            if let Some(severity) = severity {
                out.push(
                    Finding::new(
                        severity,
                        format!("{path} has used {:.0}% of its inodes", ifrac * 100.0),
                    )
                    .hint(format!(
                        "{} files left before writes fail, whatever the free space — \
                         lots of small files (caches, node_modules) are the usual cause",
                        m.inodes_free
                    )),
                );
            }
        }
    }
    out
}

/// Cleanup targets big enough to call out. Only sized targets count, so these
/// appear as background sizing finishes.
fn target_findings(targets: &[CleanupTarget]) -> Vec<Finding> {
    let mut out = Vec::new();
    for t in targets {
        let size = t.size_bytes.unwrap_or(0);
        let jump = Jump::Target(t.id.clone());
        let finding = match t.id.as_str() {
            "journal-vacuum" if size >= GIB => Some(
                Finding::new(Severity::Warning, format!("System journal: {} can be vacuumed", human(size)))
                    .hint(t.label.clone()),
            ),
            "old-kernels" => Some(
                Finding::new(Severity::Info, format!("{} still installed", t.label))
                    .hint("Each one keeps its modules and initramfs on disk"),
            ),
            id if id.starts_with("coredumps-") && size > 0 => Some(
                Finding::new(Severity::Info, format!("Core dumps: {}", human(size)))
                    .hint("Crash dumps are only useful while debugging the crash"),
            ),
            "trash" if size >= GIB => {
                Some(Finding::new(Severity::Info, format!("Trash holds {}", human(size))))
            }
            _ if t.category == Category::PackageManager
                && t.id.ends_with("-cache")
                && size >= 2 * GIB =>
            {
                Some(Finding::new(Severity::Info, format!("{}: {}", t.label, human(size))))
            }
            _ => None,
        };
        out.extend(finding.map(|f| f.jump(jump)));
    }
    out
}

/// Merge both sources, most severe first (stable within a severity).
pub fn merge(mut state: Vec<Finding>, platform: &[Finding]) -> Vec<Finding> {
    state.extend(platform.iter().cloned());
    state.sort_by_key(|f| f.severity);
    state
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scanner::mounts::MountKind;
    use std::path::PathBuf;

    fn mount(used: u64, total: u64, inodes: (u64, u64)) -> MountInfo {
        MountInfo {
            device: "/dev/x".into(),
            mount_point: PathBuf::from("/"),
            fs_type: "ext4".into(),
            kind: MountKind::Local,
            total_bytes: total,
            available_bytes: total - used,
            used_bytes: used,
            aliases: Vec::new(),
            inodes_total: inodes.0,
            inodes_free: inodes.1,
        }
    }

    #[test]
    fn disk_thresholds() {
        assert!(disk_findings(&[mount(50, 100, (0, 0))]).is_empty());
        assert_eq!(disk_findings(&[mount(90, 100, (0, 0))])[0].severity, Severity::Warning);
        assert_eq!(disk_findings(&[mount(97, 100, (0, 0))])[0].severity, Severity::Critical);
    }

    #[test]
    fn inodes_only_when_fixed_table() {
        // Dynamic inode filesystems report 0 total: never flagged.
        assert!(disk_findings(&[mount(10, 100, (0, 0))]).is_empty());
        let f = disk_findings(&[mount(10, 100, (1000, 20))]);
        assert_eq!(f.len(), 1);
        assert_eq!(f[0].severity, Severity::Critical);
    }

    #[test]
    fn remote_mounts_ignored() {
        let mut m = mount(99, 100, (0, 0));
        m.kind = MountKind::Cloud;
        assert!(disk_findings(&[m]).is_empty());
    }

    #[test]
    fn merge_sorts_by_severity() {
        let state = vec![Finding::new(Severity::Info, "a")];
        let platform = [Finding::new(Severity::Critical, "b"), Finding::new(Severity::Warning, "c")];
        let titles: Vec<String> = merge(state, &platform).into_iter().map(|f| f.title).collect();
        assert_eq!(titles, ["b", "c", "a"]);
    }
}
