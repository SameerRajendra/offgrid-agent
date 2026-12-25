# Creates the `agent-sandbox` WSL2 distro used by the agent's shell tool.
#   - fresh Ubuntu 24.04 rootfs under <agent_home>\wsl (agent_home: configs\local.toml) (does not touch your `Ubuntu` distro)
#   - non-root user `agent`
#   - Windows drives NOT automounted, Windows interop off, Windows PATH not appended
#   - only <agent_home>\workspace is mounted, at /workspace
# Idempotent: re-running re-applies the configuration.
param(
    [string]$Distro    = 'agent-sandbox',
    [string]$Image     = 'Ubuntu-24.04',
    [string]$Location,
    [string]$Workspace
)
$ErrorActionPreference = 'Stop'
. (Join-Path $PSScriptRoot '..\settings.ps1')
if (-not $Location)  { $Location  = Join-Path (Get-LocalSetting agent_home) 'wsl' }
if (-not $Workspace) { $Workspace = Join-Path (Get-LocalSetting agent_home) 'workspace' }

function Get-Distros {
    $raw = wsl.exe -l -q
    # wsl.exe prints UTF-16; PowerShell may leave NULs in the strings.
    @($raw | ForEach-Object { ($_ -replace "`0", '').Trim() } | Where-Object { $_ })
}

New-Item -ItemType Directory -Force $Location, $Workspace | Out-Null

if ((Get-Distros) -notcontains $Distro) {
    Write-Host "== Installing $Image as $Distro in $Location ==" -ForegroundColor Cyan
    wsl.exe --install $Image --name $Distro --location $Location --no-launch
    if ((Get-Distros) -notcontains $Distro) { throw "install of $Distro failed" }
} else {
    Write-Host "== $Distro already registered; re-applying configuration ==" -ForegroundColor Cyan
}

# Windows path -> fstab form (backslashes as \134, spaces as \040).
$wsFstab = ($Workspace -replace '\\', '\134') -replace ' ', '\040'

$setup = @"
set -eu
if ! id agent >/dev/null 2>&1; then
  useradd -m -s /bin/bash agent
fi
UID_A=`$(id -u agent); GID_A=`$(id -g agent)
mkdir -p /workspace
cat > /etc/wsl.conf <<EOF
[boot]
systemd = false

[automount]
enabled = false
mountFsTab = true

[interop]
enabled = false
appendWindowsPath = false

[user]
default = agent
EOF
grep -v ' /workspace ' /etc/fstab > /etc/fstab.new 2>/dev/null || true
echo "$wsFstab /workspace drvfs metadata,uid=`$UID_A,gid=`$GID_A 0 0" >> /etc/fstab.new
mv /etc/fstab.new /etc/fstab
echo "configured: user agent (uid `$UID_A), /workspace <- $Workspace"
"@

Write-Host '== Configuring the distro (as root) ==' -ForegroundColor Cyan
# Strip CRs that the pipe may add before bash reads the script.
$setup | wsl.exe -d $Distro -u root --exec bash -c "tr -d '\r' | bash -s"
if ($LASTEXITCODE -ne 0) { throw "configuration failed ($LASTEXITCODE)" }

wsl.exe --terminate $Distro | Out-Null

# Seed the workspace for the M1 gate demo (only when empty).
if (-not (Get-ChildItem -Force $Workspace | Select-Object -First 1)) {
    Write-Host "== Seeding $Workspace ==" -ForegroundColor Cyan
    New-Item -ItemType Directory -Force "$Workspace\src", "$Workspace\notes" | Out-Null
    Set-Content -Encoding utf8 "$Workspace\README.md" @'
# Weather Notes

A tiny demo project for the local agent's M1 gate.

It reads daily temperature readings from `data/readings.csv`, computes the
weekly average, and prints a one-line summary. Run it with:

    python3 src/summary.py

## Status
- Parsing and averaging work.
- TODO: handle missing readings (see notes/todo.md).
'@
    Set-Content -Encoding utf8 "$Workspace\src\summary.py" @'
import csv
from statistics import mean

with open("data/readings.csv") as f:
    temps = [float(r["temp_c"]) for r in csv.DictReader(f)]
print(f"{len(temps)} readings, weekly average {mean(temps):.1f} C")
'@
    New-Item -ItemType Directory -Force "$Workspace\data" | Out-Null
    Set-Content -Encoding utf8 "$Workspace\data\readings.csv" "day,temp_c`nMon,11.5`nTue,12.0`nWed,9.8`nThu,10.4`nFri,13.1`nSat,14.0`nSun,12.7"
    Set-Content -Encoding utf8 "$Workspace\notes\todo.md" "- Handle empty temp_c values instead of crashing`n- Add a min/max line"
}

Write-Host '== Verifying ==' -ForegroundColor Cyan
wsl.exe -d $Distro --cd /workspace --exec bash -c 'echo "user: $(whoami)"; echo "pwd: $(pwd)"; ls -1 /workspace; if [ -e /mnt/c ] && [ -n "$(ls -A /mnt/c 2>/dev/null)" ]; then echo "WARNING: /mnt/c is visible"; else echo "windows drives: not mounted"; fi; if command -v cmd.exe >/dev/null; then echo "WARNING: interop on"; else echo "interop: off"; fi'
Write-Host "agent-sandbox ready." -ForegroundColor Green
