<#
.SYNOPSIS
    Builds, checks, tests and installs DevDriveDedup (devdrivededup.exe).
.DESCRIPTION
    Targets run in the order given and the script stops at the first failure.
      build      release build: target\release\devdrivededup.exe (default)
      lint       formatting check and clippy, warnings as errors
      test       unit tests and the ReFS end-to-end tests (skipped off ReFS)
      install    copies the release build to the cargo bin folder, which is on PATH
      uninstall  removes it from there
      clean      deletes the target folder
.EXAMPLE
    .\build.ps1 lint test install
#>
param(
    # Takes every word given, so `.\build.ps1 lint test` runs both.
    [Parameter(ValueFromRemainingArguments)]
    [ValidateSet('build', 'lint', 'test', 'install', 'uninstall', 'clean')]
    [string[]] $Targets = @('build')
)
$ErrorActionPreference = 'Stop'
Set-Location $PSScriptRoot

function Invoke-Cargo {
    & cargo @args
    if ($LASTEXITCODE -ne 0) { throw "cargo $args failed (exit $LASTEXITCODE)" }
}

foreach ($target in $Targets) {
    Write-Host "== $target" -ForegroundColor Cyan
    switch ($target) {
        'build'     { Invoke-Cargo build --release --locked }
        'lint'      { Invoke-Cargo fmt --check; Invoke-Cargo clippy --release --locked --all-targets '--' -D warnings }
        'test'      { Invoke-Cargo test --release --locked }
        'install'   { Invoke-Cargo install --path . --locked --force }
        'uninstall' { Invoke-Cargo uninstall devdrivededup }
        'clean'     { Invoke-Cargo clean }
    }
}
