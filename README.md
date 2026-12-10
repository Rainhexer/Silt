```
    ░▒▓█  silt  █▓▒░
  sift · settle · clean
```

**Tired of bulky storage cleaners that need subscriptions and are slow to use? Look no further! Silt is here.**

Silt is a free, open-source storage cleaner that lives in your terminal. It's a single ~2MB static binary written in Rust. It has no dependencies, no accounts and no subscriptions. It starts instantly, scans fast, and shows you what's eating your disk in a clear and understandable way. You mark what you want gone, from directories, curated cleanup targets or installed packages, and clear it all with one confirmation.

**Why Silt is different**

- **Fast and tiny.** One Rust binary, instant startup, no daemon, no GUI toolkit.
- **Safe by design.** A fixed target registry is the only source of deletable paths, risk tiers separate Safe from Caution, and Silt never runs as root (on Windows it runs elevated only when you press `u`).
- **Platform-aware.** On Linux it purges pacman/apt/dnf/zypper caches, the systemd journal and Flatpak; on macOS it handles Homebrew, Xcode DerivedData, simulators and `~/Library` caches; on Windows it finds the gigabytes hiding in temp folders, Windows Update leftovers, shader caches, crash dumps, `Windows.old` and restore points. Containers and user caches the right way everywhere.
- **Yours to keep.** With an MIT license you can modify, share, tweak and contribute to making the best storage cleaner there is.

## Install (latest release)

One command on **Linux** (any distro), **macOS** (Intel or Apple Silicon) or **Windows** (Git Bash/MSYS2), no dependencies:

```bash
curl -fsSL https://github.com/Rainhexer/Silt/releases/latest/download/install.sh | sh
```

Detects your OS and CPU (x86_64 or ARM), downloads the binary built for exactly that platform to `/usr/local/bin` (or `~/.local/bin` if that doesn't exist or isn't writable; always `~/.local/bin` on Windows), and makes `silt` available in your terminal. On macOS, make sure `~/.local/bin` is on your `PATH` if the installer falls back to it.

On **Windows** without a POSIX shell, use PowerShell instead. It installs to `%LOCALAPPDATA%\Programs\silt` and adds that to your user `PATH`, no admin rights needed:

```powershell
irm https://github.com/Rainhexer/Silt/releases/latest/download/install.ps1 | iex
```

Re-run the same command to update.

### From source (Bleeding-Edge)

```bash
cargo install --git https://github.com/Rainhexer/Silt
```

## Use

```bash
silt                              # interactive TUI
silt --json --root /              # headless scan report
silt --all-safe                   # clean safe targets
silt --target=cache-npm           # clean one target by id
silt --list-targets               # list what can be cleaned
```

Headless cleanup deletes immediately — it prints the plan, then executes it.
There is no dry-run mode. In the TUI, deletion happens only after an explicit
`y` on the confirmation.

Five tabs (Tab/Shift-Tab, 1-5): **Directories** (ncdu-style drill), **Targets** (curated
targets with risk tiers), **Packages** (installed packages), **System**
(mounts/pressure), **Log** (action log). On macOS a sixth tab, **Apps**, sits
after Packages (so keys run 1-6).

**Apps (macOS)** lists every `.app` in `/Applications` and `~/Applications`
with its total footprint and when it was last opened. `s` cycles the sort
between size, least used and name. Marking an app queues a deep uninstall: the
bundle plus the files it left in `~/Library` and `/Library` (Application
Support, Caches, Containers, Group Containers, Preferences, Saved State,
HTTPStorages, WebKit, Logs, LaunchAgents/Daemons, PrivilegedHelperTools).
Files are matched by bundle id, or by exact app name in folders where vendors
use the name. The detail panel shows every path before you confirm. Running apps
are asked to quit first. Apple apps are protected. Leftovers are only removed
once the bundle itself is gone.

**Windows.** Targets cover `%TEMP%` and `C:\Windows\Temp`, Windows Update
downloads, Delivery Optimization, superseded WinSxS components (DISM), error
reports and crash dumps (including `MEMORY.DMP` and LiveKernelReports),
servicing logs, upgrade staging (`$Windows.~BT`) and `Windows.old`, the
hibernation file, DirectX/NVIDIA/AMD/Intel shader caches, per-profile browser
caches (Chrome, Edge, Brave, Vivaldi, Opera, Firefox), Electron app caches,
Store app temp files, Steam and Epic caches, Adobe media cache, old JetBrains
IDE versions, Scoop/Chocolatey leftovers, old installers in Downloads and the
Recycle Bin on every drive. The Packages tab lists everything in Settings ›
Installed apps plus Scoop apps and runs each one's own uninstaller. Shared
runtimes (Visual C++, .NET, WebView2) are protected. Files another program
has open are skipped, not reported as failures. System targets need
Administrator: press `u` to restart Silt elevated (one UAC prompt). System
Restore points use the same "older than" picker as Linux snapshots, and the
newest one per drive is always kept.

**System snapshots (Linux).** Restore points made by **Snapper** (one target
per config), **Timeshift**, **ZFS** and **LVM** show up as Caution targets.
`Space` on one opens an "older than" picker — 1, 3, 7, 14, 30 or 90 days, or a
custom date (`2026-10-01`) or age (`45d`, `6w`, `3m`) — and every choice shows
how many snapshots it covers and how much space it frees. Exact where the tool
allows (ZFS dry runs, Timeshift rsync hard-link accounting, LVM classic
snapshots); a `≥` lower bound for btrfs exclusive usage. Snapshots a tool still
needs (Snapper's booted/default snapshot, held or cloned ZFS snapshots, an LVM
snapshot mid-merge) are never deleted. Listing needs root: if sudo has no
cached credentials, press `u` in the picker. Headless:
`silt --target=snapshots-snapper-root --older-than=14d`.

Mark items with `Space` in Directories, Targets, Packages and Apps. Selections
persist across tabs and are summarized in a box at the bottom. `Enter` (from
any tab) opens one confirmation covering everything selected.

Safe targets are bulk-selectable; Caution targets require per-item confirmation.
Vim keys (`j/k/h/l`), 8 live-switchable themes (`t`/`T`).

## Architecture

```
src/
  main.rs       CLI
  app.rs        state + event loop
  scanner/      walker + mounts
  targets/      fixed registry (sole deletion authority) + shared targets
  packages/     installed-package model
  ui/           ratatui rendering
  platform/     the only OS-specific code
    mod.rs        `Platform` trait + shared system profile
    unix.rs       OS layer for every Unix-like OS (sudo, permissions, time)
    linux/        pacman/apt/dnf/zypper, journald, Flatpak, Snap
    macos/        Homebrew, Xcode, ~/Library
    windows/      temp/update/dump folders, shader caches, installed programs
      sys.rs        Windows OS layer (elevation, file attributes, time)
```

Everything outside `platform/` is platform-agnostic, so a fix there lands on
every OS. Each release binary compiles in exactly one backend. Adding an OS is
described in [docs/PLATFORMS.md](docs/PLATFORMS.md).

The target registry is the only source of deletable paths. Never runs as root (Windows: only when you restart it elevated with `u`).

## License

[MIT](LICENSE)
