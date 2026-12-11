# Standalone Windows installer for Caliper (https://github.com/edonadei/caliper).
# Usage:
#   irm https://github.com/edonadei/caliper/releases/latest/download/install.ps1 | iex
# Environment overrides:
#   $env:CALIPER_VERSION     Pin a specific release tag (default: latest)
#   $env:CALIPER_INSTALL_DIR Destination directory (default: $env:LOCALAPPDATA\Programs\caliper\bin)
#   $env:CALIPER_REPO        GitHub repo slug (default: edonadei/caliper)

$ErrorActionPreference = 'Stop'
[Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12

$Repo = if ($env:CALIPER_REPO) { $env:CALIPER_REPO } else { 'edonadei/caliper' }
$Version = if ($env:CALIPER_VERSION) { $env:CALIPER_VERSION } else { 'latest' }
$InstallDir = if ($env:CALIPER_INSTALL_DIR) {
    $env:CALIPER_INSTALL_DIR
} else {
    Join-Path $env:LOCALAPPDATA 'Programs\caliper\bin'
}

if (-not [Environment]::Is64BitOperatingSystem) {
    throw 'caliper installer: 32-bit Windows is not supported.'
}
$Arch = $env:PROCESSOR_ARCHITECTURE
if ($Arch -eq 'ARM64') {
    throw 'caliper installer: native Windows ARM64 binaries are not yet published. Install via `uv tool install caliper-eval` or run under x64 emulation.'
}

$Archive = 'caliper-x86_64-pc-windows-msvc.zip'
if ($Version -eq 'latest') {
    $BaseUrl = "https://github.com/$Repo/releases/latest/download"
} else {
    $Tag = if ($Version.StartsWith('v')) { $Version } else { "v$Version" }
    $BaseUrl = "https://github.com/$Repo/releases/download/$Tag"
}

$TempDir = Join-Path ([System.IO.Path]::GetTempPath()) ("caliper-install-" + [Guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Force -Path $TempDir | Out-Null

try {
    $ArchivePath = Join-Path $TempDir $Archive
    $SumsPath = Join-Path $TempDir 'SHA256SUMS.txt'

    Write-Host "Downloading $Archive..."
    Invoke-WebRequest -UseBasicParsing -Uri "$BaseUrl/$Archive" -OutFile $ArchivePath
    Invoke-WebRequest -UseBasicParsing -Uri "$BaseUrl/SHA256SUMS.txt" -OutFile $SumsPath

    $Expected = $null
    foreach ($Line in Get-Content -Path $SumsPath) {
        if ($Line -match '^([0-9a-fA-F]{64})\s+\*?(.+)$') {
            if ($Matches[2].Trim() -eq $Archive) {
                $Expected = $Matches[1].ToLowerInvariant()
                break
            }
        }
    }
    if (-not $Expected) {
        throw "caliper installer: no checksum entry for $Archive in SHA256SUMS.txt"
    }

    $Actual = (Get-FileHash -Path $ArchivePath -Algorithm SHA256).Hash.ToLowerInvariant()
    if ($Actual -ne $Expected) {
        throw "caliper installer: checksum mismatch for $Archive (expected $Expected, got $Actual)"
    }

    $ExtractDir = Join-Path $TempDir 'extract'
    Expand-Archive -Path $ArchivePath -DestinationPath $ExtractDir -Force
    $SourceBin = Join-Path $ExtractDir 'caliper.exe'
    if (-not (Test-Path $SourceBin)) {
        throw 'caliper installer: archive did not contain caliper.exe'
    }

    New-Item -ItemType Directory -Force -Path $InstallDir | Out-Null
    $DestBin = Join-Path $InstallDir 'caliper.exe'
    Copy-Item -Path $SourceBin -Destination $DestBin -Force

    $UserPath = [Environment]::GetEnvironmentVariable('Path', 'User')
    $Entries = if ($UserPath) { $UserPath -split ';' | Where-Object { $_ } } else { @() }
    if ($Entries -notcontains $InstallDir) {
        $NewUserPath = ($Entries + $InstallDir) -join ';'
        [Environment]::SetEnvironmentVariable('Path', $NewUserPath, 'User')
        Write-Host "Added $InstallDir to your user PATH."
    }
    if (($env:Path -split ';') -notcontains $InstallDir) {
        $env:Path = "$InstallDir;$env:Path"
    }

    $InstalledVer = & $DestBin --version
    Write-Host "Installed $InstalledVer to $DestBin"
} finally {
    Remove-Item -Recurse -Force -ErrorAction SilentlyContinue $TempDir
}
