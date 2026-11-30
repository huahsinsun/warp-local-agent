# Inno Setup installer script

## What is `windows-installer.iss`?

On Windows, programs are conventionally installed using an installer, also known as an installation wizard.
The installer is a single executable that takes care of:
* Creating a directory to store the program's files
* Downloading assets
* Initializing registry entries
* Creating a desktop icon
* ... and more, depending on the application's needs.


`windows-installer.iss` is an **Inno Setup script**:
a configuration file for building a Warp installer.
The Inno Setup Compiler takes a script file and generates an installer executable.
This is roughly equivalent to the bundling process on MacOS.


## How to edit the installer

See the Inno Setup documentation: [Inno Setup Help](https://jrsoftware.org/ishelp/).
This script can be edited manually using any code editor.
However, it requires the Inno Setup compiler to be turned into a `.exe` file.


## How to compile this installer

First, ensure you've set up your environment.
* Download and install the [Inno Setup Compiler](https://jrsoftware.org/isdl.php).
* Run `cargo build` to ensure the installer uses the latest version of Warp.

### Option 1: Use the CLI
1. Add the Inno Setup Command-line Compiler executable to your shell path.
By default, it is located at `C:\Program Files (x86)\Inno Setup 6\ISCC.exe`.
2. Compile the installer:
```shell
iscc .\script\windows\windows-installer.iss
```
3. Run the generated executable:
```shell
.\script\windows\Output\Warp-Windows-Setup.exe
```

The script begins with a series of preprocessor definitions.
From the command line, use the `/D` flag to emulate preprocessor definitions
and override the hardcoded defaults.
Usage: `iscc <script path> /D<name>[=<value>]`

The following constants can be overwritten:
* `MyAppVersion` (default: `0.1.0`)
* `MyAppExeName` (default: `warp.exe`)
* `ReleaseChannel` (default: `dev`)
* `TargetProfileDir` (default: `debug`)

### Option 2: Use the GUI
1. Open the Inno Setup application and select this script.
2. Click the "compile" button. This will generate an installer executable in a directory called `Output` at the same level as this script.
2. To run the installer, click the "run" button in Inno Setup.

## Build Warp Local Agent for Windows x64

Run from the repository root in PowerShell 7 on Windows x64. Install the Rust
toolchain pinned in `rust-toolchain.toml`, the MSVC C++ build tools and Windows
SDK, Git for Windows, CMake, Protobuf, and LLVM. Set `LIBCLANG_PATH` to the
directory containing `libclang.dll` if it is outside the system search path.
Put `cargo-about` 0.8.4 and `ISCC.exe` on `PATH`.

```powershell
git rev-parse HEAD
rustc -vV
cargo about --version

$version = 'v0.2026.11.30.00.01.oss_00'
# The compiler logs its version when compiling the installer.
.\script\windows\bundle.ps1 -ARTIFACT app -CHANNEL local-agent -ARCH x64 -RELEASE_TAG $version
Get-FileHash -Algorithm SHA256 -LiteralPath .\Cargo.lock, .\script\windows\Output\WarpLocalAgentSetup.exe
```

The bundler builds `warp-local-agent.exe` with the `rlto` profile and `Cargo.lock`,
generates the settings schema with that executable, and uses the OSS resources
to produce `script\windows\Output\WarpLocalAgentSetup.exe`. Use a new release tag
for each upgrade build and save each installer with its tag and checksum before
building the next one. To rerun only the installer stage for a built binary,
set `SETTINGS_SCHEMA_EXECUTABLE` to the built executable and pass
`-SKIP_BUILD_BINARY` with the original architecture, profile and tag.

Setup defaults to a per-user install under
`%LOCALAPPDATA%\Programs\WarpLocalAgent`. It registers `warplocalagent://` and
installs `bin\warp-local-agent.cmd`. The PATH task is optional. For unattended
installation, pass `/CURRENTUSER /SP- /VERYSILENT /SUPPRESSMSGBOXES /NORESTART`.
Close Warp Local Agent before running the upgrade or uninstalling it. Use the
**WarpLocalAgent** entry in Windows Installed apps to uninstall the edition.

The app uses `HKCU\Software\Warp.dev\WarpLocalAgent` for native preferences,
`%LOCALAPPDATA%\warp\WarpLocalAgent` for the SQLite database and local Agent
state, and `%USERPROFILE%\.warp-local-agent` for user-authored Warp files. Keep
any Local Agent sessions you want to retain before uninstalling, which removes
the edition's AppData. Windows and WSL Pi installations and manual Pi sessions
live in their own locations.


## Using icons

Windows has its own icon file format that bundles together multiple icon sizes.
App icons are located in `app/channels/<channel_name>/icon/no-padding`.
The `.ico` files are generated using imagemagick:

```shell
convert 16x16.png 32x32.png 48x48.png 64x64.png 256x256.png icon.ico
```

Note that sizes above 256x256 are not supported.
See the [Inno Setup docs](https://jrsoftware.org/ishelp/index.php?topic=setup_setupiconfile).
