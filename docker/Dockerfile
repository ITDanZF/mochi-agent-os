# syntax=docker/dockerfile:1.7
# ==============================================================================
# Stage 1: Pure Rust Release Builder (`yuzu-agent` single binary with BuildKit cache)
# ==============================================================================
FROM rust:1-bookworm AS rust-builder

WORKDIR /build/rust-agent
COPY rust-agent/ ./

RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/build/rust-agent/target \
    (cargo test --workspace --offline || cargo test --workspace) \
    && (cargo build --release --bin yuzu-agent --offline || cargo build --release --bin yuzu-agent) \
    && cp /build/rust-agent/target/release/yuzu-agent /usr/local/bin/yuzu-agent-built \
    && ls -lh /usr/local/bin/yuzu-agent-built

# ==============================================================================
# Stage 2: Isolated Linux Virtual-Host Sandbox (WeChat 4.1 + Mochi Agent OS)
# ==============================================================================
FROM lscr.io/linuxserver/weixin:latest

ARG INSTALL_AGY=true

ENV WECHAT_CONTAINER_MODE=1 \
    AGENT_HOST=0.0.0.0 \
    AGENT_PORT=18765 \
    MOCHI_DATA_DIR=/app/data \
    MOCHI_PERSONA_DIR=/app/persona \
    MOCHI_ASSETS_DIR=/app/assets/expressions \
    DISPLAY=:1 \
    XAUTHORITY=/config/.XDG/Xauthority \
    PIXELFLUX_WAYLAND=false \
    TZ=Asia/Shanghai \
    LANG=zh_CN.UTF-8 \
    LANGUAGE=zh_CN:zh \
    LC_ALL=zh_CN.UTF-8 \
    NOVNC_URL="http://127.0.0.1:18767/"

WORKDIR /app

# 1. Prefer IPv4 in getaddrinfo (prevents WSL2 Docker IPv6 unreachable delays)
RUN echo "precedence ::ffff:0:0/96  100" >> /etc/gai.conf

# 2. Install native C++ Tesseract Chinese OCR + lightweight free Edge-TTS/miniaudio (zero ffmpeg, zero GPU)
RUN apt-get update \
    && apt-get install -y --no-install-recommends tesseract-ocr tesseract-ocr-chi-sim \
    && rm -rf /var/lib/apt/lists/* \
    && /lsiopy/bin/pip3 install --no-cache-dir edge-tts miniaudio

COPY docker/yuzu-edge-tts /usr/local/bin/yuzu-edge-tts
COPY docker/yuzu-ensure-virtual-mic /usr/local/bin/yuzu-ensure-virtual-mic
RUN sed -i 's/\r$//' /usr/local/bin/yuzu-edge-tts /usr/local/bin/yuzu-ensure-virtual-mic \
    && chmod 755 /usr/local/bin/yuzu-edge-tts /usr/local/bin/yuzu-ensure-virtual-mic \
    && if [ -f /usr/bin/wechat ] && ! grep -q "yuzu-ensure-virtual-mic" /usr/bin/wechat; then \
         sed -i '2a /usr/local/bin/yuzu-ensure-virtual-mic || true' /usr/bin/wechat; \
       fi

# 3. Optional: Pre-install clean official Linux `agy` CLI binary (ZERO credentials baked!)
RUN if [ "$INSTALL_AGY" = "true" ]; then \
      HOME=/root curl -fsSL https://antigravity.google/cli/install.sh | HOME=/root bash \
      && for cand in /root/.local/bin/agy /config/.local/bin/agy; do \
           if [ -f "$cand" ]; then cp -a "$cand" /usr/local/bin/agy && chmod 755 /usr/local/bin/agy; break; fi; \
         done \
      && /usr/local/bin/agy --version \
      && rm -rf /root/.gemini/antigravity-cli /config/.gemini/antigravity-cli; \
    fi

# 4. Copy single compiled Rust Personal Agent OS binary
COPY --from=rust-builder /usr/local/bin/yuzu-agent-built /usr/local/bin/yuzu-agent
RUN chmod 755 /usr/local/bin/yuzu-agent

# 5. Register native s6-overlay init hook & longrun Rust `yuzu-agent` service
COPY docker/init-mochi-sandbox /etc/s6-overlay/s6-rc.d/init-mochi-sandbox/run
COPY docker/s6-mochi-run /etc/s6-overlay/s6-rc.d/svc-mochi-agent/run
RUN sed -i 's/\r$//' /etc/s6-overlay/s6-rc.d/init-mochi-sandbox/run /etc/s6-overlay/s6-rc.d/svc-mochi-agent/run \
    && chmod +x /etc/s6-overlay/s6-rc.d/init-mochi-sandbox/run /etc/s6-overlay/s6-rc.d/svc-mochi-agent/run \
    && printf 'oneshot\n' > /etc/s6-overlay/s6-rc.d/init-mochi-sandbox/type \
    && printf '/etc/s6-overlay/s6-rc.d/init-mochi-sandbox/run\n' > /etc/s6-overlay/s6-rc.d/init-mochi-sandbox/up \
    && mkdir -p /etc/s6-overlay/s6-rc.d/init-mochi-sandbox/dependencies.d \
    && touch /etc/s6-overlay/s6-rc.d/init-mochi-sandbox/dependencies.d/init-os-end \
    && touch /etc/s6-overlay/s6-rc.d/user/contents.d/init-mochi-sandbox \
    && printf 'longrun\n' > /etc/s6-overlay/s6-rc.d/svc-mochi-agent/type \
    && mkdir -p /etc/s6-overlay/s6-rc.d/svc-mochi-agent/dependencies.d \
    && touch /etc/s6-overlay/s6-rc.d/svc-mochi-agent/dependencies.d/init-services \
    && touch /etc/s6-overlay/s6-rc.d/svc-mochi-agent/dependencies.d/init-mochi-sandbox \
    && touch /etc/s6-overlay/s6-rc.d/user/contents.d/svc-mochi-agent

EXPOSE 18765 3000

HEALTHCHECK --interval=30s --timeout=5s --start-period=20s --retries=3 \
  CMD curl -fsS http://127.0.0.1:18765/api/health || exit 1
