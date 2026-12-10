//! Windows OS layer: the counterpart of `platform/unix.rs` (same items, same
//! meaning), re-exported by `platform/mod.rs`.
//!
//! Privileges work differently from Unix. There is no `sudo` that can run a
//! single command elevated and cache the grant, so Silt never escalates per
//! command: when something needs Administrator rights, the user restarts
//! Silt elevated (`u`, one UAC prompt) and everything runs from there.

use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::MetadataExt;
use std::path::Path;
use std::process::{Child, Command};
use std::sync::OnceLock;

use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, LocalFree, ERROR_ACCESS_DENIED, FILETIME, HANDLE, INVALID_HANDLE_VALUE, SYSTEMTIME};
use windows_sys::Win32::Security::Authorization::ConvertSidToStringSidW;
use windows_sys::Win32::Security::{GetTokenInformation, TokenElevation, TokenUser, TOKEN_ELEVATION, TOKEN_QUERY, TOKEN_USER};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, DELETE, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_DELETE, FILE_SHARE_READ,
    FILE_SHARE_WRITE, OPEN_EXISTING,
};
use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
use windows_sys::Win32::System::Time::{FileTimeToSystemTime, SystemTimeToTzSpecificLocalTime};
use windows_sys::Win32::UI::Shell::ShellExecuteW;
use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

// ---- privileges ----

pub const ADMIN_NAME: &str = "Administrator";

pub const ADMIN_SHORT: &str = "admin";

pub const NEEDS_ADMIN_CELL: &str = "admin only";

pub const GRANT_ACTION: &str = "restart as Administrator";

pub const GRANT_HELP: &str = "restart Silt as Administrator (system folders, restore points)";

pub const SNAP_AUTH_NOTE: &str = "Listing needs Administrator — press u to restart Silt as Administrator.";

pub const ROOT_NOTE: &str = "Targets that need Administrator run once Silt is restarted elevated (u).";

pub const ADMIN_NOTE: &str = "Needs Administrator — press u to restart Silt as Administrator.";

pub const ADMIN_PREFIX: &str = "(admin) ";

pub const ROOT_LABEL: &str = "Running as Administrator";

/// Windows can't elevate one command and keep the grant; Silt restarts
/// elevated instead.
pub const ELEVATES_INLINE: bool = false;

/// `Command::new` only appends `.exe` itself; the rest are found on `PATH`
/// for detection and run through `cmd /C`.
pub const EXE_SUFFIXES: &[&str] = &[".exe", ".cmd", ".bat", ".com"];

/// True when this process runs with an elevated (Administrator) token.
pub fn is_root() -> bool {
    static ELEVATED: OnceLock<bool> = OnceLock::new();
    *ELEVATED.get_or_init(|| {
        with_token(|token| {
            let mut elev = TOKEN_ELEVATION { TokenIsElevated: 0 };
            let mut len = 0u32;
            // SAFETY: `elev` is a valid out buffer of the size we pass.
            let ok = unsafe {
                GetTokenInformation(
                    token,
                    TokenElevation,
                    (&mut elev as *mut TOKEN_ELEVATION).cast(),
                    std::mem::size_of::<TOKEN_ELEVATION>() as u32,
                    &mut len,
                )
            };
            (ok != 0).then_some(elev.TokenIsElevated != 0)
        })
        .unwrap_or(false)
    })
}

/// String SID of the current user (`S-1-5-21-…`), which names the user's
/// folder in every drive's `$Recycle.Bin`.
pub fn user_sid() -> Option<String> {
    with_token(|token| {
        let mut len = 0u32;
        // SAFETY: a size query with a null buffer is the documented pattern.
        unsafe { GetTokenInformation(token, TokenUser, std::ptr::null_mut(), 0, &mut len) };
        if len == 0 {
            return None;
        }
        // u64 storage keeps TOKEN_USER's pointer field aligned.
        let mut buf = vec![0u64; (len as usize).div_ceil(8)];
        // SAFETY: `buf` holds at least `len` bytes.
        let ok = unsafe { GetTokenInformation(token, TokenUser, buf.as_mut_ptr().cast(), len, &mut len) };
        if ok == 0 {
            return None;
        }
        // SAFETY: on success the buffer starts with a TOKEN_USER.
        let sid = unsafe { (*(buf.as_ptr() as *const TOKEN_USER)).User.Sid };
        let mut wide: *mut u16 = std::ptr::null_mut();
        // SAFETY: `sid` points into `buf`, alive for the call; the string is
        // LocalAlloc'ed by the API and freed below.
        if unsafe { ConvertSidToStringSidW(sid, &mut wide) } == 0 || wide.is_null() {
            return None;
        }
        let s = unsafe {
            let n = (0..).take_while(|&i| *wide.add(i) != 0).count();
            String::from_utf16_lossy(std::slice::from_raw_parts(wide, n))
        };
        unsafe { LocalFree(wide.cast()) };
        Some(s)
    })
}

/// Run `f` with this process's token (query access), closing it after.
fn with_token<T>(f: impl FnOnce(HANDLE) -> Option<T>) -> Option<T> {
    let mut token: HANDLE = std::ptr::null_mut();
    // SAFETY: the pseudo-handle from GetCurrentProcess needs no closing.
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
        return None;
    }
    let out = f(token);
    // SAFETY: `token` was opened above and is closed exactly once.
    unsafe { CloseHandle(token) };
    out
}

/// True when deleting `p` needs Administrator rights: it can't be opened for
/// DELETE as this user. Anything in the user's own profile is assumed ours,
/// which keeps this free for the common case (it runs while drawing).
pub fn path_needs_root(p: &Path) -> bool {
    if is_root() || p.symlink_metadata().is_err() {
        return false;
    }
    if dirs::home_dir().is_some_and(|h| p.starts_with(h)) {
        return false;
    }
    // Sharing violations etc. aren't a permission problem.
    open_for_delete(p) == Err(ERROR_ACCESS_DENIED)
}

/// Try opening `p` with DELETE access (without following links): Ok when
/// this user may delete it, else the Win32 error.
fn open_for_delete(p: &Path) -> Result<(), u32> {
    let wide = wide(p.as_os_str());
    // SAFETY: `wide` is NUL-terminated; the handle is closed on success.
    let h = unsafe {
        CreateFileW(
            wide.as_ptr(),
            DELETE,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            std::ptr::null(),
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
            std::ptr::null_mut(),
        )
    };
    if h == INVALID_HANDLE_VALUE {
        return Err(unsafe { GetLastError() });
    }
    unsafe { CloseHandle(h) };
    Ok(())
}

/// No per-command elevation on Windows (see the module docs).
pub fn elevated(_cmd: &str, _args: &[String], _interactive: bool) -> Option<(String, Vec<String>)> {
    None
}

pub fn admin_remove_command(_path: &Path, _interactive: bool) -> Option<Command> {
    None
}

pub fn admin_empty_command(_dir: &Path, _interactive: bool) -> Option<Command> {
    None
}

/// Admin commands can run without a prompt only when Silt is elevated.
pub fn admin_cached() -> bool {
    is_root()
}

/// Nothing to prompt for in place: the user restarts Silt elevated.
pub fn admin_authenticate() -> bool {
    is_root()
}

pub fn admin_refresh() {}

/// Start an elevated copy of Silt in a new console window (one UAC prompt).
/// The caller exits once this succeeds. Fails when the user declines.
pub fn restart_elevated() -> std::io::Result<()> {
    let exe = std::env::current_exe()?;
    let cwd = std::env::current_dir().unwrap_or_else(|_| std::env::temp_dir());
    let verb = wide(OsStr::new("runas"));
    let file = wide(exe.as_os_str());
    let dir = wide(cwd.as_os_str());
    // SAFETY: all strings are NUL-terminated and outlive the call.
    let code = unsafe {
        ShellExecuteW(
            std::ptr::null_mut(),
            verb.as_ptr(),
            file.as_ptr(),
            std::ptr::null(),
            dir.as_ptr(),
            SW_SHOWNORMAL,
        )
    } as isize;
    // ShellExecute reports success as a value above 32.
    if code > 32 {
        Ok(())
    } else {
        Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "the Administrator prompt was declined",
        ))
    }
}

fn wide(s: &OsStr) -> Vec<u16> {
    s.encode_wide().chain(std::iter::once(0)).collect()
}

// ---- files ----

const FILE_ATTRIBUTE_READONLY: u32 = 0x1;
const FILE_ATTRIBUTE_OFFLINE: u32 = 0x1000;
const FILE_ATTRIBUTE_RECALL_ON_OPEN: u32 = 0x4_0000;
const FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS: u32 = 0x40_0000;

/// Always 0: volume mount points and junctions are reparse points, which the
/// walker treats as links and never enters, so every directory it reaches
/// is on the scan root's volume.
pub fn device_id(_md: &std::fs::Metadata) -> u64 {
    0
}

/// Directory identity for symlink-loop detection (only used when following
/// links): the hash of its resolved path.
pub fn dir_key(path: &Path, _md: &std::fs::Metadata) -> (u64, u64) {
    use std::hash::{Hash, Hasher};
    let resolved = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    let mut h = std::collections::hash_map::DefaultHasher::new();
    resolved.hash(&mut h);
    (0, h.finish())
}

/// Bytes a file occupies locally. Cloud placeholders (OneDrive and other
/// Files-On-Demand providers) report their full size but store nothing until
/// opened, so they count as 0.
pub fn file_size(md: &std::fs::Metadata) -> u64 {
    let cloud = FILE_ATTRIBUTE_OFFLINE | FILE_ATTRIBUTE_RECALL_ON_OPEN | FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS;
    if md.file_attributes() & cloud != 0 {
        0
    } else {
        md.len()
    }
}

/// True when failing to delete `path` with `e` means another process holds
/// it open (or a directory still has delete-pending entries because of
/// that). Such entries are skipped, not reported as failures: Windows
/// refuses to delete open files, and temp/cache folders always have a few.
pub fn is_in_use(path: &Path, e: &std::io::Error) -> bool {
    const ERROR_ACCESS_DENIED_: i32 = 5;
    const ERROR_SHARING_VIOLATION: i32 = 32;
    const ERROR_LOCK_VIOLATION: i32 = 33;
    const ERROR_DIR_NOT_EMPTY: i32 = 145;
    const ERROR_USER_MAPPED_FILE: i32 = 1224;
    match e.raw_os_error() {
        Some(ERROR_SHARING_VIOLATION | ERROR_LOCK_VIOLATION | ERROR_DIR_NOT_EMPTY | ERROR_USER_MAPPED_FILE) => true,
        // A DLL or executable a running program has loaded can't be deleted
        // either, but Windows reports that as "access denied". Tell it from
        // a real permission problem: we *may* delete it (it opens for DELETE)
        // and it isn't merely read-only (that's fixed and retried instead).
        Some(ERROR_ACCESS_DENIED_) => {
            let readonly = path
                .symlink_metadata()
                .is_ok_and(|m| m.file_attributes() & FILE_ATTRIBUTE_READONLY != 0);
            !readonly && open_for_delete(path).is_ok()
        }
        _ => false,
    }
}

/// Clear the read-only attribute under `root` (git objects, some npm
/// packages): Windows refuses to delete read-only files. Never follows
/// links. Returns true if anything changed.
pub fn make_tree_writable(root: &Path) -> bool {
    let mut changed = false;
    let mut stack = vec![root.to_path_buf()];
    while let Some(p) = stack.pop() {
        let Ok(meta) = p.symlink_metadata() else { continue };
        if meta.file_attributes() & FILE_ATTRIBUTE_READONLY != 0 {
            let mut perms = meta.permissions();
            #[allow(clippy::permissions_set_readonly_false)]
            perms.set_readonly(false);
            if std::fs::set_permissions(&p, perms).is_ok() {
                changed = true;
            }
        }
        if meta.file_type().is_dir() {
            if let Ok(rd) = std::fs::read_dir(&p) {
                stack.extend(rd.flatten().map(|e| e.path()));
            }
        }
    }
    changed
}

// ---- processes ----

pub fn terminate(child: &mut Child) {
    let _ = child.kill();
}

// ---- time ----

/// Seconds east of UTC in local time at Unix time `ts`, using the time
/// zone's rule for that date (so DST matches what tools printed then).
pub fn local_offset(ts: i64) -> i64 {
    // FILETIME: 100 ns ticks since 1601-01-01.
    let ticks = (ts + 11_644_473_600).max(0) as u64 * 10_000_000;
    let ft = FILETIME { dwLowDateTime: ticks as u32, dwHighDateTime: (ticks >> 32) as u32 };
    let zero = SYSTEMTIME {
        wYear: 0,
        wMonth: 0,
        wDayOfWeek: 0,
        wDay: 0,
        wHour: 0,
        wMinute: 0,
        wSecond: 0,
        wMilliseconds: 0,
    };
    let (mut utc, mut local) = (zero, zero);
    // SAFETY: plain value conversions into our out structs.
    let ok = unsafe {
        FileTimeToSystemTime(&ft, &mut utc) != 0
            && SystemTimeToTzSpecificLocalTime(std::ptr::null(), &utc, &mut local) != 0
    };
    if !ok {
        return 0;
    }
    let as_ts = |t: &SYSTEMTIME| {
        crate::snapshots::time::utc_ts(
            i32::from(t.wYear),
            u32::from(t.wMonth),
            u32::from(t.wDay),
            u32::from(t.wHour),
            u32::from(t.wMinute),
            u32::from(t.wSecond),
        )
    };
    as_ts(&local) - as_ts(&utc)
}
