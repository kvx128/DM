# Tests the Windows release files on a clean Windows (CI runs it on windows-latest):
#
#   powershell -File scripts/test/windows-smoke.ps1 -Dir DIR -Url URL -Sha256 HEX
#
# DIR has the release files; URL is a file to download and HEX its SHA-256.
#
# 1. Portable zip: dm starts from dm-host, downloads, keeps its data beside itself and
#    writes nothing to the user's profile.
# 2. Its command-line tool downloads the file.
#    Started with the system (--tray), dm keeps its window hidden until opened.
# 3. Installer (silent): files, the browsers' native-messaging keys, magnet links.
# 4. The installed dm starts from dm-host and downloads.
# 5. Uninstaller (silent): files and keys are gone (starting with the system too), magnet
#    links are left as they were.
param(
  [Parameter(Mandatory)] [string] $Dir,
  [Parameter(Mandatory)] [string] $Url,
  [Parameter(Mandatory)] [string] $Sha256
)
$ErrorActionPreference = 'Stop'
if (-not $env:GITHUB_ACTIONS -and $env:DM_TEST_ANYWAY -ne '1') {
  Write-Host 'This installs and uninstalls dm, deletes its data and ends it: it runs in CI only (DM_TEST_ANYWAY=1 to force).'
  exit 1
}
$here = $PSScriptRoot
$work = Join-Path $env:RUNNER_TEMP "dm-test-$PID"
if (-not $env:RUNNER_TEMP) { $work = Join-Path $env:TEMP "dm-test-$PID" }
New-Item -ItemType Directory -Force $work | Out-Null
$downloads = Join-Path $env:USERPROFILE 'Downloads'
$profileData = Join-Path $env:LOCALAPPDATA 'app.dm.desktop'
$installDir = Join-Path $env:LOCALAPPDATA 'dm'

function Fail([string] $m) { Write-Host "FAIL: $m"; exit 1 }
function Step([string] $m) { Write-Host ''; Write-Host "== $m" }
# Whether one of the process's own windows can be seen. Not MainWindowHandle: that is
# any visible window, and tao (Tauri's windowing) keeps one up for its messages, 15x15,
# transparent and click-through ("Tao Thread Event Target"), even while dm's is hidden.
Add-Type @"
using System; using System.Text; using System.Runtime.InteropServices;
public static class DmWindows {
  delegate bool EnumProc(IntPtr h, IntPtr l);
  [DllImport("user32.dll")] static extern bool EnumWindows(EnumProc p, IntPtr l);
  [DllImport("user32.dll")] static extern uint GetWindowThreadProcessId(IntPtr h, out uint pid);
  [DllImport("user32.dll")] static extern bool IsWindowVisible(IntPtr h);
  [DllImport("user32.dll")] static extern IntPtr GetWindow(IntPtr h, uint cmd);
  [DllImport("user32.dll", CharSet = CharSet.Unicode)] static extern int GetClassName(IntPtr h, StringBuilder s, int n);
  public static bool Shown(int pid) {
    bool shown = false;
    EnumWindows((h, l) => {
      uint p; GetWindowThreadProcessId(h, out p);
      if (p != (uint)pid || !IsWindowVisible(h) || GetWindow(h, 4) != IntPtr.Zero) return true;
      var c = new StringBuilder(256); GetClassName(h, c, 256);
      if (c.ToString() != "Tao Thread Event Target") shown = true;
      return !shown;
    }, IntPtr.Zero);
    return shown;
  }
}
"@
function Smoke([string] $hostExe, [string] $data, [string] $name) {
  python "$here/smoke.py" --host $hostExe --data $data --downloads $downloads --url $Url --sha256 $Sha256 --name $name --stop
  if ($LASTEXITCODE -ne 0) { Fail "smoke test failed for $hostExe" }
}

Step '1. Portable zip'
if (Test-Path $profileData) { Remove-Item -Recurse -Force $profileData }
$p = Join-Path $work 'portable'
Expand-Archive (Join-Path $Dir 'dm-windows-x64-portable.zip') $p
Get-ChildItem $p | Format-Table Name, Length -AutoSize
foreach ($f in 'dm-app.exe', 'dm-host.exe', 'dm.exe', 'portable.txt') {
  if (-not (Test-Path (Join-Path $p $f))) { Fail "the zip has no $f" }
}
Smoke (Join-Path $p 'dm-host.exe') (Join-Path $p 'data') 'portable-test.bin'
if (Test-Path $profileData) { Fail "the portable copy wrote to $profileData" }
if (-not (Test-Path (Join-Path $p 'data\webview'))) { Fail 'the web view keeps its files outside the portable folder' }
Write-Host "ok: everything is in $p\data"

Step '2. Command line'
& (Join-Path $p 'dm.exe') ifaces
$cli = Join-Path $work 'cli.bin'
& (Join-Path $p 'dm.exe') get $Url -o $cli --sha256 $Sha256
if ($LASTEXITCODE -ne 0) { Fail 'dm get failed' }
if ((Get-FileHash $cli -Algorithm SHA256).Hash -ne $Sha256.ToUpper()) { Fail "the CLI's file is damaged" }
Write-Host 'ok'

Step '2b. Started with the system: the window stays in the tray'
$app = Start-Process (Join-Path $p 'dm-app.exe') -ArgumentList '--tray' -PassThru
Start-Sleep 10
$app.Refresh()
if ($app.HasExited) { Fail "dm-app --tray exited ($($app.ExitCode))" }
if ([DmWindows]::Shown($app.Id)) { Fail 'dm-app --tray showed its window' }
# Started with the system again while it runs: still hidden.
Start-Process (Join-Path $p 'dm-app.exe') -ArgumentList '--tray' -Wait
Start-Sleep 2
if ([DmWindows]::Shown($app.Id)) { Fail 'a second --tray start showed the window' }
# Opened by the user: the window comes up.
Start-Process (Join-Path $p 'dm-app.exe') -Wait
for ($i = 0; $i -lt 20 -and -not [DmWindows]::Shown($app.Id); $i++) { Start-Sleep -Milliseconds 500 }
if (-not [DmWindows]::Shown($app.Id)) { Fail 'opening dm again did not show its window' }
Stop-Process -Id $app.Id -Force
$app.WaitForExit()
Write-Host 'ok'

Step '3. Installer'
$magnetBefore = (Get-ItemProperty 'HKCU:\Software\Classes\magnet\shell\open\command' -ErrorAction SilentlyContinue).'(default)'
$setup = Start-Process (Join-Path $Dir 'dm-windows-x64-setup.exe') -ArgumentList '/S' -Wait -PassThru
if ($setup.ExitCode -ne 0) { Fail "the installer exited with $($setup.ExitCode)" }
foreach ($f in 'dm-app.exe', 'dm-host.exe', 'app.dm.host.json', 'app.dm.host.firefox.json', 'extension\manifest.json', 'uninstall.exe') {
  if (-not (Test-Path (Join-Path $installDir $f))) { Fail "the installer put no $f in $installDir" }
}
$keys = @{
  'Chrome' = 'HKCU:\Software\Google\Chrome\NativeMessagingHosts\app.dm.host'
  'Edge' = 'HKCU:\Software\Microsoft\Edge\NativeMessagingHosts\app.dm.host'
  'Chromium' = 'HKCU:\Software\Chromium\NativeMessagingHosts\app.dm.host'
  'Brave' = 'HKCU:\Software\BraveSoftware\Brave-Browser\NativeMessagingHosts\app.dm.host'
  'Firefox' = 'HKCU:\Software\Mozilla\NativeMessagingHosts\app.dm.host'
}
foreach ($b in $keys.Keys) {
  $manifest = (Get-ItemProperty $keys[$b] -ErrorAction SilentlyContinue).'(default)'
  if (-not $manifest -or -not (Test-Path $manifest)) { Fail "no native-messaging manifest registered for $b" }
  $m = Get-Content $manifest -Raw | ConvertFrom-Json
  $exe = if ([IO.Path]::IsPathRooted($m.path)) { $m.path } else { Join-Path (Split-Path $manifest) $m.path }
  if (-not (Test-Path $exe)) { Fail "$b's manifest points at $exe, which isn't there" }
}
$magnet = (Get-ItemProperty 'HKCU:\Software\Classes\magnet\shell\open\command').'(default)'
if ($magnet -notlike "*$installDir\dm-app.exe*") { Fail "magnet links don't open in dm: $magnet" }
Write-Host 'ok: files, browser registrations and magnet links are in place'

Step '4. Installed dm'
Smoke (Join-Path $installDir 'dm-host.exe') $profileData 'installed-test.bin'

Step '5. Uninstaller'
# "Start dm when I sign in" turned on, as dm writes it; uninstalling takes it away.
$run = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Run'
New-ItemProperty $run -Name 'dm' -Value "`"$installDir\dm-app.exe`" --tray" -Force | Out-Null
# _?= runs it in place (otherwise it copies itself away and returns at once).
$un = Start-Process (Join-Path $installDir 'uninstall.exe') -ArgumentList '/S', "_?=$installDir" -Wait -PassThru
if ($un.ExitCode -ne 0) { Fail "the uninstaller exited with $($un.ExitCode)" }
if (Test-Path (Join-Path $installDir 'dm-app.exe')) { Fail 'dm-app.exe is still there' }
foreach ($b in $keys.Keys) {
  if (Test-Path $keys[$b]) { Fail "$b's native-messaging key is still there" }
}
$magnetAfter = (Get-ItemProperty 'HKCU:\Software\Classes\magnet\shell\open\command' -ErrorAction SilentlyContinue).'(default)'
if ($magnetAfter -ne $magnetBefore) { Fail "magnet links weren't put back (before: '$magnetBefore', after: '$magnetAfter')" }
if ((Get-ItemProperty $run -ErrorAction SilentlyContinue).dm) { Fail 'dm still starts with the system' }
Write-Host 'ok: files and keys removed, magnet links as before, no start with the system'

Write-Host ''
Write-Host 'PASS'
