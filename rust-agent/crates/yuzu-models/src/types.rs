use async_trait::async_trait;
use chrono::Local;
use serde::{Deserialize, Serialize};
use yuzu_core::{ModelProfile, RouteTier};

pub fn now_str() -> String {
    Local::now().format("%Y-%m-%d %H:%M:%S").to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelCapabilities {
    pub supports_vision: bool,
    pub supports_json_mode: bool,
    pub supports_tool_calls: bool,
    pub requires_proxy: bool,
    pub auth_mode: String,
    pub display_name: String,
    pub badge: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelHealth {
    pub provider_id: String,
    pub status: String, // READY | NEED_LOGIN | UNCONFIGURED | ERROR
    pub ok: bool,
    pub message: String,
    pub latency_ms: u64,
    pub model_name: String,
    pub checked_at: String,
}

#[derive(Debug, Clone)]
pub struct ModelRequest {
    pub system_prompt: String,
    pub user_prompt: String,
    pub tier: RouteTier,
    pub timeout_secs: f64,
    pub temperature: f64,
    pub max_tokens: u32,
    pub image_paths: Vec<String>,
    /// Existing local image paths referenced in the conversation's recent history window.
    pub history_image_paths: Vec<String>,
    pub attachment_paths: Vec<String>,
    /// When true (e.g. Expert Advisor mode), enables tool-assisted research/web lookup in `agy`.
    pub enable_tools: bool,
}

#[derive(Debug, Clone)]
pub struct ModelResponse {
    pub text: String,
    pub provider_id: String,
    pub model_name: String,
    pub effort: String,
    pub latency_ms: u64,
}

#[async_trait]
pub trait ModelAdapter: Send + Sync {
    fn provider_id(&self) -> &'static str;
    fn capabilities(&self) -> ModelCapabilities;

    fn resolve_model_name(&self, profile: &ModelProfile, tier: RouteTier) -> String {
        match tier {
            RouteTier::Low | RouteTier::Medium => {
                if !profile.fast_model.trim().is_empty() {
                    profile.fast_model.trim().to_string()
                } else {
                    profile.smart_model.trim().to_string()
                }
            }
            RouteTier::High | RouteTier::XHigh => {
                if !profile.smart_model.trim().is_empty() {
                    profile.smart_model.trim().to_string()
                } else {
                    profile.fast_model.trim().to_string()
                }
            }
        }
    }

    fn resolve_effort(&self, tier: RouteTier) -> &'static str {
        tier.effort_str()
    }

    async fn health_check(&self, profile: &ModelProfile, run_ping: bool) -> ModelHealth;
    async fn generate(
        &self,
        profile: &ModelProfile,
        req: &ModelRequest,
    ) -> anyhow::Result<ModelResponse>;
}
