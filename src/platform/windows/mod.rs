//! Windows backend: temp and cache folders Windows never empties, update and
//! upgrade leftovers, crash dumps, GPU shader caches, browser and Electron
//! caches, restore points, and the installed-programs list (registry) plus
//! Scoop for the Packages tab.

mod packages;
pub(super) mod sys;
mod targets;

use std::path::{Path, PathBuf};

use serde::Serialize;

use crate::config::Config;
use crate::packages::Package;
use crate::platform::{binary_exists, InfoRow, Platform, SystemProfile};
use crate::targets::CleanupTarget;

pub struct Windows;

impl Platform for Windows {
    const NAME: &'static str = "windows";
    const OPEN_COMMAND: &'static str = "explorer";

    type Details = WinDetails;

    fn detect() -> WinDetails {
        let system_drive = system_drive();
        let windows_dir = std::env::var_os("SystemRoot")
            .map(PathBuf::from)
            .unwrap_or_else(|| system_drive.join("Windows"));
        let scoop_root = std::env::var_os("SCOOP")
            .map(PathBuf::from)
            .or_else(|| dirs::home_dir().map(|h| h.join("scoop")))
            .filter(|p| p.join("apps").is_dir());
        let choco_root = std::env::var_os("ChocolateyInstall")
            .map(PathBuf::from)
            .or_else(|| program_data().map(|p| p.join("chocolatey")))
            .filter(|p| p.join("lib").is_dir());
        WinDetails {
            hibernation: system_drive.join("hiberfil.sys").symlink_metadata().is_ok(),
            has_winget: binary_exists("winget"),
            has_wsl: windows_dir.join("System32").join("wsl.exe").is_file(),
            steam_root: targets::steam_root(),
            elevated: sys::is_root(),
            scoop_root,
            choco_root,
            windows_dir,
            system_drive,
        }
    }

    fn info_rows(d: &WinDetails) -> Vec<InfoRow> {
        let mut managers: Vec<&str> = Vec::new();
        if d.has_winget {
            managers.push("winget");
        }
        if d.scoop_root.is_some() {
            managers.push("scoop");
        }
        if d.choco_root.is_some() {
            managers.push("chocolatey");
        }
        vec![
            InfoRow::Text(
                "Package managers",
                if managers.is_empty() { "none".into() } else { managers.join(", ") },
            ),
            InfoRow::Text("System drive", d.system_drive.display().to_string()),
            InfoRow::Gap,
            InfoRow::Flag("Administrator", d.elevated),
            InfoRow::Flag("Hibernation file", d.hibernation),
            InfoRow::Flag("WSL", d.has_wsl),
            InfoRow::Flag("Steam", d.steam_root.is_some()),
        ]
    }

    fn targets(profile: &SystemProfile, _config: &Config) -> Vec<CleanupTarget> {
        targets::detect(&profile.details)
    }

    fn packages(profile: &SystemProfile) -> (Vec<Package>, Vec<String>) {
        packages::list_installed(&profile.details)
    }

    /// Relative to `%LOCALAPPDATA%` (`dirs::cache_dir()` on Windows). Only
    /// exact cache folders: LocalAppData also holds installed programs and
    /// app state, so nothing broader may be named here.
    fn known_user_caches() -> &'static [(&'static str, &'static str)] {
        &[
            ("npm-cache/_cacache", "npm cache"),
            ("pip/Cache", "pip cache"),
            ("Yarn/Cache", "Yarn cache"),
            ("pnpm-cache", "pnpm metadata cache"),
            ("go-build", "Go build cache"),
            ("NuGet/v3-cache", "NuGet HTTP cache"),
            ("NuGet/plugins-cache", "NuGet plugin cache"),
            ("ms-playwright", "Playwright browsers"),
            ("node-gyp/Cache", "node-gyp headers"),
            ("electron/Cache", "Electron download cache"),
            ("electron-builder/Cache", "electron-builder cache"),
            ("Microsoft/vscode-cpptools/ipch", "VS Code C++ IntelliSense cache"),
            ("Unity/cache", "Unity asset cache"),
            ("D3DSCache", "DirectX shader cache"),
            ("NVIDIA/DXCache", "NVIDIA DirectX shader cache"),
            ("NVIDIA/GLCache", "NVIDIA OpenGL shader cache"),
            ("AMD/DxCache", "AMD DirectX shader cache"),
            ("AMD/DxcCache", "AMD DXC shader cache"),
            ("AMD/VkCache", "AMD Vulkan shader cache"),
            ("AMD/GLCache", "AMD OpenGL shader cache"),
            ("Intel/ShaderCache", "Intel shader cache"),
            ("Microsoft/Windows/INetCache", "Internet cache (WebView, legacy IE)"),
            ("CrashDumps", "Application crash dumps"),
            ("Microsoft/Windows/WER/ReportArchive", "Error reports (sent)"),
            ("Microsoft/Windows/WER/ReportQueue", "Error reports (queued)"),
            ("SquirrelTemp", "Squirrel installer leftovers"),
        ]
    }

    /// `%LOCALAPPDATA%` is where Windows apps keep their state and often
    /// their whole install, not a disposable cache: no catch-all target.
    fn skip_user_cache(_name: &str) -> bool {
        true
    }

    fn leftover_dirs(home: &Path, name: &str) -> Vec<PathBuf> {
        ["AppData/Roaming", "AppData/Local", "AppData/LocalLow"]
            .into_iter()
            .map(|base| home.join(base).join(name))
            .collect()
    }

    fn default_scan_excludes() -> Vec<PathBuf> {
        // Shadow-copy storage and restore metadata: access is always denied.
        vec![system_drive().join("System Volume Information")]
    }

    fn default_scan_root() -> PathBuf {
        system_drive()
    }

    fn skip_home_dir(name: &str) -> bool {
        // AppData holds installed Electron apps (their `node_modules` sit
        // next to a package.json). Cloud folders whose client doesn't
        // register a sync root are caught by name.
        matches!(name, "AppData" | "scoop" | "MicrosoftEdgeBackups" | "Dropbox" | "Nextcloud")
            || name.starts_with("OneDrive")
            || name.starts_with("iCloud")
            || name.starts_with("Google Drive")
    }

    /// Sync roots registered with the Windows Cloud Files API (OneDrive,
    /// Nextcloud, Dropbox, Google Drive, iCloud, …).
    fn cloud_folders() -> Vec<PathBuf> {
        let Ok(manager) = winreg::RegKey::predef(winreg::enums::HKEY_LOCAL_MACHINE)
            .open_subkey("SOFTWARE\\Microsoft\\Windows\\CurrentVersion\\Explorer\\SyncRootManager")
        else {
            return Vec::new();
        };
        manager
            .enum_keys()
            .flatten()
            .filter_map(|provider| manager.open_subkey(format!("{provider}\\UserSyncRoots")).ok())
            .flat_map(|roots| {
                roots
                    .enum_values()
                    .flatten()
                    .filter_map(|(name, _)| roots.get_value::<String, _>(&name).ok())
                    .collect::<Vec<_>>()
            })
            .map(|p| PathBuf::from(p.trim_end_matches(['\\', '\0'])))
            .collect()
    }

    fn snapshot_sources() -> Vec<crate::snapshots::Source> {
        if binary_exists("vssadmin") {
            vec![crate::snapshots::Source::Vss]
        } else {
            Vec::new()
        }
    }

    fn protected_paths(home: Option<&Path>) -> Vec<PathBuf> {
        let drive = system_drive();
        let windows = std::env::var_os("SystemRoot")
            .map(PathBuf::from)
            .unwrap_or_else(|| drive.join("Windows"));
        let mut paths = vec![
            windows.join("System32"),
            windows.join("SysWOW64"),
            windows.join("WinSxS"),
            windows.clone(),
            drive.join("Program Files"),
            drive.join("Program Files (x86)"),
            drive.join("ProgramData"),
            drive.join("Users"),
            drive.join("Users").join("Public"),
        ];
        for var in ["ProgramFiles", "ProgramFiles(x86)", "ProgramData", "PUBLIC"] {
            paths.extend(std::env::var_os(var).map(PathBuf::from));
        }
        if let Some(home) = home {
            paths.push(home.to_path_buf());
            for rel in [
                "AppData",
                "AppData/Local",
                "AppData/LocalLow",
                "AppData/Roaming",
                "Desktop",
                "Documents",
                "Downloads",
                "Music",
                "Pictures",
                "Videos",
                "OneDrive",
            ] {
                paths.push(home.join(rel));
            }
        }
        paths
    }

    fn hide_mount(_mount_point: &Path, _fs_type: &str) -> bool {
        // sysinfo lists drive letters only; nothing OS-internal to hide.
        false
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct WinDetails {
    /// `C:\`
    pub system_drive: PathBuf,
    /// `C:\Windows`
    pub windows_dir: PathBuf,
    pub elevated: bool,
    pub has_winget: bool,
    pub scoop_root: Option<PathBuf>,
    pub choco_root: Option<PathBuf>,
    pub has_wsl: bool,
    pub hibernation: bool,
    pub steam_root: Option<PathBuf>,
}

/// `C:\` (the drive Windows boots from).
fn system_drive() -> PathBuf {
    let drive = std::env::var("SystemDrive").unwrap_or_else(|_| "C:".into());
    PathBuf::from(format!("{}\\", drive.trim_end_matches('\\')))
}

/// `C:\ProgramData`
fn program_data() -> Option<PathBuf> {
    std::env::var_os("ProgramData").map(PathBuf::from)
}
