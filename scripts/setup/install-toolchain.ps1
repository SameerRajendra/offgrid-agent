# Installs the build toolchain for offgrid-agent without Visual Studio:
#   - Rust stable, GNU target (x86_64-pc-windows-gnu), homes in `toolchains` (configs\local.toml)
#   - WinLibs MinGW-w64 GCC (POSIX threads, MSVCRT runtime, matches the Rust gnu target)
# Idempotent: safe to re-run.
param([string]$Root)
$ErrorActionPreference = 'Stop'
if (-not $Root) {
    . (Join-Path $PSScriptRoot '..\settings.ps1')
    $Root = Get-LocalSetting toolchains
}

$WinLibsV  = '16.2.0posix-23.1.3-14.0.0-msvcrt-r3'
$WinLibsZ  = 'winlibs-x86_64-posix-seh-gcc-16.2.0-mingw-w64msvcrt-14.0.0-r3.zip'
$WinLibsUrl = "https://github.com/brechtsanders/winlibs_mingw/releases/download/$WinLibsV/$WinLibsZ"

$env:RUSTUP_HOME = "$Root\rustup"
$env:CARGO_HOME  = "$Root\cargo"
[Environment]::SetEnvironmentVariable('RUSTUP_HOME', $env:RUSTUP_HOME, 'User')
[Environment]::SetEnvironmentVariable('CARGO_HOME',  $env:CARGO_HOME,  'User')
$rustup = "$Root\cargo\bin\rustup.exe"

Write-Host '== Rust (GNU target) ==' -ForegroundColor Cyan
& $rustup toolchain install stable-x86_64-pc-windows-gnu --profile minimal -c clippy,rustfmt
& $rustup default stable-x86_64-pc-windows-gnu
if ((& $rustup toolchain list) -match 'msvc') {
    # Unusable without Visual Studio's linker; reclaim the space.
    & $rustup toolchain uninstall stable-x86_64-pc-windows-msvc
}

Write-Host '== WinLibs MinGW-w64 ==' -ForegroundColor Cyan
$dest = "$Root\winlibs"
$gcc  = "$dest\mingw64\bin\gcc.exe"
if (-not (Test-Path $gcc)) {
    New-Item -ItemType Directory -Force "$Root\downloads", $dest | Out-Null
    $zip = "$Root\downloads\$WinLibsZ"
    if (-not (Test-Path $zip)) {
        Write-Host "Downloading $WinLibsUrl"
        curl.exe -L --fail -o $zip $WinLibsUrl
    }
    Write-Host "Extracting to $dest"
    tar.exe -xf $zip -C $dest
    Remove-Item $zip
}

Write-Host '== User PATH ==' -ForegroundColor Cyan
$userPath = [Environment]::GetEnvironmentVariable('Path', 'User')
$parts = @($userPath -split ';' | Where-Object { $_ })
foreach ($p in @("$Root\cargo\bin", "$dest\mingw64\bin")) {
    if ($parts -notcontains $p) { $parts += $p; Write-Host "added $p" }
}
[Environment]::SetEnvironmentVariable('Path', ($parts -join ';'), 'User')
$env:Path = "$Root\cargo\bin;$dest\mingw64\bin;$env:Path"

& $gcc --version | Select-Object -First 1
& "$Root\cargo\bin\cargo.exe" --version
& "$Root\cargo\bin\rustc.exe" -vV | Select-String host
Write-Host 'Toolchain ready. Open a new terminal to pick up PATH.' -ForegroundColor Green
