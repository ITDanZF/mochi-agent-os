<#
.SYNOPSIS
  Builds (if needed) and launches the Windows Mochi Live2D Desktop Pet in background.
#>
$ErrorActionPreference = "Stop"

$AppDir = Split-Path -Parent $PSScriptRoot
Push-Location $AppDir
try {
    $corePath = Join-Path $AppDir "public\live2d-assets\core\live2dcubismcore.min.js"
    if (!(Test-Path $corePath)) {
        Write-Host "[1/3] Fetching Live2D Cubism 4 Core & Hiyori model..." -ForegroundColor Cyan
        powershell -ExecutionPolicy Bypass -File ".\scripts\fetch-live2d-assets.ps1"
    }

    $exePath = Join-Path $AppDir "src-tauri\target\release\mochi-desktop-pet.exe"
    if (!(Test-Path $exePath)) {
        Write-Host "[2/3] Building frontend & Tauri release binary..." -ForegroundColor Cyan
        pnpm build
        if ($LASTEXITCODE -ne 0) { throw "Frontend build failed" }
        cargo build --release --features custom-protocol --manifest-path "src-tauri\Cargo.toml"
        if ($LASTEXITCODE -ne 0) { throw "Tauri release build failed" }
    }

    Write-Host "[3/3] Launching Mochi Live2D Pet..." -ForegroundColor Green
    Start-Process -FilePath $exePath -WorkingDirectory $AppDir
} finally {
    Pop-Location
}
