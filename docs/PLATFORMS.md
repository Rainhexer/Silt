# Platforms

Silt supports **Linux**, **macOS** and **Windows**. This page explains how
platform support is organised and how to add a new OS.

## The rule

All OS-specific code lives in `src/platform/`. Everything else (scanner,
UI, the target registry, the deletion engine, config) is shared and must
stay platform-agnostic. A fix in shared code applies to every OS.

If you're about to write `#[cfg(target_os = ...)]`, a hardcoded system
path, a call to an OS tool, or an OS API (`libc`, `std::os::unix`,
`std::os::windows`) outside `src/platform/`, put it behind the `Platform`
trait or the OS layer instead. (Tests may gate themselves with `#[cfg(unix)]`
or `#[cfg(windows)]` when they need OS features to set up fixtures.)

## How it fits together

```
src/platform/
  mod.rs        Platform trait, backend selection, SystemProfile, helpers
  unix.rs       OS layer shared by every Unix-like backend
  linux/        Linux backend
  macos/        macOS backend
  windows/      Windows backend
    sys.rs        Windows OS layer
```

- **One backend per binary.** `platform/mod.rs` chooses the backend with
  `#[cfg(target_os)]`, and only that module is compiled. A Windows binary
  contains no Linux or macOS code and the reverse is also true, so each
  download only has what its platform needs. Windows-only crates (`winreg`,
  `windows-sys`) are never built for the others.
- **The trait is the contract.** Each backend is a unit struct that
  implements `Platform`. If a backend is missing a method, the build fails
  on that platform, and CI builds every platform.
- **Callers never name a backend.** Shared code calls the free functions
  in `platform` (`platform::targets()`, `platform::packages()`,
  `platform::open_in_file_manager()`, …), which forward to the backend
  compiled into that binary.
- **Platform-only dependencies** go under
  `[target.'cfg(...)'.dependencies]` in `Cargo.toml`.

### What a backend provides

| Item                       | Purpose                                                        |
|----------------------------|----------------------------------------------------------------|
| `NAME`                     | `"linux"`, `"macos"`, `"windows"`. Shown in `--profile`        |
| `OPEN_COMMAND`             | Opens a path in the file manager (`xdg-open`, `open`, `explorer`) |
| `Details` + `detect()`     | Platform-specific profile fields (package manager, …)          |
| `info_rows()`              | Extra rows for the System tab                                  |
| `targets()`                | Platform-only cleanup targets (package caches, logs, trash)    |
| `packages()`               | Installed-package inventory for the Packages tab              |
| `known_user_caches()`      | Named subdirectories of the user cache dir                     |
| `skip_user_cache()`        | Cache dirs the catch-all target must never touch               |
| `leftover_dirs()`          | Per-user data to purge after uninstalling a package            |
| `HAS_APPS` + `apps()`      | Optional: app inventory + leftovers for the Apps tab           |
| `quit_app()`               | Optional: ask a running app to quit before deep uninstall      |
| `default_scan_excludes()`  | Pseudo-filesystems and mount roots to skip                     |
| `default_scan_root()`      | Optional: what the Directories tab scans (`/`; `C:\`)          |
| `skip_home_dir()`          | Optional: folders in `~` the project search never enters      |
| `cloud_folders()`          | Optional: cloud-sync folders that aren't mounts                |
| `snapshot_sources()`       | Optional: snapshot/restore-point sets for the age picker       |
| `protected_paths()`        | Paths a recursive delete must refuse                           |
| `hide_mount()`             | Mounts to hide (pseudo-fs, OS-internal volumes)                |

The shared code covers the rest: user caches under `dirs::cache_dir()`,
npm/cargo caches, Docker/Podman, the scanner and the whole UI.

### The OS layer

Some things differ by OS family rather than by backend: Linux and macOS
share Unix privileges, file identity and signals. These live in an OS layer
beside the backends, `platform/unix.rs` for Unix and
`platform/windows/sys.rs` for Windows. Both export the same items, and
`platform/mod.rs` re-exports the one that is compiled, so the export list
there is the contract:

| Item                                   | Purpose                                                  |
|----------------------------------------|----------------------------------------------------------|
| `is_root()`, `path_needs_root()`       | Running as admin; whether deleting a path needs admin    |
| `elevated()`                           | Wrap one command to run as admin (`sudo`), or `None`     |
| `admin_remove_command()`, `admin_empty_command()` | Delete/empty a path as admin                  |
| `admin_cached()`, `admin_authenticate()`, `admin_refresh()` | Credential check, prompt, keepalive |
| `ELEVATES_INLINE`, `restart_elevated()` | Per-command elevation (sudo), or relaunch Silt elevated (Windows) |
| `device_id()`, `dir_key()`             | Same-filesystem rule and symlink-loop detection           |
| `file_size()`                          | Bytes a file counts for (cloud placeholders count as 0)   |
| `is_in_use()`                          | Error means "open in another program": skip, don't fail   |
| `make_tree_writable()`                 | Undo read-only modes/attributes before retrying a delete  |
| `terminate()`                          | Stop a child process (SIGTERM on Unix)                    |
| `local_offset()`                       | Local UTC offset at a moment, for snapshot dates          |
| `ADMIN_*`, `GRANT_*`, `ROOT_*`, …      | UI wording for admin rights ("sudo" vs "Administrator")  |

## Adding a platform

Example: FreeBSD.

1. **Backend.** Create `src/platform/freebsd/mod.rs` with
   `pub struct FreeBsd;` and `impl Platform for FreeBsd`. Copy the macOS
   backend to start; it's the smallest. Split large parts into submodules,
   for example `targets.rs` and `packages.rs`.
2. **Select it.** In `src/platform/mod.rs`, add the backend:
   ```rust
   #[cfg(target_os = "freebsd")]
   mod freebsd;
   #[cfg(target_os = "freebsd")]
   pub type Current = freebsd::FreeBsd;
   ```
   Then add `target_os = "freebsd"` to the `compile_error!` guard. A Unix
   OS reuses `platform/unix.rs`; anything else needs its own OS layer (see
   `windows/sys.rs`) selected next to the `use … as os` lines.
3. **Release.** Add the Rust target triple to the matrix in
   `.github/workflows/release.yml`, and the OS to `ci.yml`.
4. **Installer.** Add one line to the `uname -s` case in `install.sh`
   that maps the OS to its triple suffix. (Windows also has `install.ps1`
   for machines without a POSIX shell.)

## Platform notes

**Linux.** Detects pacman, apt, dnf, zypper and nix. Supports the systemd
journal, core dumps, old Debian kernels, Flatpak and Snap. Release binaries
are static musl builds.

**macOS.** Homebrew formulae and casks appear in the Packages tab, and
the Apps tab lists every `.app` (plus bundle-less folders in
`/Applications`, linked apps, loose apps in Downloads/Desktop/Documents,
game-launcher installs and Caskroom apps) with the files each one scatters
across `~/Library` and `/Library`.

Targets include `brew cleanup`, `brew autoremove`, Xcode DerivedData,
DeviceSupport, Archives (Caution), simulator caches, unavailable
simulators, `~/Library/Logs`, crash reports, the Trash, Android SDK parts,
Unity and Claude VM caches, Electron/Chromium web caches, old installers in
Downloads, iOS backups and Mail downloads (Full Disk Access), staged macOS
updates and Time Machine local snapshots. Shared developer targets cover
Gradle, Bun, NuGet, Ollama models, pipx, extra rustup toolchains and
per-project `node_modules`, `target/` and virtualenvs.

**Leftovers.** Library entries named after a bundle id that no installed app,
package receipt or app name claims are offered as "Leftovers of …" targets.
The check is skipped entirely when Spotlight's app index looks incomplete.
`com.apple.*`, system and SDK ids are never touched, and containers need Full
Disk Access. Reading `~/.Trash` also requires it; without it the Trash target
falls back to asking Finder. Config lives in
`~/Library/Application Support/silt/config.toml`.

**Windows.** Release binaries are MSVC builds for x86_64 and ARM64. Config
lives in `%APPDATA%\silt\config.toml`; the Directories tab scans the system
drive.

*Privileges.* Windows has no `sudo` that can elevate one command and keep
the grant, so `ELEVATES_INLINE` is false: targets needing Administrator
(anything under `C:\Windows`, `ProgramData` or a drive root, and
machine-wide uninstalls) are listed with "size needs admin" where they can't
be read, and confirming a selection that includes them runs nothing and
asks the user to press `u`, which restarts Silt elevated in a new window
(one UAC prompt). `path_needs_root` probes for DELETE access, skipping the
user's own profile so drawing stays cheap.

*Deletion.* Files open in another program can't be deleted on Windows; the
engine skips them and reports "N in use — skipped" instead of failing the
target. Read-only files (git objects) are made writable and retried.
Junctions and directory symlinks are unlinked, never entered. Locked-down
folders (`Windows.old`, `$Windows.~BT`) are taken over with `takeown` and
`icacls` (Administrators by SID, so it works on any display language) before
removal.

*Targets.* `%TEMP%`, Explorer thumbnail/icon caches, `C:\Windows\Temp`,
Windows Update downloads, Delivery Optimization, WinSxS component cleanup
(DISM), error reports, `MEMORY.DMP`, minidumps and LiveKernelReports,
CBS/DISM logs, the Windows Installer `$PatchCache$`, NVIDIA driver downloads,
`C:\NVIDIA`/`C:\AMD`/`C:\Intel` extraction folders, upgrade staging,
`Windows.old` (Caution), the hibernation file (Caution, `powercfg`),
DirectX/NVIDIA/AMD/Intel shader caches, Chromium-browser caches per profile
and Firefox caches, Electron app caches (any folder with a Chromium
`Local State`/`Preferences`), Store app TempState and web caches, Steam web
cache/shader caches/partial downloads in every library, Epic launcher web
cache, Spotify, Adobe media cache, JetBrains caches and old IDE versions'
data, Scoop cache and old versions, Chocolatey backups, uv, Hugging Face and
PyTorch model caches, old installers in Downloads and the Recycle Bin on
every drive. `%LOCALAPPDATA%` holds app installs and state, so there is no
"other caches" catch-all: only exact cache folders are named.

*Packages.* The registry's Uninstall keys (machine 64/32-bit and per-user,
hiding system components and updates, like Settings does) plus Scoop apps.
MSI products uninstall with `msiexec /x … /passive`; others run their
`QuietUninstallString` or `UninstallString`. Leftover data is never purged
automatically, because many uninstallers return before they finish. Visual
C++ redistributables, .NET runtimes, WebView2 and Edge are protected.

*Restore points.* System Restore / Volume Shadow Copies are a snapshot
source, listed through CIM (not localized `vssadmin` output) and deleted with
`vssadmin delete shadows /shadow={id}`. Windows reports only the total space
per drive, so per-point sizes are unknown; the newest point per drive is
always kept.

*Scanning.* Cloud placeholders (OneDrive, Nextcloud and other Files On
Demand providers) count as 0 bytes, and registered sync roots are never
searched for project artifacts. `AppData` is skipped too, since installed
Electron apps keep `node_modules` there.
