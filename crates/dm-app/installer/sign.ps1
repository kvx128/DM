# Signs one file (an .exe) with Authenticode, if a code-signing certificate is set up.
# The installer build calls it for dm-host.exe, dm-app.exe, the installer and the
# uninstaller (bundle.json: beforeBuildCommand and signCommand).
#
#   DM_SIGN_PFX             path to the certificate and key, a .pfx file; or
#   DM_SIGN_PFX_BASE64      the .pfx itself as base64 (for a CI secret)
#   DM_SIGN_PFX_PASSWORD    the .pfx's password, if it has one
#   DM_SIGN_TIMESTAMP_URL   RFC 3161 timestamp server; default http://timestamp.digicert.com,
#                           "none" to skip (a signature without one stops being valid
#                           when the certificate expires)
#   DM_SIGN_REQUIRED=1      fail when no certificate is set (release builds)
#   DM_SIGNTOOL             signtool.exe to use; default the newest Windows SDK's
#
# With no certificate set it says so and leaves the file unsigned, so builds work
# without one. The certificate is only read from the file: nothing is added to the
# Windows certificate store.
param([Parameter(Mandatory = $true)][string]$File)
$ErrorActionPreference = "Stop"

$pfx = $env:DM_SIGN_PFX
$temp = $null
if (-not $pfx -and $env:DM_SIGN_PFX_BASE64) {
    $temp = Join-Path ([IO.Path]::GetTempPath()) ("dm-sign-" + [Guid]::NewGuid().ToString("N") + ".pfx")
    [IO.File]::WriteAllBytes($temp, [Convert]::FromBase64String($env:DM_SIGN_PFX_BASE64))
    $pfx = $temp
}
if (-not $pfx) {
    if ($env:DM_SIGN_REQUIRED -eq "1") {
        Write-Error "DM_SIGN_REQUIRED is set but there is no certificate (DM_SIGN_PFX or DM_SIGN_PFX_BASE64)"
    }
    Write-Host "sign.ps1: no certificate set (DM_SIGN_PFX); $File stays unsigned"
    exit 0
}

try {
    $tool = $env:DM_SIGNTOOL
    if (-not $tool) {
        $kits = Join-Path ${env:ProgramFiles(x86)} "Windows Kits\10\bin"
        $tool = Get-ChildItem $kits -Filter signtool.exe -Recurse -ErrorAction SilentlyContinue |
            Where-Object { $_.Directory.Name -eq "x64" } |
            Sort-Object { [version]$_.Directory.Parent.Name } -Descending |
            Select-Object -First 1 -ExpandProperty FullName
    }
    if (-not $tool) {
        $tool = (Get-Command signtool.exe -ErrorAction SilentlyContinue).Source
    }
    if (-not $tool) { Write-Error "signtool.exe not found: install the Windows SDK or set DM_SIGNTOOL" }

    $sargs = @("sign", "/fd", "SHA256", "/d", "dm", "/f", $pfx)
    if ($env:DM_SIGN_PFX_PASSWORD) { $sargs += @("/p", $env:DM_SIGN_PFX_PASSWORD) }
    $ts = $env:DM_SIGN_TIMESTAMP_URL
    if (-not $ts) { $ts = "http://timestamp.digicert.com" }
    if ($ts -ne "none") { $sargs += @("/tr", $ts, "/td", "SHA256") }
    $sargs += $File

    # Three tries: timestamp servers sometimes fail for a moment.
    for ($i = 1; $i -le 3; $i++) {
        & $tool @sargs
        if ($LASTEXITCODE -eq 0) { break }
        if ($i -lt 3) { Start-Sleep -Seconds 3 }
    }
    if ($LASTEXITCODE -ne 0) { Write-Error "signtool failed on $File (exit $LASTEXITCODE)" }
} finally {
    if ($temp) { Remove-Item -Force $temp -ErrorAction SilentlyContinue }
}
