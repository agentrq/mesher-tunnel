# SPDX-License-Identifier: Apache-2.0
#
# mesher-tunnel installer and updater for Windows.
#
#   irm https://raw.githubusercontent.com/agentrq/mesher-tunnel/main/setup/install.ps1 | iex
#
# It downloads the release archive for this machine from GitHub Releases,
# verifies it against the release's checksums.txt (mandatory, no flag skips
# it), puts mesher-tunnel.exe in %LOCALAPPDATA%\Programs\mesher-tunnel and adds
# that folder to the user PATH. It does not enrol the machine or start
# anything, and it refuses to run as Administrator.
#
# ASCII only: Windows PowerShell 5.1 reads a BOM-less script as the ANSI code
# page.
#
# Environment (irm | iex takes no parameters):
#
#   MESHER_TUNNEL_VERSION       a release to install, e.g. 0.1.0 or v0.1.0
#   MESHER_TUNNEL_INSTALL_DIR   where to put it
#   GITHUB_TOKEN                used for the API call, if set

$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'

$Repo = 'agentrq/mesher-tunnel'
$Api = "https://api.github.com/repos/$Repo/releases"
$Downloads = "https://github.com/$Repo/releases/download"
$ReleasesPage = "https://github.com/$Repo/releases"
$Server = 'https://app.mesher.sh'

function Say([string]$Message) { Write-Host $Message }
function Note([string]$Message) { Write-Host "  $Message" }
function Die([string]$Message) {
    Write-Host "error: $Message" -ForegroundColor Red
    # throw, not exit: under irm | iex, exit would close the window.
    throw $Message
}

$identity = [Security.Principal.WindowsIdentity]::GetCurrent()
$principal = New-Object Security.Principal.WindowsPrincipal($identity)
if ($principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
    Die "do not run this as Administrator. Run it from a regular, non-elevated PowerShell window, as the user that will run mesher-tunnel."
}

switch ($env:PROCESSOR_ARCHITECTURE) {
    'AMD64' { $arch = 'x86_64' }
    'ARM64' { $arch = 'aarch64' }
    default { Die "unsupported architecture: $($env:PROCESSOR_ARCHITECTURE). See $ReleasesPage" }
}
$filename = "mesher-tunnel-windows-$arch.zip"

[Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12

if ($env:MESHER_TUNNEL_VERSION) {
    $tag = 'v' + ($env:MESHER_TUNNEL_VERSION -replace '^v', '')
}
else {
    Say 'Looking up the latest mesher-tunnel release...'
    $headers = @{ 'Accept' = 'application/vnd.github+json' }
    if ($env:GITHUB_TOKEN) { $headers['Authorization'] = "Bearer $($env:GITHUB_TOKEN)" }
    try {
        $latest = Invoke-RestMethod -Uri "$Api/latest" -Headers $headers -UseBasicParsing
    }
    catch {
        Die 'could not reach the GitHub release API. Is the network up?'
    }
    $tag = $latest.tag_name
    if (-not $tag) { Die "no mesher-tunnel release found. See $ReleasesPage" }
}
$version = $tag -replace '^v', ''

$destDir = $env:MESHER_TUNNEL_INSTALL_DIR
if (-not $destDir) {
    $destDir = Join-Path (Join-Path $env:LOCALAPPDATA 'Programs') 'mesher-tunnel'
}
$exePath = Join-Path $destDir 'mesher-tunnel.exe'

$alreadyInstalled = $false
if (Test-Path $exePath) {
    $current = & $exePath version 2>$null | Select-Object -First 1
    if ($current -and $current.ToString() -eq "mesher-tunnel $version") {
        Say "mesher-tunnel $version is already installed at $exePath."
        $alreadyInstalled = $true
    }
}

if (-not $alreadyInstalled) {
    $tmpDir = Join-Path ([IO.Path]::GetTempPath()) "mesher-tunnel-$([IO.Path]::GetRandomFileName())"
    New-Item -ItemType Directory -Path $tmpDir -Force | Out-Null
    try {
        $download = Join-Path $tmpDir $filename
        Say "Downloading $filename ($tag)..."
        try {
            Invoke-WebRequest -Uri "$Downloads/$tag/$filename" -OutFile $download -UseBasicParsing
        }
        catch {
            Die "download failed: $Downloads/$tag/$filename. Is $tag a release? See $ReleasesPage"
        }
        $checksums = Join-Path $tmpDir 'checksums.txt'
        try {
            Invoke-WebRequest -Uri "$Downloads/$tag/checksums.txt" -OutFile $checksums -UseBasicParsing
        }
        catch {
            Die "could not download checksums.txt for $tag, so $filename cannot be verified. Nothing was installed."
        }
        $expected = $null
        foreach ($line in Get-Content $checksums) {
            $fields = $line -split '\s+'
            if ($fields.Count -ge 2 -and ($fields[1] -replace '^\*', '') -eq $filename) {
                $expected = $fields[0].ToLower()
                break
            }
        }
        if (-not $expected) { Die "checksums.txt for $tag does not list $filename. Nothing was installed." }
        $actual = (Get-FileHash -Path $download -Algorithm SHA256).Hash.ToLower()
        if ($actual -ne $expected) {
            Die "checksum mismatch for $filename -- the download is corrupt or has been tampered with. Nothing was installed."
        }
        Note 'Checksum verified.'

        $unpacked = Join-Path $tmpDir 'unpacked'
        Expand-Archive -Path $download -DestinationPath $unpacked -Force
        $exeSource = Join-Path $unpacked 'mesher-tunnel.exe'
        if (-not (Test-Path $exeSource)) { Die "$filename did not contain mesher-tunnel.exe" }

        New-Item -ItemType Directory -Path $destDir -Force | Out-Null
        Say "Installing to $exePath..."
        try {
            Copy-Item -Path $exeSource -Destination $exePath -Force
        }
        catch {
            Die "could not write $exePath. Is mesher-tunnel running? Stop it and run this again."
        }
    }
    finally {
        Remove-Item -Recurse -Force $tmpDir -ErrorAction SilentlyContinue
    }
    Say ''
    Say "Installed mesher-tunnel $version to $exePath"
}

$userPath = [Environment]::GetEnvironmentVariable('Path', 'User')
$entries = @()
if ($userPath) { $entries = $userPath -split ';' }
if ($entries -notcontains $destDir) {
    $newPath = if ($userPath) { "$userPath;$destDir" } else { $destDir }
    [Environment]::SetEnvironmentVariable('Path', $newPath, 'User')
    $env:Path = "$env:Path;$destDir"
    Say ''
    Note "$destDir was added to your PATH. Open a new terminal for it to take effect there;"
    Note 'it already works in this one.'
}

Say ''
Say 'Next: enrol this machine with mesher (you approve it in your browser):'
Say ''
Say "  mesher-tunnel enroll --server $Server"
