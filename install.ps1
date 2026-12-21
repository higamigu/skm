$ErrorActionPreference = "Stop"

$Repo = if ($env:SKM_REPO) { $env:SKM_REPO } else { "higamigu/skm" }
$InstallDir = if ($env:SKM_INSTALL_DIR) {
  $env:SKM_INSTALL_DIR
} else {
  Join-Path $env:LOCALAPPDATA "Programs\skm\bin"
}

$Arch = if ($env:PROCESSOR_ARCHITECTURE -eq "ARM64" -or $env:PROCESSOR_ARCHITEW6432 -eq "ARM64") {
  "aarch64"
} else {
  "x86_64"
}

if ($env:SKM_VERSION) {
  $Version = $env:SKM_VERSION.TrimStart("v")
  $Tag = "v$Version"
} else {
  $Release = Invoke-RestMethod -Uri "https://api.github.com/repos/$Repo/releases/latest" -Headers @{ "User-Agent" = "skm-installer" }
  $Tag = $Release.tag_name
  $Version = $Tag.TrimStart("v")
}

$Asset = "skm-$Version-$Arch-pc-windows-msvc.zip"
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
    $ModifyPath = if ($env:SKM_MODIFY_PATH -eq "1") {
      $true
    } elseif ($env:SKM_MODIFY_PATH -eq "0" -or $env:SKM_NO_PATH_PROMPT) {
      $false
    } else {
      $true
    }
    if (-not $ModifyPath) {
      Write-Host "Add $InstallDir to your PATH to run 'skm' directly (re-run with SKM_MODIFY_PATH=1 to update it automatically)."
    } else {
      $NewUserPath = if ([string]::IsNullOrWhiteSpace($UserPath)) { $InstallDir } else { "$UserPath;$InstallDir" }
      [Environment]::SetEnvironmentVariable("Path", $NewUserPath, "User")
      $env:Path = "$env:Path;$InstallDir"
      Write-Host "Added $InstallDir to your user PATH. Open a new terminal to use 'skm' directly."
    }
  }
  & $Dest --version
} finally {
  Remove-Item $Tmp -Recurse -Force -ErrorAction SilentlyContinue
}
