# Starts the desktop app in dev mode (Vite + Tauri) with the ${toolchains} toolchain.
# Prerequisite: LM Studio server running with the model loaded:
#   lms server start; lms load qwen/qwen3.5-9b --gpu max -c 32768 -y
$ErrorActionPreference = 'Stop'
$env:RUSTUP_HOME = '${toolchains}\rustup'
$env:CARGO_HOME  = '${toolchains}\cargo'
$env:Path = "${toolchains}\cargo\bin;${toolchains}\winlibs\mingw64\bin;$env:Path"
Set-Location (Join-Path $PSScriptRoot '..\apps\desktop')
npm run tauri dev
