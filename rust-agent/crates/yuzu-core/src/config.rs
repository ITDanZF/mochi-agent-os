use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::RwLock;

pub const PROVIDER_ORDER: [&str; 6] = ["agy", "deepseek", "gemini", "openai", "anthropic", "rule"];

pub fn mask_secret(raw: &str) -> String {
    let s = raw.trim();
    if s.is_empty() {
        return String::new();
    }
    let chars: Vec<char> = s.chars().collect();
    if chars.len() <= 8 {
        return "*".repeat(chars.len());
    }
    let head: String = chars[..4].iter().collect();
    let tail: String = chars[chars.len() - 4..].iter().collect();
    format!("{head}****{tail}")
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelProfile {
    pub provider_id: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub api_key: String,
    #[serde(default)]
    pub base_url: String,
    #[serde(default)]
    pub agy_path: String,
    #[serde(default)]
    pub fast_model: String,
    #[serde(default)]
    pub smart_model: String,
    #[serde(default = "default_fast_timeout")]
    pub fast_timeout: f64,
    #[serde(default = "default_smart_timeout")]
    pub smart_timeout: f64,
    #[serde(default)]
    pub proxy_url: String,
    #[serde(default = "default_ai_tag")]
    pub ai_tag: String,
    #[serde(default = "default_temperature")]
    pub temperature: f64,
    #[serde(default = "default_max_tokens")]
    pub max_tokens: u32,
}

impl ModelProfile {
    pub fn to_public_json(&self) -> serde_json::Value {
        serde_json::json!({
            "provider_id": self.provider_id,
            "enabled": self.enabled,
            "has_api_key": !self.api_key.trim().is_empty(),
            "api_key_masked": mask_secret(&self.api_key),
            "base_url": self.base_url,
            "agy_path": self.agy_path,
            "fast_model": self.fast_model,
            "smart_model": self.smart_model,
            "fast_timeout": self.fast_timeout,
            "smart_timeout": self.smart_timeout,
            "proxy_url": self.proxy_url,
            "ai_tag": self.ai_tag,
            "temperature": self.temperature,
            "max_tokens": self.max_tokens,
        })
    }
}

pub fn default_profile_for(provider_id: &str) -> ModelProfile {
    match provider_id {
        "agy" => ModelProfile {
            provider_id: "agy".into(),
            enabled: true,
            api_key: String::new(),
            base_url: String::new(),
            agy_path: String::new(),
            fast_model: "gemini-helium-low".into(),
            smart_model: "gemini-4-neon-medium".into(),
            fast_timeout: 24.0,
            smart_timeout: 48.0,
            proxy_url: String::new(),
            ai_tag: "【Mochi Agent】".into(),
            temperature: 0.75,
            max_tokens: 420,
        },
        "deepseek" => ModelProfile {
            provider_id: "deepseek".into(),
            enabled: true,
            api_key: String::new(),
            base_url: "https://api.deepseek.com/v1".into(),
            agy_path: String::new(),
            fast_model: "deepseek-chat".into(),
            smart_model: "deepseek-chat".into(),
            fast_timeout: 12.0,
            smart_timeout: 28.0,
            proxy_url: String::new(),
            ai_tag: "【DeepSeek - Mochi】".into(),
            temperature: 0.75,
            max_tokens: 420,
        },
        "gemini" => ModelProfile {
            provider_id: "gemini".into(),
            enabled: true,
            api_key: String::new(),
            base_url: "https://generativelanguage.googleapis.com/v1beta".into(),
            agy_path: String::new(),
            fast_model: "gemini-2.5-flash".into(),
            smart_model: "gemini-2.5-pro".into(),
            fast_timeout: 12.0,
            smart_timeout: 28.0,
            proxy_url: String::new(),
            ai_tag: "【Gemini - Mochi】".into(),
            temperature: 0.75,
            max_tokens: 420,
        },
        "openai" => ModelProfile {
            provider_id: "openai".into(),
            enabled: true,
            api_key: String::new(),
            base_url: "https://api.openai.com/v1".into(),
            agy_path: String::new(),
            fast_model: "gpt-4o-mini".into(),
            smart_model: "gpt-4o".into(),
            fast_timeout: 12.0,
            smart_timeout: 28.0,
            proxy_url: String::new(),
            ai_tag: "【OpenAI - Mochi】".into(),
            temperature: 0.75,
            max_tokens: 420,
        },
        "anthropic" => ModelProfile {
            provider_id: "anthropic".into(),
            enabled: true,
            api_key: String::new(),
            base_url: "https://api.anthropic.com".into(),
            agy_path: String::new(),
            fast_model: "claude-3-5-haiku-latest".into(),
            smart_model: "claude-3-5-sonnet-latest".into(),
            fast_timeout: 12.0,
            smart_timeout: 28.0,
            proxy_url: String::new(),
            ai_tag: "【Claude - Mochi】".into(),
            temperature: 0.75,
            max_tokens: 420,
        },
        _ => ModelProfile {
            provider_id: "rule".into(),
            enabled: true,
            api_key: String::new(),
            base_url: String::new(),
            agy_path: String::new(),
            fast_model: "mochi-offline-rule".into(),
            smart_model: "mochi-offline-rule".into(),
            fast_timeout: 4.0,
            smart_timeout: 8.0,
            proxy_url: String::new(),
            ai_tag: "【Mochi 离线兜底】".into(),
            temperature: 0.75,
            max_tokens: 420,
        },
    }
}

pub fn default_profiles() -> BTreeMap<String, ModelProfile> {
    let mut map = BTreeMap::new();
    for pid in PROVIDER_ORDER {
        map.insert(pid.to_string(), default_profile_for(pid));
    }
    map
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LlmConfig {
    #[serde(default = "default_active_provider")]
    pub provider: String,
    #[serde(default = "default_active_provider")]
    pub active_provider: String,
    #[serde(default = "default_true")]
    pub auto_sync_ai_tag: bool,
    #[serde(default = "default_true")]
    pub enable_tiered_routing: bool,
    #[serde(default = "default_temperature")]
    pub temperature: f64,
    #[serde(default = "default_max_tokens")]
    pub max_tokens: u32,
    #[serde(default = "default_profiles")]
    pub profiles: BTreeMap<String, ModelProfile>,
}

impl Default for LlmConfig {
    fn default() -> Self {
        Self {
            provider: "agy".into(),
            active_provider: "agy".into(),
            auto_sync_ai_tag: true,
            enable_tiered_routing: true,
            temperature: 0.75,
            max_tokens: 420,
            profiles: default_profiles(),
        }
    }
}

impl LlmConfig {
    pub fn ensure_all_profiles(&mut self) {
        for pid in PROVIDER_ORDER {
            self.profiles
                .entry(pid.to_string())
                .or_insert_with(|| default_profile_for(pid));
        }
        if self.active_provider.trim().is_empty() || self.active_provider == "auto" {
            if !self.provider.trim().is_empty() && self.provider != "auto" {
                self.active_provider = self.provider.clone();
            } else {
                self.active_provider = "agy".into();
            }
        }
        if !self.profiles.contains_key(&self.active_provider) {
            self.active_provider = "rule".into();
        }
        self.provider = self.active_provider.clone();
    }

    pub fn active_profile(&self) -> ModelProfile {
        self.profiles
            .get(&self.active_provider)
            .cloned()
            .unwrap_or_else(|| default_profile_for(&self.active_provider))
    }

    pub fn profile_for(&self, provider_id: &str) -> ModelProfile {
        self.profiles
            .get(provider_id)
            .cloned()
            .unwrap_or_else(|| default_profile_for(provider_id))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UiGeometryConfig {
    #[serde(default = "default_nav_rail_width")]
    pub nav_rail_width_px: u32,
    #[serde(default = "default_sidebar_right")]
    pub sidebar_right_px: u32,
    #[serde(default = "default_header_top")]
    pub header_top_px: u32,
    #[serde(default = "default_header_bottom")]
    pub header_bottom_px: u32,
    #[serde(default = "default_input_height")]
    pub input_height_px: u32,
    #[serde(default = "default_session_row_height")]
    pub session_row_height_px: u32,
}

impl Default for UiGeometryConfig {
    fn default() -> Self {
        Self {
            nav_rail_width_px: default_nav_rail_width(),
            sidebar_right_px: default_sidebar_right(),
            header_top_px: default_header_top(),
            header_bottom_px: default_header_bottom(),
            input_height_px: default_input_height(),
            session_row_height_px: default_session_row_height(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MonitorTarget {
    pub name: String,
    #[serde(default = "default_channel_id")]
    pub channel_id: String,
    #[serde(default = "default_chat_type")]
    pub chat_type: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_reply_mode")]
    pub reply_mode: String,
    #[serde(default = "default_trigger_mode")]
    pub trigger_mode: String,
    #[serde(default = "default_triggers")]
    pub triggers: Vec<String>,
    #[serde(default = "default_important_keywords")]
    pub important_keywords: Vec<String>,
    #[serde(default = "default_cooldown")]
    pub cooldown_seconds: u64,
    #[serde(default)]
    pub custom_note: String,
    #[serde(default)]
    pub skill_name: String,
    /// Per-target model cost/quality policy: "balanced" (Helium+Neon), "economy" (Helium only), "flagship" (Neon floor)
    #[serde(default = "default_model_policy")]
    pub model_policy: String,
    #[serde(default = "default_ai_tag")]
    pub ai_tag: String,
    #[serde(default = "default_true")]
    pub multi_bubble: bool,
    #[serde(default = "default_true")]
    pub enable_mentions: bool,
    #[serde(default = "default_true")]
    pub enable_memes: bool,
    #[serde(default = "default_true")]
    pub enable_scroll_catchup: bool,
    #[serde(default)]
    pub introduced: bool,
    #[serde(default)]
    pub auto_expert_on_serious: Option<bool>,
    #[serde(default)]
    pub allow_voice_reply: Option<bool>,
}

impl MonitorTarget {
    pub fn allows_auto_expert(&self) -> bool {
        self.auto_expert_on_serious
            .unwrap_or_else(|| self.chat_type != "group")
    }

    pub fn allows_voice_reply(&self) -> bool {
        self.allow_voice_reply
            .unwrap_or_else(|| self.chat_type != "group")
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VoiceConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_voice_provider")]
    pub provider: String,
    #[serde(default = "default_edge_voice")]
    pub default_voice: String,
    #[serde(default = "default_voice_max_chars")]
    pub max_voice_chars: usize,
    #[serde(default = "default_voice_summary_chars")]
    pub long_summary_chars: usize,
    #[serde(default = "default_voice_timeout")]
    pub timeout_secs: u64,
}

impl Default for VoiceConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            provider: default_voice_provider(),
            default_voice: default_edge_voice(),
            max_voice_chars: default_voice_max_chars(),
            long_summary_chars: default_voice_summary_chars(),
            timeout_secs: default_voice_timeout(),
        }
    }
}

/// Configuration for the general-purpose Container OS MCP Server (`/mcp`, Streamable HTTP).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct McpConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Container runtime mode: `"hybrid"` | `"desktop-mcp"` | `"wechat"`.
    #[serde(default = "default_mcp_mode")]
    pub mode: String,
    /// Freefall-inspired autonomy mode: `"drive"` | `"background"` | `"guide"` | `"dry_run"`.
    #[serde(default = "default_mcp_exec_mode")]
    pub execution_mode: String,
    /// Bearer token required on `/mcp` requests (auto-generated on first boot if empty).
    #[serde(default)]
    pub auth_token: String,
    /// DesktopLease TTL in seconds before automatically returning control to WeChat in hybrid mode.
    #[serde(default = "default_mcp_lease_ttl")]
    pub lease_ttl_secs: u64,
    /// Pause MCP GUI execution automatically if human moves the mouse (>24px) in Selkies desktop.
    #[serde(default = "default_true")]
    pub human_takeover_pause: bool,
    /// Mask blacklisted privacy windows (default WeChat) in screenshots and block clicks inside them.
    #[serde(default = "default_true")]
    pub privacy_mask_enabled: bool,
    #[serde(default = "default_privacy_masked_apps")]
    pub privacy_masked_apps: Vec<String>,
    /// Shell sandbox level: `"strict_landlock"` (default) | `"container_bash"`.
    #[serde(default = "default_mcp_shell_policy")]
    pub shell_policy: String,
    /// Require human confirmation in console for high-risk actions.
    #[serde(default = "default_true")]
    pub confirm_high_risk: bool,
    /// Default max screenshot long edge in pixels (`1280` prevents silent API downscale drift).
    #[serde(default = "default_mcp_max_edge")]
    pub default_max_edge: u32,
    /// Default screenshot encoding: `"jpeg"` or `"png"`.
    #[serde(default = "default_mcp_image_format")]
    pub default_image_format: String,
}

impl Default for McpConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            mode: default_mcp_mode(),
            execution_mode: default_mcp_exec_mode(),
            auth_token: String::new(),
            lease_ttl_secs: default_mcp_lease_ttl(),
            human_takeover_pause: true,
            privacy_mask_enabled: true,
            privacy_masked_apps: default_privacy_masked_apps(),
            shell_policy: default_mcp_shell_policy(),
            confirm_high_risk: true,
            default_max_edge: default_mcp_max_edge(),
            default_image_format: default_mcp_image_format(),
        }
    }
}

impl McpConfig {
    pub fn ensure_auth_token(&mut self) {
        if self.auth_token.trim().is_empty() {
            let raw = uuid::Uuid::new_v4().simple().to_string();
            self.auth_token = format!("mochi_mcp_{raw}");
        }
    }

    pub fn effective_mode(&self) -> String {
        if let Ok(env_mode) = std::env::var("MOCHI_MODE") {
            let m = env_mode.trim().to_lowercase();
            if matches!(m.as_str(), "hybrid" | "desktop-mcp" | "wechat") {
                return m;
            }
        }
        let m = self.mode.trim().to_lowercase();
        if matches!(m.as_str(), "hybrid" | "desktop-mcp" | "wechat") {
            m
        } else {
            "hybrid".into()
        }
    }

    pub fn to_public_json(&self) -> serde_json::Value {
        serde_json::json!({
            "enabled": self.enabled,
            "mode": self.effective_mode(),
            "execution_mode": self.execution_mode,
            "auth_token": self.auth_token,
            "auth_token_masked": mask_secret(&self.auth_token),
            "lease_ttl_secs": self.lease_ttl_secs,
            "human_takeover_pause": self.human_takeover_pause,
            "privacy_mask_enabled": self.privacy_mask_enabled,
            "privacy_masked_apps": self.privacy_masked_apps,
            "shell_policy": self.shell_policy,
            "confirm_high_risk": self.confirm_high_risk,
            "default_max_edge": self.default_max_edge,
            "default_image_format": self.default_image_format,
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentConfig {
    #[serde(default = "default_host")]
    pub host: String,
    #[serde(default = "default_port")]
    pub port: u16,
    #[serde(default = "default_account_profile")]
    pub account_profile: String,
    #[serde(default)]
    pub self_wechat_name: String,
    #[serde(default = "default_reply_skill")]
    pub default_reply_skill: String,
    #[serde(default = "default_true")]
    pub strict_whitelist: bool,
    #[serde(default = "default_true")]
    pub require_live_generation: bool,
    #[serde(default = "default_poll_interval")]
    pub poll_interval_seconds: f64,
    #[serde(default = "default_retry_seconds")]
    pub wechat_retry_seconds: f64,
    #[serde(default = "default_idle_seconds")]
    pub idle_before_send_seconds: f64,
    #[serde(default = "default_max_idle")]
    pub max_idle_wait_seconds: f64,
    #[serde(default = "default_global_mode")]
    pub global_mode: String,
    #[serde(default = "default_ai_tag")]
    pub default_ai_tag: String,
    #[serde(default)]
    pub persona_extra_prompt: String,
    #[serde(default = "default_owner_channels")]
    pub owner_channels: Vec<String>,
    #[serde(default = "default_heartbeat_minutes")]
    pub heartbeat_interval_minutes: u64,
    #[serde(default)]
    pub ui_geometry: UiGeometryConfig,
    #[serde(default)]
    pub llm: LlmConfig,
    #[serde(default)]
    pub voice: VoiceConfig,
    #[serde(default)]
    pub mcp: McpConfig,
    #[serde(default)]
    pub humanize: crate::humanize::HumanizeConfig,
    #[serde(default = "default_targets")]
    pub targets: Vec<MonitorTarget>,
}

impl Default for AgentConfig {
    fn default() -> Self {
        Self {
            host: default_host(),
            port: default_port(),
            account_profile: default_account_profile(),
            self_wechat_name: String::new(),
            default_reply_skill: default_reply_skill(),
            strict_whitelist: true,
            require_live_generation: true,
            poll_interval_seconds: default_poll_interval(),
            wechat_retry_seconds: default_retry_seconds(),
            idle_before_send_seconds: default_idle_seconds(),
            max_idle_wait_seconds: default_max_idle(),
            global_mode: default_global_mode(),
            default_ai_tag: default_ai_tag(),
            persona_extra_prompt: String::new(),
            owner_channels: default_owner_channels(),
            heartbeat_interval_minutes: default_heartbeat_minutes(),
            ui_geometry: UiGeometryConfig::default(),
            llm: LlmConfig::default(),
            voice: VoiceConfig::default(),
            mcp: McpConfig::default(),
            humanize: crate::humanize::HumanizeConfig::default(),
            targets: default_targets(),
        }
    }
}

pub struct ConfigStore {
    path: PathBuf,
    inner: RwLock<AgentConfig>,
}

impl ConfigStore {
    pub fn load_or_create(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref().to_path_buf();
        let mut cfg = if path.exists() {
            let raw = fs::read_to_string(&path)
                .with_context(|| format!("failed reading config {}", path.display()))?;
            serde_json::from_str::<AgentConfig>(&raw).unwrap_or_default()
        } else {
            AgentConfig::default()
        };
        cfg.llm.ensure_all_profiles();
        cfg.mcp.ensure_auth_token();
        if cfg.owner_channels.is_empty() {
            cfg.owner_channels = default_owner_channels();
        }
        let store = Self {
            path,
            inner: RwLock::new(cfg),
        };
        store.persist()?;
        Ok(store)
    }

    pub fn get(&self) -> AgentConfig {
        self.inner.read().expect("config lock poisoned").clone()
    }

    pub fn update<F>(&self, f: F) -> Result<AgentConfig>
    where
        F: FnOnce(&mut AgentConfig),
    {
        let snapshot = {
            let mut guard = self.inner.write().expect("config lock poisoned");
            f(&mut guard);
            guard.llm.ensure_all_profiles();
            guard.mcp.ensure_auth_token();
            guard.clone()
        };
        self.persist_snapshot(&snapshot)?;
        Ok(snapshot)
    }

    pub fn persist(&self) -> Result<()> {
        let snapshot = self.get();
        self.persist_snapshot(&snapshot)
    }

    fn persist_snapshot(&self, cfg: &AgentConfig) -> Result<()> {
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent)?;
        }
        let tmp = self.path.with_extension("json.tmp");
        let text = serde_json::to_string_pretty(cfg)?;
        fs::write(&tmp, text)?;
        fs::rename(&tmp, &self.path)?;
        Ok(())
    }
}

fn default_true() -> bool { true }
fn default_fast_timeout() -> f64 { 20.0 }
fn default_smart_timeout() -> f64 { 48.0 }
fn default_temperature() -> f64 { 0.75 }
fn default_max_tokens() -> u32 { 420 }
fn default_active_provider() -> String { "agy".into() }
fn default_ai_tag() -> String { "【Mochi Agent】".into() }
fn default_channel_id() -> String { "wechat".into() }
fn default_account_profile() -> String { "whitelist_strict".into() }
fn default_reply_skill() -> String { "wechat-auto-reply".into() }
fn default_model_policy() -> String { "balanced".into() }
fn default_nav_rail_width() -> u32 { 64 }
fn default_sidebar_right() -> u32 { 312 }
fn default_header_top() -> u32 { 20 }
fn default_header_bottom() -> u32 { 92 }
fn default_input_height() -> u32 { 190 }
fn default_session_row_height() -> u32 { 64 }
fn default_chat_type() -> String { "user".into() }
fn default_reply_mode() -> String { "draft".into() }
fn default_trigger_mode() -> String { "all".into() }
fn default_cooldown() -> u64 { 10 }
fn default_host() -> String { "0.0.0.0".into() }
fn default_port() -> u16 { 18765 }
fn default_poll_interval() -> f64 { 3.0 }
fn default_retry_seconds() -> f64 { 4.0 }
fn default_idle_seconds() -> f64 { 1.5 }
fn default_max_idle() -> f64 { 12.0 }
fn default_voice_provider() -> String { "edge_tts".into() }
fn default_edge_voice() -> String { "zh-CN-XiaoyiNeural".into() }
fn default_voice_max_chars() -> usize { 80 }
fn default_voice_summary_chars() -> usize { 60 }
fn default_voice_timeout() -> u64 { 10 }
fn default_mcp_mode() -> String { "hybrid".into() }
fn default_mcp_exec_mode() -> String { "drive".into() }
fn default_mcp_lease_ttl() -> u64 { 60 }
fn default_privacy_masked_apps() -> Vec<String> { vec!["wechat".into(), "weixin".into()] }
fn default_mcp_shell_policy() -> String { "strict_landlock".into() }
fn default_mcp_max_edge() -> u32 { 1280 }
fn default_mcp_image_format() -> String { "jpeg".into() }
fn default_global_mode() -> String { "draft".into() }
fn default_heartbeat_minutes() -> u64 { 15 }
fn default_owner_channels() -> Vec<String> { vec!["文件传输助手".into()] }
fn default_triggers() -> Vec<String> {
    vec!["@Mochi".into(), "Mochi".into(), "/mochi".into()]
}
fn default_important_keywords() -> Vec<String> {
    vec![
        "@Mochi".into(),
        "Mochi".into(),
        "@所有人".into(),
        "重要".into(),
        "紧急".into(),
        "集合".into(),
        "救命".into(),
        "通知".into(),
    ]
}
fn default_targets() -> Vec<MonitorTarget> {
    vec![
        MonitorTarget {
            name: "文件传输助手".into(),
            channel_id: "wechat".into(),
            chat_type: "user".into(),
            enabled: true,
            reply_mode: "auto".into(),
            trigger_mode: "keyword".into(),
            triggers: vec!["Mochi".into(), "/mochi".into(), "/ping".into()],
            important_keywords: default_important_keywords(),
            cooldown_seconds: 5,
            custom_note: "主人特权控制台通道（Zone 0）".into(),
            skill_name: String::new(),
            model_policy: "balanced".into(),
            ai_tag: default_ai_tag(),
            multi_bubble: true,
            enable_mentions: true,
            enable_memes: true,
            enable_scroll_catchup: true,
            introduced: false,
            auto_expert_on_serious: None,
            allow_voice_reply: None,
        },
        MonitorTarget {
            name: "示例群聊".into(),
            channel_id: "wechat".into(),
            chat_type: "group".into(),
            enabled: true,
            reply_mode: "draft".into(),
            trigger_mode: "all".into(),
            triggers: default_triggers(),
            important_keywords: default_important_keywords(),
            cooldown_seconds: 10,
            custom_note: "示例白名单群聊（Zone 1 隔离域，默认草稿观察模式）".into(),
            skill_name: String::new(),
            model_policy: "balanced".into(),
            ai_tag: default_ai_tag(),
            multi_bubble: true,
            enable_mentions: true,
            enable_memes: true,
            enable_scroll_catchup: true,
            introduced: false,
            auto_expert_on_serious: None,
            allow_voice_reply: None,
        },
    ]
}
