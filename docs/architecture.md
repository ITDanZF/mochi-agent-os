# Mochi Personal Agent OS — Architecture Overview

## 1. Design Philosophy: Personal Agent OS vs Single-App Bot

Instead of hardcoding automation logic inside a monolithic WeChat script, **Mochi Agent OS** separates the **Operating System Kernel** from **Channel Drivers**:

| Layer | Crate(s) | Responsibility |
| :--- | :--- | :--- |
| **L1 · Core Contracts & Security** | `yuzu-core` | `ChannelDriver` trait (`CanonicalEvent` / `ActionIntent`), CaMeL Typestate Trust Zones (`OwnerZone` / `UntrustedZone`), `ContextCompiler`, 4-Tier Hybrid Router, Persona SSOT & Quality Gate |
| **L2 · Model Runtime** | `yuzu-models` | Lock-free hot-swapping (`ArcSwap`), `SecretString` memory protection, headless `agy` PTY auth & native multimodal vision, DeepSeek / Gemini / OpenAI / Anthropic HTTP adapters |
| **L3 · Memory & Skills** | `yuzu-memory`, `yuzu-skills` | Transparent Markdown SSOT (`SOUL.md`, `USER.md`, `MEMORY.md`, `daily/`, `contacts/`) + SQLite WAL/FTS5 + live trace events; 3-stage Progressive Disclosure `SKILL.md` registry |
| **L4 · Execution Sandbox** | `yuzu-sandbox` | `env_clear()` + Linux Landlock isolated command runner accessible strictly from `OwnerZone` |
| **L5 · Channel Drivers & Control Plane** | `yuzu-channel-wechat`, `yuzu-control-plane`, `yuzu-daemon` | Pluggable UI/API drivers, embedded Axum Web Console (`18765`), per-thread async `mpsc` Lane queues, and proactive `Heartbeat` scheduler |

## 2. WeChat Vision & Anti-Hallucination Pipeline (`yuzu-channel-wechat`)

1. **Fast Local FrameDiff & 2× Dark-Mode OCR (`inbox.rs`, `ocr.rs`)**: Grid-based luminance differencing (`>= 3` cells shifting `>= 18` luminance) triggers OCR within 1–2s while staying 0-CPU idle otherwise. Before Tesseract, dark-mode crops are upscaled `2×` with `CatmullRom` resampling and inverted to crisp black-on-white, then coordinates are rescaled back to exact `1×` screen coordinates.
2. **OwnerZone 3rd-Person Panoramic Sidebar Snapshot & Cross-Session Dispatch (`wechat.rs`, `context.rs`, `main.rs`)**:
   - A single OCR pass over the left sidebar text column maps visible chats, previews, unread flags, and direct click coordinates.
   - In `OwnerZone` ONLY, this panoramic snapshot + whitelist + cross-thread SQLite summary is injected as `[第三视角全局状态视图]`.
   - Owner directives can emit structured `cross_actions` to whitelist, click directly into another group/contact (with strict header OCR verification), pass outbound quality gating, send messages/stickers, and report back to the Owner.
3. **Pre-OCR 4-Connected BFS Bubble Masking (`mask_non_text_bubbles`)**:
   - Separates genuine dark-mode text bubbles (`#303030` left / `#34D08C` right) from stickers, animated emojis, and photos.
   - Paints non-text media solid canvas color before running Tesseract C++ OCR so stickers **never** produce OCR gibberish.
   - Simultaneously records each masked media region's bounding box, side (`left`/`right`), and 64-bit perceptual `dHash`.
3. **Unified Top-to-Bottom Timeline & Animation-Tolerant Dedup**:
   - Merges OCR text bubbles and media objects by vertical `y` coordinate.
   - Crops incoming left-side stickers into `data/inbound_media/wx_media_<dhash>.png` and deduplicates animated GIF frame jitter using `dhash_hamming(old, new) <= 10`.
   - Enforces the **bottom-of-thread invariant**: only messages strictly below the last right-side reply can trigger new replies, preventing scroll-up OCR jitter duplicates.
4. **Quarantined Multimodal Vision (`agy.rs`)**:
   - Passes `--mode auto --add-dir <data/inbound_media>` to `agy` (never exposing workspace secrets or memory files) and routes casual stickers to `T2-medium` (`gemini-helium-medium`) for fast, cost-effective visual reactions.
5. **Single-Writer Atomic Send (`UiActor`)**:
   - Whitelist check → switch conversation if needed → strict OCR header match → multi-bubble paste + optional `<40ms` native Rust PNG sticker attachment → FrameDiffer reset.
