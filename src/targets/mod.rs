//! Cleanup target registry. Every deletable thing Silt knows about is a
//! `CleanupTarget` produced by one of the provider modules below. Nothing
//! outside this registry is ever deleted.

pub mod containers;
pub mod dev_tools;
pub mod user_cache;

use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use serde::Serialize;

use crate::config::Config;
use crate::platform::SystemProfile;
use crate::scanner::walker::path_size;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum RiskTier {
    /// Regenerable data (package caches, thumbnails). Bulk-selectable.
    Safe,
    /// Probably fine (old logs, orphan packages). Bulk-selectable with flag.
    Moderate,
    /// Could contain real data (Docker volumes). Per-item confirm only.
    Caution,
}

impl fmt::Display for RiskTier {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RiskTier::Safe => f.write_str("safe"),
            RiskTier::Moderate => f.write_str("moderate"),
            RiskTier::Caution => f.write_str("caution"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Category {
    PackageManager,
    SystemLogs,
    UserCache,
    /// Developer-tool data: toolchains, model stores, per-project build output.
    DevTools,
    /// Data left behind by apps that are no longer installed.
    Leftovers,
    Containers,
    Trash,
    /// Arbitrary folders the user hand-picked in the Directories tab's mark-and-
    /// delete flow — not one of the curated registry targets.
    Marked,
    /// Packages uninstalled from the Packages tab.
    Packages,
    /// Apps deep-uninstalled from the Apps tab (bundle + leftovers).
    Apps,
    /// Filesystem snapshots / system restore points (Snapper, Timeshift,
    /// ZFS, LVM).
    Snapshots,
}

impl fmt::Display for Category {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let s = match self {
            Category::PackageManager => "Package manager",
            Category::SystemLogs => "System logs",
            Category::UserCache => "User cache",
            Category::DevTools => "Developer tools",
            Category::Leftovers => "Leftovers",
            Category::Containers => "Containers",
            Category::Trash => "Trash",
            Category::Marked => "Marked folders",
            Category::Packages => "Packages",
            Category::Apps => "Apps",
            Category::Snapshots => "Snapshots",
        };
        f.write_str(s)
    }
}

/// What executing a target actually does.
#[derive(Debug, Clone)]
pub enum CleanupAction {
    /// Recursively delete the contents of these paths (the paths themselves
    /// are kept if they are directories, so `~/.cache/foo` stays as an empty
    /// dir rather than vanishing).
    DeletePathContents(Vec<PathBuf>),
    /// Delete these exact paths (files or whole directories).
    DeletePaths(Vec<PathBuf>),
    /// Run an external command (package manager, journalctl, docker...).
    /// `needs_root` triggers a `sudo` prefix when not running as root.
    RunCommand {
        cmd: String,
        args: Vec<String>,
        needs_root: bool,
    },
    /// Run several external commands in order. Every command is attempted
    /// even if an earlier one failed. Empty = nothing chosen yet (snapshot
    /// targets before an age cutoff is picked).
    RunCommands(Vec<CommandSpec>),
}

/// One external command of a [`CleanupAction::RunCommands`].
#[derive(Debug, Clone)]
pub struct CommandSpec {
    pub cmd: String,
    pub args: Vec<String>,
    pub needs_root: bool,
}

#[derive(Debug, Clone)]
pub struct CleanupTarget {
    pub id: String,
    pub label: String,
    pub category: Category,
    pub risk: RiskTier,
    /// Paths involved, for display and sizing. May be empty for pure-command
    /// targets whose size comes from `size_bytes` directly.
    pub paths: Vec<PathBuf>,
    /// Reclaimable size. None = not yet sized or unknowable.
    pub size_bytes: Option<u64>,
    pub action: CleanupAction,
    /// One-line human description of what will happen.
    pub description: String,
}

impl CleanupTarget {
    /// Compute size from paths if not already set by the provider.
    pub fn ensure_sized(&mut self) {
        if self.size_bytes.is_some() {
            return;
        }
        if self.paths.is_empty() {
            return;
        }
        let total: u64 = self.paths.iter().map(|p| path_size(p)).sum();
        self.size_bytes = Some(total);
    }

    /// Human-readable preview of exactly what executing this target will do.
    pub fn plan_preview(&self) -> Vec<String> {
        let mut lines = vec![self.description.clone()];
        match &self.action {
            CleanupAction::DeletePathContents(paths) => {
                for p in paths {
                    lines.push(format!("  rm -r {}/* (keep dir)", p.display()));
                }
            }
            CleanupAction::DeletePaths(paths) => {
                for p in paths {
                    lines.push(format!("  rm -r {}", p.display()));
                }
            }
            CleanupAction::RunCommand { cmd, args, needs_root } => {
                let prefix = if *needs_root && !is_root() { "sudo " } else { "" };
                lines.push(format!("  {prefix}{cmd} {}", args.join(" ")));
            }
            CleanupAction::RunCommands(cmds) => {
                for c in cmds {
                    let prefix = if c.needs_root && !is_root() { "sudo " } else { "" };
                    lines.push(format!("  {prefix}{} {}", c.cmd, c.args.join(" ")));
                }
            }
        }
        lines
    }

    /// True when executing this target would invoke sudo — either because it
    /// runs a root command, or because some path it deletes isn't ours. The
    /// latter matters: a single root-owned `~/.cache` subdirectory used to
    /// fail with EACCES mid-run, with no chance to authenticate.
    pub fn needs_sudo(&self) -> bool {
        if is_root() {
            return false;
        }
        match &self.action {
            CleanupAction::RunCommand { needs_root, .. } => *needs_root,
            CleanupAction::RunCommands(cmds) => cmds.iter().any(|c| c.needs_root),
            CleanupAction::DeletePaths(paths) => paths.iter().any(|p| path_needs_root(p)),
            // Emptying a directory unlinks its children, so a user-owned
            // directory (e.g. ~/.Trash) can still hold root-owned entries
            // (an app uninstalled with sudo and trashed afterwards).
            CleanupAction::DeletePathContents(paths) => paths.iter().any(|p| {
                path_needs_root(p)
                    || std::fs::read_dir(p)
                        .map(|rd| rd.flatten().any(|e| path_needs_root(&e.path())))
                        .unwrap_or(false)
            }),
        }
    }

    /// Execute for real.
    ///
    /// Every path is attempted: one failure never aborts the rest of the
    /// target, and the log is returned whether or not anything failed, so the
    /// underlying error is always visible in the Log tab.
    ///
    /// `interactive_sudo` controls how root escalation works: `true` lets sudo
    /// prompt on the terminal (headless mode, or systems that won't cache
    /// credentials); `false` uses `sudo -n`, which fails fast instead of
    /// blocking on a prompt the user can't see behind the TUI.
    pub fn execute(&self, interactive_sudo: bool) -> ExecOutcome {
        self.execute_cancellable(interactive_sudo, &AtomicBool::new(false))
    }

    /// [`execute`](Self::execute), stopping early once `cancel` is set.
    /// File deletion checks the flag between every entry, so even a huge tree
    /// on a slow (network) filesystem stops within one unlink. External
    /// commands (package managers, docker) are left to finish their current
    /// step — killing them mid-transaction can corrupt their state.
    pub fn execute_cancellable(&self, interactive_sudo: bool, cancel: &AtomicBool) -> ExecOutcome {
        let mut out = ExecOutcome::default();
        if cancel.load(Ordering::Relaxed) {
            out.cancelled = true;
            return out;
        }
        match &self.action {
            CleanupAction::DeletePathContents(paths) => {
                for path in paths {
                    if cancel.load(Ordering::Relaxed) {
                        break;
                    }
                    delete_contents(path, interactive_sudo, cancel, &mut out);
                }
            }
            CleanupAction::DeletePaths(paths) => {
                for path in paths {
                    if cancel.load(Ordering::Relaxed) {
                        break;
                    }
                    if path.symlink_metadata().is_err() {
                        continue;
                    }
                    match remove_path(path, interactive_sudo, cancel) {
                        Removal::Removed => out.log.push(format!("removed {}", path.display())),
                        Removal::RemovedAsRoot => {
                            out.log.push(format!("removed {} (as root)", path.display()))
                        }
                        Removal::Cancelled => {
                            out.log.push(format!("cancelled while removing {}", path.display()))
                        }
                        Removal::Failed(e) => {
                            out.errors.push(format!("{}: {e:#}", path.display()));
                            out.log.push(format!("! failed {}: {e:#}", path.display()));
                        }
                    }
                }
            }
            CleanupAction::RunCommand { cmd, args, needs_root } => {
                run_command(cmd, args, *needs_root, interactive_sudo, &mut out);
            }
            CleanupAction::RunCommands(cmds) => {
                for c in cmds {
                    if cancel.load(Ordering::Relaxed) {
                        break;
                    }
                    run_command(&c.cmd, &c.args, c.needs_root, interactive_sudo, &mut out);
                }
            }
        }
        out.cancelled = cancel.load(Ordering::Relaxed);
        out
    }
}

/// Run one external command, sudo-prefixed when it needs root, appending its
/// command line, output and any failure to `out`.
fn run_command(
    cmd: &str,
    args: &[String],
    needs_root: bool,
    interactive_sudo: bool,
    out: &mut ExecOutcome,
) {
    let (program, full_args) = if needs_root && !is_root() {
        let mut a = if interactive_sudo {
            vec![cmd.to_string()]
        } else {
            vec!["-n".to_string(), cmd.to_string()]
        };
        a.extend(args.iter().cloned());
        ("sudo".to_string(), a)
    } else {
        (cmd.to_string(), args.to_vec())
    };
    out.log.push(format!("$ {program} {}", full_args.join(" ")));
    match std::process::Command::new(&program).args(&full_args).output() {
        Ok(output) => {
            for line in String::from_utf8_lossy(&output.stdout).lines() {
                out.log.push(line.to_string());
            }
            for line in String::from_utf8_lossy(&output.stderr).lines() {
                out.log.push(format!("! {line}"));
            }
            if !output.status.success() {
                out.errors
                    .push(describe_command_failure(&program, &output, interactive_sudo));
            }
        }
        Err(e) => {
            out.errors.push(format!("running {program}: {e}"));
            out.log.push(format!("! running {program}: {e}"));
        }
    }
}

/// Result of executing one target: the full log (always), plus whatever went
/// wrong (empty when the target fully succeeded).
#[derive(Debug, Default)]
pub struct ExecOutcome {
    pub log: Vec<String>,
    pub errors: Vec<String>,
    /// The user cancelled the run while (or before) this target executed;
    /// whatever was deleted so far stays deleted.
    pub cancelled: bool,
}

impl ExecOutcome {
    pub fn ok(&self) -> bool {
        self.errors.is_empty()
    }
}

/// Why a command that exited nonzero failed. Distinguishes sudo refusing to
/// authenticate from the command itself failing — conflating the two used to
/// report a working sudo as "credentials expired".
fn describe_command_failure(
    program: &str,
    output: &std::process::Output,
    interactive_sudo: bool,
) -> String {
    let stderr = String::from_utf8_lossy(&output.stderr);
    if program == "sudo" && is_sudo_auth_failure(&stderr) {
        return if interactive_sudo {
            "sudo authentication failed".to_string()
        } else {
            "sudo credentials expired — confirm the cleanup again to re-authenticate".to_string()
        };
    }
    let detail: Vec<&str> = stderr.lines().filter(|l| !l.trim().is_empty()).collect();
    match detail.last() {
        Some(last) => format!("{program} exited with {}: {}", output.status, last.trim()),
        None => format!("{program} exited with {}", output.status),
    }
}

/// True when sudo's own stderr says it couldn't authenticate, as opposed to
/// the command under it failing.
pub(crate) fn is_sudo_auth_failure(stderr: &str) -> bool {
    const MARKERS: &[&str] = &[
        "a password is required",
        "a terminal is required",
        "no askpass program",
        "incorrect password",
        "you must have a tty",
        "is not in the sudoers file",
        "no tty present",
    ];
    MARKERS.iter().any(|m| stderr.contains(m))
}

enum Removal {
    Removed,
    RemovedAsRoot,
    /// Stopped by the user partway through; the path may be half-deleted.
    Cancelled,
    Failed(anyhow::Error),
}

fn cancelled_err() -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::Interrupted, "cancelled")
}

/// `remove_dir_all` that checks `cancel` before every entry. Never follows
/// symlinks (they are unlinked, not traversed). Entries that vanish under us
/// count as removed.
fn remove_tree(root: &Path, cancel: &AtomicBool) -> std::io::Result<()> {
    use std::io::ErrorKind::NotFound;
    let ok_if_gone = |r: std::io::Result<()>| match r {
        Err(e) if e.kind() == NotFound => Ok(()),
        r => r,
    };
    // (path, children already queued) — a post-order walk on an explicit
    // stack, so a deep tree can't overflow ours.
    let mut stack = vec![(root.to_path_buf(), false)];
    while let Some((path, expanded)) = stack.pop() {
        if cancel.load(Ordering::Relaxed) {
            return Err(cancelled_err());
        }
        if expanded {
            ok_if_gone(std::fs::remove_dir(&path))?;
            continue;
        }
        let meta = match path.symlink_metadata() {
            Ok(m) => m,
            Err(e) if e.kind() == NotFound => continue,
            Err(e) => return Err(e),
        };
        if meta.file_type().is_dir() {
            let rd = match std::fs::read_dir(&path) {
                Ok(rd) => rd,
                Err(e) if e.kind() == NotFound => continue,
                Err(e) => return Err(e),
            };
            stack.push((path, true));
            for entry in rd {
                stack.push((entry?.path(), false));
            }
        } else {
            ok_if_gone(std::fs::remove_file(&path))?;
        }
    }
    Ok(())
}

/// Remove a file or directory, escalating to `sudo rm -rf` when the direct
/// removal fails and the path is still there. Root-owned files inside an
/// otherwise-ours cache directory are the common case: `remove_dir_all` fails
/// partway with EACCES or "Directory not empty", and only root can finish.
fn remove_path(path: &Path, interactive_sudo: bool, cancel: &AtomicBool) -> Removal {
    let is_dir = path
        .symlink_metadata()
        .map(|m| m.file_type().is_dir())
        .unwrap_or(false);
    let first = if is_dir {
        remove_tree(path, cancel)
    } else {
        std::fs::remove_file(path)
    };
    match first {
        Ok(()) => Removal::Removed,
        Err(_) if cancel.load(Ordering::Relaxed) => Removal::Cancelled,
        Err(e) => {
            // Vanished under us (another process, or a partial remove that
            // finished the job) — nothing left to do.
            if path.symlink_metadata().is_err() {
                return Removal::Removed;
            }
            // Read-only directories we own (makepkg's `pkg/` is 0555, Go's
            // module cache too) block unlinking their children. Restore
            // write permission and retry before reaching for sudo.
            if is_dir
                && make_tree_writable(path)
                && (remove_tree(path, cancel).is_ok() || path.symlink_metadata().is_err())
            {
                return Removal::Removed;
            }
            if cancel.load(Ordering::Relaxed) {
                return Removal::Cancelled;
            }
            if is_root() {
                return Removal::Failed(anyhow::anyhow!("{e}"));
            }
            match sudo_rm(path, interactive_sudo, cancel) {
                Ok(()) => Removal::RemovedAsRoot,
                Err(_) if cancel.load(Ordering::Relaxed) => Removal::Cancelled,
                Err(se) => Removal::Failed(anyhow::anyhow!("{e}; sudo fallback: {se:#}")),
            }
        }
    }
}

/// Add owner-write (and search) permission to every directory under `root`
/// that we own, without following symlinks. Returns true if anything changed.
fn make_tree_writable(root: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    let mut changed = false;
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(meta) = dir.symlink_metadata() else { continue };
        if !meta.file_type().is_dir() {
            continue;
        }
        let mode = meta.permissions().mode();
        if mode & 0o700 != 0o700 {
            let fixed = std::fs::Permissions::from_mode(mode | 0o700);
            if std::fs::set_permissions(&dir, fixed).is_ok() {
                changed = true;
            }
        }
        if let Ok(rd) = std::fs::read_dir(&dir) {
            stack.extend(rd.flatten().map(|e| e.path()));
        }
    }
    changed
}

/// Remove one hand-picked path (the Directories tab's mark-and-delete flow),
/// escalating to sudo when the direct removal can't finish. `try_direct` is
/// false when the path is already known to belong to another user, so the
/// doomed filesystem call is skipped.
pub fn remove_marked(
    path: &Path,
    try_direct: bool,
    interactive_sudo: bool,
    cancel: &AtomicBool,
) -> Result<()> {
    if path.symlink_metadata().is_err() {
        return Ok(());
    }
    if !try_direct {
        return sudo_rm(path, interactive_sudo, cancel);
    }
    match remove_path(path, interactive_sudo, cancel) {
        Removal::Removed | Removal::RemovedAsRoot => Ok(()),
        Removal::Cancelled => bail!("cancelled"),
        Removal::Failed(e) => Err(e),
    }
}

/// Run a command to completion like `Command::output`, but stop it with
/// SIGTERM once `cancel` is set. SIGTERM (not SIGKILL) matters for `sudo`:
/// sudo relays it to the root child, whereas a SIGKILLed sudo would leave
/// that child running. Only for commands safe to interrupt (`rm`, `find`).
fn output_cancellable(
    cmd: &mut std::process::Command,
    cancel: &AtomicBool,
) -> std::io::Result<std::process::Output> {
    use std::io::Read;
    use std::process::Stdio;
    let mut child = cmd
        // Match `Command::output`: the child never reads our terminal.
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    // Drain both pipes on helper threads so a chatty child can't block on a
    // full pipe while we poll.
    let drain = |pipe: Option<Box<dyn Read + Send>>| {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            if let Some(mut p) = pipe {
                let _ = p.read_to_end(&mut buf);
            }
            buf
        })
    };
    let out_t = drain(child.stdout.take().map(|p| Box::new(p) as Box<dyn Read + Send>));
    let err_t = drain(child.stderr.take().map(|p| Box::new(p) as Box<dyn Read + Send>));
    let mut signalled = false;
    let status = loop {
        if let Some(st) = child.try_wait()? {
            break st;
        }
        if !signalled && cancel.load(Ordering::Relaxed) {
            // SAFETY: plain kill(2) on our own child's pid.
            unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGTERM) };
            signalled = true;
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    Ok(std::process::Output {
        status,
        stdout: out_t.join().unwrap_or_default(),
        stderr: err_t.join().unwrap_or_default(),
    })
}

fn sudo_rm(path: &Path, interactive_sudo: bool, cancel: &AtomicBool) -> Result<()> {
    guard_recursive_delete(path)?;
    let mut cmd = std::process::Command::new("sudo");
    if !interactive_sudo {
        cmd.arg("-n");
    }
    cmd.args(["rm", "-rf", "--"]).arg(path);
    let output = output_cancellable(&mut cmd, cancel)
        .with_context(|| format!("running sudo rm on {}", path.display()))?;
    if cancel.load(Ordering::Relaxed) {
        bail!("cancelled");
    }
    if output.status.success() {
        return Ok(());
    }
    bail!("{}", describe_command_failure("sudo", &output, interactive_sudo));
}

/// Refuse to hand `rm -rf` a path that would take out the system or the whole
/// home directory, whatever a provider or a stale registry entry claims.
fn guard_recursive_delete(path: &Path) -> Result<()> {
    let resolved = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    if resolved.components().count() <= 1 {
        bail!("refusing to recursively delete {}", resolved.display());
    }
    // System directories and the home directory, per platform.
    // Compare both spellings: on merged-/usr systems `/bin` is a symlink to
    // `/usr/bin`, so a protected path must match after resolving too.
    let protected = crate::platform::protected_paths().into_iter().any(|p| {
        p == resolved || p.canonicalize().is_ok_and(|c| c == resolved)
    });
    if protected {
        bail!("refusing to recursively delete {}", resolved.display());
    }
    Ok(())
}

/// Empty a directory without removing it. Failures are recorded per entry so
/// one unreadable subdirectory can't strand the other forty-five.
fn delete_contents(dir: &Path, interactive_sudo: bool, cancel: &AtomicBool, out: &mut ExecOutcome) {
    if !dir.is_dir() {
        return;
    }
    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(e) => {
            // Not even listable as this user — root owns it. Sudo can still
            // empty it in one shot.
            if is_root() {
                out.errors.push(format!("reading {}: {e}", dir.display()));
                out.log.push(format!("! reading {}: {e}", dir.display()));
                return;
            }
            match sudo_empty_dir(dir, interactive_sudo, cancel) {
                Ok(()) => out.log.push(format!("emptied {} (as root)", dir.display())),
                Err(_) if cancel.load(Ordering::Relaxed) => {
                    out.log.push(format!("cancelled while emptying {} (as root)", dir.display()))
                }
                Err(se) => {
                    out.errors
                        .push(format!("reading {}: {e}; sudo fallback: {se:#}", dir.display()));
                    out.log.push(format!(
                        "! reading {}: {e}; sudo fallback: {se:#}",
                        dir.display()
                    ));
                }
            }
            return;
        }
    };
    let mut removed = 0u64;
    let mut as_root = 0u64;
    let mut failed = 0u64;
    let mut cancelled = false;
    for entry in entries.flatten() {
        if cancel.load(Ordering::Relaxed) {
            cancelled = true;
            break;
        }
        let path = entry.path();
        match remove_path(&path, interactive_sudo, cancel) {
            Removal::Removed => removed += 1,
            Removal::Cancelled => {
                cancelled = true;
                break;
            }
            Removal::RemovedAsRoot => {
                removed += 1;
                as_root += 1;
            }
            Removal::Failed(e) => {
                failed += 1;
                out.errors.push(format!("{}: {e:#}", path.display()));
                out.log.push(format!("! skipped {}: {e:#}", path.display()));
            }
        }
    }
    let mut line = format!("emptied {} ({removed} entries", dir.display());
    if as_root > 0 {
        line.push_str(&format!(", {as_root} as root"));
    }
    if failed > 0 {
        line.push_str(&format!(", {failed} failed"));
    }
    if cancelled {
        line.push_str(", cancelled");
    }
    line.push(')');
    out.log.push(line);
}

/// `sudo find <dir> -mindepth 1 -maxdepth 1 -exec rm -rf -- {} +` — empties a
/// directory the current user can't even read, keeping the directory itself.
fn sudo_empty_dir(dir: &Path, interactive_sudo: bool, cancel: &AtomicBool) -> Result<()> {
    guard_recursive_delete(dir)?;
    let mut cmd = std::process::Command::new("sudo");
    if !interactive_sudo {
        cmd.arg("-n");
    }
    cmd.arg("find")
        .arg(dir)
        .args(["-mindepth", "1", "-maxdepth", "1", "-exec", "rm", "-rf", "--", "{}", "+"]);
    let output = output_cancellable(&mut cmd, cancel)
        .with_context(|| format!("running sudo find on {}", dir.display()))?;
    if cancel.load(Ordering::Relaxed) {
        bail!("cancelled");
    }
    if output.status.success() {
        return Ok(());
    }
    bail!("{}", describe_command_failure("sudo", &output, interactive_sudo));
}

pub use crate::platform::{is_root, path_needs_root};

/// Refreshes the sudo timestamp in the background so a long cleanup can't
/// outlive the credentials it was authorized with. Stops on drop.
pub struct SudoKeepalive {
    stop: Arc<AtomicBool>,
}

impl SudoKeepalive {
    /// Starts the refresher. No-op (returns None) when already root.
    pub fn start() -> Option<Self> {
        if is_root() {
            return None;
        }
        let stop = Arc::new(AtomicBool::new(false));
        let flag = stop.clone();
        std::thread::Builder::new()
            .name("silt-sudo-keepalive".into())
            .spawn(move || {
                // sudo's default timestamp_timeout is 15 minutes; refreshing
                // every 60s keeps it alive without hammering it.
                while !flag.load(Ordering::Relaxed) {
                    for _ in 0..60 {
                        if flag.load(Ordering::Relaxed) {
                            return;
                        }
                        std::thread::sleep(Duration::from_secs(1));
                    }
                    let _ = std::process::Command::new("sudo").args(["-n", "-v"]).output();
                }
            })
            .ok()?;
        Some(Self { stop })
    }
}

impl Drop for SudoKeepalive {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

/// Build the full target registry for this system: the platform's own
/// targets first, then the ones every platform shares. Sizing is done lazily
/// by the caller (it can be slow) — providers set `size_bytes` only when cheap.
pub fn build_registry(profile: &SystemProfile, config: &Config) -> Vec<CleanupTarget> {
    let mut targets = crate::platform::targets(profile, config);
    targets.extend(user_cache::detect());
    targets.extend(dev_tools::detect());
    targets.extend(containers::detect(profile));
    targets.extend(crate::snapshots::placeholder_targets());
    targets
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("silt-test-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn removes_read_only_directories_without_sudo() {
        use std::os::unix::fs::PermissionsExt;
        let base = scratch("readonly");
        let pkg = base.join("yay/pkg/inner");
        std::fs::create_dir_all(&pkg).unwrap();
        std::fs::write(pkg.join("f"), b"x").unwrap();
        for d in [&pkg, &base.join("yay/pkg")] {
            std::fs::set_permissions(d, std::fs::Permissions::from_mode(0o555)).unwrap();
        }
        // interactive_sudo=false => `sudo -n`, which must not be needed.
        assert!(matches!(remove_path(&base.join("yay"), false, &AtomicBool::new(false)), Removal::Removed));
        assert!(!base.join("yay").exists());
        let _ = std::fs::remove_dir_all(&base);
    }

    fn target(action: CleanupAction) -> CleanupTarget {
        CleanupTarget {
            id: "t".into(),
            label: "t".into(),
            category: Category::UserCache,
            risk: RiskTier::Safe,
            paths: Vec::new(),
            size_bytes: None,
            action,
            description: "t".into(),
        }
    }

    #[test]
    fn delete_paths_removes_every_path() {
        let root = scratch("delete-paths");
        let dirs: Vec<PathBuf> = (0..5)
            .map(|i| {
                let d = root.join(format!("d{i}"));
                std::fs::create_dir_all(d.join("nested")).unwrap();
                std::fs::write(d.join("nested/f"), b"xxxx").unwrap();
                d
            })
            .collect();

        let out = target(CleanupAction::DeletePaths(dirs.clone())).execute(false);

        assert!(out.ok(), "unexpected errors: {:?}", out.errors);
        for d in &dirs {
            assert!(!d.exists(), "{} survived", d.display());
        }
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// The regression that made a 40 GiB selection reclaim 3.5 GiB: one
    /// undeletable path used to abort the whole target with `?`, stranding
    /// every path after it.
    #[test]
    fn one_failure_does_not_strand_the_rest() {
        let root = scratch("keep-going");
        // A directory we can't remove from: no write permission on the parent
        // means its child can't be unlinked.
        let locked = root.join("locked");
        std::fs::create_dir_all(locked.join("child")).unwrap();
        let mut perms = std::fs::metadata(&locked).unwrap().permissions();
        std::os::unix::fs::PermissionsExt::set_mode(&mut perms, 0o500);
        std::fs::set_permissions(&locked, perms).unwrap();

        let after: Vec<PathBuf> = (0..3)
            .map(|i| {
                let d = root.join(format!("after{i}"));
                std::fs::create_dir_all(&d).unwrap();
                d
            })
            .collect();

        let mut paths = vec![locked.join("child")];
        paths.extend(after.iter().cloned());
        target(CleanupAction::DeletePaths(paths)).execute(false);

        for d in &after {
            assert!(!d.exists(), "{} was stranded by an earlier failure", d.display());
        }

        let mut perms = std::fs::metadata(&locked).unwrap().permissions();
        std::os::unix::fs::PermissionsExt::set_mode(&mut perms, 0o700);
        std::fs::set_permissions(&locked, perms).unwrap();
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn cancel_stops_a_tree_delete_and_is_not_an_error() {
        let root = scratch("cancel");
        let big = root.join("big");
        for i in 0..50 {
            let d = big.join(format!("d{i}"));
            std::fs::create_dir_all(&d).unwrap();
            std::fs::write(d.join("f"), b"x").unwrap();
        }
        let later = root.join("later");
        std::fs::create_dir_all(&later).unwrap();

        let cancel = AtomicBool::new(true);
        let out = target(CleanupAction::DeletePaths(vec![big.clone(), later.clone()]))
            .execute_cancellable(false, &cancel);
        assert!(out.cancelled);
        assert!(out.ok(), "cancel must not count as failure: {:?}", out.errors);
        assert!(big.exists() && later.exists(), "nothing touched once cancelled");

        // Cancelled mid-tree: remove_tree bails out on the flag, leaving the rest.
        assert!(remove_tree(&big, &AtomicBool::new(true)).is_err());
        assert!(big.exists());
        remove_tree(&big, &AtomicBool::new(false)).unwrap();
        assert!(!big.exists());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn remove_tree_unlinks_symlinks_without_following() {
        let root = scratch("symlink");
        let outside = root.join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("keep"), b"x").unwrap();
        let doomed = root.join("doomed");
        std::fs::create_dir_all(&doomed).unwrap();
        std::os::unix::fs::symlink(&outside, doomed.join("link")).unwrap();

        remove_tree(&doomed, &AtomicBool::new(false)).unwrap();
        assert!(!doomed.exists());
        assert!(outside.join("keep").exists(), "symlink target must survive");
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn delete_path_contents_keeps_the_directory() {
        let root = scratch("contents");
        let cache = root.join("cache");
        std::fs::create_dir_all(cache.join("sub")).unwrap();
        std::fs::write(cache.join("file"), b"data").unwrap();
        std::fs::write(cache.join(".hidden"), b"data").unwrap();

        let out = target(CleanupAction::DeletePathContents(vec![cache.clone()])).execute(false);

        assert!(out.ok(), "unexpected errors: {:?}", out.errors);
        assert!(cache.is_dir(), "the directory itself must survive");
        assert_eq!(std::fs::read_dir(&cache).unwrap().count(), 0, "dotfiles too");
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// A failing command must still surface its command line and stderr —
    /// they used to be dropped along with the error.
    #[test]
    fn failed_command_still_returns_its_log() {
        let out = target(CleanupAction::RunCommand {
            cmd: "sh".into(),
            args: vec!["-c".into(), "echo boom >&2; exit 3".into()],
            needs_root: false,
        })
        .execute(false);

        assert!(!out.ok());
        assert!(out.log.iter().any(|l| l.starts_with("$ sh")), "log: {:?}", out.log);
        assert!(out.log.iter().any(|l| l.contains("boom")), "log: {:?}", out.log);
        assert!(out.errors[0].contains("exit status: 3"), "{:?}", out.errors);
    }

    #[test]
    fn command_failure_is_not_blamed_on_sudo() {
        let output = std::process::Command::new("sh")
            .args(["-c", "echo 'error: could not lock database' >&2; exit 1"])
            .output()
            .unwrap();
        let msg = describe_command_failure("sudo", &output, false);
        assert!(msg.contains("could not lock database"), "{msg}");
        assert!(!msg.contains("credentials expired"), "{msg}");
    }

    #[test]
    fn sudo_auth_failure_is_reported_as_such() {
        let output = std::process::Command::new("sh")
            .args(["-c", "echo 'sudo: a password is required' >&2; exit 1"])
            .output()
            .unwrap();
        assert!(describe_command_failure("sudo", &output, false).contains("credentials expired"));
    }

    #[test]
    fn refuses_to_recursively_delete_critical_paths() {
        for p in ["/", "/usr", "/var", "/etc"] {
            assert!(
                guard_recursive_delete(Path::new(p)).is_err(),
                "{p} must be refused"
            );
        }
        for p in crate::platform::protected_paths() {
            if p.exists() {
                assert!(guard_recursive_delete(&p).is_err(), "{} must be refused", p.display());
            }
        }
        if let Some(home) = dirs::home_dir() {
            assert!(guard_recursive_delete(&home).is_err());
            assert!(guard_recursive_delete(&home.join(".cache/foo")).is_ok());
        }
    }
}
