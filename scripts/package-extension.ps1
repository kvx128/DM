# Builds the browser extension's store packages from extension/:
#   dist/dm-extension-<version>-chromium.zip   Chrome Web Store and Edge Add-ons
#   dist/dm-extension-<version>-firefox.xpi    addons.mozilla.org (AMO)
#
#   powershell -NoProfile -ExecutionPolicy Bypass -File scripts/package-extension.ps1
#
# extension/ itself stays the unpacked, all-browsers version. Each package gets a
# manifest trimmed for its store:
# - Chromium: no "key" (the stores refuse it and assign their own ID), no Firefox
#   settings, and only the service worker.
# - Firefox: no "key", and only the background script (Firefox doesn't run service
#   workers); the add-on keeps its ID, extension@dm.app, and says it collects no data.
# Zip entries use forward slashes (AMO rejects backslashes, which Compress-Archive
# writes on Windows PowerShell 5.1).
$ErrorActionPreference = "Stop"
Add-Type -AssemblyName System.IO.Compression
Add-Type -AssemblyName System.IO.Compression.FileSystem

$root = Split-Path $PSScriptRoot -Parent
$src = Join-Path $root "extension"
$out = Join-Path $root "dist"
New-Item -ItemType Directory -Force $out | Out-Null
$manifest = Get-Content -Raw -Encoding UTF8 (Join-Path $src "manifest.json") | ConvertFrom-Json
$version = $manifest.version

# What goes in: the extension's own files, its translations (_locales) among them.
$files = Get-ChildItem $src -Recurse -File |
    Where-Object { $_.Name -ne "manifest.json" -and $_.Extension -in ".js", ".html", ".css", ".png", ".json" } |
    ForEach-Object { $_.FullName.Substring($src.Length + 1).Replace("\", "/") } |
    Sort-Object

function Write-Package([string]$path, [string]$manifestJson) {
    if (Test-Path $path) { Remove-Item -Force $path }
    $zip = [System.IO.Compression.ZipFile]::Open($path, "Create")
    try {
        $e = $zip.CreateEntry("manifest.json", "Optimal")
        $w = New-Object System.IO.StreamWriter($e.Open(), (New-Object System.Text.UTF8Encoding($false)))
        $w.Write($manifestJson)
        $w.Dispose()
        foreach ($f in $files) {
            [void][System.IO.Compression.ZipFileExtensions]::CreateEntryFromFile($zip, (Join-Path $src $f), $f, "Optimal")
        }
    } finally {
        $zip.Dispose()
    }
    Write-Host ("{0}  {1:N0} bytes" -f $path, (Get-Item $path).Length)
}

function Copy-Manifest { $manifest | ConvertTo-Json -Depth 20 | ConvertFrom-Json }

# Chromium stores.
$m = Copy-Manifest
$m.PSObject.Properties.Remove("key")
$m.PSObject.Properties.Remove("browser_specific_settings")
$m.background = [pscustomobject]@{ service_worker = $manifest.background.service_worker }
Write-Package (Join-Path $out "dm-extension-$version-chromium.zip") ($m | ConvertTo-Json -Depth 20)

# Firefox.
$m = Copy-Manifest
$m.PSObject.Properties.Remove("key")
$m.background = [pscustomobject]@{ scripts = @($manifest.background.scripts) }
$m.browser_specific_settings.gecko | Add-Member -Force -NotePropertyName data_collection_permissions `
    -NotePropertyValue ([pscustomobject]@{ required = @("none") })
Write-Package (Join-Path $out "dm-extension-$version-firefox.xpi") ($m | ConvertTo-Json -Depth 20)
