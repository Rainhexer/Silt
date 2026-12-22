//! Linux health probes: failed systemd units, pending reboot.

use std::path::Path;

use super::{InitSystem, LinuxDetails};
use crate::health::{Finding, Severity};
use crate::platform::{binary_exists, run_capture};

pub fn checks(d: &LinuxDetails) -> Vec<Finding> {
    let mut out = Vec::new();
    if d.init_system == InitSystem::Systemd && binary_exists("systemctl") {
        out.extend(failed_units(&[], "system", "systemctl status"));
        out.extend(failed_units(&["--user"], "user", "systemctl --user status"));
    }
    out.extend(pending_reboot());
    out
}

/// Units systemd reports as failed, in one finding per scope.
fn failed_units(scope: &[&str], label: &str, status_cmd: &str) -> Option<Finding> {
    let mut args = scope.to_vec();
    args.extend(["--failed", "--no-legend", "--plain", "--no-pager"]);
    let out = run_capture("systemctl", &args)?;
    let units = parse_failed_units(&out);
    let first = units.first()?;
    let title = match units.len() {
        1 => format!("Failed {label} unit: {first}"),
        n => format!("{n} failed {label} units: {}", units.join(", ")),
    };
    Some(Finding::new(Severity::Warning, title).hint(format!("See why: {status_cmd} {first}")))
}

fn parse_failed_units(out: &str) -> Vec<String> {
    out.lines()
        // Older systemd prints a "●" marker even with --plain.
        .map(|l| l.trim_start_matches(|c: char| c == '●' || c.is_whitespace()))
        .filter_map(|l| l.split_whitespace().next())
        .map(String::from)
        .collect()
}

/// The kernel was upgraded but the old one is still running.
fn pending_reboot() -> Option<Finding> {
    // Debian/Ubuntu: set by update-notifier after upgrades that need it.
    if Path::new("/run/reboot-required").exists() {
        let pkgs = std::fs::read_to_string("/run/reboot-required.pkgs").unwrap_or_default();
        let mut f = Finding::new(Severity::Warning, "Reboot required after updates");
        let pkgs: Vec<&str> = pkgs.split_whitespace().collect();
        if !pkgs.is_empty() {
            f = f.hint(format!("Updated: {}", pkgs.join(", ")));
        }
        return Some(f);
    }
    // Arch and friends remove the running kernel's modules on upgrade: if its
    // module dir is gone while others exist, a newer kernel is waiting.
    let running = std::fs::read_to_string("/proc/sys/kernel/osrelease").ok()?;
    let running = running.trim();
    let modules = ["/usr/lib/modules", "/lib/modules"]
        .into_iter()
        .map(Path::new)
        .find(|p| p.is_dir())?;
    if kernel_replaced(modules, running) {
        return Some(
            Finding::new(Severity::Warning, "Kernel updated — reboot to switch to it")
                .hint(format!(
                    "Running {running}, whose modules were removed: new devices may not work"
                )),
        );
    }
    None
}

fn kernel_replaced(modules: &Path, running: &str) -> bool {
    if modules.join(running).is_dir() {
        return false;
    }
    std::fs::read_dir(modules)
        .map(|rd| rd.flatten().any(|e| e.path().is_dir()))
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_plain_and_bulleted() {
        let out = "foo.service loaded failed failed Foo\n\
                   ● bar.mount   loaded failed failed Bar\n";
        assert_eq!(parse_failed_units(out), ["foo.service", "bar.mount"]);
        assert!(parse_failed_units("").is_empty());
    }

    #[test]
    fn detects_replaced_kernel() {
        let dir = std::env::temp_dir().join(format!("silt-mod-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("6.2.0-new")).unwrap();
        assert!(kernel_replaced(&dir, "6.1.0-old"));
        assert!(!kernel_replaced(&dir, "6.2.0-new"));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
