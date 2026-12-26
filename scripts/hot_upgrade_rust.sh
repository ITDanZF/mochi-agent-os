#!/usr/bin/env bash
# Zero-WeChat-Restart hot upgrade for Rust `yuzu-agent` inside `mochi-agent-os`.
set -euo pipefail

CONTAINER_NAME="${1:-mochi-agent-os}"
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
PROJECT_DIR="$(dirname "$SCRIPT_DIR")"

cd "$PROJECT_DIR"

echo "[1/4] Building Rust binary (rust-builder stage only, BuildKit cached)..."
docker build --target rust-builder -f docker/Dockerfile -t mochi-rust-builder .

echo "[2/4] Extracting compiled /usr/local/bin/yuzu-agent binary..."
TMP_BIN="$(mktemp /tmp/mochi-agent-hot.XXXXXX)"
trap 'rm -f "$TMP_BIN"; docker rm -f mochi-bin-extract >/dev/null 2>&1 || true' EXIT
docker rm -f mochi-bin-extract >/dev/null 2>&1 || true
docker create --name mochi-bin-extract mochi-rust-builder >/dev/null
docker cp mochi-bin-extract:/usr/local/bin/yuzu-agent-built "$TMP_BIN"

echo "[3/4] Atomically swapping binary inside ${CONTAINER_NAME} (WeChat untouched)..."
docker cp "$TMP_BIN" "${CONTAINER_NAME}:/usr/local/bin/yuzu-agent.new"
docker exec "$CONTAINER_NAME" sh -c "chmod 755 /usr/local/bin/yuzu-agent.new && mv -f /usr/local/bin/yuzu-agent.new /usr/local/bin/yuzu-agent"

echo "[4/4] Hot-restarting ONLY svc-mochi-agent via s6-svc -r..."
docker exec "$CONTAINER_NAME" s6-svc -r /run/service/svc-mochi-agent
sleep 2
docker exec "$CONTAINER_NAME" curl -fsS http://127.0.0.1:18765/api/health
echo ""
echo "[OK] Mochi Agent OS hot-upgraded with ZERO WeChat restart!"
