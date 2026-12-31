<#
.SYNOPSIS
  Fetches Live2D Cubism 4 Core runtime and the official free Hiyori sample model
  into local git-ignored `public/live2d-assets/` for `apps/desktop-pet`.
#>
$ErrorActionPreference = "Stop"

$AppDir = Split-Path -Parent $PSScriptRoot
$AssetsRoot = Join-Path $AppDir "public\live2d-assets"
$CoreDir = Join-Path $AssetsRoot "core"
$ModelDir = Join-Path $AssetsRoot "models\Hiyori"

New-Item -ItemType Directory -Force -Path $CoreDir | Out-Null
New-Item -ItemType Directory -Force -Path $ModelDir | Out-Null

function Download-File {
    param([string]$Url, [string]$Dest)
    $parent = Split-Path -Parent $Dest
    if (!(Test-Path $parent)) {
        New-Item -ItemType Directory -Force -Path $parent | Out-Null
    }
    Write-Host "  GET $Url" -ForegroundColor DarkGray
    Invoke-WebRequest -Uri $Url -OutFile $Dest -UseBasicParsing -TimeoutSec 30
}

Write-Host "[1/2] Downloading Live2D Cubism 4 Core runtime..." -ForegroundColor Cyan
$corePath = Join-Path $CoreDir "live2dcubismcore.min.js"
if (!(Test-Path $corePath) -or (Get-Item $corePath).Length -lt 50000) {
    Download-File -Url "https://cubism.live2d.com/sdk-web/cubismcore/live2dcubismcore.min.js" -Dest $corePath
}
Write-Host "  OK: $corePath ($((Get-Item $corePath).Length) bytes)" -ForegroundColor Green

Write-Host "[2/2] Downloading official Live2D Cubism 4 sample model (Hiyori)..." -ForegroundColor Cyan
$baseUrl = "https://raw.githubusercontent.com/Live2D/CubismWebSamples/develop/Samples/Resources/Hiyori"
$modelJsonPath = Join-Path $ModelDir "Hiyori.model3.json"
Download-File -Url "$baseUrl/Hiyori.model3.json" -Dest $modelJsonPath

$modelJson = Get-Content $modelJsonPath -Raw -Encoding UTF8 | ConvertFrom-Json
$relFiles = New-Object System.Collections.Generic.List[string]

$refs = $modelJson.FileReferences
if ($refs.Moc) { $relFiles.Add([string]$refs.Moc) }
if ($refs.Physics) { $relFiles.Add([string]$refs.Physics) }
if ($refs.Pose) { $relFiles.Add([string]$refs.Pose) }
if ($refs.DisplayInfo) { $relFiles.Add([string]$refs.DisplayInfo) }
if ($refs.Textures) {
    foreach ($t in $refs.Textures) { $relFiles.Add([string]$t) }
}
if ($refs.Expressions) {
    foreach ($e in $refs.Expressions) {
        if ($e.File) { $relFiles.Add([string]$e.File) }
    }
}
if ($refs.Motions) {
    foreach ($prop in $refs.Motions.PSObject.Properties) {
        foreach ($m in $prop.Value) {
            if ($m.File) { $relFiles.Add([string]$m.File) }
        }
    }
}

$uniqueFiles = $relFiles | Select-Object -Unique
foreach ($rel in $uniqueFiles) {
    $dest = Join-Path $ModelDir ($rel -replace "/", "\")
    if (!(Test-Path $dest) -or (Get-Item $dest).Length -eq 0) {
        Download-File -Url "$baseUrl/$rel" -Dest $dest
    }
}

Write-Host "[OK] Live2D assets ready in $AssetsRoot ($($uniqueFiles.Count) model files + Cubism 4 Core)." -ForegroundColor Green
