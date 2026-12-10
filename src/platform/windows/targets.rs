//! Windows cleanup targets. Most of what fills a Windows drive sits where
//! nobody looks: temp folders Windows never empties, Windows Update and
//! upgrade leftovers, crash dumps, superseded components, the hibernation
//! file, GPU shader caches, per-profile browser caches, Electron app caches,
//! game launcher caches and installer extraction folders.
//!
//! Targets under the Windows directory, ProgramData or a drive root need
//! Administrator rights. They are always listed (so the user knows they
//! exist); when Silt isn't elevated their size may be unknown and running
//! them asks the user to restart Silt as Administrator.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use super::WinDetails;
use crate::platform::dir_has_entries;
use crate::targets::{Category, CleanupAction, CleanupTarget, CommandSpec, RiskTier};

pub fn detect(d: &WinDetails) -> Vec<CleanupTarget> {
    let mut t = Vec::new();
    if let Some(home) = dirs::home_dir() {
        let local = dirs::data_local_dir().unwrap_or_else(|| home.join("AppData/Local"));
        let roaming = dirs::data_dir().unwrap_or_else(|| home.join("AppData/Roaming"));
        t.extend(user_temp_and_shell(&local));
        t.extend(browsers(&local));
        t.extend(app_web_caches(&local, &roaming));
        t.extend(store_apps(&local));
        t.extend(app_caches(&home, &local, &roaming));
        t.extend(jetbrains(&local, &roaming));
        t.extend(old_installers());
    }
    t.extend(recycle_bin());
    if let Some(steam) = &d.steam_root {
        t.extend(steam_targets(steam));
    }
    t.extend(package_managers(d));
    t.extend(system(d));
    t
}

// ---- builders ----

/// Empty these folders (those that exist and have entries).
fn contents(
    id: &str,
    label: &str,
    category: Category,
    risk: RiskTier,
    paths: Vec<PathBuf>,
    desc: &str,
) -> Option<CleanupTarget> {
    let paths: Vec<PathBuf> = paths.into_iter().filter(|p| dir_has_entries(p)).collect();
    (!paths.is_empty()).then(|| CleanupTarget {
        id: id.into(),
        label: label.into(),
        category,
        risk,
        action: CleanupAction::DeletePathContents(paths.clone()),
        paths,
        size_bytes: None,
        description: desc.into(),
    })
}

/// Delete these exact files/folders (those that exist).
fn remove(
    id: &str,
    label: &str,
    category: Category,
    risk: RiskTier,
    paths: Vec<PathBuf>,
    desc: &str,
) -> Option<CleanupTarget> {
    let paths: Vec<PathBuf> = paths.into_iter().filter(|p| p.symlink_metadata().is_ok()).collect();
    (!paths.is_empty()).then(|| CleanupTarget {
        id: id.into(),
        label: label.into(),
        category,
        risk,
        action: CleanupAction::DeletePaths(paths.clone()),
        paths,
        size_bytes: None,
        description: desc.into(),
    })
}

/// Empty system folders only an Administrator can list or clear. Shown
/// whenever the folder exists; when it can't be read, the size is unknown
/// rather than a misleading 0 B.
fn admin_contents(
    id: &str,
    label: &str,
    category: Category,
    risk: RiskTier,
    paths: Vec<PathBuf>,
    desc: &str,
) -> Option<CleanupTarget> {
    let paths: Vec<PathBuf> = paths.into_iter().filter(|p| p.is_dir()).collect();
    if paths.is_empty() {
        return None;
    }
    let readable = paths.iter().all(|p| std::fs::read_dir(p).is_ok());
    if readable && !paths.iter().any(|p| dir_has_entries(p)) {
        return None;
    }
    Some(CleanupTarget {
        id: id.into(),
        label: if readable { label.into() } else { format!("{label} (size needs admin)") },
        category,
        risk,
        action: CleanupAction::DeletePathContents(paths.clone()),
        paths: if readable { paths } else { Vec::new() },
        size_bytes: None,
        description: desc.into(),
    })
}

/// Take ownership of folders Windows locks down (upgrade staging,
/// Windows.old: owned by TrustedInstaller/SYSTEM with deny-heavy ACLs), grant
/// Administrators full control, then delete them. The SID form of
/// Administrators keeps this working on non-English Windows.
fn takeover_and_delete(paths: &[PathBuf]) -> Vec<CommandSpec> {
    let mut cmds = Vec::new();
    for p in paths {
        let p = p.display().to_string();
        let spec = |cmd: &str, args: &[&str]| CommandSpec {
            cmd: cmd.into(),
            args: args.iter().map(|a| a.to_string()).collect(),
            needs_root: true,
        };
        cmds.push(spec("takeown", &["/F", &p, "/R", "/A"]));
        cmds.push(spec("icacls", &[&p, "/grant", "*S-1-5-32-544:F", "/T", "/C", "/Q"]));
        cmds.push(spec("cmd", &["/D", "/C", "rd", "/S", "/Q", &p]));
    }
    cmds
}

// ---- per-user ----

fn user_temp_and_shell(local: &Path) -> Vec<CleanupTarget> {
    let mut t = Vec::new();
    t.extend(contents(
        "win-temp",
        "Temporary files",
        Category::UserCache,
        RiskTier::Safe,
        vec![std::env::temp_dir()],
        "Empty your temp folder (%TEMP%). Installers and apps leave gigabytes here and \
         Windows never cleans it; files still open in a program are skipped",
    ));

    // Explorer's thumbnail and icon databases: rebuilt as folders are browsed.
    let explorer = local.join("Microsoft/Windows/Explorer");
    let dbs: Vec<PathBuf> = std::fs::read_dir(&explorer)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| {
            let n = e.file_name().to_string_lossy().to_lowercase();
            (n.starts_with("thumbcache_") || n.starts_with("iconcache_")) && n.ends_with(".db")
        })
        .map(|e| e.path())
        .collect();
    t.extend(remove(
        "win-thumbcache",
        "Thumbnail & icon cache",
        Category::UserCache,
        RiskTier::Safe,
        dbs,
        "Delete Explorer's thumbnail and icon databases (rebuilt as you browse; the ones \
         Explorer has open are skipped)",
    ));
    t
}

/// Chromium-family browsers under `%LOCALAPPDATA%`: (dir, name).
const CHROMIUM_BROWSERS: &[(&str, &str)] = &[
    ("Google/Chrome/User Data", "Chrome"),
    ("Google/Chrome Beta/User Data", "Chrome Beta"),
    ("Microsoft/Edge/User Data", "Edge"),
    ("BraveSoftware/Brave-Browser/User Data", "Brave"),
    ("Vivaldi/User Data", "Vivaldi"),
    ("Chromium/User Data", "Chromium"),
    ("Yandex/YandexBrowser/User Data", "Yandex Browser"),
    ("Opera Software/Opera Stable", "Opera"),
    ("Opera Software/Opera GX Stable", "Opera GX"),
];

/// Disposable folders inside a Chromium profile.
const PROFILE_CACHES: &[&str] = &[
    "Cache",
    "Code Cache",
    "GPUCache",
    "DawnCache",
    "DawnGraphiteCache",
    "DawnWebGPUCache",
    "Service Worker/CacheStorage",
    "Service Worker/ScriptCache",
];

/// Disposable folders at the `User Data` level, shared by every profile.
const BROWSER_CACHES: &[&str] = &["ShaderCache", "GrShaderCache", "GraphiteDawnCache", "component_crx_cache"];

fn browsers(local: &Path) -> Vec<CleanupTarget> {
    let mut t = Vec::new();
    for (rel, name) in CHROMIUM_BROWSERS {
        let data = local.join(rel);
        if !data.is_dir() {
            continue;
        }
        let mut paths: Vec<PathBuf> = BROWSER_CACHES.iter().map(|c| data.join(c)).collect();
        // Profiles: Default, Profile 1, …, Guest Profile — anything with a
        // Preferences file. Opera keeps a single profile at the top level.
        let profiles = std::fs::read_dir(&data)
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.join("Preferences").is_file())
            .chain(data.join("Preferences").is_file().then(|| data.clone()));
        for profile in profiles {
            paths.extend(PROFILE_CACHES.iter().map(|c| profile.join(c)));
        }
        let id = format!("win-browser-{}", name.to_lowercase().replace(' ', "-"));
        t.extend(contents(
            &id,
            &format!("{name} cache"),
            Category::UserCache,
            RiskTier::Safe,
            paths,
            &format!(
                "Delete {name}'s page, code, GPU and service-worker caches in every profile \
                 (history, passwords and cookies stay; close {name} first for a full clean)"
            ),
        ));
    }

    // Firefox: profiles live in Roaming, their caches in Local.
    let profiles = local.join("Mozilla/Firefox/Profiles");
    let paths: Vec<PathBuf> = std::fs::read_dir(&profiles)
        .into_iter()
        .flatten()
        .flatten()
        .flat_map(|e| ["cache2", "startupCache", "thumbnails"].map(|c| e.path().join(c)))
        .collect();
    t.extend(contents(
        "win-browser-firefox",
        "Firefox cache",
        Category::UserCache,
        RiskTier::Safe,
        paths,
        "Delete Firefox's page and startup caches in every profile (close Firefox first \
         for a full clean)",
    ));
    t
}

/// Disposable folders Electron (and other Chromium-embedding) apps keep in
/// their data folder.
const WEB_CACHE_DIRS: &[&str] = &[
    "Cache",
    "Code Cache",
    "GPUCache",
    "DawnCache",
    "DawnGraphiteCache",
    "DawnWebGPUCache",
    "GrShaderCache",
    "ShaderCache",
    "CachedData",
    "CachedExtensionVSIXs",
    "Service Worker/CacheStorage",
    "Service Worker/ScriptCache",
];

/// Discord, Slack, VS Code, Teams, Spotify, Figma, Notion, Obsidian, … — every
/// app built on Chromium keeps a full browser cache in its data folder.
fn app_web_caches(local: &Path, roaming: &Path) -> Vec<CleanupTarget> {
    let mut paths = Vec::new();
    for base in [roaming, local] {
        for app in std::fs::read_dir(base).into_iter().flatten().flatten() {
            let dir = app.path();
            // A Chromium data folder has a Local State or Preferences file;
            // that rules out unrelated folders that happen to be named Cache.
            if !(dir.join("Local State").is_file() || dir.join("Preferences").is_file()) {
                continue;
            }
            paths.extend(WEB_CACHE_DIRS.iter().map(|c| dir.join(c)));
        }
    }
    let n = paths.iter().filter(|p| dir_has_entries(p)).count();
    contents(
        "win-app-web-caches",
        &format!("Electron & embedded-browser app caches ({n})"),
        Category::UserCache,
        RiskTier::Safe,
        paths,
        "Delete the browser caches inside apps like Discord, Slack, VS Code, Teams, Spotify \
         and Figma (rebuilt on next launch; quit them first)",
    )
    .into_iter()
    .collect()
}

/// Microsoft Store / packaged apps keep temp files and a web cache per app.
fn store_apps(local: &Path) -> Vec<CleanupTarget> {
    let paths: Vec<PathBuf> = std::fs::read_dir(local.join("Packages"))
        .into_iter()
        .flatten()
        .flatten()
        .flat_map(|e| ["TempState", "AC/INetCache", "AC/Temp"].map(|c| e.path().join(c)))
        .collect();
    contents(
        "win-store-app-temp",
        "Store app temp files & web caches",
        Category::UserCache,
        RiskTier::Safe,
        paths,
        "Empty TempState and web caches of Microsoft Store apps (app data and settings stay)",
    )
    .into_iter()
    .collect()
}

fn app_caches(home: &Path, local: &Path, roaming: &Path) -> Vec<CleanupTarget> {
    let mut t = Vec::new();
    let mut add = |x: Option<CleanupTarget>| t.extend(x);
    add(contents(
        "win-adobe-media-cache",
        "Adobe media cache",
        Category::UserCache,
        RiskTier::Safe,
        vec![
            roaming.join("Adobe/Common/Media Cache Files"),
            roaming.join("Adobe/Common/Media Cache"),
            roaming.join("Adobe/Common/Peak Files"),
        ],
        "Delete Premiere Pro / After Effects / Media Encoder conformed audio and peak files \
         (regenerated when a project is opened)",
    ));
    add(contents(
        "win-spotify-cache",
        "Spotify cache",
        Category::UserCache,
        RiskTier::Moderate,
        vec![local.join("Spotify/Data"), local.join("Spotify/Browser/Cache")],
        "Delete Spotify's streaming cache (downloaded playlists download again)",
    ));
    add(contents(
        "win-epic-webcache",
        "Epic Games Launcher web cache",
        Category::UserCache,
        RiskTier::Safe,
        std::fs::read_dir(local.join("EpicGamesLauncher/Saved"))
            .into_iter()
            .flatten()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with("webcache"))
            .map(|e| e.path())
            .collect(),
        "Delete the launcher's embedded-browser cache (games are untouched)",
    ));
    add(contents(
        "win-uv-cache",
        "uv cache",
        Category::DevTools,
        RiskTier::Safe,
        vec![local.join("uv/cache")],
        "Delete uv's package cache (re-downloaded when needed)",
    ));
    // Cross-platform tools keep ~/.cache even on Windows.
    let dot = home.join(".cache");
    add(contents(
        "win-dotcache-ml-models",
        "Hugging Face & PyTorch model caches",
        Category::DevTools,
        RiskTier::Moderate,
        vec![dot.join("huggingface"), dot.join("torch")],
        "Delete downloaded ML models and datasets in ~/.cache (re-downloaded on next use, \
         often several GB)",
    ));
    add(contents(
        "win-dotcache-tools",
        "Browser-automation & hook caches",
        Category::DevTools,
        RiskTier::Safe,
        vec![dot.join("puppeteer"), dot.join("selenium"), dot.join("pre-commit")],
        "Delete Puppeteer/Selenium browser downloads and pre-commit environments in ~/.cache",
    ));
    t
}

/// JetBrains IDEs keep a data folder per version (`IntelliJIdea2023.2`) and
/// never remove the old ones after an upgrade.
fn jetbrains(local: &Path, roaming: &Path) -> Vec<CleanupTarget> {
    let mut t = Vec::new();
    let mut caches = Vec::new();
    // (product, version, folder) for every versioned folder.
    let mut versions: Vec<(String, Vec<u32>, PathBuf)> = Vec::new();
    for base in [local.join("JetBrains"), roaming.join("JetBrains")] {
        for e in std::fs::read_dir(&base).into_iter().flatten().flatten() {
            let path = e.path();
            if !path.is_dir() {
                continue;
            }
            caches.push(path.join("caches"));
            let name = e.file_name().to_string_lossy().into_owned();
            if let Some((product, version)) = split_version(&name) {
                versions.push((product, version, path));
            }
        }
    }
    t.extend(contents(
        "win-jetbrains-caches",
        "JetBrains IDE caches",
        Category::DevTools,
        RiskTier::Safe,
        caches,
        "Delete JetBrains IDE index caches (rebuilt when a project is opened; close the IDE first)",
    ));
    let mut old = Vec::new();
    for (product, version, path) in &versions {
        let newest = versions
            .iter()
            .filter(|(p, _, _)| p == product)
            .map(|(_, v, _)| v)
            .max();
        if newest.is_some_and(|n| n > version) {
            old.push(path.clone());
        }
    }
    t.extend(remove(
        "win-jetbrains-old",
        "Old JetBrains IDE versions' data",
        Category::DevTools,
        RiskTier::Moderate,
        old,
        "Delete settings, plugins, caches and logs of IDE versions you've upgraded from \
         (the newest version of each IDE is kept)",
    ));
    t
}

/// `IntelliJIdea2024.1` → ("IntelliJIdea", [2024, 1]).
fn split_version(name: &str) -> Option<(String, Vec<u32>)> {
    let at = name.find(|c: char| c.is_ascii_digit())?;
    let (product, ver) = name.split_at(at);
    let parts: Vec<u32> = ver.split('.').map(|p| p.parse().ok()).collect::<Option<_>>()?;
    (!product.is_empty() && parts.first().is_some_and(|y| *y >= 2000)).then(|| (product.to_string(), parts))
}

/// Installers and disk images in Downloads that have sat there a month.
fn old_installers() -> Vec<CleanupTarget> {
    let Some(downloads) = dirs::download_dir() else { return Vec::new() };
    let cutoff = SystemTime::now() - Duration::from_secs(30 * 86_400);
    let paths: Vec<PathBuf> = std::fs::read_dir(&downloads)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| {
            let name = e.file_name().to_string_lossy().to_lowercase();
            let installer = [".exe", ".msi", ".msix", ".msixbundle", ".appx", ".appxbundle"]
                .iter()
                .any(|ext| name.ends_with(ext));
            let old = e
                .metadata()
                .ok()
                .and_then(|m| m.modified().ok())
                .is_some_and(|t| t < cutoff);
            installer && old && e.file_type().is_ok_and(|t| t.is_file())
        })
        .map(|e| e.path())
        .collect();
    let n = paths.len();
    remove(
        "win-old-installers",
        &format!("Old installers in Downloads ({n})"),
        Category::UserCache,
        RiskTier::Moderate,
        paths,
        "Delete .exe/.msi/.msix setup files in Downloads older than 30 days (the programs \
         they installed stay)",
    )
    .into_iter()
    .collect()
}

/// Your Recycle Bin on every drive (`X:\$Recycle.Bin\<your SID>`).
fn recycle_bin() -> Vec<CleanupTarget> {
    let Some(sid) = super::sys::user_sid() else { return Vec::new() };
    let paths: Vec<PathBuf> = crate::scanner::mounts::list_mounts()
        .into_iter()
        .filter(|m| !m.is_remote())
        .map(|m| m.mount_point.join("$Recycle.Bin").join(&sid))
        .collect();
    contents(
        "win-recycle-bin",
        "Recycle Bin",
        Category::Trash,
        RiskTier::Moderate,
        paths,
        "Empty the Recycle Bin on every drive",
    )
    .into_iter()
    .collect()
}

// ---- launchers and package managers ----

/// Steam's install folder, from the registry.
pub fn steam_root() -> Option<PathBuf> {
    let key = winreg::RegKey::predef(winreg::enums::HKEY_CURRENT_USER)
        .open_subkey("Software\\Valve\\Steam")
        .ok()?;
    let path: String = key.get_value("SteamPath").ok()?;
    Some(PathBuf::from(path)).filter(|p| p.join("steamapps").is_dir())
}

/// Every Steam library folder (`steamapps/libraryfolders.vdf`).
fn steam_libraries(root: &Path) -> Vec<PathBuf> {
    let mut libs = vec![root.to_path_buf()];
    if let Ok(vdf) = std::fs::read_to_string(root.join("steamapps/libraryfolders.vdf")) {
        for line in vdf.lines() {
            let mut quoted = line.split('"').skip(1).step_by(2);
            if quoted.next() == Some("path") {
                if let Some(p) = quoted.next() {
                    let p = PathBuf::from(p.replace("\\\\", "\\"));
                    if !libs.contains(&p) {
                        libs.push(p);
                    }
                }
            }
        }
    }
    libs
}

fn steam_targets(root: &Path) -> Vec<CleanupTarget> {
    let libs = steam_libraries(root);
    let mut t = Vec::new();
    t.extend(contents(
        "win-steam-caches",
        "Steam web cache, logs & dumps",
        Category::UserCache,
        RiskTier::Safe,
        vec![root.join("appcache/httpcache"), root.join("logs"), root.join("dumps")],
        "Delete Steam's store/web cache, logs and crash dumps (games are untouched)",
    ));
    t.extend(contents(
        "win-steam-shadercache",
        "Steam shader caches",
        Category::UserCache,
        RiskTier::Moderate,
        libs.iter().map(|l| l.join("steamapps/shadercache")).collect(),
        "Delete precompiled game shaders in every Steam library (rebuilt or re-downloaded; \
         games may stutter briefly on next launch)",
    ));
    t.extend(contents(
        "win-steam-downloads",
        "Steam unfinished downloads",
        Category::UserCache,
        RiskTier::Moderate,
        libs.iter()
            .flat_map(|l| [l.join("steamapps/downloading"), l.join("steamapps/temp")])
            .collect(),
        "Delete partial game downloads and update staging (paused downloads start over)",
    ));
    t
}

fn package_managers(d: &WinDetails) -> Vec<CleanupTarget> {
    let mut t = Vec::new();
    if let Some(scoop) = &d.scoop_root {
        t.extend(contents(
            "win-scoop-cache",
            "Scoop download cache",
            Category::PackageManager,
            RiskTier::Safe,
            vec![scoop.join("cache")],
            "Delete downloaded installers Scoop keeps after installing (scoop cache rm *)",
        ));
        t.extend(remove(
            "win-scoop-old-versions",
            "Scoop old app versions",
            Category::PackageManager,
            RiskTier::Safe,
            scoop_old_versions(scoop),
            "Delete app versions Scoop kept after updating (scoop cleanup *); the current \
             version of every app stays",
        ));
    }
    if let Some(choco) = &d.choco_root {
        t.extend(admin_contents(
            "win-choco-backups",
            "Chocolatey package backups",
            Category::PackageManager,
            RiskTier::Safe,
            vec![choco.join("lib-bkp"), choco.join("lib-bad")],
            "Delete the copies of packages Chocolatey keeps from upgrades and failed installs",
        ));
    }
    t
}

/// Version folders in `scoop/apps/<app>/` other than the one `current`
/// points to.
fn scoop_old_versions(scoop: &Path) -> Vec<PathBuf> {
    let mut old = Vec::new();
    for app in std::fs::read_dir(scoop.join("apps")).into_iter().flatten().flatten() {
        let dir = app.path();
        let Ok(current) = std::fs::read_link(dir.join("current")) else { continue };
        let current = current.file_name().map(|n| n.to_os_string());
        for v in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
            let name = v.file_name();
            let is_dir = v.file_type().is_ok_and(|t| t.is_dir());
            if is_dir && name != "current" && Some(&name) != current.as_ref() {
                old.push(v.path());
            }
        }
    }
    old
}

// ---- system (Administrator) ----

fn system(d: &WinDetails) -> Vec<CleanupTarget> {
    let win = &d.windows_dir;
    let drive = &d.system_drive;
    let program_data = super::program_data().unwrap_or_else(|| drive.join("ProgramData"));
    let mut t = Vec::new();
    let mut add = |x: Option<CleanupTarget>| t.extend(x);

    add(admin_contents(
        "win-system-temp",
        "Windows temp folder",
        Category::SystemLogs,
        RiskTier::Safe,
        vec![win.join("Temp")],
        "Empty C:\\Windows\\Temp, where services and installers running as SYSTEM leave \
         files (files in use are skipped)",
    ));
    add(admin_contents(
        "win-update-downloads",
        "Windows Update downloads",
        Category::PackageManager,
        RiskTier::Safe,
        vec![win.join("SoftwareDistribution/Download")],
        "Delete update packages Windows Update already installed (SoftwareDistribution\\Download); \
         anything still needed is downloaded again",
    ));

    let delivery = win.join("ServiceProfiles/NetworkService/AppData/Local/Microsoft/Windows/DeliveryOptimization/Cache");
    if delivery.is_dir() {
        let readable = std::fs::read_dir(&delivery).is_ok();
        if !readable || dir_has_entries(&delivery) {
            add(Some(CleanupTarget {
                id: "win-delivery-optimization".into(),
                label: if readable {
                    "Delivery Optimization cache".into()
                } else {
                    "Delivery Optimization cache (size needs admin)".into()
                },
                category: Category::PackageManager,
                risk: RiskTier::Safe,
                paths: if readable { vec![delivery] } else { Vec::new() },
                size_bytes: None,
                action: CleanupAction::RunCommand {
                    cmd: "powershell".into(),
                    args: ["-NoProfile", "-NonInteractive", "-Command", "Delete-DeliveryOptimizationCache -Force"]
                        .map(String::from)
                        .to_vec(),
                    needs_root: true,
                },
                description: "Clear the cache Windows uses to share updates and Store apps with \
                              other PCs (Delete-DeliveryOptimizationCache)"
                    .into(),
            }));
        }
    }

    add(admin_contents(
        "win-error-reports",
        "System error reports",
        Category::SystemLogs,
        RiskTier::Safe,
        vec![
            program_data.join("Microsoft/Windows/WER/ReportArchive"),
            program_data.join("Microsoft/Windows/WER/ReportQueue"),
            program_data.join("Microsoft/Windows/WER/Temp"),
        ],
        "Delete Windows Error Reporting archives and queued reports (often include full \
         memory dumps)",
    ));
    add(remove(
        "win-memory-dump",
        "System memory dump",
        Category::SystemLogs,
        RiskTier::Moderate,
        vec![win.join("MEMORY.DMP")],
        "Delete C:\\Windows\\MEMORY.DMP, the full memory dump from the last blue screen \
         (only useful for diagnosing that crash; can be as large as your RAM)",
    ));
    add(admin_contents(
        "win-crash-dumps",
        "Minidumps & kernel reports",
        Category::SystemLogs,
        RiskTier::Moderate,
        vec![win.join("Minidump"), win.join("LiveKernelReports")],
        "Delete blue-screen minidumps and LiveKernelReports (GPU/driver watchdog dumps, \
         often several GB that nothing ever removes)",
    ));
    add(admin_contents(
        "win-setup-logs",
        "Windows servicing logs",
        Category::SystemLogs,
        RiskTier::Moderate,
        vec![win.join("Logs/CBS"), win.join("Logs/DISM"), win.join("Logs/MoSetup")],
        "Delete component-servicing, DISM and upgrade logs (CBS logs and their .cab archives \
         grow without limit; logs in use are skipped)",
    ));
    add(admin_contents(
        "win-installer-patch-cache",
        "Windows Installer patch cache",
        Category::PackageManager,
        RiskTier::Moderate,
        vec![win.join("Installer/$PatchCache$")],
        "Delete the baseline copies Windows Installer keeps of patched files ($PatchCache$); \
         repairing an MSI product may then ask for its original installer",
    ));
    add(contents(
        "win-nvidia-downloads",
        "NVIDIA driver downloads",
        Category::PackageManager,
        RiskTier::Safe,
        vec![program_data.join("NVIDIA Corporation/Downloader")],
        "Delete driver packages the NVIDIA app / GeForce Experience downloaded and kept",
    ));
    add(remove(
        "win-driver-extract",
        "Driver installer leftovers",
        Category::Leftovers,
        RiskTier::Moderate,
        ["NVIDIA", "AMD", "Intel"].iter().map(|n| drive.join(n)).filter(|p| p.is_dir()).collect(),
        "Delete C:\\NVIDIA, C:\\AMD and C:\\Intel: folders GPU and chipset driver installers \
         unpack into and never remove (the installed drivers are unaffected)",
    ));

    // Upgrade staging and the previous Windows installation. Locked down by
    // TrustedInstaller, so a plain delete fails even as Administrator.
    let staging: Vec<PathBuf> = ["$Windows.~BT", "$Windows.~WS", "$WINDOWS.~Q", "$GetCurrent", "Windows10Upgrade"]
        .iter()
        .map(|n| drive.join(n))
        .filter(|p| p.is_dir())
        .collect();
    if !staging.is_empty() {
        add(Some(CleanupTarget {
            id: "win-upgrade-staging".into(),
            label: "Windows upgrade staging files".into(),
            category: Category::Leftovers,
            risk: RiskTier::Moderate,
            paths: staging.clone(),
            size_bytes: None,
            action: CleanupAction::RunCommands(takeover_and_delete(&staging)),
            description: "Delete the hidden $Windows.~BT/~WS folders a feature update or the \
                          Upgrade Assistant leaves on C:\\ (taken over from TrustedInstaller, \
                          then removed)"
                .into(),
        }));
    }
    let old = drive.join("Windows.old");
    if old.is_dir() {
        add(Some(CleanupTarget {
            id: "win-windows-old".into(),
            label: "Previous Windows installation (Windows.old)".into(),
            category: Category::Leftovers,
            risk: RiskTier::Caution,
            paths: vec![old.clone()],
            size_bytes: None,
            action: CleanupAction::RunCommands(takeover_and_delete(std::slice::from_ref(&old))),
            description: "Delete C:\\Windows.old. You lose the option to go back to your \
                          previous Windows version, and any files the upgrade moved there"
                .into(),
        }));
    }

    add(Some(CleanupTarget {
        id: "win-component-store".into(),
        label: "Superseded Windows components (WinSxS)".into(),
        category: Category::PackageManager,
        risk: RiskTier::Moderate,
        paths: Vec::new(),
        size_bytes: None,
        action: CleanupAction::RunCommand {
            cmd: "dism".into(),
            args: ["/Online", "/Cleanup-Image", "/StartComponentCleanup"].map(String::from).to_vec(),
            needs_root: true,
        },
        description: "Remove component versions replaced by later updates from C:\\Windows\\WinSxS \
                      (DISM /StartComponentCleanup, what Disk Cleanup's \"Windows Update Cleanup\" \
                      does; takes several minutes, size unknown until it runs)"
            .into(),
    }));

    let hiberfil = drive.join("hiberfil.sys");
    if d.hibernation {
        add(Some(CleanupTarget {
            id: "win-hibernation".into(),
            label: "Hibernation file (hiberfil.sys)".into(),
            category: Category::Leftovers,
            risk: RiskTier::Caution,
            size_bytes: std::fs::metadata(&hiberfil).ok().map(|m| m.len()),
            paths: Vec::new(),
            action: CleanupAction::RunCommand {
                cmd: "powercfg".into(),
                args: vec!["/hibernate".into(), "off".into()],
                needs_root: true,
            },
            description: "Turn hibernation off (powercfg /hibernate off), which deletes \
                          hiberfil.sys — usually 40% of your RAM. Also disables Fast Startup; \
                          undo with powercfg /hibernate on"
                .into(),
        }));
    }
    t
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn jetbrains_versions() {
        assert_eq!(split_version("IntelliJIdea2024.1"), Some(("IntelliJIdea".into(), vec![2024, 1])));
        assert_eq!(split_version("PyCharmCE2023.3"), Some(("PyCharmCE".into(), vec![2023, 3])));
        assert_eq!(split_version("consentOptions"), None);
        assert_eq!(split_version("Toolbox"), None);
        assert!(split_version("Rider2024.1").unwrap().1 > split_version("Rider2023.3").unwrap().1);
    }

    #[test]
    fn takeover_uses_locale_independent_sid() {
        let cmds = takeover_and_delete(&[PathBuf::from("C:\\Windows.old")]);
        assert_eq!(cmds.len(), 3);
        assert!(cmds.iter().all(|c| c.needs_root));
        assert!(cmds[1].args.contains(&"*S-1-5-32-544:F".to_string()));
        assert_eq!(cmds[2].args.last().unwrap(), "C:\\Windows.old");
    }

    #[test]
    fn steam_library_parsing() {
        let root = std::env::temp_dir().join(format!("silt-steam-{}", std::process::id()));
        std::fs::create_dir_all(root.join("steamapps")).unwrap();
        std::fs::write(
            root.join("steamapps/libraryfolders.vdf"),
            "\"libraryfolders\"\n{\n\t\"0\"\n\t{\n\t\t\"path\"\t\t\"D:\\\\SteamLibrary\"\n\t}\n}\n",
        )
        .unwrap();
        let libs = steam_libraries(&root);
        assert_eq!(libs, vec![root.clone(), PathBuf::from("D:\\SteamLibrary")]);
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// Live smoke test: build every target on this machine without panicking.
    #[test]
    fn detect_smoke() {
        let profile = crate::platform::SystemProfile::detect();
        for t in detect(&profile.details) {
            assert!(t.id.starts_with("win-"), "{}", t.id);
            eprintln!("{:<30} {:?} {}", t.id, t.risk, t.label);
        }
    }
}
