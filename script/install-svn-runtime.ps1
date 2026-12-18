[CmdletBinding()]
param(
    [string]$Destination = "$PSScriptRoot\..\target\debug\svn",
    [ValidateSet('x86_64', 'aarch64', 'x64', 'arm64')]
    [string]$Architecture = [System.Runtime.InteropServices.RuntimeInformation]::OSArchitecture.ToString(),
    [string]$Archive
)

$ErrorActionPreference = 'Stop'
if ($Architecture -in @('aarch64', 'arm64')) {
    $platform = 'ARM64'
    $checksum = '65BF60ED3D01E55912CAB14A1F60A373A7689EDF73023C071B3FB587871033D4'
} else {
    $platform = 'x64'
    $checksum = '98BB798DD6C70CC875B9BDACD600594351CF88F0A39A831A5055DF061C871BB5'
}

if (-not $Archive) {
    $package = "Apache-Subversion-1.15.0-$platform.zip"
    $cache = New-Item -ItemType Directory -Force -Path "$PSScriptRoot\..\target\svn-downloads"
    $Archive = Join-Path $cache.FullName $package
    if (-not (Test-Path -LiteralPath $Archive) -or (Get-FileHash -LiteralPath $Archive -Algorithm SHA256).Hash -ne $checksum) {
        Invoke-WebRequest -Uri "https://www.visualsvn.com/files/$package" -OutFile $Archive
    }
}
if ((Get-FileHash -LiteralPath $Archive -Algorithm SHA256).Hash -ne $checksum) {
    throw "Unexpected checksum for $Archive"
}
# Keep VisualSVN's full distribution, including the licenses for each component.
Expand-Archive -LiteralPath $Archive -DestinationPath $Destination -Force
