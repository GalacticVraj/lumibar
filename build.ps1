# Builds LumiBar. Usage: .\build.ps1 [release|check|test|run|debug|install|package]
param([string]$mode = "release")
$tc = "$env:USERPROFILE\.rustup\toolchains\stable-x86_64-pc-windows-gnu\lib\rustlib\x86_64-pc-windows-gnu\bin\self-contained"
$env:Path = "$env:USERPROFILE\.cargo\bin;$tc;$env:Path"
# The exe would otherwise carry this PC's user name in its panic messages (C:\Users\<you>\.cargo\...).
$env:CARGO_ENCODED_RUSTFLAGS = "--remap-path-prefix=$env:USERPROFILE\.cargo=cargo"
Set-Location $PSScriptRoot
$exe = ".\target\release\LumiBar.exe"
switch ($mode) {
  "check"   { cargo check --message-format short }
  "test"    { cargo test --bin LumiBar }
  "run"     { cargo run --release }
  "debug"   { cargo build }
  # Build release and run its self-installer: it quits any running LumiBar (or old Nexus OS),
  # installs to %LOCALAPPDATA%\Programs\LumiBar (Start menu, sign-in, Apps & features),
  # migrates old Nexus data and starts the installed copy.
  "install" {
    cargo build --release; if ($LASTEXITCODE -ne 0) { break }
    $p = Start-Process $exe -ArgumentList "--install" -PassThru; $null = $p.Handle; $p.WaitForExit()
    if ($p.ExitCode -ne 0) { Write-Host "Install failed ($($p.ExitCode))"; break }
    Write-Host "Installed and started: $env:LOCALAPPDATA\Programs\LumiBar\LumiBar.exe"
  }
  # dist\LumiBar-<version>\LumiBar.exe + dist\LumiBar-<version>-portable.zip. The exe installs
  # itself (double-click it, or LumiBar.exe --install); LumiBar.exe --uninstall removes it.
  "package" {
    cargo build --release; if ($LASTEXITCODE -ne 0) { break }
    $ver = ([regex]'(?m)^version = "([^"]+)"').Match((Get-Content Cargo.toml -Raw)).Groups[1].Value
    $dir = "dist\LumiBar-$ver"; $zip = "dist\LumiBar-$ver-portable.zip"
    New-Item -ItemType Directory -Force $dir | Out-Null
    Copy-Item $exe "$dir\LumiBar.exe" -Force
    # Next to the exe in the release: install.ps1 checks the download against it.
    (Get-FileHash $exe -Algorithm SHA256).Hash.ToLower() + "  LumiBar.exe" | Out-File "$dir\LumiBar.exe.sha256" -Encoding ascii
    Copy-Item "src\plugins\guide.html" "$dir\LumiBar Guide.html" -Force
    Compress-Archive -Path "$dir\LumiBar.exe", "$dir\LumiBar Guide.html" -DestinationPath $zip -Force
    Write-Host "Package: $PSScriptRoot\$dir\LumiBar.exe"
    Write-Host "Zip:     $PSScriptRoot\$zip"
  }
  default   { cargo build --release; if ($?) { Write-Host "Built: $PSScriptRoot\target\release\LumiBar.exe" } }
}
