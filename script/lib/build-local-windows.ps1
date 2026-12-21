#Requires -Version 7.2
[CmdletBinding()]
param([Parameter(Mandatory)][string]$Destination)

$ErrorActionPreference = 'Stop'
$workspace = (Resolve-Path -LiteralPath "$PSScriptRoot\..\..").Path
$Destination = (Resolve-Path -LiteralPath $Destination).Path
if (Get-ChildItem -LiteralPath $Destination -Force | Select-Object -First 1) {
    throw "Expected an empty staging directory at $Destination"
}

$architecture = switch ([Runtime.InteropServices.RuntimeInformation]::OSArchitecture) {
    'X64' { 'x64' }
    'Arm64' { 'arm64' }
    default { throw "Unsupported Windows architecture: $_" }
}

# Some checkouts have a private Rust toolchain and Spectre libraries in the build tree.
if (!(Get-Command cargo.exe -CommandType Application -ErrorAction SilentlyContinue) -and
    (Test-Path -LiteralPath "$workspace\target\ch\bin\cargo.exe")) {
    $env:CARGO_HOME = "$workspace\target\ch"
    $env:RUSTUP_HOME = "$workspace\target\rh"
    $env:PATH = "$env:CARGO_HOME\bin;$env:PATH"
}

$vswhere = Join-Path ([Environment]::GetFolderPath('ProgramFilesX86')) 'Microsoft Visual Studio\Installer\vswhere.exe'
if (!$env:VCINSTALLDIR -and (Test-Path -LiteralPath $vswhere)) {
    $visualStudio = & $vswhere -utf8 -latest -products '*' -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationPath
    if ($visualStudio) {
        $developerArch = if ($architecture -eq 'x64') { 'amd64' } else { 'arm64' }
        Import-Module "$visualStudio\Common7\Tools\Microsoft.VisualStudio.DevShell.dll"
        # A developer shell can otherwise select an older side-by-side compiler that fails to build WebRTC.
        $versionFile = "$visualStudio\VC\Auxiliary\Build\Microsoft.VCToolsVersion.default.txt"
        $toolset = [version](Get-Content -LiteralPath $versionFile -Raw).Trim()
        Enter-VsDevShell -VsInstallPath $visualStudio -Arch $developerArch -HostArch $developerArch -SkipAutomaticLocation -DevCmdArguments "-vcvars_ver=$($toolset.ToString(2))"
    }
}
if ($env:VCToolsVersion) {
    $compiler = "$workspace\target\spectre\Contents\VC\Tools\MSVC\$env:VCToolsVersion\bin\Host$architecture\$architecture"
    if (Test-Path -LiteralPath "$compiler\cl.exe") {
        $env:PATH = "$compiler;$env:PATH"
    }
}

Set-Location -LiteralPath $workspace
$env:RELEASE_CHANNEL = 'stable'
$env:ZED_RELEASE_CHANNEL = $env:RELEASE_CHANNEL
$env:RELEASE_VERSION = & "$PSScriptRoot\..\get-crate-version.ps1" zed
$env:ZED_MY_LOCAL_INSTALL = '1'
# An upstream update would replace the local build with the official binaries.
$env:ZED_UPDATE_EXPLANATION = 'Zed My はこのリポジトリの script/install-local.ps1 で更新してください。'
$binaries = @{}
$arguments = @(
    'build', '--locked', '--profile', 'release-fast', '--message-format=json-render-diagnostics'
    '--package', 'zed', '--bin', 'zed'
    '--package', 'cli', '--bin', 'cli'
    '--package', 'auto_update_helper', '--bin', 'auto-update-helper'
)
# Cargo reports the actual output paths, including custom target directories.
& cargo.exe @arguments | ForEach-Object {
    if ($_ -match '"executable"\s*:\s*"') {
        $artifact = ConvertFrom-Json -InputObject $_
        $binaries[$artifact.target.name] = $artifact.executable
    }
}
if ($LASTEXITCODE -ne 0) {
    throw "Cargo build failed (exit code $LASTEXITCODE)."
}

$output = Split-Path -Parent $binaries['zed']
$files = @{
    'ZedMy.exe' = $binaries['zed']
    'app-icon.ico' = "$workspace\crates\zed\resources\windows\app-icon.ico"
    'bin\zed.exe' = $binaries['cli']
    'bin\zed' = "$workspace\crates\zed\resources\windows\zed.sh"
    'tools\auto_update_helper.exe' = $binaries['auto-update-helper']
    'conpty.dll' = "$output\conpty.dll"
    'x64\OpenConsole.exe' = "$output\x64\OpenConsole.exe"
    'arm64\OpenConsole.exe' = "$output\arm64\OpenConsole.exe"
}
foreach ($relativePath in $files.Keys) {
    $source = $files[$relativePath]
    if (!$source -or !(Test-Path -LiteralPath $source -PathType Leaf) -or (Get-Item -LiteralPath $source).Length -eq 0) {
        throw "Missing build output for $relativePath. Check the Cargo build warnings."
    }
    $path = Join-Path $Destination $relativePath
    [void][IO.Directory]::CreateDirectory((Split-Path -Parent $path))
    Copy-Item -LiteralPath $source -Destination $path
}

$archive = "$workspace\target\svn-$architecture.zip"
if (!(Test-Path -LiteralPath $archive)) {
    $archive = $null
}
& "$PSScriptRoot\..\install-svn-runtime.ps1" -Destination "$Destination\svn" -Architecture $architecture -Archive $archive
