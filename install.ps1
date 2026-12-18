$ErrorActionPreference = "Stop"

$Repo = if ($env:SKM_REPO) { $env:SKM_REPO } else { "higamigu/skm" }
$InstallDir = if ($env:SKM_INSTALL_DIR) {
  $env:SKM_INSTALL_DIR
} else {
  Join-Path $env:LOCALAPPDATA "Programs\skm\bin"
}

if ($env:PROCESSOR_ARCHITECTURE -eq "ARM64") {
  throw "Windows release binaries are currently built for x86_64 only."
}

if ($env:SKM_VERSION) {
  $Version = $env:SKM_VERSION.TrimStart("v")
  $Tag = "v$Version"
} else {
  $Release = Invoke-RestMethod -Uri "https://api.github.com/repos/$Repo/releases/latest" -Headers @{ "User-Agent" = "skm-installer" }
  $Tag = $Release.tag_name
  $Version = $Tag.TrimStart("v")
}

$Asset = "skm-$Version-x86_64-pc-windows-msvc.zip"
$BaseUrl = "https://github.com/$Repo/releases/download/$Tag"
$Tmp = Join-Path ([System.IO.Path]::GetTempPath()) ("skm-install-" + [guid]::NewGuid().ToString("N"))
New-Item -ItemType Directory -Path $Tmp | Out-Null

try {
  $Zip = Join-Path $Tmp $Asset
  Write-Host "Downloading $Asset ($Tag)..."
  Invoke-WebRequest -Uri "$BaseUrl/$Asset" -OutFile $Zip -UseBasicParsing

  $SumsPath = Join-Path $Tmp "SHA256SUMS"
  try {
    Invoke-WebRequest -Uri "$BaseUrl/SHA256SUMS" -OutFile $SumsPath -UseBasicParsing
  } catch {
    $SumsPath = $null
  }
  if ($SumsPath -and (Test-Path $SumsPath)) {
    $SumPattern = '\s\*?' + [regex]::Escape($Asset) + '$'
    $Line = Get-Content $SumsPath | Where-Object { $_ -match $SumPattern } | Select-Object -First 1
    if (-not $Line) {
      throw "checksum entry for $Asset not found in SHA256SUMS"
    }
    $Expected = ($Line -split '\s+')[0].ToLowerInvariant()
    $Actual = (Get-FileHash -Algorithm SHA256 -Path $Zip).Hash.ToLowerInvariant()
    if ($Expected -ne $Actual) {
      throw "checksum verification failed for $Asset"
    }
  } else {
    Write-Warning "SHA256SUMS not available; skipping checksum verification"
  }

  Expand-Archive -Path $Zip -DestinationPath $Tmp -Force
  $Binary = Join-Path $Tmp "skm.exe"
  if (-not (Test-Path $Binary)) {
    throw "archive did not contain skm.exe"
  }

  New-Item -ItemType Directory -Path $InstallDir -Force | Out-Null
  $Dest = Join-Path $InstallDir "skm.exe"
  Copy-Item $Binary $Dest -Force
  Write-Host "Installed skm $Tag to $Dest"

  if (-not (Get-Command git -ErrorAction SilentlyContinue)) {
    Write-Warning "'git' was not found on PATH. skm needs Git to install skills from GitHub/GitLab - install it with: winget install Git.Git"
  }

  $UserPath = [Environment]::GetEnvironmentVariable("Path", "User")
  if (-not (($UserPath -split ';') -contains $InstallDir)) {
    Write-Host "Add $InstallDir to your PATH to run 'skm' directly."
  }
  & $Dest --version
} finally {
  Remove-Item $Tmp -Recurse -Force -ErrorAction SilentlyContinue
}
