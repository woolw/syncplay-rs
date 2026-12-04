# Installs syncplay-rs on Windows from its GitHub releases. After that it
# updates itself (the "Update to X" button), but running this again also
# updates an install made by this script; it does nothing if you're current.
#
#   irm https://raw.githubusercontent.com/woolw/syncplay-rs/main/scripts/install.ps1 | iex
#
# With options, run it as a script block (or save it and run the file):
#
#   & ([scriptblock]::Create((irm https://raw.githubusercontent.com/woolw/syncplay-rs/main/scripts/install.ps1))) -Version v0.3.3
#
#   -Version TAG   install that release instead of the latest
#   -Force         reinstall even if that version is already installed
#   -Uninstall     remove what this script installed
#
# Installs to %LOCALAPPDATA%\Programs\syncplay-rs, adds that folder to your
# user PATH, and adds a Start menu shortcut. Downloads are checked against
# the release's SHA256SUMS. You need mpv on PATH, or playerpath set in
# syncplay.ini.
param(
    [string]$Version = "",
    [switch]$Force,
    [switch]$Uninstall
)

$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'   # Invoke-WebRequest is very slow with it
# Windows PowerShell 5 may not offer TLS 1.2 by default; GitHub requires it.
[Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12

$repo = 'woolw/syncplay-rs'
$dir = Join-Path $env:LOCALAPPDATA 'Programs\syncplay-rs'
$exe = Join-Path $dir 'syncplay-rs.exe'
# The exe is a GUI app and prints nothing for --version, so remember it here.
$versionFile = Join-Path $dir 'version.txt'
$shortcut = Join-Path ([Environment]::GetFolderPath('Programs')) 'Syncplay-rs.lnk'

function Set-UserPath([bool]$present) {
    $current = [Environment]::GetEnvironmentVariable('Path', 'User')
    $parts = @($current -split ';' | Where-Object { $_ -and ($_.TrimEnd('\') -ne $dir) })
    if ($present) { $parts += $dir }
    $new = $parts -join ';'
    if ($new -ne $current) {
        [Environment]::SetEnvironmentVariable('Path', $new, 'User')
        return $true
    }
    return $false
}

if ($Uninstall) {
    Remove-Item -Recurse -Force -ErrorAction SilentlyContinue $dir, $shortcut
    [void](Set-UserPath $false)
    Write-Host 'Removed syncplay-rs. Your settings in syncplay.ini are untouched.'
    return
}

if ($Version -and -not $Version.StartsWith('v')) { $Version = "v$Version" }
if (-not $Version) {
    try {
        $Version = (Invoke-RestMethod "https://api.github.com/repos/$repo/releases/latest").tag_name
    } catch {
        throw "Couldn't reach GitHub to find the latest release: $_"
    }
}
$plain = $Version.TrimStart('v')

$installed = ''
if ((Test-Path $exe) -and (Test-Path $versionFile)) {
    $installed = (Get-Content $versionFile -Raw).Trim()
}
if ($installed -eq $plain -and -not $Force) {
    Write-Host "syncplay-rs $plain is already installed and current."
    return
}
if ($installed) {
    Write-Host "==> Updating syncplay-rs $installed -> $plain"
} else {
    Write-Host "==> Installing syncplay-rs $plain"
}

$work = Join-Path ([IO.Path]::GetTempPath()) ("syncplay-rs-" + [guid]::NewGuid())
New-Item -ItemType Directory -Path $work | Out-Null
try {
    $asset = "syncplay-rs-$Version-x86_64-windows.zip"
    $base = "https://github.com/$repo/releases/download/$Version"
    $zip = Join-Path $work $asset
    try {
        Invoke-WebRequest -UseBasicParsing -Uri "$base/$asset" -OutFile $zip
        Invoke-WebRequest -UseBasicParsing -Uri "$base/SHA256SUMS" -OutFile (Join-Path $work 'SHA256SUMS')
    } catch {
        throw "Couldn't download $asset (does release $Version exist and have binaries yet?): $_"
    }
    $expected = $null
    foreach ($line in Get-Content (Join-Path $work 'SHA256SUMS')) {
        $fields = $line -split '\s+', 2
        if ($fields.Count -eq 2 -and $fields[1].TrimStart('*') -eq $asset) { $expected = $fields[0] }
    }
    if (-not $expected) { throw "$asset isn't listed in the release's SHA256SUMS" }
    $actual = (Get-FileHash -Algorithm SHA256 $zip).Hash
    if ($actual -ne $expected) { throw "Checksum mismatch for $asset; not installing it." }

    Expand-Archive -Path $zip -DestinationPath $work
    $unpacked = Join-Path $work "syncplay-rs-$Version-x86_64-windows"
    if (-not (Test-Path (Join-Path $unpacked 'syncplay-rs.exe'))) {
        throw "The download doesn't contain syncplay-rs.exe"
    }

    New-Item -ItemType Directory -Force -Path $dir | Out-Null
    # A running exe can't be overwritten, but it can be renamed out of the way.
    $old = "$exe.old"
    Remove-Item -Force -ErrorAction SilentlyContinue $old
    if (Test-Path $exe) { Move-Item -Force $exe $old }
    Copy-Item -Force (Join-Path $unpacked '*') $dir
    Remove-Item -Force -ErrorAction SilentlyContinue $old
    Set-Content -Path $versionFile -Value $plain -Encoding ASCII
} finally {
    Remove-Item -Recurse -Force -ErrorAction SilentlyContinue $work
}

$shell = New-Object -ComObject WScript.Shell
$link = $shell.CreateShortcut($shortcut)
$link.TargetPath = $exe
$link.WorkingDirectory = $dir
$link.Description = 'Watch videos in sync with friends (Syncplay client)'
$link.Save()

Write-Host "==> Installed $exe"
if (Set-UserPath $true) {
    Write-Host "Added $dir to your user PATH; open a new terminal to use 'syncplay-rs'."
}
if (-not (Get-Command mpv -ErrorAction SilentlyContinue)) {
    Write-Host "Note: mpv isn't on your PATH; install it, or set playerpath in syncplay.ini."
}
Write-Host 'Done. Run this script again any time to update.'
