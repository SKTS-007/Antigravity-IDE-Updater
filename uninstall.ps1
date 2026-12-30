param(
    [switch]$App,
    [switch]$Ide,
    [switch]$Both,
    [switch]$Self,
    [switch]$DryRun,
    [switch]$Yes
)

$ErrorActionPreference = "Stop"

$targetExe = Join-Path $env:LOCALAPPDATA "antigravity-update\bin\antigravity-update.exe"
$localRelease = Join-Path $PSScriptRoot "target\release\antigravity-update.exe"

$exe = if (Test-Path $targetExe) {
    $targetExe
} elseif (Test-Path $localRelease) {
    $localRelease
} else {
    throw "antigravity-update.exe not found in $targetExe"
}

$argsList = @("uninstall")
if ($App) { $argsList += "--app" }
if ($Ide) { $argsList += "--ide" }
if ($Both) { $argsList += "--both" }
if ($Self) { $argsList += "--self" }
if ($DryRun) { $argsList += "--dry-run" }
if ($Yes) { $argsList += "--yes" }

& $exe @argsList
exit $LASTEXITCODE
