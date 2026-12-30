[CmdletBinding()]
param(
    [switch]$SkipBuild,
    [string]$Dir,
    [switch]$NoPath,
    [switch]$Force
)

$ErrorActionPreference = 'Stop'
$dotSourced = $MyInvocation.InvocationName -eq '.'
$repoRoot = Split-Path -Parent $PSScriptRoot
$binary = Join-Path $repoRoot 'target\release\termibble.exe'
$resolvedDir = if ($Dir) { [System.IO.Path]::GetFullPath($Dir) } else { $null }
$code = 0

Push-Location $repoRoot
try {
    if (-not $SkipBuild) {
        & cargo build --release
        $code = $LASTEXITCODE
    }
    if ($code -eq 0) {
        if (-not (Test-Path -LiteralPath $binary -PathType Leaf)) {
            [Console]::Error.WriteLine(
                "termibble install: built binary not found at $binary; run without -SkipBuild first."
            )
            $code = 1
        } else {
            $installArgs = @('install')
            if ($resolvedDir) {
                $installArgs += @('--dir', $resolvedDir)
            }
            if ($NoPath) {
                $installArgs += '--no-path'
            }
            if ($Force) {
                $installArgs += '--force'
            }
            & $binary @installArgs
            $code = $LASTEXITCODE
        }
    }
}
finally {
    Pop-Location
}

if ($code -eq 0 -and -not $NoPath) {
    $installDir = if ($resolvedDir) {
        $resolvedDir
    }
    elseif ($env:LOCALAPPDATA) {
        Join-Path $env:LOCALAPPDATA 'termibble\bin'
    }
    else {
        Join-Path $env:USERPROFILE 'AppData\Local\termibble\bin'
    }

    $normalized = $installDir.Trim().TrimEnd('\', '/')
    $entries = @()
    if ($env:Path) {
        foreach ($entry in ($env:Path -split ';')) {
            if (-not $entry -or $entry.Trim() -eq '') {
                continue
            }
            if (-not [string]::Equals(
                    $entry.Trim().TrimEnd('\', '/'),
                    $normalized,
                    [System.StringComparison]::OrdinalIgnoreCase
                )) {
                $entries += $entry
            }
        }
    }
    # Prepend so a stale earlier copy cannot shadow the just-installed binary
    # in a dot-sourced current PowerShell session.
    $env:Path = (@($normalized) + $entries) -join ';'
}

if ($dotSourced) {
    $global:LASTEXITCODE = $code
    return
}
exit $code
