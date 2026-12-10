//! Platform layer: the only place Silt knows which OS it runs on.
//!
//! Everything outside `platform/` is platform-agnostic. Each supported OS has
//! one backend module (`linux/`, `macos/`, …) that implements the [`Platform`]
//! trait. Exactly one backend is compiled into a given binary, chosen by
//! `#[cfg(target_os)]` below, so a macOS build carries no Linux code and vice
//! versa.
//!
//! The rest of the crate never names a backend: it calls the free functions
//! in this module, which forward to [`Current`].
//!
//! Adding a platform: see `docs/PLATFORMS.md`. In short — create
//! `platform/<os>/mod.rs`, implement [`Platform`] for a unit struct, and add
//! one `cfg` line to the backend selection below. The compiler lists anything
//! that's missing.

use std::path::{Path, PathBuf};
use std::process::Command;

use serde::Serialize;

use crate::apps::InstalledApp;
use crate::config::Config;
use crate::packages::Package;
use crate::targets::CleanupTarget;

// ---- OS layer: privileges, file identity, permissions, local time ----
//
// Shared by every backend of one OS family, so it sits beside the backends
// rather than in them. Both implementations export the same items; the
// list below is the contract.

#[cfg(unix)]
pub mod unix;
#[cfg(unix)]
use self::unix as os;
#[cfg(windows)]
use self::windows::sys as os;

pub use self::os::{
    admin_authenticate, admin_cached, admin_empty_command, admin_refresh, admin_remove_command,
    device_id, dir_key, elevated, file_size, is_in_use, is_root, local_offset, make_tree_writable,
    path_needs_root, restart_elevated, terminate, ADMIN_NAME, ADMIN_NOTE, ADMIN_PREFIX, ADMIN_SHORT,
    ELEVATES_INLINE, GRANT_ACTION, GRANT_HELP, NEEDS_ADMIN_CELL, ROOT_LABEL, ROOT_NOTE,
    SNAP_AUTH_NOTE,
};

// ---- backend selection: the one place that maps an OS to its backend ----

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
pub type Current = linux::Linux;

#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
pub type Current = macos::MacOs;

#[cfg(target_os = "windows")]
mod windows;
#[cfg(target_os = "windows")]
pub type Current = windows::Windows;

#[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
compile_error!(
    "Silt has no backend for this OS yet. See docs/PLATFORMS.md to add one \
     (implement the `Platform` trait in src/platform/<os>/)."
);

/// The platform-specific part of the system profile (package manager, init
/// system, sandboxed app stores, developer tooling, …).
pub type Details = <Current as Platform>::Details;

/// The contract every OS backend fulfils. Methods are associated functions
/// (no `self`): a backend is a namespace, not an object.
pub trait Platform {
    /// Short OS key: `"linux"`, `"macos"`, `"windows"`. Matches the release
    /// asset naming.
    const NAME: &'static str;

    /// Command that opens a path in the desktop file manager.
    const OPEN_COMMAND: &'static str;

    /// Platform-specific profile fields. Serialized flat into `--profile`
    /// and `--json` output alongside the shared fields.
    type Details: Clone + Serialize + Send + 'static;

    /// Probe the system for platform-specific facts. Called once at startup.
    fn detect() -> Self::Details;

    /// Rows for the System tab, after the shared OS/kernel rows.
    fn info_rows(details: &Self::Details) -> Vec<InfoRow>;

    /// Cleanup targets only this platform has (package manager caches,
    /// system logs, trash, …). Shared targets (user caches, containers) are
    /// added by `targets::build_registry`.
    fn targets(profile: &SystemProfile, config: &Config) -> Vec<CleanupTarget>;

    /// Installed-package inventory for the Packages tab, plus warnings for
    /// sources that had to be skipped.
    fn packages(profile: &SystemProfile) -> (Vec<Package>, Vec<String>);

    /// True when this backend can list applications for the Apps tab. The
    /// tab is hidden everywhere else.
    const HAS_APPS: bool = false;

    /// Installed applications with their leftover files, for the Apps tab's
    /// deep uninstall, plus warnings for anything that had to be skipped.
    fn apps() -> (Vec<InstalledApp>, Vec<String>) {
        (Vec::new(), Vec::new())
    }

    /// Ask a running app to quit before it is removed. Returns a log line
    /// when it was running.
    fn quit_app(_app: &InstalledApp) -> Option<String> {
        None
    }

    /// A permission the OS withholds from this process that limits Silt
    /// (macOS: Full Disk Access). None when nothing is missing.
    fn access_issue() -> Option<AccessIssue> {
        None
    }

    /// Open the OS settings page where `access_issue` can be fixed.
    fn open_access_settings() -> std::io::Result<()> {
        Ok(())
    }

    /// Well-known subdirectories of the user cache dir (`dirs::cache_dir()`),
    /// as `(relative path, label)`. Each becomes its own Safe target.
    fn known_user_caches() -> &'static [(&'static str, &'static str)];

    /// Top-level cache dirs the catch-all "other caches" target must never
    /// touch (OS-owned, or cleaned by a dedicated target).
    fn skip_user_cache(_name: &str) -> bool {
        false
    }

    /// Per-user data a removed package may leave behind, by exact name.
    fn leftover_dirs(home: &Path, name: &str) -> Vec<PathBuf>;

    /// Default `scan.exclude_paths`: pseudo-filesystems and mount roots.
    fn default_scan_excludes() -> Vec<PathBuf>;

    /// Default `scan.default_root`: what the Directories tab scans.
    fn default_scan_root() -> PathBuf {
        PathBuf::from("/")
    }

    /// Folders directly under `~` the project-artifact search must not enter
    /// (app data that holds `node_modules` belonging to installed apps).
    fn skip_home_dir(_name: &str) -> bool {
        false
    }

    /// Cloud-sync folders that aren't mounts (OneDrive, Nextcloud, Dropbox
    /// virtual files). Treated like remote mounts: never searched for
    /// project artifacts, since deleting there deletes on every device.
    fn cloud_folders() -> Vec<PathBuf> {
        Vec::new()
    }

    /// Snapshot / restore-point sets present on this system.
    fn snapshot_sources() -> Vec<crate::snapshots::Source> {
        Vec::new()
    }

    /// Paths that must never be handed to a recursive delete.
    fn protected_paths(home: Option<&Path>) -> Vec<PathBuf>;

    /// Mounts to hide from the System tab and scan exclusions (pseudo-fs,
    /// OS-internal volumes).
    fn hide_mount(mount_point: &Path, fs_type: &str) -> bool;
}

/// A missing OS permission, shown to the user as a startup popup.
pub struct AccessIssue {
    /// Name of the app that needs the permission (the host terminal).
    pub app: String,
}

/// One row of the System tab.
pub enum InfoRow {
    Text(&'static str, String),
    Flag(&'static str, bool),
    Gap,
}

// ---- shared system profile ----

/// What Silt knows about the machine. The shared fields come from `sysinfo`
/// and work everywhere; `details` is filled by the active backend.
#[derive(Debug, Clone, Serialize)]
pub struct SystemProfile {
    /// Backend key (`Platform::NAME`).
    pub platform: &'static str,
    pub os_id: String,
    pub os_name: String,
    pub os_version: Option<String>,
    pub kernel: String,
    pub arch: String,
    pub hostname: String,
    pub has_docker: bool,
    pub has_podman: bool,
    #[serde(flatten)]
    pub details: Details,
}

impl SystemProfile {
    pub fn detect() -> Self {
        use sysinfo::System;
        SystemProfile {
            platform: Current::NAME,
            os_id: System::distribution_id(),
            os_name: System::long_os_version()
                .or_else(System::name)
                .unwrap_or_else(|| "unknown".into()),
            os_version: System::os_version(),
            kernel: System::kernel_version().unwrap_or_else(|| "unknown".into()),
            arch: System::cpu_arch(),
            hostname: System::host_name().unwrap_or_else(|| "unknown".into()),
            has_docker: binary_exists("docker"),
            has_podman: binary_exists("podman"),
            details: Current::detect(),
        }
    }
}

// ---- forwarding API used by the rest of the crate ----

pub fn info_rows(profile: &SystemProfile) -> Vec<InfoRow> {
    Current::info_rows(&profile.details)
}

pub fn targets(profile: &SystemProfile, config: &Config) -> Vec<CleanupTarget> {
    Current::targets(profile, config)
}

pub fn packages(profile: &SystemProfile) -> (Vec<Package>, Vec<String>) {
    Current::packages(profile)
}

pub fn has_apps() -> bool {
    Current::HAS_APPS
}

pub fn apps() -> (Vec<InstalledApp>, Vec<String>) {
    Current::apps()
}

pub fn quit_app(app: &InstalledApp) -> Option<String> {
    Current::quit_app(app)
}

pub fn access_issue() -> Option<AccessIssue> {
    Current::access_issue()
}

pub fn open_access_settings() -> std::io::Result<()> {
    Current::open_access_settings()
}

pub fn known_user_caches() -> &'static [(&'static str, &'static str)] {
    Current::known_user_caches()
}

pub fn skip_user_cache(name: &str) -> bool {
    Current::skip_user_cache(name)
}

pub fn leftover_dirs(name: &str) -> Vec<PathBuf> {
    let Some(home) = dirs::home_dir() else {
        return Vec::new();
    };
    Current::leftover_dirs(&home, &name.to_lowercase())
        .into_iter()
        .filter(|p| p.exists())
        .collect()
}

pub fn default_scan_excludes() -> Vec<PathBuf> {
    Current::default_scan_excludes()
}

pub fn default_scan_root() -> PathBuf {
    Current::default_scan_root()
}

pub fn skip_home_dir(name: &str) -> bool {
    Current::skip_home_dir(name)
}

pub fn cloud_folders() -> Vec<PathBuf> {
    Current::cloud_folders()
}

pub fn snapshot_sources() -> Vec<crate::snapshots::Source> {
    Current::snapshot_sources()
}

pub fn protected_paths() -> Vec<PathBuf> {
    Current::protected_paths(dirs::home_dir().as_deref())
}

pub fn hide_mount(mount_point: &Path, fs_type: &str) -> bool {
    Current::hide_mount(mount_point, fs_type)
}

/// Open a path in the desktop file manager (non-blocking).
pub fn open_in_file_manager(path: &Path) -> std::io::Result<&'static str> {
    Command::new(Current::OPEN_COMMAND)
        .arg(path)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map(|_| Current::OPEN_COMMAND)
}

// ---- small helpers every backend uses ----

/// True when `name` is an executable on `PATH` (`name.exe` and friends on
/// Windows).
pub fn binary_exists(name: &str) -> bool {
    let Some(path_var) = std::env::var_os("PATH") else {
        return false;
    };
    std::env::split_paths(&path_var).any(|dir| {
        os::EXE_SUFFIXES
            .iter()
            .any(|ext| dir.join(format!("{name}{ext}")).is_file())
    })
}

/// Run a command with a C locale (parsers depend on English field names and
/// `.` decimal separators) and capture stdout. None on spawn failure or
/// non-zero exit.
pub fn run_capture(cmd: &str, args: &[&str]) -> Option<String> {
    let output = Command::new(cmd)
        .args(args)
        .env("LC_ALL", "C")
        .output()
        .ok()?;
    if output.status.success() {
        Some(String::from_utf8_lossy(&output.stdout).into_owned())
    } else {
        None
    }
}

/// True when a directory exists and has at least one entry.
pub fn dir_has_entries(path: &Path) -> bool {
    std::fs::read_dir(path)
        .map(|mut rd| rd.next().is_some())
        .unwrap_or(false)
}
