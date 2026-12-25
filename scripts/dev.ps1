# Starts the desktop app in dev mode (Vite + Tauri) with the toolchain in
# `toolchains` (configs\local.toml).
$ErrorActionPreference = 'Stop'
. (Join-Path $PSScriptRoot 'settings.ps1')
$Root = Get-LocalSetting toolchains
$env:RUSTUP_HOME = "$Root\rustup"
$env:CARGO_HOME  = "$Root\cargo"
$env:Path = "$Root\cargo\bin;$Root\winlibs\mingw64\bin;$env:Path"
Set-Location (Join-Path $PSScriptRoot '..\apps\desktop')
npm run tauri dev
