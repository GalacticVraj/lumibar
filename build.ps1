# Builds LumiBar. Usage: .\build.ps1 [release|check|test|run|debug|install|package|store]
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
  # dist\LumiBar-<version>.msix for the Microsoft Store (docs/STORE.md). Same exe as "package"; the
  # Store signs it. Set store\identity.json first.
  "store" {
    $ErrorActionPreference = "Stop"
    if (-not (Test-Path "$PSScriptRoot\store\AppxManifest.xml")) { throw "store\AppxManifest.xml is missing" }
    cargo build --release; if ($LASTEXITCODE -ne 0) { break }
    $sdk = "10.0.28000.3231"; $tools = "target\sdk-$sdk"
    $appx = "$tools\bin\10.0.28000.0\x64\makeappx.exe"
    if (-not (Test-Path $appx)) {
      # Microsoft's packaging tool, from its own NuGet package.
      Invoke-WebRequest "https://www.nuget.org/api/v2/package/Microsoft.Windows.SDK.BuildTools/$sdk" -OutFile "target\sdk.zip" -UseBasicParsing
      Expand-Archive "target\sdk.zip" $tools -Force
    }
    $sig = Get-AuthenticodeSignature $appx
    if ($sig.Status -ne "Valid" -or $sig.SignerCertificate.Subject -notlike "*O=Microsoft Corporation*") { throw "makeappx.exe isn't signed by Microsoft" }
    $id = Get-Content store\identity.json -Raw | ConvertFrom-Json
    $ver = ([regex]'(?m)^version = "([^"]+)"').Match((Get-Content Cargo.toml -Raw)).Groups[1].Value
    $dir = "target\msix"; New-Item -ItemType Directory -Force "$dir\Assets" | Out-Null
    Copy-Item $exe "$dir\LumiBar.exe" -Force
    Copy-Item "store\Assets\*.png" "$dir\Assets" -Force
    $x = Get-Content store\AppxManifest.xml -Raw
    foreach ($k in "name", "publisher", "publisherDisplayName") { $x = $x.Replace("{$k}", [Security.SecurityElement]::Escape($id.$k)) }
    [IO.File]::WriteAllText("$PSScriptRoot\$dir\AppxManifest.xml", $x.Replace("{version}", "$ver.0"))
    New-Item -ItemType Directory -Force dist | Out-Null
    # Index the icon sizes (taskbar, Start, search) into resources.pri.
    $pri = Join-Path (Split-Path $appx) "makepri.exe"
    & $pri createconfig /cf "target\priconfig.xml" /dq en-US /o | Out-Null
    & $pri new /pr $dir /cf "target\priconfig.xml" /of "$dir\resources.pri" /mn "$dir\AppxManifest.xml" /o | Out-Null
    if ($LASTEXITCODE -ne 0) { throw "makepri failed" }
    & $appx pack /o /d $dir /p "dist\LumiBar-$ver.msix" | Select-Object -Last 3
    if ($LASTEXITCODE -ne 0) { throw "makeappx failed" }
    if ($id.publisher -like "CN=00000000*") { Write-Warning "store\identity.json still has placeholders: the Store will refuse this package." }
    Write-Host "Store package: $PSScriptRoot\dist\LumiBar-$ver.msix"
  }
  default   { cargo build --release; if ($?) { Write-Host "Built: $PSScriptRoot\target\release\LumiBar.exe" } }
}
