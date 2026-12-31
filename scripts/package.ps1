# package.ps1 — assemble the portable ("green") J2E folder.
#
#   powershell -NoProfile -ExecutionPolicy Bypass -File scripts\package.ps1 [-Zip] [-Fresh] [-DryRun]
#
# Output: %LOCALAPPDATA%\j2e-dist\J2E\   (j2e.exe + onnxruntime.dll + models\ + j2e.ico)
# With -Fresh : a brand-new folder name %LOCALAPPDATA%\j2e-dist\J2E-<yyyyMMdd-HHmmss>\ instead.
# With -Zip   : <output folder>.zip
#
# The folder is self-contained: j2e.exe detects the models\ folder beside it and keeps
# state.db / exports / lock there too. Copy the folder anywhere and run j2e.exe.
#
# Data protection:
#  * Fail closed — an existing output folder is never deleted or overwritten (it may hold the
#    running install's state.db, exports\ or lock). Rename it first, or use -Fresh. An existing
#    <output>.zip is refused too: nothing is overwritten, not even with -Force.
#  * Assets are staged in a sibling .staging-<stamp>\<name> folder and moved into place only when
#    complete, so an interrupted or repeated assembly leaves the previous install untouched.
#  * The zip is archived from the private stage *before* the folder is published, so a published
#    folder is never rewritten and the archive holds assets only — no runtime state.db / exports\ /
#    lock / heartbeat can be in it.
# -DryRun prints the plan and checks the fail-closed guards without copying or archiving.
param(
    [switch]$Zip,
    [switch]$Fresh,
    [switch]$DryRun,
    [string]$OutBase = (Join-Path $env:LOCALAPPDATA "j2e-dist")
)
$ErrorActionPreference = "Stop"
$OutBase = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($OutBase)

$root   = Split-Path -Parent $PSScriptRoot              # TBX-026 - J2E
$crate  = Join-Path $root "j2e"
$target = if ($env:CARGO_TARGET_DIR) { $env:CARGO_TARGET_DIR } else { Join-Path $env:LOCALAPPDATA "j2e-target" }
$exe    = Join-Path $target "release\j2e.exe"
$src    = Join-Path $env:LOCALAPPDATA "J2E"             # asset source (already downloaded models)
$models = Join-Path $src "models"
$dll    = Join-Path $src "bin\onnxruntime.dll"

$stamp  = Get-Date -Format "yyyyMMdd-HHmmss"
$name   = if ($Fresh) { "J2E-$stamp" } else { "J2E" }
$out    = Join-Path $OutBase $name
$zipPath = "$out.zip"
# Per-invocation staging: even runs in the same second never share cleanup paths.
$stageRoot = Join-Path $OutBase ".staging-$stamp-$([Guid]::NewGuid().ToString('N'))"
$stage     = Join-Path $stageRoot $name
$stageZip  = Join-Path $stageRoot "$name.zip"

# fail closed: the existing install (state.db, exports\, lock) is never touched or replaced
if (Test-Path -LiteralPath $out) {
    throw @"
output already exists: $out
it may hold your state.db, exports\ and lock, so nothing was changed.
Upgrade safely: Move-Item '$out' '$out-old'   (keep the old folder until the new build runs),
then rerun this script; or rerun with -Fresh to install beside it as J2E-$stamp.
"@
}

# fail closed: an existing archive is refused rather than overwritten
if ($Zip -and (Test-Path -LiteralPath $zipPath)) {
    throw @"
zip already exists: $zipPath
failed closed: nothing was overwritten. Delete or rename it, then rerun.
"@
}

if ($DryRun) {
    Write-Host ("plan (dry run): stage {0} -> {1}" -f $stage, $out)
    Write-Host ("zip: {0}" -f $(if ($Zip) { "$zipPath (archived from the stage, before publishing)" } else { "no" }))
    Write-Host ("guards: output absent, zip absent - nothing copied, archived or launched")
    return
}

foreach ($p in @($exe, $models, $dll)) {
    if (-not (Test-Path -LiteralPath $p)) { throw "missing: $p" }
}

New-Item -ItemType Directory -Path $stage -Force | Out-Null
try {
    Copy-Item -LiteralPath $exe $stage
    Copy-Item -LiteralPath $dll $stage
    Copy-Item -LiteralPath $models -Destination (Join-Path $stage "models") -Recurse
    $ico = Join-Path $crate "assets\j2e.ico"
    if (Test-Path -LiteralPath $ico) { Copy-Item -LiteralPath $ico $stage }
    if ($Zip) {
        # Build from private assets, before the app is runnable. Keep the folder as the zip root.
        Add-Type -AssemblyName System.IO.Compression.FileSystem
        [System.IO.Compression.ZipFile]::CreateFromDirectory(
            $stage, $stageZip, [System.IO.Compression.CompressionLevel]::Optimal, $true)
    }
    # Both moves refuse an existing destination, even if it appeared after the guards above.
    [System.IO.Directory]::Move($stage, $out)
    if ($Zip) {
        [System.IO.File]::Move($stageZip, $zipPath)
        $zmb = (Get-Item -LiteralPath $zipPath).Length / 1MB
        Write-Host ("zip: {0}  ({1:N0} MB)" -f $zipPath, $zmb)
    }
} finally {
    # Never remove a published path: it may belong to another invocation or an existing app.
    if (Test-Path -LiteralPath $stageRoot) { Remove-Item -LiteralPath $stageRoot -Recurse -Force }
}

$mb = (Get-ChildItem -Recurse -File -LiteralPath $out | Measure-Object Length -Sum).Sum / 1MB
Write-Host ("portable folder: {0}  ({1:N0} MB)" -f $out, $mb)

Write-Host "run: $out\j2e.exe"
