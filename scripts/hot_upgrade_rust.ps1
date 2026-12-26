<#
.SYNOPSIS
  Zero-WeChat-Restart hot upgrade for Rust `yuzu-agent` inside `mochi-agent-os`.
  Compiles ONLY the `rust-builder` stage, atomically swaps `/usr/local/bin/yuzu-agent`,
  and restarts ONLY `svc-mochi-agent` via `s6-svc -r`. WeChat NEVER restarts or logs out.
#>
param(
    [string]$ContainerName = "mochi-agent-os"
)
$ErrorActionPreference = "Stop"

$ProjectDir = Split-Path -Parent $PSScriptRoot
Push-Location $ProjectDir
try {
    Write-Host "[1/4] Building Rust binary (rust-builder stage only, BuildKit cached)..." -ForegroundColor Cyan
    docker build --target rust-builder -f docker/Dockerfile -t mochi-rust-builder .
    if ($LASTEXITCODE -ne 0) { throw "Rust builder stage failed" }

    Write-Host "[2/4] Extracting compiled /usr/local/bin/yuzu-agent binary..." -ForegroundColor Cyan
    $tmpBin = Join-Path $env:TEMP "mochi-agent-hot.bin"
    $prevPref = $ErrorActionPreference
    $ErrorActionPreference = "Continue"
    docker rm -f mochi-bin-extract 2>$null | Out-Null
    $ErrorActionPreference = $prevPref
    docker create --name mochi-bin-extract mochi-rust-builder | Out-Null
    try {
        docker cp "mochi-bin-extract:/usr/local/bin/yuzu-agent-built" $tmpBin
        if ($LASTEXITCODE -ne 0) { throw "docker cp extract failed" }
    } finally {
        docker rm -f mochi-bin-extract 2>$null | Out-Null
    }

    Write-Host "[3/4] Atomically swapping binary inside $ContainerName (WeChat untouched)..." -ForegroundColor Cyan
    docker cp $tmpBin "${ContainerName}:/usr/local/bin/yuzu-agent.new"
    docker exec $ContainerName sh -c "chmod 755 /usr/local/bin/yuzu-agent.new && mv -f /usr/local/bin/yuzu-agent.new /usr/local/bin/yuzu-agent"
    Remove-Item -Force $tmpBin -ErrorAction SilentlyContinue

    Write-Host "[4/4] Hot-restarting ONLY svc-mochi-agent via s6-svc -r..." -ForegroundColor Cyan
    docker exec $ContainerName s6-svc -r /run/service/svc-mochi-agent
    Start-Sleep -Seconds 2
    docker exec $ContainerName curl -fsS http://127.0.0.1:18765/api/health
    Write-Host "`n[OK] Mochi Agent OS hot-upgraded with ZERO WeChat restart!" -ForegroundColor Green
} finally {
    Pop-Location
}
