//! Developer-tool data that is large but not a plain cache: language
//! toolchains, local model stores, and per-project build output
//! (`target/`, `node_modules/`, virtualenvs). Everything here is home-relative,
//! so it is shared by every platform.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use super::{Category, CleanupAction, CleanupTarget, RiskTier};
use crate::platform::{binary_exists, dir_has_entries, run_capture};

/// Project folders deeper than this under `~` are not searched.
const PROJECT_DEPTH: usize = 5;
/// Upper bound on per-project targets, biggest-risk-first by staleness.
const MAX_PROJECT_TARGETS: usize = 60;

pub fn detect() -> Vec<CleanupTarget> {
    let Some(home) = dirs::home_dir() else {
        return Vec::new();
    };
    let mut targets = Vec::new();
    targets.extend(toolchain_caches(&home));
    targets.extend(rustup_toolchains(&home));
    targets.extend(project_artifacts(&home));
    targets
}

fn contents_target(
    id: &str,
    label: &str,
    path: PathBuf,
    risk: RiskTier,
    desc: &str,
) -> Option<CleanupTarget> {
    dir_has_entries(&path).then(|| CleanupTarget {
        id: id.into(),
        label: label.into(),
        category: Category::DevTools,
        risk,
        action: CleanupAction::DeletePathContents(vec![path.clone()]),
        paths: vec![path],
        size_bytes: None,
        description: desc.into(),
    })
}

fn toolchain_caches(home: &Path) -> Vec<CleanupTarget> {
    let mut t = Vec::new();
    let mut add = |x: Option<CleanupTarget>| t.extend(x);
    add(contents_target(
        "dev-gradle-caches",
        "Gradle caches",
        home.join(".gradle/caches"),
        RiskTier::Safe,
        "Delete downloaded dependencies and build caches (re-downloaded on next build)",
    ));
    add(contents_target(
        "dev-gradle-wrapper",
        "Gradle wrapper distributions",
        home.join(".gradle/wrapper/dists"),
        RiskTier::Moderate,
        "Delete downloaded Gradle versions (each project re-downloads its own)",
    ));
    add(contents_target(
        "dev-bun-cache",
        "Bun install cache",
        home.join(".bun/install/cache"),
        RiskTier::Safe,
        "Delete Bun's package cache",
    ));
    add(contents_target(
        "dev-nuget",
        "NuGet packages",
        home.join(".nuget/packages"),
        RiskTier::Safe,
        "Delete the global NuGet package cache (restored on next build)",
    ));
    add(contents_target(
        "dev-ollama-models",
        "Ollama models",
        home.join(".ollama/models"),
        RiskTier::Caution,
        "Delete every downloaded Ollama model (multi-GB re-download to get them back)",
    ));
    add(contents_target(
        "dev-pipx-venvs",
        "pipx applications",
        home.join(".local/pipx/venvs"),
        RiskTier::Caution,
        "Delete every pipx-installed tool (their commands in ~/.local/bin will break)",
    ));
    add(contents_target(
        "dev-android-avd",
        "Android virtual devices",
        home.join(".android/avd"),
        RiskTier::Caution,
        "Delete emulator images and their data",
    ));
    add(contents_target(
        "dev-android-cache",
        "Android tooling cache",
        home.join(".android/cache"),
        RiskTier::Safe,
        "Delete the Android SDK manager cache",
    ));
    t
}

/// Every installed rustup toolchain except the default one.
fn rustup_toolchains(home: &Path) -> Vec<CleanupTarget> {
    let dir = home.join(".rustup/toolchains");
    if !dir.is_dir() || !binary_exists("rustup") {
        return Vec::new();
    }
    let Some(out) = run_capture("rustup", &["toolchain", "list"]) else {
        return Vec::new();
    };
    out.lines()
        .filter(|l| !l.contains("(default)") && !l.contains("(active"))
        .filter_map(|l| l.split_whitespace().next())
        .filter(|name| dir.join(name).is_dir())
        .map(|name| CleanupTarget {
            id: format!("dev-rustup-{name}"),
            label: format!("Rust toolchain {name}"),
            category: Category::DevTools,
            risk: RiskTier::Moderate,
            paths: vec![dir.join(name)],
            size_bytes: None,
            action: CleanupAction::RunCommand {
                cmd: "rustup".into(),
                args: vec!["toolchain".into(), "uninstall".into(), name.into()],
                needs_root: false,
            },
            description: format!("rustup toolchain uninstall {name} (not your default toolchain)"),
        })
        .collect()
}

/// What kind of regenerable project output a directory is.
struct ArtifactKind {
    dir_name: &'static str,
    /// A sibling file that proves the directory belongs to a real project.
    marker: &'static [&'static str],
    label: &'static str,
    regen: &'static str,
}

const KINDS: &[ArtifactKind] = &[
    ArtifactKind {
        dir_name: "node_modules",
        marker: &["package.json"],
        label: "node_modules",
        regen: "npm/yarn/pnpm install",
    },
    ArtifactKind {
        dir_name: "target",
        marker: &["Cargo.toml"],
        label: "Rust target",
        regen: "cargo build",
    },
    ArtifactKind {
        dir_name: ".venv",
        marker: &["pyproject.toml", "requirements.txt", "setup.py", "Pipfile"],
        label: "Python venv",
        regen: "recreating the virtualenv",
    },
    ArtifactKind {
        dir_name: "venv",
        marker: &["pyproject.toml", "requirements.txt", "setup.py", "Pipfile"],
        label: "Python venv",
        regen: "recreating the virtualenv",
    },
];

struct Found {
    path: PathBuf,
    kind: &'static ArtifactKind,
    age_days: u64,
}

fn project_artifacts(home: &Path) -> Vec<CleanupTarget> {
    // Cloud/network mounts (rclone, sshfs, NFS, …) under ~ are never walked:
    // every readdir/stat there is a network round-trip, and deleting a
    // node_modules or venv through e.g. an rclone WebDAV mount is one HTTP
    // request per file — tens of thousands of them, which looks like a hang.
    // It would also delete the folder for every device synced to that cloud.
    let remote: Vec<PathBuf> = crate::scanner::mounts::list_mounts()
        .into_iter()
        .filter(|m| m.is_remote())
        .map(|m| m.mount_point)
        .chain(crate::platform::cloud_folders())
        .collect();
    let mut found = Vec::new();
    walk_projects(home, home, 0, &remote, &mut found);
    // Stalest first: those are the ones a user is least likely to need.
    found.sort_by_key(|f| std::cmp::Reverse(f.age_days));
    found.truncate(MAX_PROJECT_TARGETS);
    found
        .into_iter()
        .map(|f| {
            let project = f.path.parent().unwrap_or(&f.path);
            let shown = project
                .strip_prefix(home)
                .map(|p| Path::new("~").join(p).display().to_string())
                .unwrap_or_else(|_| project.display().to_string());
            CleanupTarget {
                id: format!("dev-project-{}", f.path.display()),
                label: format!("{}: {shown} (idle {}d)", f.kind.label, f.age_days),
                category: Category::DevTools,
                risk: RiskTier::Moderate,
                paths: vec![f.path.clone()],
                size_bytes: None,
                action: CleanupAction::DeletePaths(vec![f.path]),
                description: format!(
                    "Delete build output of {shown}; rebuilt by {}",
                    f.kind.regen
                ),
            }
        })
        .collect()
}

/// Bounded search for project artifacts under the home directory. Skips
/// hidden folders, `Library`, the platform's app-data folders (`AppData`),
/// remote mounts, and anything inside an artifact itself.
fn walk_projects(home: &Path, dir: &Path, depth: usize, skip: &[PathBuf], out: &mut Vec<Found>) {
    if depth > PROJECT_DEPTH || skip.iter().any(|s| s == dir) {
        return;
    }
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    for entry in rd.flatten() {
        let Ok(ft) = entry.file_type() else { continue };
        if !ft.is_dir() {
            continue;
        }
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let path = entry.path();
        if let Some(kind) = KINDS.iter().find(|k| k.dir_name == name) {
            let is_project = kind.marker.iter().any(|m| dir.join(m).is_file());
            let looks_right = kind.dir_name != "venv" && kind.dir_name != ".venv"
                || path.join("pyvenv.cfg").is_file();
            if is_project && looks_right && dir != home {
                out.push(Found {
                    age_days: idle_days(dir),
                    path,
                    kind,
                });
            }
            continue; // never descend into an artifact
        }
        let hidden = name.starts_with('.')
            || (depth == 0
                && (matches!(name.as_ref(), "Library" | "Applications" | "Movies" | "Music" | "Pictures")
                    || crate::platform::skip_home_dir(&name)))
            || name.ends_with(".app");
        if !hidden {
            walk_projects(home, &path, depth + 1, skip, out);
        }
    }
}

/// Days since anything directly in the project folder (sources, manifests)
/// changed. A proxy for "am I still working on this".
fn idle_days(project: &Path) -> u64 {
    let newest = std::fs::read_dir(project)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| {
            let n = e.file_name();
            let n = n.to_string_lossy();
            !matches!(n.as_ref(), "node_modules" | "target" | ".venv" | "venv")
        })
        .filter_map(|e| e.metadata().ok()?.modified().ok())
        .max();
    newest
        .and_then(|t| SystemTime::now().duration_since(t).ok())
        .unwrap_or(Duration::ZERO)
        .as_secs()
        / 86_400
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_artifacts_only_next_to_markers() {
        let root = std::env::temp_dir().join(format!("silt-dev-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let proj = root.join("work/app");
        std::fs::create_dir_all(proj.join("node_modules/x/node_modules")).unwrap();
        std::fs::write(proj.join("package.json"), "{}").unwrap();
        std::fs::create_dir_all(root.join("work/loose/target")).unwrap();

        let mut out = Vec::new();
        walk_projects(Path::new("/nonexistent-home"), &root, 0, &[], &mut out);
        assert_eq!(out.len(), 1, "nested node_modules and marker-less target ignored");
        assert!(out[0].path.ends_with("app/node_modules"));
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn remote_mounts_are_not_walked() {
        let root = std::env::temp_dir().join(format!("silt-dev-remote-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        // Not a name any platform skips by itself: only the mount list may.
        let cloud = root.join("remote-mount");
        let proj = cloud.join("proj");
        std::fs::create_dir_all(proj.join(".venv")).unwrap();
        std::fs::write(proj.join(".venv/pyvenv.cfg"), "").unwrap();
        std::fs::write(proj.join("requirements.txt"), "").unwrap();

        let mut out = Vec::new();
        walk_projects(Path::new("/nonexistent-home"), &root, 0, &[], &mut out);
        assert_eq!(out.len(), 1, "found when the folder is local");

        let mut out = Vec::new();
        walk_projects(Path::new("/nonexistent-home"), &root, 0, &[cloud], &mut out);
        assert!(out.is_empty(), "skipped when it is a remote mount: {:?}", out.len());
        std::fs::remove_dir_all(&root).unwrap();
    }
}
