//! Linux backend: distro package managers, systemd journal, Flatpak, Snap.

mod flatpak;
mod health;
mod package_cache;
mod packages;
mod system_logs;

use std::fmt;
use std::path::{Path, PathBuf};

use serde::Serialize;

use crate::config::Config;
use crate::packages::Package;
use crate::platform::{binary_exists, InfoRow, Platform, SystemProfile};
use crate::targets::CleanupTarget;

pub struct Linux;

impl Platform for Linux {
    const NAME: &'static str = "linux";
    const OPEN_COMMAND: &'static str = "xdg-open";

    type Details = LinuxDetails;

    fn detect() -> LinuxDetails {
        LinuxDetails {
            package_manager: detect_package_manager(),
            init_system: detect_init_system(),
            has_flatpak: binary_exists("flatpak"),
            has_snap: binary_exists("snap"),
            has_nix: binary_exists("nix-store") || Path::new("/nix/store").is_dir(),
            desktop_env: detect_desktop_env(),
        }
    }

    fn info_rows(d: &LinuxDetails) -> Vec<InfoRow> {
        vec![
            InfoRow::Text("Package manager", d.package_manager.to_string()),
            InfoRow::Text("Init system", d.init_system.to_string()),
            InfoRow::Text(
                "Desktop",
                d.desktop_env
                    .clone()
                    .unwrap_or_else(|| "none (headless?)".into()),
            ),
            InfoRow::Gap,
            InfoRow::Flag("Flatpak", d.has_flatpak),
            InfoRow::Flag("Snap", d.has_snap),
            InfoRow::Flag("Nix", d.has_nix),
        ]
    }

    fn health_checks(profile: &SystemProfile) -> Vec<crate::health::Finding> {
        health::checks(&profile.details)
    }

    fn targets(profile: &SystemProfile, config: &Config) -> Vec<CleanupTarget> {
        let d = &profile.details;
        let mut targets = Vec::new();
        targets.extend(package_cache::detect(d));
        targets.extend(system_logs::detect(d, config));
        targets.extend(flatpak::detect(d));
        targets
    }

    fn packages(profile: &SystemProfile) -> (Vec<Package>, Vec<String>) {
        packages::list_installed(&profile.details)
    }

    fn known_user_caches() -> &'static [(&'static str, &'static str)] {
        &[
            ("mozilla", "Firefox cache"),
            ("chromium", "Chromium cache"),
            ("google-chrome", "Chrome cache"),
            ("BraveSoftware", "Brave cache"),
            ("thumbnails", "Thumbnail cache"),
            ("pip", "pip cache"),
            ("yarn", "Yarn cache"),
            ("pnpm", "pnpm store cache"),
            ("go-build", "Go build cache"),
            ("mesa_shader_cache", "Mesa shader cache"),
            ("nvidia", "NVIDIA shader cache"),
            ("fontconfig", "Fontconfig cache"),
        ]
    }

    fn leftover_dirs(home: &Path, name: &str) -> Vec<PathBuf> {
        vec![
            home.join(".cache").join(name),
            home.join(".config").join(name),
            home.join(".local/share").join(name),
        ]
    }

    fn default_scan_excludes() -> Vec<PathBuf> {
        ["/mnt", "/run/media", "/proc", "/sys", "/dev"]
            .into_iter()
            .map(PathBuf::from)
            .collect()
    }

    fn protected_paths(home: Option<&Path>) -> Vec<PathBuf> {
        let mut paths: Vec<PathBuf> = [
            "/bin", "/boot", "/dev", "/etc", "/home", "/lib", "/lib64", "/opt", "/proc", "/root",
            "/run", "/sbin", "/srv", "/sys", "/usr", "/var",
        ]
        .into_iter()
        .map(PathBuf::from)
        .collect();
        paths.extend(home.map(Path::to_path_buf));
        paths
    }

    fn hide_mount(_mount_point: &Path, fs_type: &str) -> bool {
        matches!(fs_type, "tmpfs" | "devtmpfs" | "overlay" | "squashfs")
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct LinuxDetails {
    pub package_manager: PackageManager,
    pub init_system: InitSystem,
    pub has_flatpak: bool,
    pub has_snap: bool,
    pub has_nix: bool,
    pub desktop_env: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum PackageManager {
    Pacman,
    Apt,
    Dnf,
    Zypper,
    Nix,
    Unknown,
}

impl fmt::Display for PackageManager {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let s = match self {
            PackageManager::Pacman => "pacman",
            PackageManager::Apt => "apt",
            PackageManager::Dnf => "dnf",
            PackageManager::Zypper => "zypper",
            PackageManager::Nix => "nix",
            PackageManager::Unknown => "unknown",
        };
        f.write_str(s)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum InitSystem {
    Systemd,
    Other,
}

impl fmt::Display for InitSystem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            InitSystem::Systemd => f.write_str("systemd"),
            InitSystem::Other => f.write_str("other"),
        }
    }
}

fn detect_package_manager() -> PackageManager {
    // Order matters: some distros ship multiple (e.g. Arch containers with apt
    // installed for cross-builds). First match wins.
    let candidates = [
        ("pacman", PackageManager::Pacman),
        ("apt", PackageManager::Apt),
        ("dnf", PackageManager::Dnf),
        ("zypper", PackageManager::Zypper),
        ("nix-env", PackageManager::Nix),
    ];
    for (bin, pm) in candidates {
        if binary_exists(bin) {
            return pm;
        }
    }
    PackageManager::Unknown
}

fn detect_init_system() -> InitSystem {
    if Path::new("/run/systemd/system").is_dir() {
        InitSystem::Systemd
    } else {
        InitSystem::Other
    }
}

fn detect_desktop_env() -> Option<String> {
    for var in ["XDG_CURRENT_DESKTOP", "DESKTOP_SESSION"] {
        if let Ok(value) = std::env::var(var) {
            if !value.is_empty() {
                return Some(value);
            }
        }
    }
    None
}
