# Mochi Agent OS

<p align="center">
  <strong>English</strong> | <a href="README_ZH.md">简体中文</a>
</p>

> **Pure-Rust Personal Agent OS & Isolated Linux WeChat Sandbox** — 100% physical zero-interference, zero Python runtime, compile-time CaMeL security isolation, lock-free multi-model hot-switching, cross-family hybrid routing, and native multimodal sticker/image vision.

[![CI](https://img.shields.io/badge/Rust-1.80+-orange.svg)](https://www.rust-lang.org/)
[![Docker](https://img.shields.io/badge/Docker-Multi--Stage-blue.svg)](https://www.docker.com/)
[![License: MIT](https://img.shields.io/badge/License-MIT-green.svg)](LICENSE)

---

## Highlights

- **Single-Binary Pure Rust Microkernel (`yuzu-agent`, 8 Cargo Crates)**
  - Native `tokio` async runtime + `axum` embedded web console (`rust-embed`) + `x11rb` X11 screen capture + native `tesseract` C++ Chinese OCR + `<40ms` `ab_glyph` CJK sticker card compositor.
  - Runs alongside Linux WeChat 4.1 inside a single isolated Docker container (`lscr.io/linuxserver/weixin`), with **zero host mouse/keyboard interference** and **zero WeChat restarts** during code hot-upgrades (`s6-svc -r`).
- **Channel-Agnostic Personal Agent OS Architecture**
  - External apps plug in strictly via the `ChannelDriver` trait (`CanonicalEvent` + `ActionIntent`). WeChat is Driver #1; Feishu, Telegram, Email, or Browser drivers plug into the same kernel, memory, skills, and model router without changing core logic.
- **Compile-Time CaMeL Trust Zone Isolation + Linux Landlock Sandbox**
  - Uses Rust Typestate (`TrustContext<OwnerZone>` vs `TrustContext<UntrustedZone>`) so external contacts and groups are **physically unable** to access `SandboxExecutor`, `USER.md`, `MEMORY.md`, or credentials.
  - Owner commands (e.g., inside `文件传输助手`) execute with `Command::env_clear()` + Linux **Landlock** filesystem sandboxing.
- **Cross-Family Hybrid Model Routing + Lock-Free Hot-Switching (`ArcSwap` + `SecretString`)**
  - 6 hot-swappable model slots (`agy` headless CLI, `deepseek`, `gemini`, `openai`, `anthropic`, `rule`) with zero-downtime switching and masked secret handling.
  - 4-tier difficulty routing (**T1 Low → T2 Medium → T3 Smart → T4 Flagship**) with per-target policy (`balanced` / `economy` / `flagship`) and **self-escalation** (`"escalate": true`) when a lightweight model encounters a hard technical question.
- **OwnerZone 3rd-Person Panoramic Awareness & Cross-Session Orchestration**
  - Designated owner channels (e.g., `文件传输助手` or the owner's primary WeChat DM) receive a live global view: visible sidebar threads + message previews, active whitelist, and recent cross-thread activity (strictly hidden from `UntrustedZone` by CaMeL isolation).
  - Supports structured `cross_actions` dispatch: tell your agent in DM *"I just invited you to Group X, go introduce yourself"* and it calibrates the exact group name from the live sidebar, auto-enables `@mention` whitelisting, clicks directly into Group X, delivers the intro + sticker, and switches back to report completion.
- **Native Multimodal Sticker & Image Vision + 2× Dark-Mode OCR**
  - Pre-OCR 4-connected BFS bubble segmentation (`mask_non_text_bubbles`) cleanly isolates dark text bubbles from colorful/B&W stickers so stickers never pollute OCR with gibberish, while 2× CatmullRom upscaling + dark-mode inversion keeps small CJK fonts razor-sharp.
  - Incoming stickers/images are cropped into an isolated `inbound_media/` folder, deduplicated with animation-tolerant 64-bit `dHash` (Hamming `≤ 10` absorbs GIF frame jitter), paired with WeChat's sidebar preview label, and passed directly to multimodal vision models.
- **Real-Time Pipeline Observability & Strict Whitelist Safety**
  - Built-in Web Control Plane (`http://127.0.0.1:18765/`) featuring:
    - Live Pipeline Trace Logs (`detect → route → skill → llm → gate → send`)
    - Strict whitelist with per-chat mode (`auto` / `draft` / `observe`), `@mention` triggers, cooldowns, and anti-misroute header verification before every send
    - Live Skill Sandbox chat tester (test prompts, headers, routing tiers, and sticker rendering without touching WeChat)

---

## Architecture

```mermaid
flowchart LR
  subgraph Drivers["Channel Drivers (Pluggable)"]
    WX["WeChatDriver (x11rb + BFS Bubble Mask + Tesseract + dHash)"]
    FUTURE["Future Drivers (Feishu / Telegram / Email / Browser)"]
  end

  subgraph Kernel["Mochi Personal Agent OS (Pure Rust Single Binary)"]
    LANE["Per-Thread Async Lane Queue + Dedup"]
    CAMEL["CaMeL Trust Classifier (OwnerZone vs UntrustedZone)"]
    ROUTER["4-Tier Hybrid Router + Self-Escalation"]
    SKILLS["Progressive Disclosure Skills (SKILL.md) + Persona SSOT"]
    MEM["Transparent Brain Memory (Markdown SSOT + SQLite WAL/FTS5)"]
    GATE["Deterministic Quality & Leak Guard"]
    SAND["Landlock SandboxExecutor (OwnerZone Only)"]
  end

  subgraph Models["Lock-Free Model Layer (ArcSwap + SecretString)"]
    AGY["Headless agy CLI (Helium + Neon + Native Vision)"]
    API["DeepSeek / Gemini / OpenAI / Anthropic HTTP Adapters"]
  end

  WX --> LANE
  FUTURE -.-> LANE
  LANE --> CAMEL
  CAMEL -->|OwnerZone| SAND
  CAMEL --> ROUTER
  ROUTER --> SKILLS
  ROUTER --> MEM
  SKILLS --> Models
  Models --> GATE
  GATE --> WX
```

See [docs/architecture.md](docs/architecture.md) for the complete architectural specification.

---

## Hybrid Model Routing Strategy

To achieve both snappy casual chat and flagship reasoning on complex questions without burning flagship quota on `"哈哈"` or stickers:

| Tier | Trigger Conditions | Default (`agy` Balanced) | DeepSeek / API |
| :--- | :--- | :--- | :--- |
| **T1 · Low** | Short casual chat, greetings, daily banter (`≤ 45` chars) | `gemini-helium-low` | `fast_model` |
| **T2 · Medium** | Medium messages, group chatter, **casual stickers/images** | `gemini-helium-medium` | `fast_model` |
| **T3 · Smart** | Code/architecture questions, long explanations, self-escalation | `gemini-4-neon-medium` | `smart_model` |
| **T4 · High / XHigh** | Urgent faults, deep multi-constraint engineering tasks | `gemini-4-neon-high` | `smart_model` |

Each whitelisted contact or group can override its policy (`balanced` / `economy` / `flagship`) directly in the Web Control Plane.

---

## Quick Start (Docker Compose)

### 1. Clone & Configure Environment

```bash
git clone https://github.com/ITDanZF/mochi-agent-os.git
cd mochi-agent-os
cp .env.example .env
# Edit .env: set LLM_PROVIDER=deepseek + DEEPSEEK_API_KEY, or LLM_PROVIDER=agy
```

### 2. Build & Launch the Isolated Sandbox

```bash
docker compose up -d --build
```

> **Tip**: Never pass `-v` to `docker compose down` if you want to preserve your WeChat login session (`mochi_weixin_config`) and CLI credentials (`mochi_agy_auth`).

### 3. Open the Consoles

- **Web Control Plane & Live Logs**: `http://127.0.0.1:18765/`
- **Isolated Linux WeChat Desktop (QR Login / Live Screen)**: `http://127.0.0.1:18767/`

### 4. Customize Your Own Persona, Skills & Stickers

This repository ships completely **persona-neutral**:
1. **Persona SSOT**: Edit [persona/persona.yaml](persona/persona.yaml) and [persona/adapters/wechat-auto.md](persona/adapters/wechat-auto.md).
2. **Reply Skill**: Edit `data/brain/skills/wechat-auto-reply/SKILL.md` (auto-seeded from [examples/brain/skills/wechat-auto-reply/SKILL.md](examples/brain/skills/wechat-auto-reply/SKILL.md) on first boot).
3. **Optional Custom Sticker Pack**: Drop `expr-01-happy.jpg` .. `expr-06-cta.jpg` into `assets/expressions/` (see [assets/expressions/README.md](assets/expressions/README.md)). Without custom art, the Rust compositor renders crisp minimalist cream cards automatically.

### 5. Zero-WeChat-Restart Hot Upgrade (For Developers)

After modifying Rust code or `static/index.html`, hot-upgrade **only** `yuzu-agent` without restarting Docker or logging out WeChat:

```powershell
# Windows (PowerShell)
.\scripts\hot_upgrade_rust.ps1
```

```bash
# macOS / Linux
chmod +x scripts/hot_upgrade_rust.sh
./scripts/hot_upgrade_rust.sh
```

---

## Project Structure

```text
mochi-agent-os/
├── docker/
│   ├── Dockerfile              # Multi-stage: rust:1-bookworm + linuxserver/weixin + tesseract + s6-overlay
│   ├── init-mochi-sandbox      # s6-overlay oneshot bootstrap & skill seeding
│   └── s6-mochi-run            # s6-overlay longrun service supervising /usr/local/bin/yuzu-agent
├── docker-compose.yml          # Self-contained single-container deployment (18765 UI + 18767 WeChat)
├── persona/                    # Generic Persona SSOT (persona.yaml, adapters/wechat-auto.md, boundaries.md)
├── examples/                   # Seed Skill templates (wechat-auto-reply/SKILL.md)
├── assets/expressions/         # Optional drop-in directory for custom character sticker packs
├── scripts/
│   ├── hot_upgrade_rust.ps1    # Windows zero-WeChat-restart binary hot-upgrade
│   └── hot_upgrade_rust.sh     # macOS/Linux zero-WeChat-restart binary hot-upgrade
├── docs/
│   └── architecture.md         # Full 5-layer Personal Agent OS architecture guide
└── rust-agent/                 # Pure Rust Cargo Workspace (8 crates)
    ├── Cargo.toml
    ├── static/index.html       # Embedded Control Plane UI (Whitelist, Models, Live Logs, Sandbox)
    └── crates/
        ├── yuzu-core/          # Config, CaMeL Typestate Zones, ChannelDriver, ContextCompiler, Routing
        ├── yuzu-models/        # ArcSwap lock-free hot-swap, SecretString, agy PTY & vision, HTTP adapters
        ├── yuzu-memory/        # Markdown SSOT (data/brain/) + SQLite WAL/FTS5 + trace logs
        ├── yuzu-skills/        # 3-stage Progressive Disclosure SKILL.md registry
        ├── yuzu-sandbox/       # env_clear + Linux Landlock isolated executor
        ├── yuzu-channel-wechat/# x11rb capture, BFS bubble masking, dHash dedup, Tesseract OCR, meme engine
        ├── yuzu-control-plane/ # Axum 18765 HTTP API + SSE/log endpoints + sandbox tester
        └── yuzu-daemon/        # Main entry (`yuzu-agent`): Gateway, Lane queues, Heartbeat scheduler
```

---

## Troubleshooting & FAQ

### WeChat Image / Sticker Upload Shows a Red `!` (Windows + Docker Desktop + Clash TUN)

If text messages send fine but images/stickers fail with a red `!` inside Docker on Windows:
1. **Cause**: Docker Desktop's `vpnKitTransparentProxy` forwards container HTTP port 80 (`POST /mmtls/...` Tencent CDN upload) through Windows System Proxy (`127.0.0.1:7897`), which can return `502 Bad Gateway` when Clash TUN is already active.
2. **Fix**:
   - Keep Clash **TUN Mode ON**, and turn **OFF** the redundant Windows **System Proxy** toggle (or bypass Tencent CDN domains `+.tc.qq.com`, `+.qq.com` in your proxy rules).
   - For `agy` / Gemini API traffic inside the container, set `LLM_PROXY_URL=http://host.docker.internal:7897` in `.env` or the Control Plane UI — this routes **only** LLM API calls through your proxy while keeping WeChat traffic 100% direct.

### Running Unit Tests Locally

```bash
cd rust-agent
cargo test --workspace
```

---

## Disclaimer

This project is intended for personal learning, local sandbox automation, and Personal Agent OS architecture research. Please comply with the Terms of Service of any third-party messaging platform you connect, respect privacy, and keep strict whitelist & AI disclosure headers enabled.

## License

Released under the [MIT License](LICENSE).
