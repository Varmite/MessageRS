# Builds MessageRS.exe and MessageRS-Setup.exe in this folder.
$ErrorActionPreference = 'Stop'
Set-Location $PSScriptRoot
$clock = [Diagnostics.Stopwatch]::StartNew()
cargo build --release
if ($LASTEXITCODE) { exit $LASTEXITCODE }
$iscc = "$env:LOCALAPPDATA\Programs\Inno Setup 6\ISCC.exe", "${env:ProgramFiles(x86)}\Inno Setup 6\ISCC.exe" | Where-Object { Test-Path $_ } | Select-Object -First 1
if (-not $iscc) { Write-Host 'The setup file needs Inno Setup: winget install JRSoftware.InnoSetup'; exit 1 }
$version = (Select-String -Path Cargo.toml -Pattern '^version = "(.+)"').Matches[0].Groups[1].Value
& $iscc /Q "/DVersion=$version" setup.iss
if ($LASTEXITCODE) { exit $LASTEXITCODE }
Write-Host ("Made MessageRS-Setup.exe in {0:N0} seconds" -f $clock.Elapsed.TotalSeconds)
try { Copy-Item target\release\messagers.exe MessageRS.exe -Force }
catch { Write-Host 'MessageRS.exe is open, so it was not replaced. Close it and run this again.'; exit 1 }
