#!/bin/sh
# Silt installer — downloads the latest prebuilt binary for this OS and CPU
# from GitHub releases. Same script, same command on every platform:
#
#   curl -fsSL https://github.com/Rainhexer/Silt/releases/latest/download/install.sh | sh
#
# On Windows it runs from Git Bash, MSYS2 or Cygwin. Without a POSIX shell,
# use the PowerShell installer instead:
#
#   irm https://github.com/Rainhexer/Silt/releases/latest/download/install.ps1 | iex
#
# Each platform gets only its own binary (built with only that platform's
# backend), so nothing for other systems is ever downloaded.
#
# Adding a platform = one line in each `case` below plus a build target in
# .github/workflows/release.yml.
set -eu

REPO="Rainhexer/Silt"
BIN="silt"

die() {
    echo "error: $*" >&2
    echo "build from source instead: cargo install --git https://github.com/$REPO" >&2
    exit 1
}

EXE=""
WINDOWS=""
case "$(uname -s)" in
    Linux)  OS_TRIPLE="unknown-linux-musl" ;;
    Darwin) OS_TRIPLE="apple-darwin" ;;
    MINGW* | MSYS* | CYGWIN*)
        OS_TRIPLE="pc-windows-msvc"
        EXE=".exe"
        WINDOWS=1
        ;;
    *)      die "unsupported OS: $(uname -s)" ;;
esac

case "$(uname -m)" in
    x86_64 | amd64)  ARCH="x86_64" ;;
    aarch64 | arm64) ARCH="aarch64" ;;
    *)               die "unsupported architecture: $(uname -m)" ;;
esac

TARGET="$ARCH-$OS_TRIPLE"
URL="https://github.com/$REPO/releases/latest/download/$BIN-$TARGET.tar.gz"

# Prefer /usr/local/bin when it exists and is writable, otherwise ~/.local/bin.
# On Windows always the per-user folder: /usr/local/bin there lives inside
# the Git/MSYS2 install and isn't on the Windows PATH.
if [ -z "$WINDOWS" ] && [ -d /usr/local/bin ] && [ -w /usr/local/bin ]; then
    INSTALL_DIR="/usr/local/bin"
else
    INSTALL_DIR="${XDG_BIN_HOME:-$HOME/.local/bin}"
    mkdir -p "$INSTALL_DIR"
fi

TMPDIR_DL="$(mktemp -d)"
trap 'rm -rf "$TMPDIR_DL"' EXIT

echo "downloading $URL"
if command -v curl >/dev/null 2>&1; then
    curl -fsSL "$URL" -o "$TMPDIR_DL/$BIN.tar.gz"
elif command -v wget >/dev/null 2>&1; then
    wget -q "$URL" -O "$TMPDIR_DL/$BIN.tar.gz"
else
    die "need curl or wget"
fi

tar -xzf "$TMPDIR_DL/$BIN.tar.gz" -C "$TMPDIR_DL"
# cp + chmod rather than `install`: identical behaviour on GNU and BSD.
cp "$TMPDIR_DL/$BIN$EXE" "$INSTALL_DIR/$BIN$EXE.tmp"
chmod 755 "$INSTALL_DIR/$BIN$EXE.tmp"
mv -f "$INSTALL_DIR/$BIN$EXE.tmp" "$INSTALL_DIR/$BIN$EXE"

echo "installed $BIN to $INSTALL_DIR/$BIN$EXE"

case ":$PATH:" in
    *":$INSTALL_DIR:"*) ;;
    *)
        echo
        echo "note: $INSTALL_DIR is not in your PATH. Add this to your shell profile:"
        echo "  export PATH=\"$INSTALL_DIR:\$PATH\""
        ;;
esac
if [ -n "$WINDOWS" ]; then
    # Shells other than this one (PowerShell, cmd, Windows Terminal) read
    # the Windows user PATH, not the shell profile.
    WIN_DIR="$INSTALL_DIR"
    if command -v cygpath >/dev/null 2>&1; then
        WIN_DIR="$(cygpath -w "$INSTALL_DIR")"
    fi
    echo
    echo "to run silt from PowerShell or cmd, add it to your Windows PATH (once, in PowerShell):"
    echo "  [Environment]::SetEnvironmentVariable('Path', [Environment]::GetEnvironmentVariable('Path', 'User') + ';$WIN_DIR', 'User')"
fi

"$INSTALL_DIR/$BIN$EXE" --version
