# Accountless Warp on Windows

The Windows local-agent work starts from [Warp upstream commit `f3ab08cf8d9c224dfef42b93ab022a8389694894`](https://github.com/warpdotdev/warp/commit/f3ab08cf8d9c224dfef42b93ab022a8389694894). Build from that commit with the local-agent changes applied. The checkout pins the Rust toolchain in `rust-toolchain.toml`.

For a development build, run the following in PowerShell from the checkout.

```powershell
cargo build --locked --bin warp-oss
$env:WARP_ACCOUNTLESS = '1'
$env:WARP_DATA_PROFILE = [Guid]::NewGuid().ToString('N')
& .\target\debug\warp-oss.exe
```

`WARP_DATA_PROFILE` creates a fresh development profile. Use the same value to check relaunch behavior with saved settings and sessions.

Accountless mode opens a terminal on first launch. Shell commands and their subprocesses use the host's network normally. Warp service connections are disabled inside the desktop app.

Run the GUI regressions directly on Windows with PowerShell and LLVM's `libclang.dll` available. Point `LIBCLANG_PATH` at the DLL's directory if the build cannot discover it. Each case runs in a temporary Warp and PowerShell profile.

```powershell
cargo run --locked -p integration --bin integration -- test_accountless_terminal_with_reachable_server
cargo run --locked -p integration --bin integration -- test_accountless_terminal_with_unreachable_server
```
