# Generates latest.json for Tauri's signed self-updater from the built NSIS
# installer and its .exe.sig. Compatible with Windows PowerShell 5.1 (ASCII only).
#
#   pwsh -NoProfile -File scripts/New-UpdateManifest.ps1 -Tag v1.5.0
param(
    [Parameter(Mandatory = $true)]
    [string]$Tag,
    [string]$BundleDir = '',
    [string]$OutputPath = ''
)
$ErrorActionPreference = 'Stop'

# PS 5.1: $PSScriptRoot is empty in param() default expressions.
if (-not $BundleDir) {
    $BundleDir = Join-Path (Split-Path $PSScriptRoot -Parent) 'src-tauri\target\release\bundle\nsis'
}

if ($Tag -notmatch '^[vV]?\d+\.\d+\.\d+(?:-[0-9A-Za-z.-]+)?$') {
    throw "Invalid release tag '$Tag' (expected vX.Y.Z or vX.Y.Z-prerelease)."
}
$version = $Tag -replace '^[vV]', ''

if (-not (Test-Path $BundleDir)) {
    throw "NSIS bundle directory not found: $BundleDir"
}

$expectedInstallerName = "HiveViewer_$version`_x64-setup.exe"
$installers = @(Get-ChildItem $BundleDir -Filter '*-setup.exe' | Where-Object {
    -not $_.PSIsContainer -and ($_.Name -replace ' ', '') -eq $expectedInstallerName
})
if ($installers.Count -ne 1) {
    throw "Expected exactly one $expectedInstallerName in $BundleDir, found $($installers.Count)."
}
$installer = $installers[0]

# build-release.ps1 strips spaces from the .exe name, while Tauri keeps the
# original productName (with spaces) on the .exe.sig; match ignoring spaces.
$expectedSigName = $installer.Name + '.sig'
$sigs = @(Get-ChildItem $BundleDir -Filter '*-setup.exe.sig' | Where-Object {
    ($_.Name -replace ' ', '') -eq $expectedSigName
})
if ($sigs.Count -ne 1) {
    throw "Expected one signature matching '$expectedSigName' in $BundleDir, found $($sigs.Count)."
}

$signature = [System.IO.File]::ReadAllText($sigs[0].FullName).Trim()
if ([string]::IsNullOrWhiteSpace($signature)) {
    throw "Signature file is empty: $($sigs[0].FullName)"
}

if (-not $OutputPath) {
    $OutputPath = Join-Path $BundleDir 'latest.json'
}

$manifest = [ordered]@{
    version = $version
    pub_date = [DateTimeOffset]::UtcNow.ToString('yyyy-MM-ddTHH:mm:ssZ', [Globalization.CultureInfo]::InvariantCulture)
    platforms = [ordered]@{
        'windows-x86_64' = [ordered]@{
            signature = $signature
            url = "https://github.com/aethel-tail/hive-viewer/releases/download/$Tag/$($installer.Name)"
        }
    }
}

$json = $manifest | ConvertTo-Json -Depth 5
$utf8NoBom = New-Object System.Text.UTF8Encoding($false)
[System.IO.File]::WriteAllText($OutputPath, $json + "`n", $utf8NoBom)
Write-Host "Wrote update manifest: $OutputPath ($($installer.Name))"
