# Downloads the prebuilt transcribe.cpp Windows bundle (CPU + Vulkan) into native/package.
# The version must match the transcribe-cpp crate version in Cargo.toml.
param([string]$Version = "0.6.0")
$ErrorActionPreference = "Stop"
$root = Split-Path -Parent $PSScriptRoot
$native = Join-Path $root "native"
New-Item -ItemType Directory -Force $native | Out-Null
$tgz = Join-Path $native "pkg.tgz"
Invoke-WebRequest "https://registry.npmjs.org/@transcribe-cpp/win32-x64-cpu-vulkan/-/win32-x64-cpu-vulkan-$Version.tgz" -OutFile $tgz
Remove-Item -Recurse -Force (Join-Path $native "package") -ErrorAction SilentlyContinue
tar -xzf $tgz -C $native
Remove-Item $tgz
Get-Content (Join-Path $native "package\contract.json")
