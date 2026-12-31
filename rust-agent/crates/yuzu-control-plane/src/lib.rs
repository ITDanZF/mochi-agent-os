//! Platform-agnostic Personal Agent OS HTTP Control Plane (Axum + rust-embed, port 18765).
//! Tracks generic `DriverHealth` for all plugged-in `ChannelDriver`s and enforces
//! live Skill-driven Neon 4-tier generation in `/api/sandbox/chat`.

use axum::{
    extract::{Path, Query, State},
    http::StatusCode,
    response::{Html, IntoResponse, Response},
    routing::{delete, get, patch, post, put},
    Json, Router,
};
use rust_embed::RustEmbed;
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use tower_http::cors::CorsLayer;
use yuzu_channel_wechat::generate_meme_card;
use yuzu_core::{
    classify_tier, detect_sensitive_intent, parse_llm_reply_json, trust::classify_trust_zone,
    ContextCompiler, DriverHealth, DriverStatus, IncomingTurn, PersonaEngine, RouteTier,
    TrustZoneKind, UntrustedData, VoiceCapabilityContext,
};
use yuzu_memory::BrainMemoryStore;
use yuzu_models::{find_agy_executable, ModelRequest, ModelRuntimeManager};
use yuzu_skills::SkillRegistry;

#[derive(RustEmbed)]
#[folder = "../../static/"]
struct StaticAssets;

pub struct ControlPlaneState {
    pub config_store: Arc<yuzu_core::ConfigStore>,
    pub model_manager: Arc<ModelRuntimeManager>,
    pub memory: Arc<BrainMemoryStore>,
    pub skills: Arc<SkillRegistry>,
    pub persona: Arc<PersonaEngine>,
    pub compiler: Arc<ContextCompiler>,
    pub meme_dir: PathBuf,
    pub avatar_path: Option<PathBuf>,
    pub poll_count: AtomicU64,
    pub heartbeat_count: AtomicU64,
    pub drivers: RwLock<BTreeMap<String, DriverHealth>>,
    pub driver_handles: RwLock<BTreeMap<String, Arc<dyn yuzu_core::ChannelDriver>>>,
    pub agent_state: RwLock<String>,
    pub mcp: Arc<yuzu_mcp::McpRuntime>,
}

#[derive(Deserialize)]
struct LogsQuery {
    #[serde(default)]
    since_id: i64,
    #[serde(default = "default_logs_limit")]
    limit: usize,
    #[serde(default)]
    level: String,
    #[serde(default)]
    target: String,
}

fn default_logs_limit() -> usize { 150 }

#[derive(Deserialize)]
struct RefreshQuery {
    #[serde(default)]
    refresh: bool,
}

#[derive(Deserialize)]
struct ModelOptionsPayload {
    auto_sync_ai_tag: Option<bool>,
    enable_tiered_routing: Option<bool>,
}

#[derive(Deserialize)]
struct ModelSlotPayload {
    enabled: Option<bool>,
    api_key: Option<String>,
    #[serde(default)]
    clear_api_key: bool,
    base_url: Option<String>,
    agy_path: Option<String>,
    fast_model: Option<String>,
    smart_model: Option<String>,
    fast_timeout: Option<f64>,
    smart_timeout: Option<f64>,
    proxy_url: Option<String>,
    ai_tag: Option<String>,
    temperature: Option<f64>,
    max_tokens: Option<u32>,
}

#[derive(Deserialize)]
struct ActivatePayload {
    #[serde(default = "default_true")]
    verify: bool,
    #[serde(default)]
    force: bool,
}

#[derive(Deserialize)]
struct AgyLoginCompletePayload {
    code: String,
}

#[derive(Deserialize)]
struct SandboxChatPayload {
    text: String,
    #[serde(default = "default_channel")]
    channel_id: String,
    #[serde(default = "default_group")]
    chat_type: String,
    #[serde(default = "default_target")]
    target_name: String,
    #[serde(default)]
    senders: Vec<String>,
    #[serde(default)]
    skill_name: String,
}

#[derive(Deserialize)]
struct WhitelistSettingsPayload {
    global_mode: Option<String>,
    self_wechat_name: Option<String>,
    default_reply_skill: Option<String>,
}

#[derive(Deserialize)]
struct UpsertTargetPayload {
    name: String,
    #[serde(default = "default_channel")]
    channel_id: String,
    #[serde(default = "default_user_type")]
    chat_type: String,
    #[serde(default = "default_true")]
    enabled: bool,
    #[serde(default = "default_auto_mode")]
    reply_mode: String,
    #[serde(default)]
    trigger_mode: String,
    #[serde(default)]
    triggers: Vec<String>,
    #[serde(default = "default_cooldown_val")]
    cooldown_seconds: u64,
    #[serde(default)]
    custom_note: String,
    #[serde(default)]
    skill_name: String,
    #[serde(default = "default_model_policy")]
    model_policy: String,
    #[serde(default = "default_true")]
    multi_bubble: bool,
    #[serde(default = "default_true")]
    enable_mentions: bool,
    #[serde(default = "default_true")]
    enable_memes: bool,
    #[serde(default)]
    allow_voice_reply: Option<bool>,
}

#[derive(Deserialize)]
struct PatchTargetPayload {
    enabled: Option<bool>,
    chat_type: Option<String>,
    reply_mode: Option<String>,
    trigger_mode: Option<String>,
    triggers: Option<Vec<String>>,
    cooldown_seconds: Option<u64>,
    custom_note: Option<String>,
    skill_name: Option<String>,
    model_policy: Option<String>,
    enable_memes: Option<bool>,
    multi_bubble: Option<bool>,
    allow_voice_reply: Option<bool>,
}

fn default_user_type() -> String { "user".into() }
fn default_auto_mode() -> String { "auto".into() }
fn default_cooldown_val() -> u64 { 8 }
fn default_model_policy() -> String { "balanced".into() }

fn default_true() -> bool { true }
fn default_channel() -> String { "wechat".into() }
fn default_group() -> String { "group".into() }
fn default_target() -> String { "示例群聊".into() }

pub fn build_router(state: Arc<ControlPlaneState>) -> Router {
    Router::new()
        .route("/", get(serve_index))
        .route("/api/health", get(api_health))
        .route("/api/drivers", get(api_list_drivers))
        .route("/api/wechat/fit-window", post(api_fit_wechat_window))
        .route("/api/logs", get(api_get_logs).delete(api_clear_logs))
        .route("/api/whitelist", get(api_get_whitelist))
        .route("/api/whitelist/settings", put(api_update_whitelist_settings))
        .route("/api/whitelist/targets", post(api_upsert_target))
        .route("/api/whitelist/targets/{name}", patch(api_patch_target))
        .route("/api/whitelist/targets/{name}", delete(api_delete_target))
        .route("/api/models", get(api_list_models))
        .route("/api/models/options", post(api_update_options))
        .route("/api/models/agy/login/start", post(api_agy_login_start))
        .route("/api/models/agy/login/complete", post(api_agy_login_complete))
        .route("/api/models/{provider_id}", put(api_update_slot))
        .route("/api/models/{provider_id}/test", post(api_test_slot))
        .route("/api/models/{provider_id}/activate", post(api_activate_slot))
        .route("/api/brain/summary", get(api_brain_summary))
        .route("/api/sandbox/chat", post(api_sandbox_chat))
        .route("/mcp", post(api_mcp_post).delete(api_mcp_delete))
        .route("/api/mcp/status", get(api_mcp_status))
        .route("/api/mcp/settings", put(api_mcp_update_settings))
        .route("/api/mcp/token/rotate", post(api_mcp_rotate_token))
        .route("/api/mcp/emergency-stop", post(api_mcp_emergency_stop))
        .route("/api/mcp/emergency-clear", post(api_mcp_emergency_clear))
        .route("/api/mcp/lease/release", post(api_mcp_release_lease))
        .layer(CorsLayer::permissive())
        .with_state(state)
}

async fn serve_index() -> Response {
    if let Some(file) = StaticAssets::get("index.html") {
        let html = String::from_utf8_lossy(file.data.as_ref()).to_string();
        Html(html).into_response()
    } else {
        (StatusCode::NOT_FOUND, "index.html missing").into_response()
    }
}

async fn api_health(State(st): State<Arc<ControlPlaneState>>) -> Json<Value> {
    let snap = st.model_manager.active_snapshot();
    let drivers = st.drivers.read().expect("drivers lock").clone();
    let wechat_status = drivers
        .get("wechat")
        .map(|d| d.status)
        .unwrap_or(DriverStatus::NotRunning);
    let ag = st.agent_state.read().expect("agent_state lock").clone();
    let cfg = st.config_store.get();
    Json(json!({
        "ok": true,
        "runtime": "rust-agent-os",
        "agent_state": ag,
        "wechat_state": wechat_status,
        "drivers": drivers,
        "active_provider": snap.provider_id,
        "runtime_epoch": snap.epoch,
        "default_reply_skill": cfg.default_reply_skill,
        "strict_whitelist": cfg.strict_whitelist,
        "require_live_generation": cfg.require_live_generation,
        "poll_count": st.poll_count.load(Ordering::Relaxed),
        "heartbeat_count": st.heartbeat_count.load(Ordering::Relaxed),
    }))
}

async fn api_list_drivers(State(st): State<Arc<ControlPlaneState>>) -> Json<Value> {
    let drivers = st.drivers.read().expect("drivers lock").clone();
    Json(json!({
        "ok": true,
        "drivers": drivers,
    }))
}

async fn api_fit_wechat_window(
    State(st): State<Arc<ControlPlaneState>>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let driver = st
        .driver_handles
        .read()
        .expect("driver_handles lock")
        .get("wechat")
        .cloned()
        .ok_or_else(|| {
            (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({"detail": "未挂载微信驱动，无法校准窗口"})),
            )
        })?;
    match driver.fit_window().await {
        Ok(detail) => {
            st.memory
                .add_event("wechat", "info", "window_fit", "wechat", &detail);
            Ok(Json(json!({ "ok": true, "detail": detail })))
        }
        Err(e) => Err((
            StatusCode::BAD_REQUEST,
            Json(json!({ "detail": format!("校准失败：{e}") })),
        )),
    }
}

async fn api_get_logs(
    State(st): State<Arc<ControlPlaneState>>,
    Query(q): Query<LogsQuery>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let level_opt = (!q.level.trim().is_empty()).then_some(q.level.trim());
    let target_opt = (!q.target.trim().is_empty()).then_some(q.target.trim());
    let events = st
        .memory
        .list_events(q.since_id, q.limit, level_opt, target_opt)
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"detail": e.to_string()}))))?;
    let latest_id = events.last().map(|e| e.id).unwrap_or(q.since_id);
    let drivers = st.drivers.read().expect("drivers lock").clone();
    let snap = st.model_manager.active_snapshot();
    Ok(Json(json!({
        "ok": true,
        "latest_id": latest_id,
        "events": events,
        "drivers": drivers,
        "active_provider": snap.provider_id,
    })))
}

async fn api_clear_logs(
    State(st): State<Arc<ControlPlaneState>>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    st.memory
        .clear_events()
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"detail": e.to_string()}))))?;
    Ok(Json(json!({ "ok": true })))
}

async fn api_get_whitelist(State(st): State<Arc<ControlPlaneState>>) -> Json<Value> {
    let cfg = st.config_store.get();
    let drivers = st.drivers.read().expect("drivers lock").clone();
    let ag = st.agent_state.read().expect("agent_state lock").clone();
    Json(json!({
        "ok": true,
        "agent_state": ag,
        "global_mode": cfg.global_mode,
        "self_wechat_name": cfg.self_wechat_name,
        "default_reply_skill": cfg.default_reply_skill,
        "strict_whitelist": cfg.strict_whitelist,
        "require_live_generation": cfg.require_live_generation,
        "owner_channels": cfg.owner_channels,
        "targets": cfg.targets,
        "skills": st.skills.list(),
        "drivers": drivers,
    }))
}

async fn api_update_whitelist_settings(
    State(st): State<Arc<ControlPlaneState>>,
    Json(payload): Json<WhitelistSettingsPayload>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    if let Some(ref mode) = payload.global_mode {
        let m = mode.trim().to_lowercase();
        if m != "auto" && m != "draft" && m != "observe" {
            return Err((
                StatusCode::BAD_REQUEST,
                Json(json!({"detail": format!("不支持的全局模式：{m}，可选 auto / draft / observe")})),
            ));
        }
    }
    if let Some(ref sk) = payload.default_reply_skill {
        let s = sk.trim();
        if let Err(e) = st.skills.resolve_reply_skill(s, s, TrustZoneKind::UntrustedZone) {
            return Err((
                StatusCode::BAD_REQUEST,
                Json(json!({"detail": format!("默认回复技能校验失败：{e}")})),
            ));
        }
    }

    let updated = st
        .config_store
        .update(|cfg| {
            if let Some(ref m) = payload.global_mode {
                cfg.global_mode = m.trim().to_lowercase();
            }
            if let Some(ref n) = payload.self_wechat_name {
                cfg.self_wechat_name = n.trim().to_string();
            }
            if let Some(ref s) = payload.default_reply_skill {
                cfg.default_reply_skill = s.trim().to_string();
            }
        })
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"detail": e.to_string()}))))?;

    st.memory.add_event(
        "system",
        "info",
        "whitelist",
        "settings",
        &format!(
            "已更新白名单全局设置：mode={}，微信昵称={}，默认技能={}",
            updated.global_mode,
            if updated.self_wechat_name.is_empty() { "未设" } else { &updated.self_wechat_name },
            updated.default_reply_skill
        ),
    );

    Ok(Json(json!({
        "ok": true,
        "global_mode": updated.global_mode,
        "self_wechat_name": updated.self_wechat_name,
        "default_reply_skill": updated.default_reply_skill,
    })))
}

async fn api_upsert_target(
    State(st): State<Arc<ControlPlaneState>>,
    Json(payload): Json<UpsertTargetPayload>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let name = payload.name.trim().to_string();
    if name.is_empty() {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(json!({"detail": "会话名称（好友备注/群名）不能为空"})),
        ));
    }
    let chat_type = if payload.chat_type == "group" { "group" } else { "user" }.to_string();
    let reply_mode = if payload.reply_mode == "draft" { "draft" } else { "auto" }.to_string();
    let trigger_mode = if payload.trigger_mode.trim().is_empty() {
        if chat_type == "group" { "keyword" } else { "all" }.to_string()
    } else if payload.trigger_mode == "all" {
        "all".to_string()
    } else {
        "keyword".to_string()
    };

    if !payload.skill_name.trim().is_empty() {
        let cfg = st.config_store.get();
        let zone = classify_trust_zone(&name, &chat_type, &cfg.owner_channels);
        if let Err(e) = st
            .skills
            .resolve_reply_skill(payload.skill_name.trim(), &cfg.default_reply_skill, zone)
        {
            return Err((
                StatusCode::BAD_REQUEST,
                Json(json!({"detail": format!("指定技能不可用：{e}")})),
            ));
        }
    }

    let updated = st
        .config_store
        .update(|cfg| {
            let mut triggers: Vec<String> = payload
                .triggers
                .iter()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect();
            if chat_type == "group" && trigger_mode == "keyword" && triggers.is_empty() {
                if !cfg.self_wechat_name.trim().is_empty() {
                    triggers.push(format!("@{}", cfg.self_wechat_name.trim()));
                }
                triggers.push("@Mochi".into());
                triggers.push("Mochi".into());
            }

            let target = yuzu_core::MonitorTarget {
                name: name.clone(),
                channel_id: if payload.channel_id.trim().is_empty() {
                    "wechat".into()
                } else {
                    payload.channel_id.trim().to_string()
                },
                chat_type: chat_type.clone(),
                enabled: payload.enabled,
                reply_mode: reply_mode.clone(),
                trigger_mode: trigger_mode.clone(),
                triggers,
                important_keywords: vec!["@所有人".into(), "重要".into(), "通知".into(), "救命".into()],
                cooldown_seconds: payload.cooldown_seconds.clamp(1, 300),
                custom_note: payload.custom_note.trim().to_string(),
                skill_name: payload.skill_name.trim().to_string(),
                model_policy: normalize_model_policy(&payload.model_policy),
                ai_tag: cfg.default_ai_tag.clone(),
                multi_bubble: payload.multi_bubble,
                enable_mentions: payload.enable_mentions,
                enable_memes: payload.enable_memes,
                enable_scroll_catchup: true,
                introduced: false,
                auto_expert_on_serious: None,
                allow_voice_reply: payload.allow_voice_reply,
            };

            if let Some(existing) = cfg.targets.iter_mut().find(|t| t.name == name) {
                *existing = target;
            } else {
                cfg.targets.push(target);
            }
        })
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"detail": e.to_string()}))))?;

    let saved = updated.targets.iter().find(|t| t.name == name).cloned();
    st.memory.add_event(
        "wechat",
        "info",
        "whitelist",
        &name,
        &format!("已保存白名单会话：{name}（{chat_type} / {reply_mode} / {trigger_mode}）"),
    );

    Ok(Json(json!({
        "ok": true,
        "target": saved,
        "targets": updated.targets,
    })))
}

async fn api_patch_target(
    State(st): State<Arc<ControlPlaneState>>,
    Path(name): Path<String>,
    Json(payload): Json<PatchTargetPayload>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let cur = st.config_store.get();
    if !cur.targets.iter().any(|t| t.name == name) {
        return Err((
            StatusCode::NOT_FOUND,
            Json(json!({"detail": format!("白名单中未找到会话：{name}")})),
        ));
    }

    let updated = st
        .config_store
        .update(|cfg| {
            if let Some(t) = cfg.targets.iter_mut().find(|t| t.name == name) {
                if let Some(v) = payload.enabled { t.enabled = v; }
                if let Some(ref v) = payload.chat_type {
                    t.chat_type = if v == "group" { "group".into() } else { "user".into() };
                }
                if let Some(ref v) = payload.reply_mode {
                    t.reply_mode = if v == "draft" { "draft".into() } else { "auto".into() };
                }
                if let Some(ref v) = payload.trigger_mode {
                    t.trigger_mode = if v == "all" { "all".into() } else { "keyword".into() };
                }
                if let Some(ref v) = payload.triggers {
                    t.triggers = v
                        .iter()
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty())
                        .collect();
                }
                if let Some(v) = payload.cooldown_seconds {
                    t.cooldown_seconds = v.clamp(1, 300);
                }
                if let Some(ref v) = payload.custom_note {
                    t.custom_note = v.trim().to_string();
                }
                if let Some(ref v) = payload.skill_name {
                    t.skill_name = v.trim().to_string();
                }
                if let Some(ref v) = payload.model_policy {
                    t.model_policy = normalize_model_policy(v);
                }
                if let Some(v) = payload.enable_memes { t.enable_memes = v; }
                if let Some(v) = payload.multi_bubble { t.multi_bubble = v; }
                if payload.allow_voice_reply.is_some() { t.allow_voice_reply = payload.allow_voice_reply; }
            }
        })
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"detail": e.to_string()}))))?;

    let saved = updated.targets.iter().find(|t| t.name == name).cloned();
    Ok(Json(json!({
        "ok": true,
        "target": saved,
    })))
}

async fn api_delete_target(
    State(st): State<Arc<ControlPlaneState>>,
    Path(name): Path<String>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let cur = st.config_store.get();
    if cur.owner_channels.iter().any(|o| o == &name) {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(json!({"detail": format!("不能删除主人特权控制台通道：{name}")})),
        ));
    }
    let updated = st
        .config_store
        .update(|cfg| {
            cfg.targets.retain(|t| t.name != name);
        })
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"detail": e.to_string()}))))?;

    st.memory.add_event("wechat", "info", "whitelist", &name, &format!("已从白名单移除：{name}"));
    Ok(Json(json!({
        "ok": true,
        "targets": updated.targets,
    })))
}

async fn api_list_models(
    State(st): State<Arc<ControlPlaneState>>,
    Query(q): Query<RefreshQuery>,
) -> Json<Value> {
    let cfg = st.config_store.get();
    let overview = st.model_manager.list_models_overview(&cfg.llm, q.refresh).await;
    Json(overview)
}

async fn api_update_options(
    State(st): State<Arc<ControlPlaneState>>,
    Json(payload): Json<ModelOptionsPayload>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let updated = st
        .config_store
        .update(|cfg| {
            if let Some(v) = payload.auto_sync_ai_tag {
                cfg.llm.auto_sync_ai_tag = v;
            }
            if let Some(v) = payload.enable_tiered_routing {
                cfg.llm.enable_tiered_routing = v;
            }
        })
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"detail": e.to_string()}))))?;

    st.model_manager.sync_active_profile_from_config(&updated.llm);
    Ok(Json(json!({
        "ok": true,
        "auto_sync_ai_tag": updated.llm.auto_sync_ai_tag,
        "enable_tiered_routing": updated.llm.enable_tiered_routing,
    })))
}

async fn api_update_slot(
    State(st): State<Arc<ControlPlaneState>>,
    Path(provider_id): Path<String>,
    Json(payload): Json<ModelSlotPayload>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    if st.model_manager.adapter(&provider_id).is_none() {
        return Err((
            StatusCode::NOT_FOUND,
            Json(json!({"detail": format!("未知模型槽位：{provider_id}")})),
        ));
    }
    let updated = st
        .config_store
        .update(|cfg| {
            let prof = cfg
                .llm
                .profiles
                .entry(provider_id.clone())
                .or_insert_with(|| yuzu_core::default_profile_for(&provider_id));
            if let Some(v) = payload.enabled { prof.enabled = v; }
            if payload.clear_api_key {
                prof.api_key.clear();
            } else if let Some(ref k) = payload.api_key {
                if !k.trim().is_empty() {
                    prof.api_key = k.trim().to_string();
                }
            }
            if let Some(ref v) = payload.base_url { prof.base_url = v.trim().to_string(); }
            if let Some(ref v) = payload.agy_path { prof.agy_path = v.trim().to_string(); }
            if let Some(ref v) = payload.fast_model { prof.fast_model = v.trim().to_string(); }
            if let Some(ref v) = payload.smart_model { prof.smart_model = v.trim().to_string(); }
            if let Some(v) = payload.fast_timeout { prof.fast_timeout = v.clamp(4.0, 90.0); }
            if let Some(v) = payload.smart_timeout { prof.smart_timeout = v.clamp(6.0, 120.0); }
            if let Some(ref v) = payload.proxy_url { prof.proxy_url = v.trim().to_string(); }
            if let Some(ref v) = payload.ai_tag { prof.ai_tag = v.trim().to_string(); }
            if let Some(v) = payload.temperature { prof.temperature = v.clamp(0.0, 2.0); }
            if let Some(v) = payload.max_tokens { prof.max_tokens = v.clamp(64, 4096); }
        })
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"detail": e.to_string()}))))?;

    st.model_manager.sync_active_profile_from_config(&updated.llm);
    let health = st
        .model_manager
        .health_check(&updated.llm, &provider_id, false)
        .await
        .map_err(|e| (StatusCode::BAD_REQUEST, Json(json!({"detail": e.to_string()}))))?;

    st.memory.add_event(
        "system",
        "info",
        "model",
        &provider_id,
        &format!("已更新模型槽位：{provider_id}"),
    );
    Ok(Json(json!({
        "ok": true,
        "provider_id": provider_id,
        "profile": updated.llm.profile_for(&provider_id).to_public_json(),
        "health": health,
    })))
}

async fn api_test_slot(
    State(st): State<Arc<ControlPlaneState>>,
    Path(provider_id): Path<String>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let cfg = st.config_store.get();
    let health = st
        .model_manager
        .health_check(&cfg.llm, &provider_id, true)
        .await
        .map_err(|e| (StatusCode::BAD_REQUEST, Json(json!({"detail": e.to_string()}))))?;
    Ok(Json(json!({
        "ok": health.ok,
        "health": health,
    })))
}

async fn api_activate_slot(
    State(st): State<Arc<ControlPlaneState>>,
    Path(provider_id): Path<String>,
    Json(payload): Json<ActivatePayload>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let res = st
        .model_manager
        .activate(&st.config_store, &provider_id, payload.verify, payload.force)
        .await
        .map_err(|e| (StatusCode::BAD_REQUEST, Json(json!({"detail": e.to_string()}))))?;
    st.memory.add_event(
        "system",
        if res.switched { "info" } else { "warn" },
        "model",
        &provider_id,
        &res.message,
    );
    Ok(Json(serde_json::to_value(res).unwrap_or_else(|_| json!({"ok": false}))))
}

async fn api_agy_login_start(State(st): State<Arc<ControlPlaneState>>) -> Json<Value> {
    let cfg = st.config_store.get();
    let profile = cfg.llm.profile_for("agy");
    let Some(agy_bin) = find_agy_executable(&profile.agy_path) else {
        return Json(json!({
            "ok": false,
            "message": "未检测到 /usr/local/bin/agy 可执行文件"
        }));
    };
    let mgr = st.model_manager.clone();
    let res = tokio::task::spawn_blocking(move || mgr.agy_adapter.login_sessions.start(&agy_bin, &profile))
        .await
        .unwrap_or_else(|e| json!({"ok": false, "message": e.to_string()}));
    Json(res)
}

async fn api_agy_login_complete(
    State(st): State<Arc<ControlPlaneState>>,
    Json(payload): Json<AgyLoginCompletePayload>,
) -> Json<Value> {
    let mgr = st.model_manager.clone();
    let code = payload.code;
    let mut res = tokio::task::spawn_blocking(move || mgr.agy_adapter.login_sessions.complete(&code))
        .await
        .unwrap_or_else(|e| json!({"ok": false, "message": e.to_string()}));

    let cfg = st.config_store.get();
    if let Ok(health) = st.model_manager.health_check(&cfg.llm, "agy", false).await {
        if let Some(obj) = res.as_object_mut() {
            obj.insert("health".into(), serde_json::to_value(&health).unwrap_or(Value::Null));
        }
        st.memory.add_event(
            "system",
            if health.ok { "info" } else { "warn" },
            "model",
            "agy",
            &format!("agy 授权提交完成：{}", health.message),
        );
    }
    Json(res)
}

async fn api_brain_summary(State(st): State<Arc<ControlPlaneState>>) -> Json<Value> {
    let cfg = st.config_store.get();
    let snap = st.model_manager.active_snapshot();
    let drivers = st.drivers.read().expect("drivers lock").clone();
    Json(json!({
        "runtime": "rust-agent-os",
        "active_provider": snap.provider_id,
        "runtime_epoch": snap.epoch,
        "default_reply_skill": cfg.default_reply_skill,
        "persona_ssot": st.persona.source_yaml_path.display().to_string(),
        "owner_channels": cfg.owner_channels,
        "drivers": drivers,
        "heartbeat_count": st.heartbeat_count.load(Ordering::Relaxed),
        "memory": st.memory.stats(),
        "skills": st.skills.list(),
    }))
}

async fn api_sandbox_chat(
    State(st): State<Arc<ControlPlaneState>>,
    Json(payload): Json<SandboxChatPayload>,
) -> Json<Value> {
    let cfg = st.config_store.get();
    let snap = st.model_manager.active_snapshot();
    let zone = classify_trust_zone(&payload.target_name, &payload.chat_type, &cfg.owner_channels);

    if let Some(reason) = detect_sensitive_intent(&payload.text) {
        return Json(json!({
            "ok": false,
            "sensitive": true,
            "sensitive_reason": reason,
            "trust_zone": zone,
            "tier": "L3",
            "engine": "rust:l3-guard",
            "bubbles": [],
        }));
    }

    let skill = match st
        .skills
        .resolve_reply_skill(&payload.skill_name, &cfg.default_reply_skill, zone)
    {
        Ok(s) => s,
        Err(e) => {
            return Json(json!({
                "ok": false,
                "error": format!("技能解析失败：{e}"),
                "trust_zone": zone,
            }));
        }
    };

    let is_expert_skill = skill.name == "wechat-expert-advisor";
    let sandbox_ai_tag = if is_expert_skill {
        let stripped = cfg
            .default_ai_tag
            .trim()
            .trim_matches(|c| matches!(c, '【' | '】' | '[' | ']'))
            .trim();
        format!("【{stripped} · 专家模式】")
    } else {
        cfg.default_ai_tag.clone()
    };
    let mut sandbox_text = payload.text.clone();
    let mut sandbox_attachments: Vec<String> = Vec::new();
    let offload_dir = st
        .meme_dir
        .parent()
        .map(|p| p.join("inbound_files"))
        .unwrap_or_else(|| std::env::temp_dir().join("yuzu_inbound_files"));
    for url in yuzu_core::ingest::extract_urls_from_text(&payload.text) {
        match yuzu_core::ingest::fetch_url_safely(&url, &offload_dir).await {
            Ok(page) if page.blocked_reason.is_none() => {
                sandbox_text.push_str(&format!(
                    "\n\n[第三方网页正文摘录 · {} ({})]\n{}",
                    if page.title.is_empty() { "无标题" } else { &page.title },
                    page.final_url,
                    page.excerpt
                ));
                if let Some(p) = page.offloaded_path {
                    sandbox_attachments.push(p.display().to_string());
                }
            }
            Ok(page) => {
                sandbox_text.push_str(&format!(
                    "\n\n[第三方链接受限说明 ({})：{}]",
                    url,
                    page.blocked_reason.unwrap_or_default()
                ));
            }
            Err(e) => {
                sandbox_text.push_str(&format!("\n\n[第三方链接安全拦截/访问失败 ({})：{e}]", url));
            }
        }
    }

    let turn = IncomingTurn {
        target_name: payload.target_name.clone(),
        chat_type: payload.chat_type.clone(),
        text: sandbox_text.clone(),
        senders: payload.senders.clone(),
        has_image: false,
        is_high_priority: false,
        ai_tag: sandbox_ai_tag,
        enable_memes: !is_expert_skill,
        multi_bubble: true,
    };
    let target_policy = cfg
        .targets
        .iter()
        .find(|t| t.name == payload.target_name)
        .map(|t| t.model_policy.as_str())
        .unwrap_or("balanced");
    let tier = classify_tier(&turn, snap.enable_tiered_routing).apply_policy(target_policy);
    let soul_ssot = st.persona.compile_soul_prompt("wechat-auto");
    let target_allows_voice = cfg
        .targets
        .iter()
        .find(|t| t.name == payload.target_name)
        .map(|t| t.allows_voice_reply())
        .unwrap_or_else(|| payload.chat_type != "group");
    let mut mem_snap = st.memory.load_snapshot(
        zone,
        &soul_ssot,
        &payload.target_name,
        skill.name.clone(),
        skill.body.clone(),
        st.skills.render_frontmatter_catalog(),
        cfg.persona_extra_prompt.clone(),
    );
    mem_snap.voice_capability = VoiceCapabilityContext {
        runtime_available: cfg.voice.enabled,
        target_allowed: target_allows_voice,
        will_send_voice_this_turn: false,
        planned_dialect: None,
        is_expert_summary_mode: is_expert_skill,
    };
    let (recent, history_images) = st
        .memory
        .recent_turns_with_media(&payload.channel_id, &payload.target_name, tier.history_window())
        .unwrap_or_default();
    let compiled = st.compiler.compile(
        zone,
        &mem_snap,
        &payload.channel_id,
        &payload.target_name,
        &payload.chat_type,
        "",
        &recent,
        &UntrustedData::new(
            format!("{}:{}:{}", payload.channel_id, payload.chat_type, payload.target_name),
            &sandbox_text,
        ),
        snap.capabilities.supports_vision,
        tier,
        &cfg.default_ai_tag,
    );

    let effective_tier = if is_expert_skill && matches!(tier, RouteTier::Low | RouteTier::Medium) {
        RouteTier::High
    } else {
        tier
    };
    let req = ModelRequest {
        system_prompt: compiled.system_prompt,
        user_prompt: compiled.user_prompt,
        tier: effective_tier,
        timeout_secs: snap.profile.smart_timeout,
        temperature: snap.profile.temperature,
        max_tokens: if is_expert_skill {
            snap.profile.max_tokens.max(1200)
        } else {
            snap.profile.max_tokens
        },
        image_paths: Vec::new(),
        history_image_paths: history_images.clone(),
        attachment_paths: sandbox_attachments.clone(),
        enable_tools: is_expert_skill,
    };

    let resp = match st.model_manager.invoke(req).await {
        Ok(r) => r,
        Err(e) => {
            return Json(json!({
                "ok": false,
                "error": format!("实时模型生成失败（严禁使用写死模板兜底）：{e}"),
                "trust_zone": zone,
                "tier": tier.as_str(),
                "effort": tier.effort_str(),
                "skill_used": skill.name,
                "runtime_epoch": snap.epoch,
            }));
        }
    };

    let mut escalated = false;
    let mut plan = match parse_llm_reply_json(
        &resp.text,
        &turn,
        effective_tier,
        format!("{}:{}", resp.provider_id, resp.model_name),
        skill.name.clone(),
        resp.latency_ms,
    ) {
        Ok(p) => p,
        Err(e) => {
            return Json(json!({
                "ok": false,
                "error": e.to_string(),
                "trust_zone": zone,
                "tier": tier.as_str(),
                "effort": tier.effort_str(),
                "skill_used": skill.name,
            }));
        }
    };

    if plan.escalate
        && matches!(tier, RouteTier::Low | RouteTier::Medium)
        && target_policy != "economy"
    {
        let esc_tier = RouteTier::High;
        let (esc_recent, esc_history_images) = st
            .memory
            .recent_turns_with_media(&payload.channel_id, &payload.target_name, esc_tier.history_window())
            .unwrap_or_default();
        let esc_compiled = st.compiler.compile(
            zone,
            &mem_snap,
            &payload.channel_id,
            &payload.target_name,
            &payload.chat_type,
            "",
            &esc_recent,
            &UntrustedData::new(
                format!("{}:{}:{}", payload.channel_id, payload.chat_type, payload.target_name),
                &payload.text,
            ),
            snap.capabilities.supports_vision,
            esc_tier,
            &cfg.default_ai_tag,
        );
        let esc_req = ModelRequest {
            system_prompt: esc_compiled.system_prompt,
            user_prompt: esc_compiled.user_prompt,
            tier: esc_tier,
            timeout_secs: snap.profile.smart_timeout,
            temperature: snap.profile.temperature,
            max_tokens: snap.profile.max_tokens,
            image_paths: Vec::new(),
            history_image_paths: esc_history_images,
            attachment_paths: sandbox_attachments,
            enable_tools: is_expert_skill,
        };
        if let Ok(esc_resp) = st.model_manager.invoke(esc_req).await {
            if let Ok(esc_plan) = parse_llm_reply_json(
                &esc_resp.text,
                &turn,
                esc_tier,
                format!("{}:{}", esc_resp.provider_id, esc_resp.model_name),
                skill.name.clone(),
                resp.latency_ms + esc_resp.latency_ms,
            ) {
                plan = esc_plan;
                escalated = true;
            }
        }
    }

    if plan.skip {
        return Json(json!({
            "ok": true,
            "skipped": true,
            "skip_reason": plan.skip_reason,
            "trust_zone": zone,
            "tier": plan.tier,
            "effort": plan.effort,
            "skill_used": plan.skill_used,
            "engine": plan.engine,
            "bubbles": [],
            "quality_warnings": [],
            "mentions": [],
            "meme_text": "",
            "meme_path": null,
            "latency_ms": plan.latency_ms,
            "escalated": escalated,
            "runtime_epoch": snap.epoch,
        }));
    }

    let checked = match st.persona.inspect_outbound_bubbles_with_cap(
        &plan.bubbles,
        "wechat-auto",
        zone == TrustZoneKind::UntrustedZone,
        if is_expert_skill { Some(1400) } else { None },
    ) {
        Ok(r) => r,
        Err(e) => {
            return Json(json!({
                "ok": false,
                "error": format!("人设与安全质检拦截：{e}"),
                "trust_zone": zone,
                "tier": plan.tier,
                "effort": plan.effort,
                "skill_used": plan.skill_used,
            }));
        }
    };

    let meme_path = if !plan.meme_text.is_empty() {
        generate_meme_card(
            &st.meme_dir,
            st.avatar_path.as_deref(),
            &plan.meme_text,
            &plan.meme_expr,
        )
        .ok()
        .map(|p| p.display().to_string())
    } else {
        None
    };

    Json(json!({
        "ok": true,
        "trust_zone": zone,
        "tier": plan.tier,
        "effort": plan.effort,
        "skill_used": plan.skill_used,
        "engine": plan.engine,
        "bubbles": checked.sanitized_bubbles,
        "quality_warnings": checked.warnings,
        "mentions": plan.mentions,
        "meme_text": plan.meme_text,
        "meme_path": meme_path,
        "latency_ms": plan.latency_ms,
        "escalated": escalated,
        "runtime_epoch": snap.epoch,
    }))
}

fn normalize_model_policy(raw: &str) -> String {
    match raw.trim().to_lowercase().as_str() {
        "economy" => "economy".into(),
        "flagship" => "flagship".into(),
        _ => "balanced".into(),
    }
}

#[derive(Deserialize)]
struct McpSettingsPayload {
    enabled: Option<bool>,
    mode: Option<String>,
    execution_mode: Option<String>,
    lease_ttl_secs: Option<u64>,
    human_takeover_pause: Option<bool>,
    privacy_mask_enabled: Option<bool>,
    privacy_masked_apps: Option<Vec<String>>,
    shell_policy: Option<String>,
    confirm_high_risk: Option<bool>,
    default_max_edge: Option<u32>,
    default_image_format: Option<String>,
}

async fn api_mcp_post(
    State(st): State<Arc<ControlPlaneState>>,
    headers: axum::http::HeaderMap,
    body: Json<Value>,
) -> Response {
    yuzu_mcp::handle_mcp_post(State(st.mcp.clone()), headers, body).await
}

async fn api_mcp_delete(
    State(st): State<Arc<ControlPlaneState>>,
    headers: axum::http::HeaderMap,
) -> Response {
    yuzu_mcp::handle_mcp_delete(State(st.mcp.clone()), headers).await
}

async fn api_mcp_status(State(st): State<Arc<ControlPlaneState>>) -> Json<Value> {
    let cfg = st.config_store.get();
    let arb = st.mcp.arbitrator.status_snapshot();
    let tools_count = yuzu_mcp::tools::tool_definitions()
        .as_array()
        .map(|a| a.len())
        .unwrap_or(0);
    Json(json!({
        "ok": true,
        "endpoint": format!("http://127.0.0.1:{}/mcp", cfg.port),
        "protocol_version": yuzu_mcp::MCP_PROTOCOL_VERSION,
        "tools_count": tools_count,
        "active_sessions": st.mcp.active_session_count(),
        "config": cfg.mcp.to_public_json(),
        "arbitrator": arb,
    }))
}

async fn api_mcp_update_settings(
    State(st): State<Arc<ControlPlaneState>>,
    Json(payload): Json<McpSettingsPayload>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let updated = st
        .config_store
        .update(|c| {
            if let Some(v) = payload.enabled {
                c.mcp.enabled = v;
            }
            if let Some(ref m) = payload.mode {
                let low = m.trim().to_lowercase();
                if matches!(low.as_str(), "hybrid" | "desktop-mcp" | "wechat") {
                    c.mcp.mode = low;
                }
            }
            if let Some(ref em) = payload.execution_mode {
                let low = em.trim().to_lowercase();
                if matches!(low.as_str(), "drive" | "background" | "guide" | "dry_run") {
                    c.mcp.execution_mode = low;
                }
            }
            if let Some(ttl) = payload.lease_ttl_secs {
                c.mcp.lease_ttl_secs = ttl.clamp(10, 600);
            }
            if let Some(v) = payload.human_takeover_pause {
                c.mcp.human_takeover_pause = v;
            }
            if let Some(v) = payload.privacy_mask_enabled {
                c.mcp.privacy_mask_enabled = v;
            }
            if let Some(ref apps) = payload.privacy_masked_apps {
                c.mcp.privacy_masked_apps = apps
                    .iter()
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect();
            }
            if let Some(ref sp) = payload.shell_policy {
                let low = sp.trim().to_lowercase();
                if matches!(low.as_str(), "strict_landlock" | "container_bash") {
                    c.mcp.shell_policy = low;
                }
            }
            if let Some(v) = payload.confirm_high_risk {
                c.mcp.confirm_high_risk = v;
            }
            if let Some(me) = payload.default_max_edge {
                c.mcp.default_max_edge = if me == 0 { 0 } else { me.clamp(640, 2560) };
            }
            if let Some(ref fmt) = payload.default_image_format {
                let low = fmt.trim().to_lowercase();
                if matches!(low.as_str(), "jpeg" | "png") {
                    c.mcp.default_image_format = low;
                }
            }
        })
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "ok": false, "error": e.to_string() }))))?;

    Ok(Json(json!({
        "ok": true,
        "config": updated.mcp.to_public_json(),
    })))
}

async fn api_mcp_rotate_token(
    State(st): State<Arc<ControlPlaneState>>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let updated = st
        .config_store
        .update(|c| {
            let raw = uuid::Uuid::new_v4().simple().to_string();
            c.mcp.auth_token = format!("mochi_mcp_{raw}");
        })
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "ok": false, "error": e.to_string() }))))?;

    Ok(Json(json!({
        "ok": true,
        "auth_token": updated.mcp.auth_token,
        "config": updated.mcp.to_public_json(),
    })))
}

async fn api_mcp_emergency_stop(State(st): State<Arc<ControlPlaneState>>) -> Json<Value> {
    st.mcp.arbitrator.trigger_emergency_stop();
    yuzu_desktop::release_all_modifiers().await;
    st.memory.add_trace_event(
        "mcp",
        "estop",
        "warn",
        "mcp_safety",
        "OS MCP",
        "控制台已触发一键急停：所有外部 MCP 写操作已硬拦截，修饰键已强制释放",
        "{}",
    );
    Json(json!({
        "ok": true,
        "arbitrator": st.mcp.arbitrator.status_snapshot(),
    }))
}

async fn api_mcp_emergency_clear(State(st): State<Arc<ControlPlaneState>>) -> Json<Value> {
    st.mcp.arbitrator.clear_emergency_stop();
    st.memory.add_trace_event(
        "mcp",
        "estop",
        "info",
        "mcp_safety",
        "OS MCP",
        "控制台已人工解除 MCP 急停状态",
        "{}",
    );
    Json(json!({
        "ok": true,
        "arbitrator": st.mcp.arbitrator.status_snapshot(),
    }))
}

async fn api_mcp_release_lease(State(st): State<Arc<ControlPlaneState>>) -> Json<Value> {
    st.mcp.arbitrator.release_lease();
    Json(json!({
        "ok": true,
        "arbitrator": st.mcp.arbitrator.status_snapshot(),
    }))
}
