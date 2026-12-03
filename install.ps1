# OpenAgentHarness one-line installer (Windows, PowerShell).
#
#   powershell -ExecutionPolicy Bypass -c "irm https://raw.githubusercontent.com/Sangeeth-Talluri/open-agent-harness/main/install.ps1 | iex"
#
# Downloads the latest release binary (x86_64-pc-windows-msvc) from
# GitHub Releases, verifies its SHA256 when the release ships a
# SHA256SUMS file, installs oah.exe into $env:LOCALAPPDATA\oah, and
# adds that directory to the user PATH if it is not already there.
# No admin rights, no telemetry.
$ErrorActionPreference = 'Stop'

$Repo = 'Sangeeth-Talluri/open-agent-harness'
$Target = 'x86_64-pc-windows-msvc'

# --- Resolve the latest release ----------------------------------------------
$Latest = Invoke-RestMethod -Uri "https://api.github.com/repos/$Repo/releases/latest"
$Tag = $Latest.tag_name
if (-not $Tag) { throw "Could not determine the latest release tag for $Repo" }
$Version = $Tag -replace '^v', ''
$Asset = "oah-$Version-$Target.zip"
$Base = "https://github.com/$Repo/releases/download/$Tag"

Write-Host "Latest release: $Tag"
Write-Host "Platform:       $Target"
Write-Host "Downloading:    $Asset"

$Work = Join-Path ([System.IO.Path]::GetTempPath()) ("oah-install-" + [System.Guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Force -Path $Work | Out-Null
try {
    $ZipPath = Join-Path $Work $Asset
    Invoke-WebRequest -Uri "$Base/$Asset" -OutFile $ZipPath -UseBasicParsing

    # --- Verify SHA256 when the release provides SHA256SUMS ------------------
    $SumsPath = Join-Path $Work 'SHA256SUMS'
    try {
        Invoke-WebRequest -Uri "$Base/SHA256SUMS" -OutFile $SumsPath -UseBasicParsing
        $Line = Get-Content $SumsPath | Where-Object { $_ -match [regex]::Escape($Asset) } | Select-Object -First 1
        if ($Line) {
            $Expected = ($Line -split '\s+')[0].ToLower()
            $Actual = (Get-FileHash -Algorithm SHA256 -Path $ZipPath).Hash.ToLower()
            if ($Actual -ne $Expected) { throw "SHA256 mismatch for $Asset (expected $Expected, got $Actual)" }
            Write-Host "SHA256 verified."
        } else {
            Write-Host "Note: $Asset not listed in SHA256SUMS - skipping checksum verification"
        }
    } catch {
        if ($_.Exception.Message -like 'SHA256 mismatch*') { throw }
        Write-Host "Note: this release has no SHA256SUMS file - skipping checksum verification"
    }

    # --- Extract and install ---------------------------------------------------
    $InstallDir = Join-Path $env:LOCALAPPDATA 'oah'
    New-Item -ItemType Directory -Force -Path $InstallDir | Out-Null
    Expand-Archive -Path $ZipPath -DestinationPath $Work -Force
    $Exe = Get-ChildItem -Path $Work -Recurse -Filter 'oah.exe' | Select-Object -First 1
    if (-not $Exe) { throw "The archive did not contain an 'oah.exe' binary" }
    Copy-Item $Exe.FullName -Destination (Join-Path $InstallDir 'oah.exe') -Force
    Write-Host "Installed: $(Join-Path $InstallDir 'oah.exe')"

    # --- Add to the user PATH if missing ---------------------------------------
    $UserPath = [Environment]::GetEnvironmentVariable('Path', 'User')
    if (($UserPath -split ';') -notcontains $InstallDir) {
        $NewPath = if ([string]::IsNullOrEmpty($UserPath)) { $InstallDir } else { "$UserPath;$InstallDir" }
        [Environment]::SetEnvironmentVariable('Path', $NewPath, 'User')
        Write-Host "Added $InstallDir to your user PATH."
    }
    if (($env:Path -split ';') -notcontains $InstallDir) {
        $env:Path = "$env:Path;$InstallDir"
    }
    Write-Host "Restart your terminal so the PATH change takes effect, then run 'oah --help'."
} finally {
    Remove-Item -Recurse -Force $Work -ErrorAction SilentlyContinue
}
