//! HTTP model adapters (DeepSeek domestic direct, Gemini API, OpenAI-compatible, Anthropic)
//! plus zero-latency offline rule fallback. All secrets wrapped with `secrecy::SecretString`.

use crate::types::{now_str, ModelAdapter, ModelCapabilities, ModelHealth, ModelRequest, ModelResponse};
use anyhow::{bail, Context, Result};
use async_trait::async_trait;
use base64::Engine;
use reqwest::Client;
use secrecy::{ExposeSecret, SecretString};
use serde_json::{json, Value};
use std::time::{Duration, Instant};
use yuzu_core::{ModelProfile, RouteTier};

fn build_http_client(profile: &ModelProfile, timeout_secs: f64, force_no_proxy_default: bool) -> Result<Client> {
    let mut builder = Client::builder()
        .timeout(Duration::from_secs_f64(timeout_secs.max(4.0)));
    let explicit_proxy = profile.proxy_url.trim();
    if !explicit_proxy.is_empty() {
        builder = builder.proxy(reqwest::Proxy::all(explicit_proxy)?);
    } else if force_no_proxy_default {
        builder = builder.no_proxy();
    } else if let Ok(env_proxy) = std::env::var("LLM_PROXY_URL") {
        let p = env_proxy.trim();
        if !p.is_empty() {
            builder = builder.proxy(reqwest::Proxy::all(p)?);
        } else {
            builder = builder.no_proxy();
        }
    } else {
        builder = builder.no_proxy();
    }
    Ok(builder.build()?)
}

fn resolve_secret(profile_key: &str, env_names: &[&str]) -> Option<SecretString> {
    let k = profile_key.trim();
    if !k.is_empty() {
        return Some(SecretString::from(k.to_string()));
    }
    for name in env_names {
        if let Ok(v) = std::env::var(name) {
            let trimmed = v.trim();
            if !trimmed.is_empty() {
                return Some(SecretString::from(trimmed.to_string()));
            }
        }
    }
    None
}

fn encode_image_base64(path: &str) -> Option<String> {
    let bytes = std::fs::read(path).ok()?;
    Some(base64::engine::general_purpose::STANDARD.encode(bytes))
}

// =========================================================================
// 1. DeepSeek Adapter (Domestic Direct, Zero VPN, Zero Gemini Exposure)
// =========================================================================
#[derive(Default)]
pub struct DeepSeekAdapter;

impl DeepSeekAdapter {
    fn resolve(&self, profile: &ModelProfile) -> (Option<SecretString>, String) {
        let key = resolve_secret(&profile.api_key, &["DEEPSEEK_API_KEY"]);
        let base = if !profile.base_url.trim().is_empty() {
            profile.base_url.trim().to_string()
        } else {
            std::env::var("DEEPSEEK_BASE_URL")
                .unwrap_or_else(|_| "https://api.deepseek.com/v1".into())
        }
        .trim_end_matches('/')
        .to_string();
        (key, base)
    }
}

#[async_trait]
impl ModelAdapter for DeepSeekAdapter {
    fn provider_id(&self) -> &'static str {
        "deepseek"
    }

    fn capabilities(&self) -> ModelCapabilities {
        ModelCapabilities {
            supports_vision: false,
            supports_json_mode: true,
            supports_tool_calls: true,
            requires_proxy: false,
            auth_mode: "api_key".into(),
            display_name: "DeepSeek（API Key 国内直连）".into(),
            badge: "分发环境 · 零 VPN · 零暴露".into(),
        }
    }

    async fn health_check(&self, profile: &ModelProfile, run_ping: bool) -> ModelHealth {
        let t0 = Instant::now();
        let (key, _) = self.resolve(profile);
        let model = self.resolve_model_name(profile, RouteTier::Low);
        if key.is_none() {
            return ModelHealth {
                provider_id: "deepseek".into(),
                status: "UNCONFIGURED".into(),
                ok: false,
                message: "尚未填写 DeepSeek API Key（请在卡片内粘贴 sk-... 后保存）".into(),
                latency_ms: 0,
                model_name: model,
                checked_at: now_str(),
            };
        }
        if !run_ping {
            return ModelHealth {
                provider_id: "deepseek".into(),
                status: "READY".into(),
                ok: true,
                message: format!("DeepSeek API Key 已就绪（国内直连 · {}）", model),
                latency_ms: t0.elapsed().as_millis() as u64,
                model_name: model,
                checked_at: now_str(),
            };
        }
        let ping = ModelRequest {
            system_prompt: r#"只返回JSON：{"pong":true}"#.into(),
            user_prompt: "ping".into(),
            tier: RouteTier::Low,
            timeout_secs: profile.fast_timeout.min(12.0),
            temperature: 0.1,
            max_tokens: 32,
            image_paths: Vec::new(),
            history_image_paths: Vec::new(),
            attachment_paths: Vec::new(),
            enable_tools: false,
        };
        match self.generate(profile, &ping).await {
            Ok(resp) => ModelHealth {
                provider_id: "deepseek".into(),
                status: "READY".into(),
                ok: true,
                message: format!("DeepSeek 直连探活成功（{}，{}ms）", resp.model_name, resp.latency_ms),
                latency_ms: resp.latency_ms,
                model_name: resp.model_name,
                checked_at: now_str(),
            },
            Err(e) => ModelHealth {
                provider_id: "deepseek".into(),
                status: "ERROR".into(),
                ok: false,
                message: format!("DeepSeek 探活失败：{e}"),
                latency_ms: t0.elapsed().as_millis() as u64,
                model_name: model,
                checked_at: now_str(),
            },
        }
    }

    async fn generate(&self, profile: &ModelProfile, req: &ModelRequest) -> Result<ModelResponse> {
        let t0 = Instant::now();
        let (key_opt, base) = self.resolve(profile);
        let key = key_opt.context("DeepSeek API Key 未配置")?;
        let model = self.resolve_model_name(profile, req.tier);
        let url = if base.ends_with("/chat/completions") {
            base
        } else {
            format!("{base}/chat/completions")
        };
        let client = build_http_client(profile, req.timeout_secs, true)?;
        let payload = json!({
            "model": model,
            "temperature": req.temperature,
            "max_tokens": req.max_tokens,
            "messages": [
                {"role": "system", "content": req.system_prompt},
                {"role": "user", "content": req.user_prompt}
            ]
        });
        let resp = client
            .post(&url)
            .bearer_auth(key.expose_secret())
            .json(&payload)
            .send()
            .await?;
        let status = resp.status();
        let body: Value = resp.json().await?;
        if !status.is_success() {
            bail!("HTTP {status}: {body}");
        }
        let text = body["choices"][0]["message"]["content"]
            .as_str()
            .unwrap_or("")
            .trim()
            .to_string();
        if text.is_empty() {
            bail!("DeepSeek 返回空内容");
        }
        Ok(ModelResponse {
            text,
            provider_id: "deepseek".into(),
            model_name: model,
            effort: req.tier.effort_str().into(),
            latency_ms: t0.elapsed().as_millis() as u64,
        })
    }
}

// =========================================================================
// 2. Gemini API Key Adapter
// =========================================================================
#[derive(Default)]
pub struct GeminiApiAdapter;

impl GeminiApiAdapter {
    fn resolve(&self, profile: &ModelProfile) -> (Option<SecretString>, String) {
        let key = resolve_secret(&profile.api_key, &["GEMINI_API_KEY", "GOOGLE_API_KEY"]);
        let base = if !profile.base_url.trim().is_empty() {
            profile.base_url.trim().to_string()
        } else {
            "https://generativelanguage.googleapis.com/v1beta".into()
        }
        .trim_end_matches('/')
        .to_string();
        (key, base)
    }
}

#[async_trait]
impl ModelAdapter for GeminiApiAdapter {
    fn provider_id(&self) -> &'static str {
        "gemini"
    }

    fn capabilities(&self) -> ModelCapabilities {
        ModelCapabilities {
            supports_vision: true,
            supports_json_mode: true,
            supports_tool_calls: true,
            requires_proxy: true,
            auth_mode: "api_key".into(),
            display_name: "Gemini（API Key 通道）".into(),
            badge: "AI Studio / GCP 独立额度".into(),
        }
    }

    async fn health_check(&self, profile: &ModelProfile, run_ping: bool) -> ModelHealth {
        let t0 = Instant::now();
        let (key, _) = self.resolve(profile);
        let model = self.resolve_model_name(profile, RouteTier::Low);
        if key.is_none() {
            return ModelHealth {
                provider_id: "gemini".into(),
                status: "UNCONFIGURED".into(),
                ok: false,
                message: "尚未配置 Gemini API Key".into(),
                latency_ms: 0,
                model_name: model,
                checked_at: now_str(),
            };
        }
        if !run_ping {
            return ModelHealth {
                provider_id: "gemini".into(),
                status: "READY".into(),
                ok: true,
                message: format!("已配置 Gemini API Key（{}）", model),
                latency_ms: t0.elapsed().as_millis() as u64,
                model_name: model,
                checked_at: now_str(),
            };
        }
        let ping = ModelRequest {
            system_prompt: r#"只返回JSON：{"pong":true}"#.into(),
            user_prompt: "ping".into(),
            tier: RouteTier::Low,
            timeout_secs: profile.fast_timeout.min(12.0),
            temperature: 0.1,
            max_tokens: 32,
            image_paths: Vec::new(),
            history_image_paths: Vec::new(),
            attachment_paths: Vec::new(),
            enable_tools: false,
        };
        match self.generate(profile, &ping).await {
            Ok(resp) => ModelHealth {
                provider_id: "gemini".into(),
                status: "READY".into(),
                ok: true,
                message: format!("Gemini API 探活成功（{}，{}ms）", resp.model_name, resp.latency_ms),
                latency_ms: resp.latency_ms,
                model_name: resp.model_name,
                checked_at: now_str(),
            },
            Err(e) => ModelHealth {
                provider_id: "gemini".into(),
                status: "ERROR".into(),
                ok: false,
                message: format!("Gemini API 探活失败：{e}"),
                latency_ms: t0.elapsed().as_millis() as u64,
                model_name: model,
                checked_at: now_str(),
            },
        }
    }

    async fn generate(&self, profile: &ModelProfile, req: &ModelRequest) -> Result<ModelResponse> {
        let t0 = Instant::now();
        let (key_opt, base) = self.resolve(profile);
        let key = key_opt.context("Gemini API Key 未配置")?;
        let model = self.resolve_model_name(profile, req.tier);
        let url = format!("{base}/models/{model}:generateContent?key={}", key.expose_secret());
        let client = build_http_client(profile, req.timeout_secs, false)?;

        let mut parts = vec![json!({"text": req.user_prompt})];
        if let Some(img_path) = req.image_paths.first() {
            if let Some(b64) = encode_image_base64(img_path) {
                parts.push(json!({
                    "inline_data": {"mime_type": "image/jpeg", "data": b64}
                }));
            }
        }
        let payload = json!({
            "system_instruction": {"parts": [{"text": req.system_prompt}]},
            "contents": [{"role": "user", "parts": parts}],
            "generationConfig": {
                "temperature": req.temperature,
                "maxOutputTokens": req.max_tokens
            }
        });
        let resp = client.post(&url).json(&payload).send().await?;
        let status = resp.status();
        let body: Value = resp.json().await?;
        if !status.is_success() {
            bail!("HTTP {status}: {body}");
        }
        let text = body["candidates"][0]["content"]["parts"][0]["text"]
            .as_str()
            .unwrap_or("")
            .trim()
            .to_string();
        if text.is_empty() {
            bail!("Gemini API 返回空内容");
        }
        Ok(ModelResponse {
            text,
            provider_id: "gemini".into(),
            model_name: model,
            effort: req.tier.effort_str().into(),
            latency_ms: t0.elapsed().as_millis() as u64,
        })
    }
}

// =========================================================================
// 3. OpenAI-Compatible Adapter (OpenAI / Qwen / SiliconFlow / Ollama)
// =========================================================================
#[derive(Default)]
pub struct OpenAiCompatAdapter;

impl OpenAiCompatAdapter {
    fn resolve(&self, profile: &ModelProfile) -> (Option<SecretString>, String) {
        let key = resolve_secret(&profile.api_key, &["OPENAI_API_KEY"]);
        let base = if !profile.base_url.trim().is_empty() {
            profile.base_url.trim().to_string()
        } else {
            std::env::var("OPENAI_BASE_URL").unwrap_or_else(|_| "https://api.openai.com/v1".into())
        }
        .trim_end_matches('/')
        .to_string();
        (key, base)
    }
}

#[async_trait]
impl ModelAdapter for OpenAiCompatAdapter {
    fn provider_id(&self) -> &'static str {
        "openai"
    }

    fn capabilities(&self) -> ModelCapabilities {
        ModelCapabilities {
            supports_vision: true,
            supports_json_mode: true,
            supports_tool_calls: true,
            requires_proxy: false,
            auth_mode: "api_key".into(),
            display_name: "OpenAI 兼容协议".into(),
            badge: "GPT / 硅基流动 / 通义 / Ollama".into(),
        }
    }

    async fn health_check(&self, profile: &ModelProfile, run_ping: bool) -> ModelHealth {
        let t0 = Instant::now();
        let (key, base) = self.resolve(profile);
        let model = self.resolve_model_name(profile, RouteTier::Low);
        let is_local = base.contains("127.0.0.1") || base.contains("localhost") || base.contains("host.docker.internal");
        if key.is_none() && !is_local {
            return ModelHealth {
                provider_id: "openai".into(),
                status: "UNCONFIGURED".into(),
                ok: false,
                message: "尚未配置 OpenAI 兼容 API Key".into(),
                latency_ms: 0,
                model_name: model,
                checked_at: now_str(),
            };
        }
        if !run_ping {
            return ModelHealth {
                provider_id: "openai".into(),
                status: "READY".into(),
                ok: true,
                message: format!("已配置 OpenAI 兼容通道（{}）", model),
                latency_ms: t0.elapsed().as_millis() as u64,
                model_name: model,
                checked_at: now_str(),
            };
        }
        let ping = ModelRequest {
            system_prompt: r#"只返回JSON：{"pong":true}"#.into(),
            user_prompt: "ping".into(),
            tier: RouteTier::Low,
            timeout_secs: profile.fast_timeout.min(12.0),
            temperature: 0.1,
            max_tokens: 32,
            image_paths: Vec::new(),
            history_image_paths: Vec::new(),
            attachment_paths: Vec::new(),
            enable_tools: false,
        };
        match self.generate(profile, &ping).await {
            Ok(resp) => ModelHealth {
                provider_id: "openai".into(),
                status: "READY".into(),
                ok: true,
                message: format!("OpenAI 兼容探活成功（{}，{}ms）", resp.model_name, resp.latency_ms),
                latency_ms: resp.latency_ms,
                model_name: resp.model_name,
                checked_at: now_str(),
            },
            Err(e) => ModelHealth {
                provider_id: "openai".into(),
                status: "ERROR".into(),
                ok: false,
                message: format!("OpenAI 兼容探活失败：{e}"),
                latency_ms: t0.elapsed().as_millis() as u64,
                model_name: model,
                checked_at: now_str(),
            },
        }
    }

    async fn generate(&self, profile: &ModelProfile, req: &ModelRequest) -> Result<ModelResponse> {
        let t0 = Instant::now();
        let (key_opt, base) = self.resolve(profile);
        let bearer = key_opt
            .as_ref()
            .map(|s| s.expose_secret().to_string())
            .unwrap_or_else(|| "ollama".into());
        let model = self.resolve_model_name(profile, req.tier);
        let url = if base.ends_with("/chat/completions") {
            base
        } else {
            format!("{base}/chat/completions")
        };
        let client = build_http_client(profile, req.timeout_secs, false)?;
        let user_content = if let Some(img) = req.image_paths.first().and_then(|p| encode_image_base64(p)) {
            json!([
                {"type": "text", "text": req.user_prompt},
                {"type": "image_url", "image_url": {"url": format!("data:image/jpeg;base64,{img}")}}
            ])
        } else {
            json!(req.user_prompt)
        };
        let payload = json!({
            "model": model,
            "temperature": req.temperature,
            "max_tokens": req.max_tokens,
            "messages": [
                {"role": "system", "content": req.system_prompt},
                {"role": "user", "content": user_content}
            ]
        });
        let resp = client.post(&url).bearer_auth(&bearer).json(&payload).send().await?;
        let status = resp.status();
        let body: Value = resp.json().await?;
        if !status.is_success() {
            bail!("HTTP {status}: {body}");
        }
        let text = body["choices"][0]["message"]["content"]
            .as_str()
            .unwrap_or("")
            .trim()
            .to_string();
        if text.is_empty() {
            bail!("OpenAI 兼容通道返回空内容");
        }
        Ok(ModelResponse {
            text,
            provider_id: "openai".into(),
            model_name: model,
            effort: req.tier.effort_str().into(),
            latency_ms: t0.elapsed().as_millis() as u64,
        })
    }
}

// =========================================================================
// 4. Anthropic Adapter
// =========================================================================
#[derive(Default)]
pub struct AnthropicAdapter;

impl AnthropicAdapter {
    fn resolve(&self, profile: &ModelProfile) -> (Option<SecretString>, String) {
        let key = resolve_secret(&profile.api_key, &["ANTHROPIC_AUTH_TOKEN", "ANTHROPIC_API_KEY"]);
        let base = if !profile.base_url.trim().is_empty() {
            profile.base_url.trim().to_string()
        } else {
            std::env::var("ANTHROPIC_BASE_URL").unwrap_or_else(|_| "https://api.anthropic.com".into())
        }
        .trim_end_matches('/')
        .to_string();
        (key, base)
    }
}

#[async_trait]
impl ModelAdapter for AnthropicAdapter {
    fn provider_id(&self) -> &'static str {
        "anthropic"
    }

    fn capabilities(&self) -> ModelCapabilities {
        ModelCapabilities {
            supports_vision: true,
            supports_json_mode: false,
            supports_tool_calls: true,
            requires_proxy: true,
            auth_mode: "api_key".into(),
            display_name: "Anthropic 协议".into(),
            badge: "Claude 系列 / 兼容中转".into(),
        }
    }

    async fn health_check(&self, profile: &ModelProfile, run_ping: bool) -> ModelHealth {
        let t0 = Instant::now();
        let (key, _) = self.resolve(profile);
        let model = self.resolve_model_name(profile, RouteTier::Low);
        if key.is_none() {
            return ModelHealth {
                provider_id: "anthropic".into(),
                status: "UNCONFIGURED".into(),
                ok: false,
                message: "尚未配置 Anthropic API Key".into(),
                latency_ms: 0,
                model_name: model,
                checked_at: now_str(),
            };
        }
        if !run_ping {
            return ModelHealth {
                provider_id: "anthropic".into(),
                status: "READY".into(),
                ok: true,
                message: format!("已配置 Anthropic 通道（{}）", model),
                latency_ms: t0.elapsed().as_millis() as u64,
                model_name: model,
                checked_at: now_str(),
            };
        }
        let ping = ModelRequest {
            system_prompt: r#"只返回JSON：{"pong":true}"#.into(),
            user_prompt: "ping".into(),
            tier: RouteTier::Low,
            timeout_secs: profile.fast_timeout.min(12.0),
            temperature: 0.1,
            max_tokens: 32,
            image_paths: Vec::new(),
            history_image_paths: Vec::new(),
            attachment_paths: Vec::new(),
            enable_tools: false,
        };
        match self.generate(profile, &ping).await {
            Ok(resp) => ModelHealth {
                provider_id: "anthropic".into(),
                status: "READY".into(),
                ok: true,
                message: format!("Anthropic 探活成功（{}，{}ms）", resp.model_name, resp.latency_ms),
                latency_ms: resp.latency_ms,
                model_name: resp.model_name,
                checked_at: now_str(),
            },
            Err(e) => ModelHealth {
                provider_id: "anthropic".into(),
                status: "ERROR".into(),
                ok: false,
                message: format!("Anthropic 探活失败：{e}"),
                latency_ms: t0.elapsed().as_millis() as u64,
                model_name: model,
                checked_at: now_str(),
            },
        }
    }

    async fn generate(&self, profile: &ModelProfile, req: &ModelRequest) -> Result<ModelResponse> {
        let t0 = Instant::now();
        let (key_opt, base) = self.resolve(profile);
        let key = key_opt.context("Anthropic API Key 未配置")?;
        let model = self.resolve_model_name(profile, req.tier);
        let url = if base.ends_with("/v1/messages") {
            base
        } else {
            format!("{base}/v1/messages")
        };
        let client = build_http_client(profile, req.timeout_secs, false)?;
        let payload = json!({
            "model": model,
            "max_tokens": req.max_tokens,
            "temperature": req.temperature,
            "system": req.system_prompt,
            "messages": [{"role": "user", "content": req.user_prompt}]
        });
        let resp = client
            .post(&url)
            .header("x-api-key", key.expose_secret())
            .header("anthropic-version", "2023-06-01")
            .json(&payload)
            .send()
            .await?;
        let status = resp.status();
        let body: Value = resp.json().await?;
        if !status.is_success() {
            bail!("HTTP {status}: {body}");
        }
        let text = body["content"][0]["text"]
            .as_str()
            .unwrap_or("")
            .trim()
            .to_string();
        if text.is_empty() {
            bail!("Anthropic 返回空内容");
        }
        Ok(ModelResponse {
            text,
            provider_id: "anthropic".into(),
            model_name: model,
            effort: req.tier.effort_str().into(),
            latency_ms: t0.elapsed().as_millis() as u64,
        })
    }
}

// =========================================================================
// 5. Offline Rule Fallback Adapter (0ms)
// =========================================================================
#[derive(Default)]
pub struct RuleFallbackAdapter;

#[async_trait]
impl ModelAdapter for RuleFallbackAdapter {
    fn provider_id(&self) -> &'static str {
        "rule"
    }

    fn capabilities(&self) -> ModelCapabilities {
        ModelCapabilities {
            supports_vision: false,
            supports_json_mode: true,
            supports_tool_calls: false,
            requires_proxy: false,
            auth_mode: "none".into(),
            display_name: "本地离线规则引擎".into(),
            badge: "0ms 断网兜底".into(),
        }
    }

    async fn health_check(&self, _profile: &ModelProfile, _run_ping: bool) -> ModelHealth {
        ModelHealth {
            provider_id: "rule".into(),
            status: "READY".into(),
            ok: true,
            message: "Rust 本地离线规则引擎就绪（0ms）".into(),
            latency_ms: 0,
            model_name: "mochi-offline-rule".into(),
            checked_at: now_str(),
        }
    }

    async fn generate(&self, _profile: &ModelProfile, _req: &ModelRequest) -> Result<ModelResponse> {
        bail!("离线规则槽位 `rule` 已禁用固定模板回复：请激活 Neon (agy) 或其他实时模型")
    }
}
