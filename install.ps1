param(
    [ValidateSet("app", "ide", "agent", "")]
    [string]$Mode = "",
    [switch]$Gui,
    [switch]$DryRun,
    [switch]$Yes,
    [switch]$NoTimer
)

$ErrorActionPreference = "Stop"

$arch = if ($env:PROCESSOR_ARCHITECTURE -eq "ARM64") { "aarch64" } else { "x86_64" }
$asset = "antigravity-update-windows-$arch.exe"

$repo = if ($env:ANTIGRAVITY_RELEASE_REPO) { $env:ANTIGRAVITY_RELEASE_REPO } else { "SKTS-007/Antigravity-IDE-Updater" }
$baseUrl = if ($env:ANTIGRAVITY_RELEASE_BASE_URL) { $env:ANTIGRAVITY_RELEASE_BASE_URL.TrimEnd("/") } else { "https://github.com/$repo/releases/latest/download" }

$binDir = Join-Path $env:LOCALAPPDATA "antigravity-update\bin"
$targetExe = Join-Path $binDir "antigravity-update.exe"

$localRelease = Join-Path $PSScriptRoot "target\release\antigravity-update.exe"
$tmpDir = Join-Path $env:TEMP ("ag-updater-" + [guid]::NewGuid().ToString("N"))

try {
    $sourceExe = $null
    if (-not $env:ANTIGRAVITY_RELEASE_BASE_URL -and (Test-Path $localRelease)) {
        $sourceExe = $localRelease
    } elseif (-not $env:ANTIGRAVITY_RELEASE_BASE_URL -and (Test-Path (Join-Path $PSScriptRoot "Cargo.toml")) -and (Get-Command cargo -ErrorAction SilentlyContinue)) {
        Write-Host "Building antigravity-update.exe from source..."
        Push-Location $PSScriptRoot
        try {
            & cargo build --release
            if ($LASTEXITCODE -ne 0) { throw "cargo build failed" }
        } finally {
            Pop-Location
        }
        $sourceExe = $localRelease
    } else {
        New-Item -ItemType Directory -Force -Path $tmpDir | Out-Null
        $dlExe = Join-Path $tmpDir $asset
        $dlSums = Join-Path $tmpDir "SHA256SUMS"

        Write-Host "Downloading $asset..."
        Invoke-WebRequest -UseBasicParsing -Uri "$baseUrl/$asset" -OutFile $dlExe
        Invoke-WebRequest -UseBasicParsing -Uri "$baseUrl/SHA256SUMS" -OutFile $dlSums

        $expectedLine = Get-Content $dlSums | Where-Object { $_ -match "^([0-9a-fA-F]{64})\s+\*?$([regex]::Escape($asset))$" } | Select-Object -First 1
        if (-not $expectedLine) {
            throw "SHA256SUMS does not contain a valid entry for $asset"
        }
        $expectedHash = ($expectedLine -split "\s+")[0].ToLowerInvariant()
        $actualHash = (Get-FileHash -Path $dlExe -Algorithm SHA256).Hash.ToLowerInvariant()
        if ($actualHash -ne $expectedHash) {
            throw "SHA-256 verification failed for $asset"
        }
        $sourceExe = $dlExe
    }

    if (-not $DryRun) {
        New-Item -ItemType Directory -Force -Path $binDir | Out-Null
        if ($sourceExe -ne $targetExe) {
            Copy-Item -Force $sourceExe $targetExe
        }

        $userPath = [Environment]::GetEnvironmentVariable("Path", "User")
        $entries = if ($userPath) { $userPath -split ";" } else { @() }
        if ($entries -notcontains $binDir) {
            $newPath = (($entries + $binDir) | Where-Object { $_ }) -join ";"
            [Environment]::SetEnvironmentVariable("Path", $newPath, "User")
            Write-Host "Added $binDir to User PATH."
        }
        $runExe = $targetExe
    } else {
        $runExe = $sourceExe
    }

    if ($Gui) {
        & $runExe gui
    } else {
        $argsList = @("install")
        if ($Mode) { $argsList += @("--mode", $Mode) }
        if ($DryRun) { $argsList += "--dry-run" }
        if ($Yes) { $argsList += "--yes" }
        if ($NoTimer) { $argsList += "--no-timer" }
        & $runExe @argsList
    }
    exit $LASTEXITCODE
} finally {
    if (Test-Path $tmpDir) {
        Remove-Item -Recurse -Force -ErrorAction SilentlyContinue $tmpDir
    }
}
