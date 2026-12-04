# Signing the Windows installer

The installer build signs every .exe and .dll it makes with Authenticode, through `crates/dm-app/installer/sign.ps1` (wired in `installer/bundle.json`: `beforeBuildCommand` signs dm-host.exe; Tauri's `signCommand` signs dm-app.exe, the NSIS plugins, the uninstaller and the installer). Without a certificate the script says so and the build goes on unsigned.

## With a certificate

Buy a code-signing certificate (an OV one; an EV one or Azure Trusted Signing builds SmartScreen reputation faster) and export it with its key as a .pfx. Then:

```powershell
$env:DM_SIGN_PFX = "C:\path\to\dm-signing.pfx"
$env:DM_SIGN_PFX_PASSWORD = "..."
$env:DM_SIGN_REQUIRED = "1"
$env:TAURI_WINDOWS_SIGNTOOL_PATH = "C:\Program Files (x86)\Windows Kits\10\bin\10.0.26100.0\x64\signtool.exe"
cd crates/dm-app
npx @tauri-apps/cli@2 build --config installer/bundle.json
```

- For CI, put the .pfx in a secret as base64 (`DM_SIGN_PFX_BASE64`) instead of a path; the script writes it to a temporary file and deletes it afterwards.
- `DM_SIGN_TIMESTAMP_URL` picks the timestamp server (default `http://timestamp.digicert.com`; `none` skips it). Keep timestamping on: without it a signature stops being valid when the certificate expires.
- `DM_SIGN_REQUIRED=1` makes a build without a certificate fail instead of going on unsigned.
- `TAURI_WINDOWS_SIGNTOOL_PATH` is needed because Tauri looks for signtool under the 64-bit Windows Kits folder, which recent SDKs don't fill. Use the newest `bin\<version>\x64\signtool.exe` you have.
- The certificate is read only from the file; nothing is put in the Windows certificate store. Hardware-token (EV) certificates need signtool's `/sha1` or `/csp` options instead of `/f`: change the script's signtool line for those.

Check the result with `Get-AuthenticodeSignature <file>`: Status `Valid` and your certificate as signer.
