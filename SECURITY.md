# Security Policy

## Threat Model & Built-In Defenses

Mochi Agent OS is designed around the **CaMeL (Capabilities & Trust Zones)** principle:

1. **Compile-Time Trust Zone Separation**:
   - `OwnerZone` (e.g., `文件传输助手`) and `UntrustedZone` (external contacts and group chats) are enforced in Rust's type system (`TrustContext<OwnerZone>` vs `TrustContext<UntrustedZone>`).
   - Untrusted handlers cannot obtain a handle to `SandboxExecutor`, `USER.md`, `MEMORY.md`, or host secrets.
2. **Prompt Injection Isolation**:
   - External messages are delimited in `<untrusted_data>` tags and filtered by a deterministic post-generation leak guard before sending.
   - Multimodal vision (`--add-dir`) is strictly scoped to the quarantined `data/inbound_media/` directory.
3. **Secret Hygiene**:
   - API keys are wrapped in `secrecy::SecretString` and masked in all API responses and logs.
   - `.env`, `data/`, and `logs/` are gitignored; OAuth tokens live exclusively in local Docker named volumes and are never baked into container images.
4. **Linux Landlock Sandbox**:
   - Privileged `/exec` commands run with `env_clear()`, timeout cutoffs, and Linux Landlock filesystem restrictions.

## Reporting a Vulnerability

If you discover a security issue (such as prompt-injection escape, credential leakage, or sandbox bypass), please **do not** open a public issue with exploit details. Report it privately via GitHub Security Advisories on this repository.
