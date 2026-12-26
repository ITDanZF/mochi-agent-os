# Contributing to Mochi Agent OS

Thank you for your interest in contributing to **Mochi Agent OS**!

## Development Workflow

1. Fork the repository and create a feature branch (`feat/...` or `fix/...`).
2. Run all Rust workspace checks before submitting a PR:
   ```bash
   cd rust-agent
   cargo test --workspace
   cargo clippy --workspace --all-targets
   ```
3. To test inside a running Docker sandbox without restarting WeChat:
   - Windows: `.\scripts\hot_upgrade_rust.ps1`
   - macOS / Linux: `./scripts/hot_upgrade_rust.sh`

## Adding a New Channel Driver

To connect another platform (e.g., Feishu, Telegram, Slack, Email, Browser):
1. Create a new crate under `rust-agent/crates/yuzu-channel-<name>/`.
2. Implement the `ChannelDriver` trait from `yuzu-core/src/channel.rs` (`poll_events` emitting `CanonicalEvent`, `execute` handling `ActionIntent`).
3. Register the driver in `yuzu-daemon/src/main.rs` — it automatically inherits CaMeL trust zones, Skills, SQLite/Markdown memory, hybrid model routing, and live trace logging.

## Guidelines

- Keep personal names, private chat logs, API keys, and proprietary IP assets out of commits.
- Prefer explicit error propagation and clear trace logs over silent fallbacks.
- Include unit tests for any new routing, masking, deduplication, or driver logic.
