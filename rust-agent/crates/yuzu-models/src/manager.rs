//! Lock-free `ArcSwap` ModelRuntimeManager supporting zero-restart atomic hot-switching,
//! verify-before-switch guard, auto AI tag synchronization, and automatic L2->L1 degradation.

use crate::agy::AgyHeadlessAdapter;
use crate::http_adapters::{
    AnthropicAdapter, DeepSeekAdapter, GeminiApiAdapter, OpenAiCompatAdapter, RuleFallbackAdapter,
};
use crate::types::{ModelAdapter, ModelCapabilities, ModelHealth, ModelRequest, ModelResponse};
use anyhow::{bail, Result};
use arc_swap::ArcSwap;
use serde::Serialize;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use yuzu_core::{ConfigStore, LlmConfig, ModelProfile, RouteTier, PROVIDER_ORDER};

#[derive(Clone)]
pub struct ActiveRuntimeSnapshot {
    pub provider_id: String,
    pub profile: ModelProfile,
    pub capabilities: ModelCapabilities,
    pub epoch: u64,
    pub enable_tiered_routing: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct ActivateResult {
    pub ok: bool,
    pub switched: bool,
    pub active_provider: String,
    pub runtime_epoch: u64,
    pub synced_ai_tag: Option<String>,
    pub message: String,
    pub health: ModelHealth,
}

pub struct ModelRuntimeManager {
    pub agy_adapter: Arc<AgyHeadlessAdapter>,
    adapters: HashMap<String, Arc<dyn ModelAdapter>>,
    active: ArcSwap<ActiveRuntimeSnapshot>,
    epoch: AtomicU64,
    health_cache: RwLock<HashMap<String, ModelHealth>>,
}

impl ModelRuntimeManager {
    pub fn new(initial_llm: &LlmConfig) -> Self {
        let agy = Arc::new(AgyHeadlessAdapter::default());
        let mut adapters: HashMap<String, Arc<dyn ModelAdapter>> = HashMap::new();
        adapters.insert("agy".into(), agy.clone());
        adapters.insert("deepseek".into(), Arc::new(DeepSeekAdapter));
        adapters.insert("gemini".into(), Arc::new(GeminiApiAdapter));
        adapters.insert("openai".into(), Arc::new(OpenAiCompatAdapter));
        adapters.insert("anthropic".into(), Arc::new(AnthropicAdapter));
        adapters.insert("rule".into(), Arc::new(RuleFallbackAdapter));

        let pid = if adapters.contains_key(&initial_llm.active_provider) {
            initial_llm.active_provider.clone()
        } else {
            "rule".into()
        };
        let profile = initial_llm.profile_for(&pid);
        let capabilities = adapters[&pid].capabilities();

        Self {
            agy_adapter: agy,
            adapters,
            active: ArcSwap::from_pointee(ActiveRuntimeSnapshot {
                provider_id: pid,
                profile,
                capabilities,
                epoch: 1,
                enable_tiered_routing: initial_llm.enable_tiered_routing,
            }),
            epoch: AtomicU64::new(1),
            health_cache: RwLock::new(HashMap::new()),
        }
    }

    pub fn active_snapshot(&self) -> Arc<ActiveRuntimeSnapshot> {
        self.active.load_full()
    }

    pub fn runtime_epoch(&self) -> u64 {
        self.epoch.load(Ordering::SeqCst)
    }

    pub fn adapter(&self, provider_id: &str) -> Option<Arc<dyn ModelAdapter>> {
        self.adapters.get(provider_id).cloned()
    }

    pub fn sync_active_profile_from_config(&self, llm: &LlmConfig) {
        let cur = self.active.load();
        if let Some(adapter) = self.adapters.get(&llm.active_provider) {
            let next = ActiveRuntimeSnapshot {
                provider_id: llm.active_provider.clone(),
                profile: llm.profile_for(&llm.active_provider),
                capabilities: adapter.capabilities(),
                epoch: cur.epoch,
                enable_tiered_routing: llm.enable_tiered_routing,
            };
            self.active.store(Arc::new(next));
        }
    }

    pub async fn health_check(
        &self,
        llm: &LlmConfig,
        provider_id: &str,
        run_ping: bool,
    ) -> Result<ModelHealth> {
        let adapter = self
            .adapter(provider_id)
            .ok_or_else(|| anyhow::anyhow!("未知模型槽位：{provider_id}"))?;
        let profile = llm.profile_for(provider_id);
        let health = adapter.health_check(&profile, run_ping).await;
        self.health_cache
            .write()
            .expect("health cache lock poisoned")
            .insert(provider_id.to_string(), health.clone());
        Ok(health)
    }

    /// Atomic zero-restart hot-switch with verify-before-switch guard & optional AI tag sync.
    pub async fn activate(
        &self,
        config_store: &ConfigStore,
        provider_id: &str,
        verify: bool,
        force: bool,
    ) -> Result<ActivateResult> {
        let adapter = self
            .adapter(provider_id)
            .ok_or_else(|| anyhow::anyhow!("未知模型槽位：{provider_id}"))?;

        let cfg = config_store.get();
        let profile = cfg.llm.profile_for(provider_id);
        let run_ping = verify && provider_id != "rule";
        let health = self.health_check(&cfg.llm, provider_id, run_ping).await?;

        if verify && !health.ok && !force {
            let cur = self.active_snapshot();
            return Ok(ActivateResult {
                ok: false,
                switched: false,
                active_provider: cur.provider_id.clone(),
                runtime_epoch: cur.epoch,
                synced_ai_tag: None,
                message: format!("热启动校验未通过，已保持原模型继续运行：{}", health.message),
                health,
            });
        }

        let new_epoch = self.epoch.fetch_add(1, Ordering::SeqCst) + 1;
        let mut synced_tag: Option<String> = None;

        let updated_cfg = config_store.update(|c| {
            c.llm.active_provider = provider_id.to_string();
            c.llm.provider = provider_id.to_string();
            if c.llm.auto_sync_ai_tag {
                let tag = profile.ai_tag.trim().to_string();
                if !tag.is_empty() {
                    c.default_ai_tag = tag.clone();
                    for t in &mut c.targets {
                        t.ai_tag = tag.clone();
                    }
                    synced_tag = Some(tag);
                }
            }
        })?;

        let next_snapshot = ActiveRuntimeSnapshot {
            provider_id: provider_id.to_string(),
            profile: updated_cfg.llm.profile_for(provider_id),
            capabilities: adapter.capabilities(),
            epoch: new_epoch,
            enable_tiered_routing: updated_cfg.llm.enable_tiered_routing,
        };
        self.active.store(Arc::new(next_snapshot));

        Ok(ActivateResult {
            ok: true,
            switched: true,
            active_provider: provider_id.to_string(),
            runtime_epoch: new_epoch,
            synced_ai_tag: synced_tag,
            message: format!(
                "已无锁热切换至 {}（Epoch #{}）",
                adapter.capabilities().display_name,
                new_epoch
            ),
            health,
        })
    }

    /// Invokes the currently active model snapshot lock-free using the 4-tier difficulty routing.
    /// Does NOT silently degrade to canned/rule templates; failures are returned explicitly.
    pub async fn invoke(&self, mut req: ModelRequest) -> Result<ModelResponse> {
        let snap = self.active_snapshot();
        if snap.provider_id == "rule" {
            bail!("当前激活槽位为离线规则 `rule`，系统要求所有回复必须由大模型实时生成，请在 18765 面板激活 Neon (agy) 或其他在线模型");
        }
        let adapter = self
            .adapter(&snap.provider_id)
            .ok_or_else(|| anyhow::anyhow!("激活模型适配器缺失：{}", snap.provider_id))?;

        if !snap.capabilities.supports_vision {
            req.image_paths.clear();
            req.history_image_paths.clear();
        }
        let has_vision_or_tools = !req.image_paths.is_empty()
            || !req.history_image_paths.is_empty()
            || !req.attachment_paths.is_empty()
            || req.enable_tools;
        req.timeout_secs = compute_request_timeout(&snap.profile, req.tier, has_vision_or_tools);

        adapter.generate(&snap.profile, &req).await
    }

    pub async fn list_models_overview(&self, llm: &LlmConfig, refresh: bool) -> Value {
        let snap = self.active_snapshot();
        let mut providers = Vec::with_capacity(PROVIDER_ORDER.len());
        for pid in PROVIDER_ORDER {
            let Some(adapter) = self.adapter(pid) else { continue };
            let profile = llm.profile_for(pid);
            let cached = self
                .health_cache
                .read()
                .expect("health cache lock poisoned")
                .get(pid)
                .cloned();
            let health = if refresh || cached.is_none() {
                self.health_check(llm, pid, false)
                    .await
                    .unwrap_or_else(|e| ModelHealth {
                        provider_id: pid.into(),
                        status: "ERROR".into(),
                        ok: false,
                        message: e.to_string(),
                        latency_ms: 0,
                        model_name: String::new(),
                        checked_at: crate::types::now_str(),
                    })
            } else {
                cached.unwrap()
            };
            providers.push(json!({
                "provider_id": pid,
                "active": snap.provider_id == pid,
                "primary": pid == "agy" || pid == "deepseek",
                "capabilities": adapter.capabilities(),
                "profile": profile.to_public_json(),
                "health": health,
            }));
        }

        json!({
            "active_provider": snap.provider_id,
            "runtime_epoch": snap.epoch,
            "auto_sync_ai_tag": llm.auto_sync_ai_tag,
            "enable_tiered_routing": llm.enable_tiered_routing,
            "engine": "rust-arc-swap",
            "credential_isolation": {
                "image_has_secrets": false,
                "agy_volume": "agy_auth:/root/.gemini/antigravity-cli",
                "safe_for_distribution": true
            },
            "providers": providers
        })
    }
}

/// Computes per-request timeout budget, granting dedicated extra headroom for multimodal
/// vision requests (which require tool-assisted image reading + dense OCR/visual reasoning)
/// without slowing down pure-text conversational turns.
pub fn compute_request_timeout(profile: &ModelProfile, tier: RouteTier, has_vision: bool) -> f64 {
    if has_vision {
        match tier {
            RouteTier::Low | RouteTier::Medium => profile.smart_timeout.max(58.0),
            RouteTier::High => profile.smart_timeout.max(68.0),
            RouteTier::XHigh => (profile.smart_timeout * 1.6).max(85.0),
        }
    } else {
        match tier {
            RouteTier::Low => profile.fast_timeout.max(18.0),
            RouteTier::Medium => profile.fast_timeout.max(26.0),
            RouteTier::High => profile.smart_timeout.max(40.0),
            RouteTier::XHigh => (profile.smart_timeout * 1.6).max(65.0),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vision_requests_get_extended_timeout_budget() {
        let profile = yuzu_core::default_profile_for("agy");
        assert!(compute_request_timeout(&profile, RouteTier::Medium, false) <= 30.0);
        assert!(compute_request_timeout(&profile, RouteTier::Medium, true) >= 58.0);
        assert!(compute_request_timeout(&profile, RouteTier::High, true) >= 68.0);
    }

    #[tokio::test]
    async fn atomic_hot_switch_and_verify_guard() {
        let tmp = std::env::temp_dir().join(format!("yuzu_cfg_{}.json", uuid::Uuid::new_v4()));
        let store = ConfigStore::load_or_create(&tmp).unwrap();
        let mgr = ModelRuntimeManager::new(&store.get().llm);

        // Switch to offline rule succeeds and increments epoch
        let sw = mgr.activate(&store, "rule", true, false).await.unwrap();
        assert!(sw.ok && sw.switched);
        assert_eq!(sw.active_provider, "rule");
        assert_eq!(sw.runtime_epoch, 2);
        assert_eq!(sw.synced_ai_tag.as_deref(), Some("【Mochi 离线兜底】"));

        // Verify-guard blocks unconfigured DeepSeek without dropping active rule slot
        let bad = mgr.activate(&store, "deepseek", true, false).await.unwrap();
        assert!(!bad.ok && !bad.switched);
        assert_eq!(bad.active_provider, "rule");
        assert_eq!(mgr.active_snapshot().provider_id, "rule");

        let _ = std::fs::remove_file(&tmp);
    }
}
