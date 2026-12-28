//! Platform-agnostic Personal Agent OS driver contracts.
//! Every external application (WeChat, Feishu, WeChat MP, Douyin, Email, Browser)
//! plugs into the kernel exclusively through `ChannelDriver` using `CanonicalEvent`
//! and `ActionIntent`.

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

pub type ChannelId = String;
pub type EntityId = String;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThreadKind {
    Direct,
    Group,
    Feed,
    System,
}

impl ThreadKind {
    pub fn as_chat_type(&self) -> &'static str {
        match self {
            ThreadKind::Group => "group",
            ThreadKind::Direct | ThreadKind::Feed | ThreadKind::System => "user",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DriverStatus {
    Ready,
    LoginRequired,
    NotRunning,
    Error,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DriverHealth {
    pub channel_id: ChannelId,
    pub status: DriverStatus,
    pub active_thread: String,
    pub detail: String,
    pub checked_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChannelCapabilities {
    pub supports_multi_bubble: bool,
    pub supports_mentions: bool,
    pub supports_images: bool,
    pub supports_voice_transcribe: bool,
    #[serde(default)]
    pub supports_voice_send: bool,
    pub supports_moments_or_feed: bool,
    pub supports_friend_requests: bool,
    pub max_single_message_chars: usize,
    pub requires_human_pacing: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ContentBlock {
    Text { text: String },
    Image { local_path: PathBuf, caption: Option<String> },
    File {
        local_path: PathBuf,
        file_name: String,
        ext: String,
        #[serde(default)]
        excerpt: String,
    },
    AudioTranscript { text: String },
    Link { title: String, url: String },
    SystemNotice { text: String },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CanonicalEvent {
    pub event_id: String,
    pub channel_id: ChannelId,
    pub account_id: String,
    pub thread_id: String,
    pub thread_title: String,
    pub thread_kind: ThreadKind,
    pub sender_handle: String,
    pub sender_name: String,
    pub is_self: bool,
    pub blocks: Vec<ContentBlock>,
    #[serde(default)]
    pub turn_anchor: String,
    pub occurred_at: String,
}

impl CanonicalEvent {
    pub fn combined_text(&self) -> String {
        let mut parts = Vec::new();
        for b in &self.blocks {
            match b {
                ContentBlock::Text { text } if !text.trim().is_empty() => parts.push(text.trim().to_string()),
                ContentBlock::AudioTranscript { text } if !text.trim().is_empty() => {
                    parts.push(format!("[语音转文字] {}", text.trim()))
                }
                ContentBlock::Link { title, url } => parts.push(format!("[链接] {title} ({url})")),
                ContentBlock::Image { caption: Some(c), .. } if !c.trim().is_empty() => {
                    parts.push(format!("[图片] {}", c.trim()))
                }
                ContentBlock::Image { .. } => parts.push("[图片]".to_string()),
                ContentBlock::File { file_name, ext, excerpt, .. } => {
                    if excerpt.trim().is_empty() {
                        parts.push(format!("[文件: {file_name} (.{ext})]"))
                    } else {
                        parts.push(format!("[文件: {file_name} (.{ext})]\n{}", excerpt.trim()))
                    }
                }
                ContentBlock::SystemNotice { text } if !text.trim().is_empty() => {
                    parts.push(format!("[系统] {}", text.trim()))
                }
                _ => {}
            }
        }
        parts.join("\n")
    }

    pub fn image_paths(&self) -> Vec<String> {
        self.blocks
            .iter()
            .filter_map(|b| match b {
                ContentBlock::Image { local_path, .. } => Some(local_path.display().to_string()),
                _ => None,
            })
            .collect()
    }

    pub fn file_paths(&self) -> Vec<String> {
        self.blocks
            .iter()
            .filter_map(|b| match b {
                ContentBlock::File { local_path, .. } => Some(local_path.display().to_string()),
                _ => None,
            })
            .collect()
    }

    pub fn has_voice_input(&self) -> bool {
        self.blocks
            .iter()
            .any(|b| matches!(b, ContentBlock::AudioTranscript { .. }))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum ActionIntent {
    SendReply {
        thread_id: String,
        thread_title: String,
        segments: Vec<String>,
        mentions: Vec<String>,
        attachments: Vec<PathBuf>,
        ai_tag: Option<String>,
        #[serde(default)]
        voice_wav_path: Option<PathBuf>,
        #[serde(default)]
        voice_duration_secs: Option<f32>,
    },
    SendAlert {
        severity: String,
        title: String,
        body: String,
        attachment: Option<PathBuf>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ActionReceipt {
    pub ok: bool,
    pub channel_id: ChannelId,
    pub thread_id: String,
    pub sent_count: usize,
    pub detail: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VisibleThreadSummary {
    pub title: String,
    pub preview: String,
    pub has_unread: bool,
}

/// Standard driver contract implemented by every external application adapter.
#[async_trait]
pub trait ChannelDriver: Send + Sync {
    fn channel_id(&self) -> &str;
    fn capabilities(&self) -> ChannelCapabilities;
    async fn health(&self) -> DriverHealth;
    fn sync_whitelist(&self, allowed_threads: Vec<String>);
    async fn visible_threads(&self) -> Vec<VisibleThreadSummary> {
        Vec::new()
    }
    /// Actively navigates to `target` (clicking sidebar or searching if off-screen), reads its
    /// current screen, and returns any trailing unreplied incoming messages (even without a red dot).
    async fn inspect_thread(&self, _target: &str) -> anyhow::Result<Vec<CanonicalEvent>> {
        Ok(Vec::new())
    }
    /// Adaptively resizes and repositions the channel window to the optimal OCR geometry for the
    /// current display viewport (no-op for headless/API channels).
    async fn fit_window(&self) -> anyhow::Result<String> {
        Ok("当前驱动不支持窗口自适应调整".into())
    }
    async fn poll_events(&self) -> anyhow::Result<Vec<CanonicalEvent>>;
    async fn execute(&self, intent: ActionIntent) -> anyhow::Result<ActionReceipt>;
}
