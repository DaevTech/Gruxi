
### Building the Windows installer

On Windows x64, install Rust, Node.js, the .NET SDK, and [WiX Toolset 6.0.2](https://wixtoolset.org/):

```powershell
dotnet tool install --global wix --version 6.0.2
npm --prefix www-admin-src ci
New-Item -ItemType Directory -Force target\wix
Push-Location target\wix
wix extension add WixToolset.UI.wixext/6.0.2
wix extension add WixToolset.Firewall.wixext/6.0.2
Pop-Location
.\scripts\pkg\windows\build-msi.ps1
.\scripts\pkg\windows\test-msi.ps1 (Get-ChildItem target\wix\gruxi-*-windows-x64.msi | Sort-Object LastWriteTime -Descending | Select-Object -First 1).FullName
```

The MSI is written to `target\wix`. It is unsigned. The installer requires administrator privileges, installs and starts the `gruxi` service as Network Service, and allows choosing an installation directory. Choose a local directory that untrusted users cannot modify. An existing non-MSI Gruxi service must be removed before installation.

The release workflow also builds and checks the MSI alongside the Windows ZIP, then attaches both to the draft release. To package an existing target-specific build locally, use `build-msi.ps1 -SkipBuild -ExecutablePath 'target\x86_64-pc-windows-msvc\release\gruxi.exe'`; the admin portal must already be built.

The installer allows incoming TCP traffic on ports 80, 443, and 8000 for all firewall profiles. Port 8000 exposes the admin portal to the network. Custom ports require separate firewall rules. Existing Windows firewall policies can override these rules.

Once the service has started, open an elevated PowerShell in the installation directory and run `.\gruxi.exe --reset-admin-password`. Sign in as `admin` at `https://localhost:8000` with the displayed password. The portal uses a self-signed certificate by default.

Upgrades and uninstall retain the `db`, `logs`, `certs`, and `www-default` data. Delete them manually if no longer needed. A silent install also opens the three default ports; because it does not display the password instructions, run the reset command above after installation.
