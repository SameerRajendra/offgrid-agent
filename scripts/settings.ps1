# Get-LocalSetting <name>: a text value from configs\local.toml, else an
# environment variable. ${name} inside a value is filled in, as the agent does.
$LocalToml = Join-Path $PSScriptRoot '..\configs\local.toml'

function Get-LocalSetting([string]$Name) {
    $value = $null
    if (Test-Path $LocalToml) {
        $line = Get-Content -Encoding utf8 $LocalToml | Where-Object { $_ -match "^\s*$Name\s*=" } | Select-Object -First 1
        if ($line -match "=\s*'([^']*)'") { $value = $Matches[1] }
        elseif ($line -match '=\s*"([^"]*)"') { $value = $Matches[1] -replace '\\\\', '\' }
    }
    if ($null -eq $value) { $value = [Environment]::GetEnvironmentVariable($Name) }
    if (-not $value) { throw "$Name is not set: add it to configs\local.toml (copy configs\local.example.toml to start one)" }
    while ($value -match '\$\{(\w+)\}') {
        $inner = $Matches[1]
        if ($inner -eq $Name) { throw "$Name refers to itself in configs\local.toml" }
        $value = $value.Replace('${' + $inner + '}', (Get-LocalSetting $inner))
    }
    $value
}
