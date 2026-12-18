# SVN development on Windows

See the [SVN user guide](../../docs/src/svn.md) for commands, settings and working copy behavior.

## Build

Use the fork's [Windows development environment](../../docs/src/development/windows.md) with PowerShell. From the repository root, stage the runtime next to the debug executable before running Zed or the native tests.

```powershell
./script/install-svn-runtime.ps1
cargo build --locked -p cli --bin cli
cargo build --locked -p zed --bin zed
./target/debug/zed.exe
```

The staging script downloads the pinned [VisualSVN Apache Subversion command-line tools archive](https://www.visualsvn.com/downloads/), checks its SHA-256 and extracts the entire distribution, including licenses. It writes to the build tree. No TortoiseSVN installation or global PATH change is needed. For an offline build, supply a copy of the matching archive.

```powershell
./script/install-svn-runtime.ps1 -Architecture x64 -Archive C:\packages\Apache-Subversion-1.15.0-x64.zip -Destination target\release\svn
```

Use `-Architecture arm64` for an ARM64 target. If you use a custom Cargo target directory or a target triple, point `-Destination` at the `svn` directory beside the resulting executable. The Windows bundle script does this when collecting installer files. Do not commit the runtime to the source tree.

The `svn` feature is enabled by default in the Windows Zed build. To build without it, use `cargo build --locked -p zed --bin zed --no-default-features`.

## Tests

```powershell
cargo test --locked -p svn_native -p svn -p svn_ui -p auto_update_helper
```

To test streaming a 513 MiB copied asset and detecting a corrupt backup, allow over 1 GiB of temporary disk space and run the opt-in test.

```powershell
cargo test --locked -p svn --lib stream_pristine_copy_above_merge_limit -- --ignored
```

The GPUI tests use simulated replies. Native tests create temporary file repositories and isolated configuration directories. One integration test runs a temporary authenticated `svnserve` on loopback. For the worker tests Cargo builds a separate `zed-svn` entry point. To exercise the same worker entry point as an installed app, build Zed from the same revision first.

```powershell
$env:ZED_SVN_TEST_EXECUTABLE = (Resolve-Path target/debug/zed.exe).Path
try {
    cargo test --locked -p svn --test worker
} finally {
    Remove-Item Env:ZED_SVN_TEST_EXECUTABLE
}
```

## Boundaries

- `svn_native` holds the Windows APR and Subversion ABI bindings and owns native lifetimes. Libraries load from `svn/bin` alongside the worker executable.
- `svn` implements operation validation, comparisons, configuration, history and stashes. Its bounded binary protocol runs over private child process pipes. The GUI starts a copy of its own executable with `--svn-worker`. The worker loads native libraries on its first request.
- `svn_ui` owns discovery, the shared working copy registry, workspace state, the dock panel, dialogs, comparisons and editor integration. Changes to Zed core use the project panel extension, workspace close checks and multi-buffer diff removal.
- A local status refresh can run automatically. The project trust gate and working copy discovery precede worker creation. Server checks require an explicit operation or an opted-in setting. A failed or interrupted server write is never automatically repeated.

When updating Subversion, check both archive hashes, the Windows updater's required libraries and the ABI bindings against the matching Apache Subversion headers. Exercise both the native and packaged worker paths before shipping.
