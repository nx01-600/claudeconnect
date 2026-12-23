# Installs or updates claudeconnect on Windows and registers it with Claude Code.
#   irm https://raw.githubusercontent.com/nx01-600/claudeconnect/main/install.ps1 | iex
# From a clone of the repository it builds that code (needs Rust), or downloads the latest
# release if it can't:
#   powershell -ExecutionPolicy Bypass -File install.ps1
$ErrorActionPreference = 'Stop'
$repo = 'nx01-600/claudeconnect'

if (-not (Get-Command claude -ErrorAction SilentlyContinue)) {
    Write-Warning 'Claude Code (claude) is not on PATH. Install it first: https://code.claude.com'
    return
}

# Update an existing copy where it is, so an old one never stays ahead on PATH.
$dir = Join-Path $env:USERPROFILE '.claudeconnect\bin'
$current = Get-Command claudeconnect -CommandType Application -ErrorAction SilentlyContinue | Select-Object -First 1
if ($current -and (Split-Path $current.Source -Leaf) -eq 'claudeconnect.exe') { $dir = Split-Path $current.Source }
$exe = Join-Path $dir 'claudeconnect.exe'
New-Item -ItemType Directory -Force $dir | Out-Null

$built = $false
$manifest = if ($PSScriptRoot) { Join-Path $PSScriptRoot 'Cargo.toml' }
if ($manifest -and (Test-Path $manifest) -and (Get-Command cargo -ErrorAction SilentlyContinue)) {
    Write-Host "Building from $PSScriptRoot (a few minutes the first time)"
    cargo build --release --locked --manifest-path $manifest --target-dir (Join-Path $PSScriptRoot 'target')
    if ($LASTEXITCODE -eq 0) {
        Copy-Item -Force (Join-Path $PSScriptRoot 'target\release\claudeconnect.exe') "$exe.download"
        $built = $true
    } else {
        Write-Warning 'The build failed, downloading the latest release instead.'
    }
}
if (-not $built) {
    $url = "https://github.com/$repo/releases/latest/download/claudeconnect-windows-x86_64.exe"
    Write-Host "Downloading $url"
    Invoke-WebRequest $url -OutFile "$exe.download" -UseBasicParsing
}

# Open Claude Code sessions keep the old exe running: it can't be overwritten, but it can be renamed.
if (Test-Path $exe) { Move-Item -Force $exe "$exe.$(Get-Date -Format yyyyMMddHHmmss).old" }
Move-Item -Force "$exe.download" $exe
Get-ChildItem $dir -Filter 'claudeconnect.exe.*.old' | Remove-Item -ErrorAction SilentlyContinue

& $exe install
