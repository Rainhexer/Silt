# Silt installer for Windows (PowerShell 5.1+), for machines without a POSIX
# shell. Downloads the latest prebuilt binary from GitHub releases:
#
#   irm https://github.com/Rainhexer/Silt/releases/latest/download/install.ps1 | iex
#
# Installs to %LOCALAPPDATA%\Programs\silt and adds that folder to your user
# PATH. No administrator rights needed. (Git Bash/MSYS2 users can use
# install.sh instead.)

$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'  # Invoke-WebRequest is ~10x faster without it

$repo = 'Rainhexer/Silt'
$arch = switch ($env:PROCESSOR_ARCHITECTURE) {
    'AMD64' { 'x86_64' }
    'ARM64' { 'aarch64' }
    default { throw "unsupported architecture: $env:PROCESSOR_ARCHITECTURE (build from source: cargo install --git https://github.com/$repo)" }
}
$target = "$arch-pc-windows-msvc"
$url = "https://github.com/$repo/releases/latest/download/silt-$target.zip"
$dir = Join-Path $env:LOCALAPPDATA 'Programs\silt'
$tmp = Join-Path ([IO.Path]::GetTempPath()) ("silt-" + [Guid]::NewGuid())

New-Item -ItemType Directory -Force -Path $dir, $tmp | Out-Null
try {
    Write-Host "downloading $url"
    [Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12
    Invoke-WebRequest -Uri $url -OutFile (Join-Path $tmp 'silt.zip') -UseBasicParsing
    Expand-Archive -Path (Join-Path $tmp 'silt.zip') -DestinationPath $tmp -Force
    Copy-Item -Path (Join-Path $tmp 'silt.exe') -Destination (Join-Path $dir 'silt.exe') -Force
} finally {
    Remove-Item -Recurse -Force $tmp -ErrorAction SilentlyContinue
}
Write-Host "installed silt to $dir\silt.exe"

$userPath = [Environment]::GetEnvironmentVariable('Path', 'User')
if (-not (($userPath -split ';') -contains $dir)) {
    $newPath = if ($userPath) { "$userPath;$dir" } else { $dir }
    [Environment]::SetEnvironmentVariable('Path', $newPath, 'User')
    $env:Path = "$env:Path;$dir"
    Write-Host "added $dir to your user PATH (open a new terminal to use it everywhere)"
}

& (Join-Path $dir 'silt.exe') --version
