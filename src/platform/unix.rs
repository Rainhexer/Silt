//! OS layer shared by every Unix-like backend (Linux, macOS, the BSDs):
//! privileges and `sudo`, file identity, permissions, process signals and
//! local time. `platform/windows/sys.rs` provides the same functions for
//! Windows; `platform/mod.rs` re-exports whichever one is compiled.

use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::Path;
use std::process::{Child, Command};

// ---- privileges ----

/// What the UI calls admin rights, in prose ("needs sudo").
pub const ADMIN_NAME: &str = "sudo";

/// Shown under a target/package/folder that needs admin rights.
pub const ADMIN_NOTE: &str = "Runs via sudo — you'll be asked for your password outside the TUI.";

/// Prefix for previewed command lines that will be elevated.
pub const ADMIN_PREFIX: &str = "sudo ";

/// Label of the "am I admin" row in the System tab.
pub const ROOT_LABEL: &str = "Running as root";

/// Short form for tight spots (key hints).
pub const ADMIN_SHORT: &str = "sudo";

/// Size cell of a snapshot set that can't be listed yet (10 columns).
pub const NEEDS_ADMIN_CELL: &str = "needs sudo";

/// What `u` does, for the key hint bar.
pub const GRANT_ACTION: &str = "grant sudo (snapshots)";

/// What `u` does, for the help screen.
pub const GRANT_HELP: &str = "grant sudo so system snapshots can be listed";

/// Status of a snapshot set waiting on admin rights.
pub const SNAP_AUTH_NOTE: &str = "Listing needs root — press u to grant sudo.";

/// Under the System tab's admin row.
pub const ROOT_NOTE: &str = "Targets that need root prompt for sudo per run.";

/// True when one command can be elevated without restarting Silt (sudo).
pub const ELEVATES_INLINE: bool = true;

/// Executable suffixes `binary_exists` tries on `PATH`.
pub const EXE_SUFFIXES: &[&str] = &[""];

/// Effective UID of the current process.
fn euid() -> u32 {
    // SAFETY: geteuid has no preconditions and cannot fail.
    unsafe { libc::geteuid() }
}

pub fn is_root() -> bool {
    euid() == 0
}

/// True when a path is owned by another user, so removing it needs root.
/// (Callers already guard on `is_root()`; a missing path needs no sudo.)
pub fn path_needs_root(p: &Path) -> bool {
    match std::fs::symlink_metadata(p) {
        Ok(m) => m.uid() != euid(),
        Err(_) => false,
    }
}

/// `cmd args` wrapped so it runs as root: `sudo [-n] cmd args`.
/// `interactive` lets sudo prompt on the terminal; otherwise `-n` makes it
/// fail fast instead of blocking on a prompt hidden behind the TUI.
pub fn elevated(cmd: &str, args: &[String], interactive: bool) -> Option<(String, Vec<String>)> {
    let mut a = if interactive { Vec::new() } else { vec!["-n".to_string()] };
    a.push(cmd.to_string());
    a.extend(args.iter().cloned());
    Some(("sudo".to_string(), a))
}

/// `rm -rf -- <path>` as root.
pub fn admin_remove_command(path: &Path, interactive: bool) -> Option<Command> {
    let mut cmd = sudo(interactive);
    cmd.args(["rm", "-rf", "--"]).arg(path);
    Some(cmd)
}

/// Empty a directory the current user can't even read, keeping the
/// directory itself: `find <dir> -mindepth 1 -maxdepth 1 -exec rm -rf -- {} +`.
pub fn admin_empty_command(dir: &Path, interactive: bool) -> Option<Command> {
    let mut cmd = sudo(interactive);
    cmd.arg("find")
        .arg(dir)
        .args(["-mindepth", "1", "-maxdepth", "1", "-exec", "rm", "-rf", "--", "{}", "+"]);
    Some(cmd)
}

fn sudo(interactive: bool) -> Command {
    let mut cmd = Command::new("sudo");
    if !interactive {
        cmd.arg("-n");
    }
    cmd
}

/// True when sudo can run without prompting (cached timestamp or NOPASSWD).
pub fn admin_cached() -> bool {
    Command::new("sudo")
        .args(["-n", "-v"])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

/// Let sudo prompt for a password on the real terminal (the TUI must be
/// suspended). True on success.
pub fn admin_authenticate() -> bool {
    Command::new("sudo")
        .arg("-v")
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

/// Refresh the sudo timestamp without prompting (keepalive tick).
pub fn admin_refresh() {
    let _ = Command::new("sudo").args(["-n", "-v"]).output();
}

/// Relaunch Silt with admin rights. Unix escalates per command instead.
pub fn restart_elevated() -> std::io::Result<()> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "sudo escalates per command on this OS",
    ))
}

// ---- files ----

/// Filesystem id of an entry (`st_dev`), for the same-filesystem rule.
pub fn device_id(md: &std::fs::Metadata) -> u64 {
    md.dev()
}

/// Identity of a directory for symlink-loop detection: (device, inode).
pub fn dir_key(_path: &Path, md: &std::fs::Metadata) -> (u64, u64) {
    (md.dev(), md.ino())
}

/// Bytes a regular file counts for in sizes.
pub fn file_size(md: &std::fs::Metadata) -> u64 {
    md.len()
}

/// True when failing to delete `path` with `e` means "another process has
/// it open". Unix can unlink open files, so nothing is ever busy.
pub fn is_in_use(_path: &Path, _e: &std::io::Error) -> bool {
    false
}

/// Add owner-write (and search) permission to every directory under `root`
/// that we own, without following symlinks. Read-only directories we own
/// (makepkg's `pkg/` is 0555, Go's module cache too) block unlinking their
/// children. Returns true if anything changed.
pub fn make_tree_writable(root: &Path) -> bool {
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

// ---- processes ----

/// Ask a child to stop. SIGTERM (not SIGKILL) matters for `sudo`: sudo
/// relays it to the root child, whereas a SIGKILLed sudo would leave that
/// child running.
pub fn terminate(child: &mut Child) {
    // SAFETY: plain kill(2) on our own child's pid.
    unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGTERM) };
}

// ---- time ----

/// Seconds east of UTC in local time at Unix time `ts` (DST included).
pub fn local_offset(ts: i64) -> i64 {
    // SAFETY: localtime_r writes into our zeroed struct; nothing is retained.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    let t = ts as libc::time_t;
    if unsafe { libc::localtime_r(&t, &mut tm) }.is_null() {
        return 0;
    }
    tm.tm_gmtoff as i64
}
