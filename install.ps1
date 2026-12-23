# Installs the latest LumiBar for this user (no admin rights):
#   irm https://raw.githubusercontent.com/GalacticVraj/lumibar/main/install.ps1 | iex
& {
  $ErrorActionPreference = "Stop"
  $ProgressPreference = "SilentlyContinue"
  [Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12
  if ([Environment]::OSVersion.Version.Build -lt 22000) { Write-Host "LumiBar needs Windows 11."; return }
  $base = "https://github.com/GalacticVraj/lumibar/releases/latest/download"
  $dir = Join-Path $env:TEMP ("LumiBar-" + [Guid]::NewGuid().ToString("N"))
  New-Item -ItemType Directory $dir | Out-Null
  try {
    $exe = Join-Path $dir "LumiBar.exe"
    Write-Host "Downloading LumiBar..."
    Invoke-WebRequest "$base/LumiBar.exe" -OutFile $exe -UseBasicParsing
    Invoke-WebRequest "$base/LumiBar.exe.sha256" -OutFile "$exe.sha256" -UseBasicParsing
    $want = ((Get-Content "$exe.sha256" -Raw).Trim() -split "\s+")[0]
    if ((Get-FileHash $exe -Algorithm SHA256).Hash -ne $want) { throw "The download is damaged. Please try again." }
    # Start-Process -Wait would also wait for LumiBar itself, which the installer starts.
    $p = Start-Process $exe -ArgumentList "--install" -PassThru; $null = $p.Handle; $p.WaitForExit()
    if ($p.ExitCode -ne 0) { throw "The installer failed ($($p.ExitCode))." }
    Write-Host "LumiBar is installed and running. Press Win+Space and type 'guide' to set it up."
  } finally {
    Remove-Item $dir -Recurse -Force -ErrorAction SilentlyContinue
  }
}
