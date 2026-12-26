//! Compile-time CaMeL Capability Isolation using Rust's Typestate pattern.
//!
//! - `OwnerZone` (Zone 0): Authenticated owner channels (e.g. 文件传输助手).
//!   Can execute `SafeTool` AND `PrivilegedTool` (with risk-level HITL guards).
//! - `UntrustedZone` (Zone 1): All group chats, friends, external links, and OCR text.
//!   By Rust's type system, functions accepting `&TrustContext<UntrustedZone>` CANNOT
//!   receive or invoke `PrivilegedTool`, making privilege escalation via prompt injection
//!   a compile-time impossibility.

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::marker::PhantomData;

/// Zero-sized type marker for Owner Privileged Domain (P-LLM / Zone 0).
#[derive(Debug, Clone, Copy)]
pub struct OwnerZone;

/// Zero-sized type marker for Quarantined Untrusted Domain (Q-LLM / Zone 1).
#[derive(Debug, Clone, Copy)]
pub struct UntrustedZone;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TrustZoneKind {
    OwnerZone,
    UntrustedZone,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActionRisk {
    /// Read-only or replies confined to the originating chat.
    Safe,
    /// Writes confined to sandbox workspace or daily notes.
    WorkspaceWrite,
    /// Irreversible / cross-chat / destructive actions requiring owner confirmation.
    ConfirmRequired,
}

/// Explicitly taints untrusted external text (group chats, OCR, web content)
/// so control flow always wraps it as inert data rather than privileged instructions.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UntrustedData {
    pub provenance: String,
    pub content: String,
}

impl UntrustedData {
    pub fn new(provenance: impl Into<String>, content: impl Into<String>) -> Self {
        Self {
            provenance: provenance.into(),
            content: content.into(),
        }
    }

    /// Formats tainted external text inside explicit data-only delimiters.
    pub fn render_quarantined(&self) -> String {
        format!(
            "<untrusted_data source=\"{}\">\n{}\n</untrusted_data>",
            self.provenance.replace('"', ""),
            self.content
        )
    }
}

#[derive(Debug, Clone)]
pub struct TrustContext<Z> {
    pub trace_id: String,
    pub channel: String,
    pub session_id: String,
    pub actor: String,
    _zone: PhantomData<Z>,
}

impl TrustContext<OwnerZone> {
    pub fn owner(
        trace_id: impl Into<String>,
        channel: impl Into<String>,
        session_id: impl Into<String>,
        actor: impl Into<String>,
    ) -> Self {
        Self {
            trace_id: trace_id.into(),
            channel: channel.into(),
            session_id: session_id.into(),
            actor: actor.into(),
            _zone: PhantomData,
        }
    }
}

impl TrustContext<UntrustedZone> {
    pub fn untrusted(
        trace_id: impl Into<String>,
        channel: impl Into<String>,
        session_id: impl Into<String>,
        actor: impl Into<String>,
    ) -> Self {
        Self {
            trace_id: trace_id.into(),
            channel: channel.into(),
            session_id: session_id.into(),
            actor: actor.into(),
            _zone: PhantomData,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolExecutionOutput {
    pub tool_name: String,
    pub ok: bool,
    pub summary: String,
    pub offloaded_path: Option<String>,
    pub risk: ActionRisk,
}

/// Safe tools callable inside BOTH Zone 0 and Zone 1 (strictly no shell/fs/secrets/cross-chat).
#[async_trait]
pub trait SafeTool: Send + Sync {
    fn name(&self) -> &str;
    fn description(&self) -> &str;
    async fn execute_safe(&self, args: Value) -> anyhow::Result<ToolExecutionOutput>;
}

/// Privileged tools callable ONLY with a `&TrustContext<OwnerZone>` proof token.
#[async_trait]
pub trait PrivilegedTool: Send + Sync {
    fn name(&self) -> &str;
    fn description(&self) -> &str;
    fn risk_level(&self) -> ActionRisk;
    async fn execute_privileged(
        &self,
        _ctx: &TrustContext<OwnerZone>,
        args: Value,
    ) -> anyhow::Result<ToolExecutionOutput>;
}

pub fn classify_trust_zone(
    target_name: &str,
    chat_type: &str,
    owner_channels: &[String],
) -> TrustZoneKind {
    if chat_type == "user" && owner_channels.iter().any(|c| c.trim() == target_name.trim()) {
        TrustZoneKind::OwnerZone
    } else {
        TrustZoneKind::UntrustedZone
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn owner_channel_is_zone0_and_group_is_zone1() {
        let owners = vec!["文件传输助手".to_string()];
        assert_eq!(
            classify_trust_zone("文件传输助手", "user", &owners),
            TrustZoneKind::OwnerZone
        );
        assert_eq!(
            classify_trust_zone("示例群聊", "group", &owners),
            TrustZoneKind::UntrustedZone
        );
        // Even if a group spoofed its name to "文件传输助手", chat_type=="group" stays Untrusted!
        assert_eq!(
            classify_trust_zone("文件传输助手", "group", &owners),
            TrustZoneKind::UntrustedZone
        );
    }
}
