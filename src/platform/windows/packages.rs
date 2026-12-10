//! Installed-package inventory: everything in Settings › Installed apps (the
//! registry's Uninstall keys, machine-wide and per-user) plus Scoop apps.
//! Uninstalls run each program's own uninstaller; MSI packages go through
//! `msiexec /x` with a progress bar and no questions.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use winreg::enums::{HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_READ, KEY_WOW64_32KEY, KEY_WOW64_64KEY};
use winreg::RegKey;

use super::WinDetails;
use crate::packages::{Package, PkgSource, SourceTone, Uninstall};
use crate::scanner::walker::path_size;

const MACHINE: PkgSource = PkgSource { name: "program", tone: SourceTone::System };
const USER: PkgSource = PkgSource { name: "user app", tone: SourceTone::App };
const SCOOP: PkgSource = PkgSource { name: "scoop", tone: SourceTone::Other };

const UNINSTALL_KEY: &str = "Software\\Microsoft\\Windows\\CurrentVersion\\Uninstall";

pub fn list_installed(d: &WinDetails) -> (Vec<Package>, Vec<String>) {
    let mut warnings = Vec::new();
    let mut pkgs = Vec::new();
    let mut seen: HashSet<(String, String)> = HashSet::new();
    // 64-bit and 32-bit (WOW6432Node) views of HKLM, then HKCU.
    let views = [
        (HKEY_LOCAL_MACHINE, KEY_WOW64_64KEY, MACHINE),
        (HKEY_LOCAL_MACHINE, KEY_WOW64_32KEY, MACHINE),
        (HKEY_CURRENT_USER, 0, USER),
    ];
    for (hive, view, source) in views {
        match RegKey::predef(hive).open_subkey_with_flags(UNINSTALL_KEY, KEY_READ | view) {
            Ok(key) => {
                for name in key.enum_keys().flatten() {
                    let Ok(entry) = key.open_subkey_with_flags(&name, KEY_READ | view) else { continue };
                    let Some(p) = program(&name, &entry, source) else { continue };
                    if seen.insert((p.name.clone(), p.version.clone())) {
                        pkgs.push(p);
                    }
                }
            }
            Err(e) if source.name == MACHINE.name => warnings.push(format!("installed programs: {e}")),
            Err(_) => {}
        }
    }
    if let Some(scoop) = &d.scoop_root {
        pkgs.extend(scoop_apps(scoop));
    }
    (pkgs, warnings)
}

fn program(key_name: &str, entry: &RegKey, source: PkgSource) -> Option<Package> {
    let s = |v: &str| entry.get_value::<String, _>(v).ok().map(|x| x.trim().to_string()).filter(|x| !x.is_empty());
    let n = |v: &str| entry.get_value::<u32, _>(v).ok();
    let name = s("DisplayName")?;
    // Windows' own components, updates/hotfixes attached to a parent, and
    // entries with nothing to run are not shown in Settings either.
    if n("SystemComponent") == Some(1) || s("ParentKeyName").is_some() {
        return None;
    }
    if s("ReleaseType").is_some_and(|r| r.contains("Update") || r.contains("Hotfix")) {
        return None;
    }
    let uninstall_string = s("UninstallString");
    let quiet = s("QuietUninstallString");
    if uninstall_string.is_none() && quiet.is_none() {
        return None;
    }
    let machine = source.name == MACHINE.name;
    let msi_guid = (n("WindowsInstaller") == Some(1)
        || uninstall_string.as_deref().is_some_and(|u| u.to_lowercase().starts_with("msiexec")))
    .then_some(key_name)
    .filter(|k| k.starts_with('{') && k.ends_with('}'));
    let uninstall = if n("NoRemove") == Some(1) {
        None
    } else if let Some(guid) = msi_guid {
        Some(Uninstall::new("msiexec", &["/x", guid, "/passive", "/norestart"], machine))
    } else {
        quiet
            .or(uninstall_string)
            .and_then(|cmd| split_command_line(&cmd))
            .map(|(cmd, args)| Uninstall { cmd, args, needs_root: machine })
    };
    let install_dir = s("InstallLocation").map(PathBuf::from).filter(|p| p.is_dir());
    let size = match n("EstimatedSize") {
        Some(kb) if kb > 0 => u64::from(kb) * 1024,
        _ => install_dir.as_deref().map(path_size).unwrap_or(0),
    };
    let essential = is_essential(&name);
    Some(Package {
        id: format!("{}:{key_name}", source.name),
        uninstall_ref: key_name.to_string(),
        version: s("DisplayVersion").unwrap_or_default(),
        description: s("Publisher").unwrap_or_default(),
        name,
        size,
        source,
        essential,
        uninstall,
        // Many uninstallers (NSIS) return at once and finish in a window of
        // their own, so "exited 0" doesn't mean the app is gone yet: never
        // purge its data on that signal.
        purge_leftovers: false,
    })
}

/// Shared runtimes other programs depend on: removing one breaks apps that
/// never mention it.
fn is_essential(name: &str) -> bool {
    let n = name.to_lowercase();
    n.starts_with("microsoft visual c++")
        || n.starts_with("microsoft .net")
        || n.starts_with("microsoft windows desktop runtime")
        || n.starts_with("microsoft asp.net core")
        || n.contains("webview2")
        || n == "microsoft edge"
        || n.starts_with("microsoft update health tools")
        || n.starts_with("windows software development kit")
}

/// Split an `UninstallString` into program and arguments. Registry values
/// are written by installers, often with an unquoted path containing spaces
/// (`C:\Program Files\App\uninst.exe /S`), so an unquoted program runs up to
/// the first `.exe`.
fn split_command_line(line: &str) -> Option<(String, Vec<String>)> {
    let line = expand_env(line.trim());
    let (program, rest) = if let Some(stripped) = line.strip_prefix('"') {
        let end = stripped.find('"')?;
        (stripped[..end].to_string(), &stripped[end + 1..])
    } else if let Some(i) = line.to_lowercase().find(".exe") {
        (line[..i + 4].to_string(), &line[i + 4..])
    } else {
        let (p, r) = line.split_once(char::is_whitespace).unwrap_or((&line, ""));
        (p.to_string(), r)
    };
    if program.is_empty() {
        return None;
    }
    // Arguments: whitespace-separated, double quotes group (quotes dropped;
    // `Command` re-quotes anything with spaces).
    let mut args = Vec::new();
    let mut cur = String::new();
    let mut quoted = false;
    let mut started = false;
    for c in rest.chars() {
        match c {
            '"' => {
                quoted = !quoted;
                started = true;
            }
            c if c.is_whitespace() && !quoted => {
                if started {
                    args.push(std::mem::take(&mut cur));
                    started = false;
                }
            }
            c => {
                cur.push(c);
                started = true;
            }
        }
    }
    if started {
        args.push(cur);
    }
    Some((program, args))
}

/// Expand `%VAR%` references (some installers write REG_SZ values with them).
fn expand_env(s: &str) -> String {
    let mut out = String::new();
    let mut rest = s;
    while let Some(start) = rest.find('%') {
        out.push_str(&rest[..start]);
        let after = &rest[start + 1..];
        match after.find('%') {
            Some(end) => match std::env::var(&after[..end]) {
                Ok(v) => {
                    out.push_str(&v);
                    rest = &after[end + 1..];
                }
                Err(_) => {
                    out.push('%');
                    rest = after;
                }
            },
            None => {
                out.push_str(&rest[start..]);
                rest = "";
            }
        }
    }
    out.push_str(rest);
    out
}

fn scoop_apps(scoop: &Path) -> Vec<Package> {
    let mut out = Vec::new();
    for e in std::fs::read_dir(scoop.join("apps")).into_iter().flatten().flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        let current = e.path().join("current");
        // Scoop updates itself through its own app folder.
        if name == "scoop" || !current.exists() {
            continue;
        }
        let version = std::fs::read_to_string(current.join("manifest.json"))
            .ok()
            .and_then(|m| serde_json::from_str::<serde_json::Value>(&m).ok())
            .and_then(|m| m.get("version")?.as_str().map(String::from))
            .unwrap_or_default();
        out.push(Package {
            id: format!("scoop:{name}"),
            uninstall_ref: name.clone(),
            version,
            size: path_size(&current),
            description: String::new(),
            source: SCOOP,
            essential: false,
            // `scoop` is a PowerShell shim (scoop.cmd); cmd resolves it.
            uninstall: Some(Uninstall::new("cmd", &["/D", "/C", "scoop", "uninstall", &name], false)),
            purge_leftovers: false,
            name,
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_uninstall_strings() {
        assert_eq!(
            split_command_line(r#""C:\Program Files\App\uninst.exe" /S"#),
            Some((r"C:\Program Files\App\uninst.exe".into(), vec!["/S".into()]))
        );
        assert_eq!(
            split_command_line(r"C:\Program Files (x86)\Foo Bar\unins000.exe /SILENT"),
            Some((r"C:\Program Files (x86)\Foo Bar\unins000.exe".into(), vec!["/SILENT".into()]))
        );
        assert_eq!(
            split_command_line(r#""C:\Users\me\AppData\Local\Discord\Update.exe" --uninstall -s "a b""#),
            Some((
                r"C:\Users\me\AppData\Local\Discord\Update.exe".into(),
                vec!["--uninstall".into(), "-s".into(), "a b".into()]
            ))
        );
        assert_eq!(split_command_line("   "), None);
    }

    #[test]
    fn expands_env_vars() {
        std::env::set_var("SILT_TEST_DIR", r"C:\X");
        assert_eq!(expand_env(r"%SILT_TEST_DIR%\u.exe /S"), r"C:\X\u.exe /S");
        assert_eq!(expand_env("100% sure"), "100% sure");
        assert_eq!(expand_env("%SILT_NOPE_VAR%"), "%SILT_NOPE_VAR%");
    }

    #[test]
    fn shared_runtimes_are_essential() {
        assert!(is_essential("Microsoft Visual C++ 2015-2022 Redistributable (x64) - 14.40.33810"));
        assert!(is_essential("Microsoft Edge WebView2 Runtime"));
        assert!(is_essential("Microsoft .NET Runtime - 8.0.6 (x64)"));
        assert!(!is_essential("Discord"));
        assert!(!is_essential("Microsoft Teams"));
    }
}
