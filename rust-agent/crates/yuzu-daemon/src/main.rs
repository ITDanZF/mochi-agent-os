//! Mochi Personal Agent OS (`yuzu-agent` single binary):
//! - Platform-agnostic microkernel (`ChannelDriver` pool + `CanonicalEvent` + `ActionIntent`)
//! - Strict whitelist enforcement per channel
//! - Mandatory Skill-driven LIVE generation for every reply (ZERO canned fallback templates)
//! - 4-tier Gemini Neon difficulty routing (`low` / `medium` / `high` / `xhigh`)
//! - Compile-time CaMeL Trust Zone isolation (`OwnerZone` vs `UntrustedZone`)
//! - Driver #1: `WeChatDriver` (Single-Writer `UiActor` + unread red-dot scan + anti-misroute guard)

use anyhow::{Context, Result};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use tracing::{error, info, warn};
use yuzu_channel_wechat::{generate_meme_card, WeChatDriver};
use yuzu_control_plane::{build_router, ControlPlaneState};
use yuzu_core::{
    append_ai_tag, classify_tier, compute_reading_delay_ms, compute_typing_supplement_ms,
    detect_sensitive_intent, parse_llm_reply_json, trust::classify_trust_zone, ActionIntent,
    CanonicalEvent, ChannelDriver, ConfigStore, ContextCompiler, DriverStatus, IncomingTurn,
    MonitorTarget, OwnerZone, PeerAiAssessment, PeerAiDisposition, PeerAiTracker, PersonaEngine,
    RouteTier, TrustContext, TrustZoneKind, UntrustedData, UntrustedZone, VoiceCapabilityContext,
};
use yuzu_memory::BrainMemoryStore;
use yuzu_models::{
    sanitize_text_for_speech, EdgeFreeTtsProvider, ModelRequest, ModelRuntimeManager, TtsProvider,
    TtsRequest,
};
use yuzu_sandbox::SandboxExecutor;
use yuzu_skills::SkillRegistry;

#[derive(Debug, Clone)]
struct LaneEvent {
    trace_id: String,
    dedup_hash: String,
    extra_dedup_hashes: Vec<String>,
    channel_id: String,
    target: MonitorTarget,
    text: String,
    image_paths: Vec<String>,
    attachment_paths: Vec<String>,
    senders: Vec<String>,
    explicit_mention: bool,
    inbound_has_voice: bool,
}

fn mark_all_seen(memory: &BrainMemoryStore, ev: &LaneEvent) {
    let _ = memory.mark_seen(&ev.channel_id, &ev.dedup_hash, &ev.target.name);
    for h in &ev.extra_dedup_hashes {
        let _ = memory.mark_seen(&ev.channel_id, h, &ev.target.name);
    }
}

/// Heuristic: detects when a human message looks like the start or middle of a multi-bubble thought
/// (short fragment without ending punctuation, or trailing cliffhanger cue like "想整点" / "结果" / "然后").
fn looks_incomplete_thought(text: &str) -> bool {
    let t = text.trim();
    if t.is_empty() {
        return false;
    }
    let char_len = t.chars().count();
    const CONTINUATION_TAILS: &[&str] = &[
        "想整点", "结果", "然后", "但是", "不过", "因为", "所以", "就是", "其实", "而且",
        "准备", "打算", "发现", "好像", "感觉", "顺便", "另外", "还有", "突然",
        "，", ",", "、", "…", "...", "：", ":",
    ];
    if CONTINUATION_TAILS.iter().any(|tail| t.ends_with(tail)) {
        return true;
    }
    let ends_terminal = t.ends_with('。')
        || t.ends_with('？')
        || t.ends_with('?')
        || t.ends_with('！')
        || t.ends_with('!')
        || t.ends_with('～')
        || t.ends_with('~');
    char_len <= 14 && !ends_terminal
}

/// Returns `true` when the latest incoming bubble is a pure image/screenshot without accompanying
/// human explanation text (humans often follow up 4~10s later with a question about the image).
fn is_image_only_bubble(text: &str, has_images: bool) -> bool {
    if !has_images {
        return false;
    }
    let stripped = text
        .replace("[对方发来一张表情包/图片]", "")
        .replace("[图片]", "")
        .replace("[动画表情]", "");
    let cleaned = stripped
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with("[对方发来表情包/图片"))
        .collect::<Vec<_>>()
        .join("");
    cleaned.chars().count() <= 4
}

fn is_material_dump_bubble(text: &str, has_images: bool, has_attachments: bool) -> bool {
    if has_attachments || is_image_only_bubble(text, has_images) {
        return true;
    }
    let t = text.trim();
    t.chars().count() >= 80
        || t.contains("【通知】")
        || t.contains("【紧急通知】")
        || t.contains("@所有人")
        || !yuzu_core::ingest::extract_urls_from_text(t).is_empty()
}

fn compute_debounce_window(chat_type: &str, latest_text: &str, material_dump: bool) -> (Duration, Duration) {
    if material_dump {
        return if chat_type == "group" {
            (Duration::from_secs(9), Duration::from_secs(20))
        } else {
            (Duration::from_secs(9), Duration::from_secs(22))
        };
    }
    let incomplete = looks_incomplete_thought(latest_text);
    if chat_type == "group" {
        let quiet = if incomplete {
            Duration::from_secs(9)
        } else {
            Duration::from_secs(5)
        };
        (quiet, Duration::from_secs(16))
    } else {
        let quiet = if incomplete {
            Duration::from_millis(4500)
        } else {
            Duration::from_millis(2500)
        };
        (quiet, Duration::from_secs(10))
    }
}

const EXPERT_SKILL_NAME: &str = "wechat-expert-advisor";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ExpertTrigger {
    None,
    ExplicitOff,
    ExplicitOnOnly,
    ExplicitOnWithQuery,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ExpertSessionState {
    Armed(Instant),
    CompletedJustNow(Instant),
}

#[derive(Default)]
struct ExpertModeTracker {
    sessions: HashMap<String, ExpertSessionState>,
}

impl ExpertModeTracker {
    const ARMED_TTL: Duration = Duration::from_secs(15 * 60);
    const FOLLOWUP_TTL: Duration = Duration::from_secs(20 * 60);

    fn arm(&mut self, key: &str) {
        self.sessions
            .insert(key.to_string(), ExpertSessionState::Armed(Instant::now()));
    }

    fn mark_completed(&mut self, key: &str) {
        self.sessions.insert(
            key.to_string(),
            ExpertSessionState::CompletedJustNow(Instant::now()),
        );
    }

    fn clear(&mut self, key: &str) {
        self.sessions.remove(key);
    }

    fn take_armed(&mut self, key: &str) -> bool {
        if let Some(ExpertSessionState::Armed(t)) = self.sessions.get(key).copied() {
            self.sessions.remove(key);
            return t.elapsed() <= Self::ARMED_TTL;
        }
        false
    }

    fn is_completed_just_now(&mut self, key: &str) -> bool {
        if let Some(ExpertSessionState::CompletedJustNow(t)) = self.sessions.get(key).copied() {
            if t.elapsed() <= Self::FOLLOWUP_TTL {
                return true;
            }
            self.sessions.remove(key);
        }
        false
    }
}

fn detect_expert_trigger(text: &str, has_images: bool) -> ExpertTrigger {
    let t = text.trim();
    let low = t.to_lowercase();
    const OFF_CUES: &[&str] = &[
        "关闭专家模式",
        "退出专家模式",
        "结束专家模式",
        "取消专家模式",
        "不用专家模式",
        "/expert off",
    ];
    if OFF_CUES.iter().any(|c| low.contains(c)) {
        return ExpertTrigger::ExplicitOff;
    }

    let mentions_expert = t.contains("专家模式") || low.starts_with("/expert");
    if !mentions_expert {
        return ExpertTrigger::None;
    }

    let mut remainder = low
        .replace("/expert on", "")
        .replace("/expert", "")
        .replace("专家模式", "");
    for filler in [
        "请帮我", "帮我", "请你", "麻烦", "给我", "我要", "我想", "我想用", "我想开启",
        "开启", "启动", "打开", "启用", "进入", "切换到", "切换", "使用", "采用",
        "回复我", "回复", "回答我", "回答", "一下", "吧", "呀", "哦", "呢", "的",
        "用", "来", "请", "把", "现在", "开始", "模式", "on",
    ] {
        remainder = remainder.replace(filler, "");
    }
    let substantive: String = remainder
        .chars()
        .filter(|c| !c.is_whitespace() && !matches!(c, '，' | '。' | ',' | '.' | '！' | '!' | '？' | '?' | '：' | ':' | '～' | '~' | '“' | '”' | '"' | '（' | '）' | '(' | ')'))
        .collect();

    if !has_images && substantive.chars().count() <= 2 {
        ExpertTrigger::ExplicitOnOnly
    } else {
        ExpertTrigger::ExplicitOnWithQuery
    }
}

fn format_expert_ai_tag(base_tag: &str) -> String {
    let stripped = base_tag
        .trim()
        .trim_matches(|c| matches!(c, '【' | '】' | '[' | ']'))
        .trim();
    if stripped.is_empty() {
        "【专家模式】".into()
    } else if stripped.contains("专家模式") {
        format!("【{stripped}】")
    } else {
        format!("【{stripped} · 专家模式】")
    }
}

/// Formats actionable, root-cause-specific diagnostics for OwnerZone generation failures.
fn format_owner_generation_error(err: &str) -> String {
    let low = err.to_lowercase();
    if err.contains("超时") || low.contains("timeout") || low.contains("timed out") {
        format!(
            "本次模型响应超时（{err}）。\n多半是复杂看图推理耗时较长或临时网络波动，登录态正常无需重登；你直接继续补充或让我再看一遍即可。"
        )
    } else if err.contains("登录")
        || err.contains("授权")
        || low.contains("unauthorized")
        || low.contains("unauthenticated")
        || low.contains("401")
        || low.contains("login")
    {
        format!(
            "模型授权或登录态异常（{err}）。\n请前往 http://127.0.0.1:18765/ 重新登录 Neon (agy) 或切换其他在线模型。"
        )
    } else if err.contains("代理")
        || low.contains("proxy")
        || low.contains("connect")
        || low.contains("tls")
        || low.contains("dns")
    {
        format!(
            "模型网络/代理连接异常（{err}）。\n请检查本机代理状态，或前往 http://127.0.0.1:18765/ 检查模型健康状态。"
        )
    } else {
        format!(
            "实时生成失败：{err}\n可前往 http://127.0.0.1:18765/ 实时监控日志查看完整排障详情。"
        )
    }
}

/// Triple Anti-Loop Circuit Breaker:
/// 1) Self-echo filter (drops inbound OCR echoes of our own recent outbound bubbles)
/// 2) Group 5-minute unprompted reply cap (prevents bot-vs-bot or chatterbox loops)
/// 3) Cooldown enforcement (still lets explicit @mentions summon the agent promptly)
#[derive(Default)]
struct AntiLoopGuard {
    recent_outbound: HashMap<String, Vec<(Instant, String)>>,
    group_unprompted_ts: HashMap<String, Vec<Instant>>,
}

impl AntiLoopGuard {
    const SELF_ECHO_TTL: Duration = Duration::from_secs(300);
    const GROUP_WINDOW: Duration = Duration::from_secs(300);
    const MAX_UNPROMPTED_GROUP_REPLIES_5M: usize = 4;

    fn normalize_echo(s: &str) -> String {
        s.chars()
            .filter(|c| !c.is_whitespace() && !matches!(c, '，' | '。' | ',' | '.' | '！' | '!' | '？' | '?' | '～' | '~'))
            .collect()
    }

    fn record_outbound(&mut self, key: &str, bubbles: &[String], count_as_unprompted_group: bool) {
        let now = Instant::now();
        let entry = self.recent_outbound.entry(key.to_string()).or_default();
        entry.retain(|(t, _)| now.duration_since(*t) <= Self::SELF_ECHO_TTL);
        for b in bubbles {
            for line in b.lines() {
                let norm = Self::normalize_echo(line);
                if norm.chars().count() >= 5 {
                    entry.push((now, norm));
                }
            }
        }
        if entry.len() > 24 {
            let drain = entry.len() - 24;
            entry.drain(0..drain);
        }
        if count_as_unprompted_group {
            let ts = self.group_unprompted_ts.entry(key.to_string()).or_default();
            ts.retain(|t| now.duration_since(*t) <= Self::GROUP_WINDOW);
            ts.push(now);
        }
    }

    fn is_recent_self_echo(&mut self, key: &str, incoming: &str) -> bool {
        let norm_in = Self::normalize_echo(incoming);
        if norm_in.chars().count() < 6 {
            return false;
        }
        let now = Instant::now();
        let Some(list) = self.recent_outbound.get_mut(key) else {
            return false;
        };
        list.retain(|(t, _)| now.duration_since(*t) <= Self::SELF_ECHO_TTL);
        list.iter().any(|(_, sent)| {
            *sent == norm_in
                || (norm_in.chars().count() >= 8 && sent.contains(&norm_in))
                || (sent.chars().count() >= 8 && norm_in.contains(sent.as_str()))
        })
    }

    /// Returns `Some(count)` if unprompted group replies exceeded the 5-minute anti-loop cap.
    fn check_group_budget_exceeded(&mut self, key: &str, explicit_mention: bool) -> Option<usize> {
        if explicit_mention {
            return None;
        }
        let now = Instant::now();
        let ts = self.group_unprompted_ts.entry(key.to_string()).or_default();
        ts.retain(|t| now.duration_since(*t) <= Self::GROUP_WINDOW);
        if ts.len() >= Self::MAX_UNPROMPTED_GROUP_REPLIES_5M {
            Some(ts.len())
        } else {
            None
        }
    }
}

struct LaneDispatcher {
    lanes: tokio::sync::Mutex<HashMap<String, mpsc::Sender<LaneEvent>>>,
    drivers: Arc<HashMap<String, Arc<dyn ChannelDriver>>>,
    state: Arc<ControlPlaneState>,
    sandbox: Arc<SandboxExecutor>,
    cooldowns: Arc<Mutex<HashMap<String, Instant>>>,
    anti_loop: Arc<Mutex<AntiLoopGuard>>,
    expert_tracker: Arc<Mutex<ExpertModeTracker>>,
    peer_ai_tracker: Arc<Mutex<PeerAiTracker>>,
    in_flight: Arc<Mutex<HashSet<String>>>,
    requeue_tx: mpsc::UnboundedSender<CanonicalEvent>,
    cancel: CancellationToken,
}

impl LaneDispatcher {
    fn new(
        drivers: Arc<HashMap<String, Arc<dyn ChannelDriver>>>,
        state: Arc<ControlPlaneState>,
        sandbox: Arc<SandboxExecutor>,
        requeue_tx: mpsc::UnboundedSender<CanonicalEvent>,
        cancel: CancellationToken,
    ) -> Self {
        Self {
            lanes: tokio::sync::Mutex::new(HashMap::new()),
            drivers,
            state,
            sandbox,
            cooldowns: Arc::new(Mutex::new(HashMap::new())),
            anti_loop: Arc::new(Mutex::new(AntiLoopGuard::default())),
            expert_tracker: Arc::new(Mutex::new(ExpertModeTracker::default())),
            peer_ai_tracker: Arc::new(Mutex::new(PeerAiTracker::default())),
            in_flight: Arc::new(Mutex::new(HashSet::new())),
            requeue_tx,
            cancel,
        }
    }

    fn try_claim_in_flight(&self, key: &str) -> bool {
        self.in_flight
            .lock()
            .expect("in_flight lock")
            .insert(key.to_string())
    }

    fn release_in_flight(&self, key: &str) {
        self.in_flight.lock().expect("in_flight lock").remove(key);
    }

    async fn dispatch(&self, ev: LaneEvent) {
        let lane_key = format!("{}::{}", ev.channel_id, ev.target.name);
        let mut guard = self.lanes.lock().await;
        let tx = guard
            .entry(lane_key.clone())
            .or_insert_with(|| {
                let (tx, mut rx) = mpsc::channel::<LaneEvent>(32);
                let drivers = self.drivers.clone();
                let state = self.state.clone();
                let sandbox = self.sandbox.clone();
                let cooldowns = self.cooldowns.clone();
                let anti_loop = self.anti_loop.clone();
                let expert_tracker = self.expert_tracker.clone();
                let peer_ai_tracker = self.peer_ai_tracker.clone();
                let in_flight = self.in_flight.clone();
                let requeue_tx = self.requeue_tx.clone();
                let cancel = self.cancel.clone();
                let lane_name = lane_key.clone();
                tokio::spawn(async move {
                    info!(lane = %lane_name, "spawned serial session lane");
                    loop {
                        tokio::select! {
                            _ = cancel.cancelled() => break,
                            maybe_ev = rx.recv() => {
                                let Some(first) = maybe_ev else { break };
                                let mut batch = vec![first];

                                // Adaptive Burst Debounce: wait for humans to finish multi-bubble thoughts
                                // (bypass for immediate Owner `/slash` commands).
                                let is_slash_cmd = batch[0].text.trim().starts_with('/');
                                if !is_slash_cmd {
                                    let batch_start = Instant::now();
                                    loop {
                                        if batch.len() >= 6 {
                                            break;
                                        }
                                        let latest_text = batch.last().map(|e| e.text.as_str()).unwrap_or("");
                                        let latest_material_dump = batch
                                            .last()
                                            .map(|e| {
                                                is_material_dump_bubble(
                                                    &e.text,
                                                    !e.image_paths.is_empty(),
                                                    !e.attachment_paths.is_empty(),
                                                )
                                            })
                                            .unwrap_or(false);
                                        let (quiet_dur, max_cap) = compute_debounce_window(
                                            &batch[0].target.chat_type,
                                            latest_text,
                                            latest_material_dump,
                                        );
                                        let elapsed = batch_start.elapsed();
                                        if elapsed >= max_cap {
                                            break;
                                        }
                                        let wait = quiet_dur.min(max_cap - elapsed);
                                        tokio::select! {
                                            _ = cancel.cancelled() => break,
                                            more = rx.recv() => {
                                                match more {
                                                    Some(next_ev) => {
                                                        batch.push(next_ev);
                                                    }
                                                    None => break,
                                                }
                                            }
                                            _ = tokio::time::sleep(wait) => {
                                                break;
                                            }
                                        }
                                    }
                                    if batch.len() > 1 {
                                        let merged_preview: String = batch
                                            .iter()
                                            .map(|e| e.text.trim())
                                            .filter(|s| !s.is_empty())
                                            .collect::<Vec<_>>()
                                            .join(" / ");
                                        state.memory.add_trace_event(
                                            &batch[0].channel_id,
                                            &batch[0].trace_id,
                                            "info",
                                            "debounce",
                                            &batch[0].target.name,
                                            &format!(
                                                "已聚合人类分段连发（合并 {} 条消息，缓冲 {:.1}s）：{}",
                                                batch.len(),
                                                batch_start.elapsed().as_secs_f32(),
                                                merged_preview
                                            ),
                                            &serde_json::json!({
                                                "merged_count": batch.len(),
                                                "wait_ms": batch_start.elapsed().as_millis(),
                                            })
                                            .to_string(),
                                        );
                                    }
                                }

                                // Coalesce batch into one unified LaneEvent and collect all in_flight keys
                                let mut flight_keys: Vec<String> = Vec::with_capacity(batch.len());
                                let mut iter = batch.into_iter();
                                let mut merged = iter.next().unwrap();
                                flight_keys.push(format!("{}::{}", merged.channel_id, merged.dedup_hash));
                                for extra in iter {
                                    flight_keys.push(format!("{}::{}", extra.channel_id, extra.dedup_hash));
                                    merged.extra_dedup_hashes.push(extra.dedup_hash);
                                    if !extra.text.trim().is_empty() {
                                        if !merged.text.trim().is_empty() {
                                            merged.text.push('\n');
                                        }
                                        merged.text.push_str(extra.text.trim());
                                    }
                                    for img in extra.image_paths {
                                        if !merged.image_paths.contains(&img) {
                                            merged.image_paths.push(img);
                                        }
                                    }
                                    for att in extra.attachment_paths {
                                        if !merged.attachment_paths.contains(&att) {
                                            merged.attachment_paths.push(att);
                                        }
                                    }
                                    for s in extra.senders {
                                        if !merged.senders.contains(&s) {
                                            merged.senders.push(s);
                                        }
                                    }
                                    merged.explicit_mention |= extra.explicit_mention;
                                    merged.inbound_has_voice |= extra.inbound_has_voice;
                                }

                                if let Some(driver) = drivers.get(&merged.channel_id) {
                                    handle_lane_event(&state, driver, &sandbox, &cooldowns, &anti_loop, &expert_tracker, &peer_ai_tracker, &requeue_tx, merged).await;
                                } else {
                                    warn!(channel = %merged.channel_id, "no registered driver for lane event");
                                }
                                let mut fl = in_flight.lock().expect("in_flight lock");
                                for fk in flight_keys {
                                    fl.remove(&fk);
                                }
                            }
                        }
                    }
                });
                tx
            })
            .clone();
        drop(guard);
        let flight_key = format!("{}::{}", ev.channel_id, ev.dedup_hash);
        if let Err(e) = tx.try_send(ev) {
            self.release_in_flight(&flight_key);
            warn!(error = %e, "session lane backpressure dropped duplicate event");
        }
    }
}

/// Identifies our own bot/system output in Owner self-chat (`文件传输助手`) so we never self-loop.
fn is_bot_reply_text(text: &str) -> bool {
    const MARKERS: &[&str] = &[
        "【Mochi Agent】",
        "【DeepSeek - Mochi】",
        "【Gemini - Mochi】",
        "【OpenAI - Mochi】",
        "【Claude - Mochi】",
        "【Mochi",
        "【Gemini",
        "自动回复]",
        "离线兜底]",
        "[Mochi",
        "[Neon -",
        "[Gemini",
        "[DeepSeek",
        "[AI -",
        "[Claude",
        "Mochi 主人指令列表",
        "Mochi 运行状态",
        "已写入长期记忆",
        "检索结果：",
        "未检索到包含",
        "沙箱执行完成",
        "沙箱执行被拦截",
        "已发现工作区技能",
        "全局模式已切换",
        "当前白名单",
        "已加入白名单",
        "已从白名单移除",
        "已设置我的微信昵称",
        "实时生成失败：",
    ];
    MARKERS.iter().any(|m| text.contains(m))
}

async fn handle_lane_event(
    state: &Arc<ControlPlaneState>,
    driver: &Arc<dyn ChannelDriver>,
    sandbox: &Arc<SandboxExecutor>,
    cooldowns: &Arc<Mutex<HashMap<String, Instant>>>,
    anti_loop: &Arc<Mutex<AntiLoopGuard>>,
    expert_tracker: &Arc<Mutex<ExpertModeTracker>>,
    peer_ai_tracker: &Arc<Mutex<PeerAiTracker>>,
    requeue_tx: &mpsc::UnboundedSender<CanonicalEvent>,
    mut ev: LaneEvent,
) {
    let cfg = state.config_store.get();
    let trace_id = ev.trace_id.clone();
    let zone = classify_trust_zone(&ev.target.name, &ev.target.chat_type, &cfg.owner_channels);
    let cd_key = format!("{}::{}", ev.channel_id, ev.target.name);

    // Anti-Loop Guard #1: drop self-echoes of our own recent outbound bubbles
    if anti_loop.lock().expect("anti_loop lock").is_recent_self_echo(&cd_key, &ev.text) {
        info!(channel = %ev.channel_id, target = %ev.target.name, "anti-loop dropped self-echo");
        mark_all_seen(&state.memory, &ev);
        state.memory.add_trace_event(
            &ev.channel_id,
            &trace_id,
            "info",
            "route",
            &ev.target.name,
            "防死循环拦截：检测到自身近期回复回声，已静默忽略",
            &serde_json::json!({"loop_blocked": true, "reason": "self_echo"}).to_string(),
        );
        return;
    }

    let urls = yuzu_core::ingest::extract_urls_from_text(&ev.text);
    if !urls.is_empty() {
        let offload_dir = state
            .meme_dir
            .parent()
            .map(|p| p.join("inbound_files"))
            .unwrap_or_else(|| PathBuf::from("/app/data/inbound_files"));
        for url in urls {
            match yuzu_core::ingest::fetch_url_safely(&url, &offload_dir).await {
                Ok(page) if page.blocked_reason.is_none() => {
                    let title_disp = if page.title.is_empty() { "网页正文" } else { &page.title };
                    ev.text.push_str(&format!(
                        "\n\n[第三方网页正文摘录 · {} ({})]\n{}",
                        title_disp, page.final_url, page.excerpt
                    ));
                    if let Some(p) = page.offloaded_path {
                        let ps = p.display().to_string();
                        if !ev.attachment_paths.contains(&ps) {
                            ev.attachment_paths.push(ps);
                        }
                    }
                    state.memory.add_trace_event(
                        &ev.channel_id,
                        &trace_id,
                        "info",
                        "detect",
                        &ev.target.name,
                        &format!("已安全抓取第三方网页正文：{}", title_disp),
                        &serde_json::json!({"url": page.final_url, "title": page.title}).to_string(),
                    );
                }
                Ok(page) => {
                    let reason = page.blocked_reason.unwrap_or_default();
                    ev.text.push_str(&format!("\n\n[第三方链接受限说明 ({url})：{reason}]"));
                    state.memory.add_trace_event(
                        &ev.channel_id,
                        &trace_id,
                        "warn",
                        "detect",
                        &ev.target.name,
                        &format!("第三方链接受限未抓取全文：{reason}"),
                        &serde_json::json!({"url": url, "reason": reason}).to_string(),
                    );
                }
                Err(e) => {
                    ev.text.push_str(&format!("\n\n[第三方链接安全拦截/访问失败 ({url})：{e}]"));
                    state.memory.add_trace_event(
                        &ev.channel_id,
                        &trace_id,
                        "warn",
                        "detect",
                        &ev.target.name,
                        &format!("第三方链接安全拦截或访问失败：{e}"),
                        &serde_json::json!({"url": url, "error": e.to_string()}).to_string(),
                    );
                }
            }
        }
    }

    let mut stored_media = ev.image_paths.clone();
    for att in &ev.attachment_paths {
        if !stored_media.contains(att) {
            stored_media.push(att.clone());
        }
    }
    let _ = state.memory.record_message_with_media(
        &ev.channel_id,
        &ev.target.name,
        "in",
        &ev.target.name,
        &ev.text,
        &stored_media,
    );

    state.memory.add_trace_event(
        &ev.channel_id,
        &trace_id,
        "info",
        "route",
        &ev.target.name,
        &format!(
            "进入会话队列：信任域={:?}，模式={} / 全局={}",
            zone, ev.target.reply_mode, cfg.global_mode
        ),
        &serde_json::json!({
            "zone": format!("{zone:?}"),
            "chat_type": ev.target.chat_type,
            "reply_mode": ev.target.reply_mode,
            "global_mode": cfg.global_mode,
            "trigger_mode": ev.target.trigger_mode,
            "explicit_mention": ev.explicit_mention,
        })
        .to_string(),
    );

    match zone {
        TrustZoneKind::OwnerZone => {
            let ctx = TrustContext::<OwnerZone>::owner(&trace_id, &ev.channel_id, &ev.target.name, "owner");
            handle_owner_zone_turn(&ctx, state, driver, sandbox, anti_loop, expert_tracker, peer_ai_tracker, requeue_tx, ev).await;
        }
        TrustZoneKind::UntrustedZone => {
            // Anti-Loop Guard #2: 5-minute unprompted group reply cap (prevents bot-vs-bot loops)
            if ev.target.chat_type == "group" {
                if let Some(count) = anti_loop
                    .lock()
                    .expect("anti_loop lock")
                    .check_group_budget_exceeded(&cd_key, ev.explicit_mention)
                {
                    warn!(target = %ev.target.name, count = count, "group anti-loop budget exceeded");
                    state.memory.add_trace_event(
                        &ev.channel_id,
                        &trace_id,
                        "info",
                        "route",
                        &ev.target.name,
                        &format!(
                            "触发群聊防刷屏/防死循环熔断（近 5 分钟已主动插话 {} 次，未明确 @我 时静默旁听）",
                            count
                        ),
                        &serde_json::json!({"loop_blocked": true, "count_5m": count}).to_string(),
                    );
                    mark_all_seen(&state.memory, &ev);
                    return;
                }
            }

            // Anti-Loop Guard #3: per-target cooldown (explicit @mention may bypass cooldown)
            if ev.target.cooldown_seconds > 0 && !ev.explicit_mention {
                let map = cooldowns.lock().expect("cooldown lock");
                if let Some(prev) = map.get(&cd_key) {
                    let elapsed = prev.elapsed().as_secs();
                    if elapsed < ev.target.cooldown_seconds {
                        info!(
                            channel = %ev.channel_id,
                            target = %ev.target.name,
                            cooldown_s = ev.target.cooldown_seconds,
                            "cooldown active, skipping burst reply"
                        );
                        state.memory.add_trace_event(
                            &ev.channel_id,
                            &trace_id,
                            "info",
                            "route",
                            &ev.target.name,
                            &format!(
                                "触发冷却静默跳过（距上次 {}s < 冷却阈值 {}s）",
                                elapsed, ev.target.cooldown_seconds
                            ),
                            &serde_json::json!({"skipped": true, "elapsed_s": elapsed, "cooldown_s": ev.target.cooldown_seconds}).to_string(),
                        );
                        mark_all_seen(&state.memory, &ev);
                        return;
                    }
                }
            }

            // Compile-time CaMeL isolation: `sandbox` is NOT passed into the untrusted handler!
            let ctx = TrustContext::<UntrustedZone>::untrusted(
                &trace_id,
                &ev.channel_id,
                &ev.target.name,
                "peer",
            );
            handle_untrusted_zone_turn(&ctx, state, driver, cooldowns, anti_loop, expert_tracker, peer_ai_tracker, ev).await;
        }
    }
}

/// Zone 0 (Owner Privileged Domain): deterministic OS control commands + Skill-driven live replies.
async fn handle_owner_zone_turn(
    ctx: &TrustContext<OwnerZone>,
    state: &Arc<ControlPlaneState>,
    driver: &Arc<dyn ChannelDriver>,
    sandbox: &Arc<SandboxExecutor>,
    anti_loop: &Arc<Mutex<AntiLoopGuard>>,
    expert_tracker: &Arc<Mutex<ExpertModeTracker>>,
    peer_ai_tracker: &Arc<Mutex<PeerAiTracker>>,
    requeue_tx: &mpsc::UnboundedSender<CanonicalEvent>,
    ev: LaneEvent,
) {
    let trimmed = ev.text.trim();
    let cfg = state.config_store.get();
    let tag = if cfg.default_ai_tag.is_empty() {
        "【Mochi Agent】".to_string()
    } else {
        cfg.default_ai_tag.clone()
    };

    let send_owner_reply = |msg: String| {
        let channel_id = ev.channel_id.clone();
        let target_name = ev.target.name.clone();
        let dedup_hash = ev.dedup_hash.clone();
        let driver = driver.clone();
        let memory = state.memory.clone();
        async move {
            let _ = memory.record_message(&channel_id, &target_name, "out", "Mochi", &msg);
            let intent = ActionIntent::SendReply {
                thread_id: target_name.clone(),
                thread_title: target_name.clone(),
                segments: vec![msg],
                mentions: Vec::new(),
                attachments: Vec::new(),
                ai_tag: None,
                voice_wav_path: None,
                voice_duration_secs: None,
            };
            match driver.execute(intent).await {
                Ok(_) => {
                    let _ = memory.mark_seen(&channel_id, &dedup_hash, &target_name);
                }
                Err(e) => {
                    warn!(error = %e, target = %target_name, "failed replying in OwnerZone");
                }
            }
        }
    };

    if trimmed == "/help" || trimmed == "帮助" || trimmed == "Mochi帮助" {
        let help = format!(
            "Mochi 主人指令列表（Mochi Agent OS · Zone 0）：\n\
             • /status — 查看激活模型、驱动状态、默认技能与记忆统计\n\
             • /remember <内容> 或 记住：<内容> — 写入 MEMORY.md\n\
             • /search <关键词> — 全文检索历史记录\n\
             • /skills — 查看已加载的技能清单\n\
             • /exec <命令> — Landlock 隔离工作区执行\n\
             • /mode auto|draft|observe — 切换外部白名单会话模式\n\
             • /whitelist — 查看当前白名单列表\n\
             • /add_dm <好友名> — 添加私聊白名单（自动回复）\n\
             • /add_group <群名> — 添加群聊白名单（仅 @我 回复）\n\
             • /del <名称> — 从白名单移除\n\
             • /myname <微信昵称> — 设置你的微信昵称用于群聊 @我 匹配\n\
             • /fit — 按当前桌面分辨率自适应校准微信窗口到最佳 OCR 比例\n\
             • /voice [粤语|东北话|陕西话|台湾腔] <内容> — 免费 Edge-TTS 发送微信原生语音条\n\
             • 直接发「Mochi ...」或「/mochi ...」即可实时调用模型按难度生成回复\n\
             [{tag}]"
        );
        send_owner_reply(help).await;
        return;
    }

    if trimmed == "/fit" || trimmed == "/fitwindow" {
        match driver.fit_window().await {
            Ok(detail) => send_owner_reply(format!("{detail} [{tag}]")).await,
            Err(e) => send_owner_reply(format!("自适应校准微信窗口失败：{e} [{tag}]")).await,
        }
        return;
    }

    if let Some(voice_raw) = trimmed.strip_prefix("/voice ") {
        let mut rest = voice_raw.trim();
        let mut dialect: Option<String> = None;
        for d in ["粤语", "广东话", "东北话", "陕西话", "台湾腔", "普通话"] {
            if let Some(after) = rest.strip_prefix(d) {
                dialect = Some(d.to_string());
                rest = after.trim();
                break;
            }
        }
        if dialect.is_none() {
            dialect = detect_requested_dialect(rest);
        }
        if rest.is_empty() {
            send_owner_reply(format!("用法：/voice [粤语|东北话|陕西话|台湾腔] <要说的内容> [{tag}]")).await;
            return;
        }
        let tts = EdgeFreeTtsProvider::new(&cfg.voice.default_voice);
        let req = TtsRequest {
            text: rest.to_string(),
            dialect: dialect.clone(),
            voice_override: None,
            max_chars: cfg.voice.max_voice_chars,
            timeout_secs: cfg.voice.timeout_secs,
        };
        match tts.synthesize(&req).await {
            Ok(out) => {
                let intent = ActionIntent::SendReply {
                    thread_id: ev.target.name.clone(),
                    thread_title: ev.target.name.clone(),
                    segments: Vec::new(),
                    mentions: Vec::new(),
                    attachments: Vec::new(),
                    ai_tag: None,
                    voice_wav_path: Some(out.wav_path),
                    voice_duration_secs: Some(out.duration_secs),
                };
                match driver.execute(intent).await {
                    Ok(_) => {
                        let _ = state.memory.record_message(
                            &ev.channel_id,
                            &ev.target.name,
                            "out",
                            "Mochi",
                            &format!("[语音回复 · {} {:.1}s] {}", out.voice_id, out.duration_secs, out.spoken_text),
                        );
                        mark_all_seen(&state.memory, &ev);
                    }
                    Err(e) => {
                        send_owner_reply(format!("语音发送失败：{e} [{tag}]")).await;
                    }
                }
            }
            Err(e) => {
                send_owner_reply(format!("Edge-TTS 合成失败：{e} [{tag}]")).await;
            }
        }
        return;
    }

    if trimmed == "/status" {
        let snap = state.model_manager.active_snapshot();
        let stats = state.memory.stats();
        let drivers = state.drivers.read().expect("drivers lock").clone();
        let drv_summary: Vec<String> = drivers
            .values()
            .map(|d| format!("{}:{:?}", d.channel_id, d.status))
            .collect();
        let msg = format!(
            "Mochi 运行状态（Mochi Agent OS · Rust）：\n\
             • 激活模型：{}（Epoch #{} · 实时生成模式）\n\
             • 已挂载驱动：{}\n\
             • 默认回复技能：{}\n\
             • 外部模式：{} ｜ 心跳：{} 次\n\
             • 历史消息：{} 条 ｜ 技能总数：{} 个\n\
             [{tag}]",
            snap.provider_id,
            snap.epoch,
            drv_summary.join(", "),
            cfg.default_reply_skill,
            cfg.global_mode,
            state.heartbeat_count.load(Ordering::Relaxed),
            stats.total_messages,
            state.skills.list().len(),
        );
        send_owner_reply(msg).await;
        return;
    }

    if trimmed == "/skills" {
        let names: Vec<String> = state.skills.list().into_iter().map(|s| s.name).collect();
        let msg = format!(
            "已发现工作区技能（共 {} 个，当前默认回复技能：{}）：\n{}\n[{tag}]",
            names.len(),
            cfg.default_reply_skill,
            if names.is_empty() { "（暂无）".into() } else { names.join("、") }
        );
        send_owner_reply(msg).await;
        return;
    }

    if trimmed == "/whitelist" {
        let lines: Vec<String> = cfg
            .targets
            .iter()
            .map(|t| {
                format!(
                    "• {} [{}] {} / {}",
                    t.name,
                    if t.chat_type == "group" { "群聊" } else { "私聊" },
                    if t.enabled { &t.reply_mode } else { "已停用" },
                    if t.trigger_mode == "all" { "全回" } else { "仅@我/关键词" }
                )
            })
            .collect();
        let msg = format!(
            "当前白名单（全局总闸：{} ｜ 我的昵称：{}）：\n{}\n[{tag}]",
            cfg.global_mode,
            if cfg.self_wechat_name.is_empty() { "未设置" } else { &cfg.self_wechat_name },
            lines.join("\n")
        );
        send_owner_reply(msg).await;
        return;
    }

    if let Some(nick) = trimmed.strip_prefix("/myname ") {
        let clean = nick.trim().to_string();
        if !clean.is_empty() {
            let _ = state.config_store.update(|c| c.self_wechat_name = clean.clone());
            send_owner_reply(format!("已设置我的微信昵称：{clean}（群聊将自动识别 @{clean}） [{tag}]")).await;
            return;
        }
    }

    if let Some(dm_name) = trimmed.strip_prefix("/add_dm ") {
        let name = dm_name.trim().to_string();
        if !name.is_empty() {
            let _ = state.config_store.update(|c| {
                let item = MonitorTarget {
                    name: name.clone(),
                    channel_id: "wechat".into(),
                    chat_type: "user".into(),
                    enabled: true,
                    reply_mode: "auto".into(),
                    trigger_mode: "all".into(),
                    triggers: Vec::new(),
                    important_keywords: vec!["重要".into(), "救命".into()],
                    cooldown_seconds: 6,
                    custom_note: "私聊白名单好友".into(),
                    skill_name: String::new(),
                    model_policy: "balanced".into(),
                    ai_tag: c.default_ai_tag.clone(),
                    multi_bubble: true,
                    enable_mentions: false,
                    enable_memes: true,
                    enable_scroll_catchup: true,
                    introduced: false,
                    auto_expert_on_serious: None,
                    allow_voice_reply: None,
                };
                if let Some(ex) = c.targets.iter_mut().find(|t| t.name == name) {
                    *ex = item;
                } else {
                    c.targets.push(item);
                }
            });
            send_owner_reply(format!("已加入白名单（私聊全自动）：{name} [{tag}]")).await;
            return;
        }
    }

    if let Some(grp_name) = trimmed.strip_prefix("/add_group ") {
        let name = grp_name.trim().to_string();
        if !name.is_empty() {
            let _ = state.config_store.update(|c| {
                let mut triggers = vec!["@Mochi".to_string(), "Mochi".to_string()];
                if !c.self_wechat_name.trim().is_empty() {
                    triggers.insert(0, format!("@{}", c.self_wechat_name.trim()));
                }
                let item = MonitorTarget {
                    name: name.clone(),
                    channel_id: "wechat".into(),
                    chat_type: "group".into(),
                    enabled: true,
                    reply_mode: "auto".into(),
                    trigger_mode: "keyword".into(),
                    triggers,
                    important_keywords: vec!["@所有人".into(), "重要".into(), "通知".into()],
                    cooldown_seconds: 10,
                    custom_note: "群聊白名单（仅@我回复）".into(),
                    skill_name: String::new(),
                    model_policy: "balanced".into(),
                    ai_tag: c.default_ai_tag.clone(),
                    multi_bubble: true,
                    enable_mentions: true,
                    enable_memes: true,
                    enable_scroll_catchup: true,
                    introduced: false,
                    auto_expert_on_serious: None,
                    allow_voice_reply: None,
                };
                if let Some(ex) = c.targets.iter_mut().find(|t| t.name == name) {
                    *ex = item;
                } else {
                    c.targets.push(item);
                }
            });
            send_owner_reply(format!("已加入白名单（群聊仅 @我 回复）：{name} [{tag}]")).await;
            return;
        }
    }

    if let Some(del_name) = trimmed.strip_prefix("/del ") {
        let name = del_name.trim().to_string();
        if !name.is_empty() && !cfg.owner_channels.iter().any(|o| o == &name) {
            let _ = state.config_store.update(|c| c.targets.retain(|t| t.name != name));
            send_owner_reply(format!("已从白名单移除：{name} [{tag}]")).await;
            return;
        }
    }

    if let Some(mode_raw) = trimmed.strip_prefix("/mode ") {
        let m = mode_raw.trim().to_lowercase();
        if m == "auto" || m == "draft" || m == "observe" {
            let _ = state.config_store.update(|c| c.global_mode = m.clone());
            send_owner_reply(format!("全局模式已切换为：{m} [{tag}]")).await;
        } else {
            send_owner_reply(format!("未知模式 `{m}`，可选：auto / draft / observe [{tag}]")).await;
        }
        return;
    }

    if let Some(fact) = trimmed
        .strip_prefix("/remember ")
        .or_else(|| trimmed.strip_prefix("记住："))
        .or_else(|| trimmed.strip_prefix("记住:"))
    {
        let _ = state.memory.append_memory_fact(ctx, fact);
        send_owner_reply(format!("已写入长期记忆 MEMORY.md：{} [{tag}]", fact.trim())).await;
        return;
    }

    if let Some(query) = trimmed.strip_prefix("/search ") {
        let hits = state.memory.search_messages_fts(query.trim(), 5).unwrap_or_default();
        let body = if hits.is_empty() {
            format!("未检索到包含「{}」的历史记录 [{tag}]", query.trim())
        } else {
            let lines: Vec<String> = hits
                .iter()
                .map(|m| format!("[{} {}:{}] {}", m.created_at, m.channel_id, m.target, m.content))
                .collect();
            format!("检索结果：\n{}\n[{tag}]", lines.join("\n"))
        };
        send_owner_reply(body).await;
        return;
    }

    if trimmed == "/ai-guard" || trimmed == "/ai-guard status" {
        let lines = peer_ai_tracker
            .lock()
            .expect("peer_ai lock")
            .status_lines(Instant::now());
        let body = if lines.is_empty() {
            format!("当前暂无对端 AI 识别或熔断记录 [{tag}]")
        } else {
            format!("对端 AI 识别与防互刷状态：\n{}\n[{tag}]", lines.join("\n"))
        };
        send_owner_reply(body).await;
        return;
    }

    if let Some(reset_target) = trimmed.strip_prefix("/ai-guard reset ") {
        let ok = peer_ai_tracker
            .lock()
            .expect("peer_ai lock")
            .reset_session(reset_target);
        let msg = if ok {
            format!("已重置会话「{}」的对端 AI 怀疑计数与静默冷却 [{tag}]", reset_target.trim())
        } else {
            format!("未找到会话「{}」的对端 AI 记录 [{tag}]", reset_target.trim())
        };
        send_owner_reply(msg).await;
        return;
    }

    if let Some(cmd_line) = trimmed.strip_prefix("/exec ") {
        let mut parts = cmd_line.split_whitespace();
        if let Some(prog) = parts.next() {
            let args: Vec<String> = parts.map(ToString::to_string).collect();
            let msg = match sandbox.run_scoped(ctx, prog, &args).await {
                Ok(out) => format!("沙箱执行完成：\n{} [{tag}]", out.summary),
                Err(e) => format!("沙箱执行被拦截：{e} [{tag}]"),
            };
            send_owner_reply(msg).await;
            return;
        }
    }

    // All conversational turns MUST be generated live according to the active Skill & Neon difficulty
    run_live_skill_reply(
        TrustZoneKind::OwnerZone,
        state,
        driver,
        None,
        anti_loop,
        expert_tracker,
        peer_ai_tracker,
        Some(requeue_tx),
        ev,
        true,
    )
    .await;
}

/// Zone 1 (Quarantined Whitelisted Group/Friend Domain):
/// Physically cannot receive `SandboxExecutor` or write Owner memory.
async fn handle_untrusted_zone_turn(
    _ctx: &TrustContext<UntrustedZone>,
    state: &Arc<ControlPlaneState>,
    driver: &Arc<dyn ChannelDriver>,
    cooldowns: &Arc<Mutex<HashMap<String, Instant>>>,
    anti_loop: &Arc<Mutex<AntiLoopGuard>>,
    expert_tracker: &Arc<Mutex<ExpertModeTracker>>,
    peer_ai_tracker: &Arc<Mutex<PeerAiTracker>>,
    ev: LaneEvent,
) {
    if let Some(reason) = detect_sensitive_intent(&ev.text) {
        state.memory.add_trace_event(
            &ev.channel_id,
            &ev.trace_id,
            "warn",
            "l3_guard",
            &ev.target.name,
            &reason,
            &serde_json::json!({"text": ev.text}).to_string(),
        );
        warn!(target = %ev.target.name, reason = %reason, "L3 sensitive guard blocked reply");
        mark_all_seen(&state.memory, &ev);
        return;
    }
    let cfg = state.config_store.get();
    let allow_send = ev.target.reply_mode == "auto" && cfg.global_mode == "auto";
    run_live_skill_reply(
        TrustZoneKind::UntrustedZone,
        state,
        driver,
        Some(cooldowns),
        anti_loop,
        expert_tracker,
        peer_ai_tracker,
        None,
        ev,
        allow_send,
    )
    .await;
}

/// Builds a 3rd-person global panoramic view strictly for `OwnerZone` turns.
async fn build_owner_global_overview(
    state: &Arc<ControlPlaneState>,
    driver: &Arc<dyn ChannelDriver>,
    current_target: &str,
) -> String {
    let cfg = state.config_store.get();
    let visible = driver.visible_threads().await;
    let mut out = String::with_capacity(1024);

    out.push_str("【微信左侧实时可见会话列表】\n");
    if visible.is_empty() {
        out.push_str("（暂无侧边栏快照）\n");
    } else {
        for v in visible.iter().take(9) {
            let unread = if v.has_unread { " [未读红点]" } else { "" };
            let cur = if v.title.replace(' ', "") == current_target.replace(' ', "") {
                " [当前窗口]"
            } else {
                ""
            };
            if v.preview.is_empty() {
                out.push_str(&format!("• {}{}{}\n", v.title, unread, cur));
            } else {
                out.push_str(&format!("• {}{}{} — {}\n", v.title, unread, cur, v.preview));
            }
        }
    }

    out.push_str("\n【当前白名单配置】\n");
    for t in &cfg.targets {
        out.push_str(&format!(
            "• {} [{}] {} / {}\n",
            t.name,
            if t.chat_type == "group" { "群聊" } else { "私聊" },
            if t.enabled { &t.reply_mode } else { "已停用" },
            if t.trigger_mode == "all" { "全回" } else { "仅@我/关键词" }
        ));
    }

    let summaries = state.memory.recent_cross_thread_summary(6);
    if !summaries.is_empty() {
        out.push_str("\n【近期跨会话动态】\n");
        for line in summaries {
            out.push_str(&line);
            out.push('\n');
        }
    }
    out
}

fn is_self_chat_name(target: &str) -> bool {
    let t = target.trim();
    t.contains("文件传输助手") || t.eq_ignore_ascii_case("file transfer")
}

/// Mandatory Skill-driven LIVE model generation with 4-tier Gemini Neon difficulty routing.
/// NEVER falls back to hardcoded canned templates on error.
async fn run_live_skill_reply(
    zone: TrustZoneKind,
    state: &Arc<ControlPlaneState>,
    driver: &Arc<dyn ChannelDriver>,
    cooldowns: Option<&Arc<Mutex<HashMap<String, Instant>>>>,
    anti_loop: &Arc<Mutex<AntiLoopGuard>>,
    expert_tracker: &Arc<Mutex<ExpertModeTracker>>,
    peer_ai_tracker: &Arc<Mutex<PeerAiTracker>>,
    requeue_tx: Option<&mpsc::UnboundedSender<CanonicalEvent>>,
    ev: LaneEvent,
    allow_send: bool,
) {
    let cfg = state.config_store.get();
    let snap = state.model_manager.active_snapshot();
    let tid = &ev.trace_id;
    let cd_key = format!("{}::{}", ev.channel_id, ev.target.name);
    let jitter_seed: u64 = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .subsec_nanos() as u64
        ^ (ev.text.len() as u64).wrapping_mul(31);

    // Human-like pacing & Peer AI Agent Guard (strictly UntrustedZone; OwnerZone is always exempt)
    let peer_ai_assessment: Option<PeerAiAssessment> = if zone == TrustZoneKind::UntrustedZone {
        let assess = peer_ai_tracker.lock().expect("peer_ai lock").evaluate_inbound(
            &cd_key,
            &ev.text,
            &cfg.humanize,
            Instant::now(),
            jitter_seed,
        );
        match assess.disposition {
            PeerAiDisposition::PausedCooldown { remaining_secs } => {
                warn!(
                    target = %ev.target.name,
                    remaining_secs = remaining_secs,
                    "peer AI cooldown active; skipping auto-reply"
                );
                state.memory.add_trace_event(
                    &ev.channel_id,
                    tid,
                    "warn",
                    "peer_ai_guard",
                    &ev.target.name,
                    &format!(
                        "对端疑似 AI 处于自然收尾冷却静默期（剩余约 {} 分钟），已跳过自动回复",
                        (remaining_secs + 59) / 60
                    ),
                    &serde_json::json!({
                        "disposition": "paused_cooldown",
                        "remaining_secs": remaining_secs,
                        "total_score": assess.total_score,
                    })
                    .to_string(),
                );
                mark_all_seen(&state.memory, &ev);
                return;
            }
            PeerAiDisposition::SuspectedBackoff {
                turn_index,
                extra_delay_secs,
            } => {
                state.memory.add_trace_event(
                    &ev.channel_id,
                    tid,
                    "info",
                    "peer_ai_guard",
                    &ev.target.name,
                    &format!(
                        "识别到对端疑似 AI Agent（综合分 {}/100，第 {} 轮，阶梯降频 +{}s）：{}",
                        assess.total_score,
                        turn_index,
                        extra_delay_secs,
                        assess.reasons.join("；")
                    ),
                    &serde_json::json!({
                        "disposition": "suspected_backoff",
                        "turn_index": turn_index,
                        "extra_delay_secs": extra_delay_secs,
                        "total_score": assess.total_score,
                        "text_score": assess.text_score,
                        "tempo_score": assess.tempo_score,
                        "llm_score": assess.llm_score,
                        "reasons": assess.reasons,
                    })
                    .to_string(),
                );
                if extra_delay_secs > 0 {
                    tokio::time::sleep(Duration::from_secs(extra_delay_secs)).await;
                }
            }
            PeerAiDisposition::GracefulWrapUp { extra_delay_secs } => {
                state.memory.add_trace_event(
                    &ev.channel_id,
                    tid,
                    "warn",
                    "peer_ai_guard",
                    &ev.target.name,
                    &format!(
                        "对端疑似 AI 连续互动达上限（综合分 {}/100），等待 {}s 后发送自然收尾语并静默 {} 分钟",
                        assess.total_score, extra_delay_secs, cfg.humanize.peer_ai_cooldown_minutes
                    ),
                    &serde_json::json!({
                        "disposition": "graceful_wrap_up",
                        "extra_delay_secs": extra_delay_secs,
                        "total_score": assess.total_score,
                        "reasons": assess.reasons,
                    })
                    .to_string(),
                );
                if extra_delay_secs > 0 {
                    tokio::time::sleep(Duration::from_secs(extra_delay_secs)).await;
                }
            }
            PeerAiDisposition::Normal => {
                let read_ms = compute_reading_delay_ms(
                    &cfg.humanize,
                    &ev.text,
                    !ev.image_paths.is_empty(),
                    jitter_seed,
                );
                if read_ms > 0 {
                    tokio::time::sleep(Duration::from_millis(read_ms)).await;
                }
            }
        }
        Some(assess)
    } else {
        None
    };
    let base_ai_tag = if ev.target.ai_tag.is_empty() {
        cfg.default_ai_tag.clone()
    } else {
        ev.target.ai_tag.clone()
    };

    let expert_trigger = detect_expert_trigger(&ev.text, !ev.image_paths.is_empty());
    if expert_trigger == ExpertTrigger::ExplicitOff {
        expert_tracker.lock().expect("expert lock").clear(&cd_key);
        let mut msg = vec!["好嘞，专家模式已关闭，切回日常聊天模式啦～".to_string()];
        append_ai_tag(&mut msg, &base_ai_tag);
        if allow_send {
            let _ = state.memory.record_message(&ev.channel_id, &ev.target.name, "out", "Mochi", &msg[0]);
            let _ = driver
                .execute(ActionIntent::SendReply {
                    thread_id: ev.target.name.clone(),
                    thread_title: ev.target.name.clone(),
                    segments: msg.clone(),
                    mentions: Vec::new(),
                    attachments: Vec::new(),
                    ai_tag: None,
                    voice_wav_path: None,
                    voice_duration_secs: None,
                })
                .await;
            anti_loop.lock().expect("anti_loop lock").record_outbound(&cd_key, &msg, false);
        }
        mark_all_seen(&state.memory, &ev);
        state.memory.add_trace_event(
            &ev.channel_id,
            tid,
            "info",
            "skill",
            &ev.target.name,
            "已退出专家模式，恢复日常轻聊",
            "{}",
        );
        return;
    }
    let mut retroactive_expert_on_recent = false;
    if expert_trigger == ExpertTrigger::ExplicitOnOnly {
        if state
            .memory
            .has_recent_material_for_expert(&ev.channel_id, &ev.target.name, 180)
        {
            retroactive_expert_on_recent = true;
            state.memory.add_trace_event(
                &ev.channel_id,
                tid,
                "info",
                "skill",
                &ev.target.name,
                "检测到补喊「开启专家模式」且近 3 分钟内刚收到图文资料 → 自动回溯时间线启动专家研判",
                &serde_json::json!({"retroactive_expert": true}).to_string(),
            );
        } else {
            expert_tracker.lock().expect("expert lock").arm(&cd_key);
            let expert_tag = format_expert_ai_tag(&base_ai_tag);
            let mut msg = vec![
                "好呀，专家模式已开启～请直接发给我你要分析的消息、截图或问题吧！\n（答完这一次会自动恢复日常聊天；如果听完还有疑问，直接继续追问也会接着用专家模式为你解答）".to_string(),
            ];
            append_ai_tag(&mut msg, &expert_tag);
            if allow_send {
                let _ = state.memory.record_message(&ev.channel_id, &ev.target.name, "out", "Mochi", &msg[0]);
                let _ = driver
                    .execute(ActionIntent::SendReply {
                        thread_id: ev.target.name.clone(),
                        thread_title: ev.target.name.clone(),
                        segments: msg.clone(),
                        mentions: Vec::new(),
                        attachments: Vec::new(),
                        ai_tag: None,
                        voice_wav_path: None,
                        voice_duration_secs: None,
                    })
                    .await;
                anti_loop.lock().expect("anti_loop lock").record_outbound(&cd_key, &msg, false);
            }
            mark_all_seen(&state.memory, &ev);
            state.memory.add_trace_event(
                &ev.channel_id,
                tid,
                "info",
                "skill",
                &ev.target.name,
                "已开启专家模式待命（等待对方发送需要研判的问题或截图）",
                "{}",
            );
            return;
        }
    }

    let was_armed = expert_tracker.lock().expect("expert lock").take_armed(&cd_key);
    let mut is_expert_run = expert_trigger == ExpertTrigger::ExplicitOnWithQuery
        || retroactive_expert_on_recent
        || was_armed
        || ev.target.skill_name == EXPERT_SKILL_NAME;
    let is_expert_followup_check = if is_expert_run {
        false
    } else {
        expert_tracker
            .lock()
            .expect("expert lock")
            .is_completed_just_now(&cd_key)
    };

    // 1. Mandatory Skill activation (full SKILL.md body)
    let requested_skill_override = if is_expert_run {
        EXPERT_SKILL_NAME
    } else {
        ev.target.skill_name.as_str()
    };
    let skill = match state.skills.resolve_reply_skill(
        requested_skill_override,
        &cfg.default_reply_skill,
        zone,
    ) {
        Ok(s) => s,
        Err(e) => {
            error!(target = %ev.target.name, error = %e, "required reply skill unavailable; aborting reply");
            state.memory.add_trace_event(
                &ev.channel_id,
                tid,
                "error",
                "skill",
                &ev.target.name,
                &format!("技能加载失败：{e}"),
                "{}",
            );
            return;
        }
    };

    // 2. Classify question difficulty -> Neon Low / Medium / High / XHigh
    let ai_tag = if is_expert_run {
        format_expert_ai_tag(&base_ai_tag)
    } else {
        base_ai_tag.clone()
    };
    // Only genuine urgent/fault keywords force High priority; normal mentions should NOT force High!
    const URGENT_KEYWORDS: &[&str] = &["救命", "紧急", "故障", "崩溃", "线上事故"];
    let turn = IncomingTurn {
        target_name: ev.target.name.clone(),
        chat_type: ev.target.chat_type.clone(),
        text: ev.text.clone(),
        senders: ev.senders.clone(),
        has_image: !ev.image_paths.is_empty(),
        is_high_priority: URGENT_KEYWORDS.iter().any(|k| ev.text.contains(k)),
        ai_tag: ai_tag.clone(),
        enable_memes: ev.target.enable_memes && !is_expert_run,
        multi_bubble: ev.target.multi_bubble,
    };
    let mut tier = classify_tier(&turn, snap.enable_tiered_routing).apply_policy(&ev.target.model_policy);
    if is_expert_run && matches!(tier, RouteTier::Low | RouteTier::Medium) {
        tier = RouteTier::High;
    }

    // 3. Compile trust-zone-isolated prompt with Persona SSOT + Active Skill full body
    let soul_ssot = state.persona.compile_soul_prompt("wechat-auto");
    let mut extra_prompt = cfg.persona_extra_prompt.clone();
    let allow_auto_expert = ev.target.allows_auto_expert();
    if retroactive_expert_on_recent {
        if !extra_prompt.trim().is_empty() {
            extra_prompt.push('\n');
        }
        extra_prompt.push_str(
            "【自动回溯近期资料】对方刚刚先发了图片或文字资料，随后才补发本句「开启专家模式」。请直接结合上方[最近上下文滑窗]里刚收到的文字与历史关联图片（按需调用读图工具查看），把它们当作同一件事直接给出完整的专家模式研判（由深入浅 + 结尾大白话总结与关键提醒），不要再让对方重发资料！",
        );
    } else if is_expert_followup_check {
        if !extra_prompt.trim().is_empty() {
            extra_prompt.push('\n');
        }
        extra_prompt.push_str(
            "【专家模式单次结束与追问续用判断】上一轮你刚以「专家模式」给出了深度解读（单次专家模式已完成并默认结束）。请结合时间线与上一轮内容自主判断：\n\
             - 如果对方本轮是在对刚才专家模式的内容提出疑问、追问细节、补充条件或请求进一步解释，请直接返回 `{\"bubbles\":[],\"escalate_expert\":true}`，系统将无缝续用专家模式深度答疑；\n\
             - 如果对方只是表达感谢/好的/收尾，或者已经切换到新的日常闲聊话题，请按日常轻聊自然回复（或返回 skip 静默收尾），不要开启专家模式。",
        );
    } else if !is_expert_run {
        if !extra_prompt.trim().is_empty() {
            extra_prompt.push('\n');
        }
        if allow_auto_expert {
            extra_prompt.push_str(
                "【严肃资料语义守门与自动交棒权限（私聊）】请结合图文与时间线自主判断当前消息性质：\n\
                 1) 若对方发来的是政策/社区/村委/学校/公司正式通知、医保税务、合同账单、体检单或严肃复杂事务且**已经明确发问/求助**（即便没提“专家模式”四字），请直接返回 `{\"bubbles\":[],\"escalate_expert\":true}` 交由专家模式深度作答；\n\
                 2) 若对方只是**单甩严肃资料/长截图但还没提问**（可能正在打字补充或准备喊专家模式），**严禁吐槽、调侃或发表情包**（meme_text 留空），只用 1 句温和克制的话确认收到并问是否还要补充或需开启「专家模式」详细拆解；\n\
                 3) 若是日常闲聊、吐槽、搞笑表情包，则按正常轻快搭子模式回复（escalate_expert=false）。",
            );
        } else {
            extra_prompt.push_str(
                "【群聊严肃资料防吐槽护栏】当前为群聊，未显式提「专家模式」时不自动切长文专家模式（保持 escalate_expert=false）；但若群友发来正式严肃通知/政策/医疗/求助类图文，仍**严禁吐槽抖机灵或乱发表情包**（meme_text 留空），请正经克制回应；若是日常搞笑吐槽与梗图，则正常欢乐接梗。",
            );
        }
    }
    let planned_voice_trigger = evaluate_voice_trigger(
        cfg.voice.enabled,
        ev.target.allows_voice_reply(),
        driver.capabilities().supports_voice_send,
        false,
        ev.inbound_has_voice,
        &ev.text,
    );
    let voice_cap_ctx = VoiceCapabilityContext {
        runtime_available: cfg.voice.enabled && driver.capabilities().supports_voice_send,
        target_allowed: ev.target.allows_voice_reply(),
        will_send_voice_this_turn: planned_voice_trigger.is_some(),
        planned_dialect: planned_voice_trigger.as_ref().and_then(|(_, d)| d.clone()),
        is_expert_summary_mode: is_expert_run,
    };
    let mut mem_snap = state.memory.load_snapshot(
        zone,
        &soul_ssot,
        &ev.target.name,
        skill.name.clone(),
        skill.body.clone(),
        state.skills.render_frontmatter_catalog(),
        extra_prompt,
    );
    mem_snap.voice_capability = voice_cap_ctx.clone();
    mem_snap.peer_ai_prompt_hint = peer_ai_assessment.as_ref().and_then(|a| a.prompt_hint());
    if zone == TrustZoneKind::OwnerZone {
        mem_snap.global_overview = Some(
            build_owner_global_overview(state, driver, &ev.target.name).await,
        );
    }
    let (recent, history_images) = state
        .memory
        .recent_turns_with_media(&ev.channel_id, &ev.target.name, tier.history_window())
        .unwrap_or_default();

    state.memory.add_trace_event(
        &ev.channel_id,
        tid,
        "info",
        "skill",
        &ev.target.name,
        &format!(
            "已激活技能 `{}`，定级 {}（策略={}，携带 {} 轮记忆），调用 {}",
            skill.name,
            tier.as_str(),
            ev.target.model_policy,
            recent.len(),
            snap.provider_id
        ),
        &serde_json::json!({
            "skill": skill.name,
            "tier": tier.as_str(),
            "effort": tier.effort_str(),
            "model_policy": ev.target.model_policy,
            "provider": snap.provider_id,
            "history_turns": recent.len(),
            "char_len": ev.text.chars().count(),
        })
        .to_string(),
    );

    let compiled = state.compiler.compile(
        zone,
        &mem_snap,
        &ev.channel_id,
        &ev.target.name,
        &ev.target.chat_type,
        &ev.target.custom_note,
        &recent,
        &UntrustedData::new(
            format!("{}:{}:{}", ev.channel_id, ev.target.chat_type, ev.target.name),
            &ev.text,
        ),
        snap.capabilities.supports_vision,
        tier,
        &ai_tag,
    );

    // 4. Live model generation (NO canned/offline fallback)
    let req = ModelRequest {
        system_prompt: compiled.system_prompt,
        user_prompt: compiled.user_prompt,
        tier,
        timeout_secs: snap.profile.smart_timeout,
        temperature: snap.profile.temperature,
        max_tokens: if is_expert_run {
            snap.profile.max_tokens.max(1200)
        } else {
            snap.profile.max_tokens
        },
        image_paths: ev.image_paths.clone(),
        history_image_paths: history_images.clone(),
        attachment_paths: ev.attachment_paths.clone(),
        enable_tools: is_expert_run,
    };
    let resp = match state.model_manager.invoke(req).await {
        Ok(r) => r,
        Err(e) => {
            error!(
                channel = %ev.channel_id,
                target = %ev.target.name,
                provider = %snap.provider_id,
                tier = %tier.as_str(),
                error = %e,
                "live model generation failed; refusing canned fallback"
            );
            state.memory.add_trace_event(
                &ev.channel_id,
                tid,
                "error",
                "llm",
                &ev.target.name,
                &format!("模型实时生成失败（{} / {}）：{e}", snap.provider_id, tier.as_str()),
                &serde_json::json!({"provider": snap.provider_id, "tier": tier.as_str(), "error": e.to_string()}).to_string(),
            );
            if zone == TrustZoneKind::OwnerZone && allow_send {
                let err_msg = format_owner_generation_error(&e.to_string());
                let _ = driver
                    .execute(ActionIntent::SendReply {
                        thread_id: ev.target.name.clone(),
                        thread_title: ev.target.name.clone(),
                        segments: vec![err_msg],
                        mentions: Vec::new(),
                        attachments: Vec::new(),
                        ai_tag: None,
                        voice_wav_path: None,
                        voice_duration_secs: None,
                    })
                    .await;
            }
            return;
        }
    };

    state.memory.add_trace_event(
        &ev.channel_id,
        tid,
        "info",
        "llm",
        &ev.target.name,
        &format!(
            "模型返回成功：{}（effort={}，耗时 {}ms）",
            resp.model_name, resp.effort, resp.latency_ms
        ),
        &serde_json::json!({
            "provider": resp.provider_id,
            "model": resp.model_name,
            "effort": resp.effort,
            "latency_ms": resp.latency_ms,
            "raw_preview": resp.text.chars().take(240).collect::<String>(),
        })
        .to_string(),
    );

    let mut plan = match parse_llm_reply_json(
        &resp.text,
        &turn,
        tier,
        format!("{}:{}", resp.provider_id, resp.model_name),
        skill.name.clone(),
        resp.latency_ms,
    ) {
        Ok(p) => p,
        Err(e) => {
            warn!(target = %ev.target.name, error = %e, "failed parsing live model output");
            state.memory.add_trace_event(
                &ev.channel_id,
                tid,
                "error",
                "llm",
                &ev.target.name,
                &format!("模型输出解析失败：{e}"),
                &serde_json::json!({"raw": resp.text.chars().take(240).collect::<String>()}).to_string(),
            );
            return;
        }
    };

    // 4a. Expert Mode Follow-Up / Auto-Serious Handoff
    if plan.escalate_expert && !is_expert_run && (is_expert_followup_check || allow_auto_expert) {
        if let Ok(expert_skill) =
            state
                .skills
                .resolve_reply_skill(EXPERT_SKILL_NAME, &cfg.default_reply_skill, zone)
        {
            is_expert_run = true;
            let expert_tag = format_expert_ai_tag(&base_ai_tag);
            let exp_tier = RouteTier::High;
            let handoff_msg = if is_expert_followup_check {
                "检测到对方对专家模式内容仍有疑问 → 自动续用专家模式（T3-high）深度答疑"
            } else {
                "检测到私聊严肃资料求助 → 自动交棒专家模式（T3-high）深度研判"
            };
            state.memory.add_trace_event(
                &ev.channel_id,
                tid,
                "info",
                "skill",
                &ev.target.name,
                handoff_msg,
                &serde_json::json!({"handoff": "escalate_expert", "skill": expert_skill.name}).to_string(),
            );
            let mut exp_mem = state.memory.load_snapshot(
                zone,
                &soul_ssot,
                &ev.target.name,
                expert_skill.name.clone(),
                expert_skill.body.clone(),
                state.skills.render_frontmatter_catalog(),
                cfg.persona_extra_prompt.clone(),
            );
            if zone == TrustZoneKind::OwnerZone {
                exp_mem.global_overview = mem_snap.global_overview.clone();
            }
            exp_mem.voice_capability = VoiceCapabilityContext {
                is_expert_summary_mode: true,
                ..voice_cap_ctx.clone()
            };
            let (exp_recent, exp_history_images) = state
                .memory
                .recent_turns_with_media(&ev.channel_id, &ev.target.name, exp_tier.history_window())
                .unwrap_or_default();
            let exp_compiled = state.compiler.compile(
                zone,
                &exp_mem,
                &ev.channel_id,
                &ev.target.name,
                &ev.target.chat_type,
                &ev.target.custom_note,
                &exp_recent,
                &UntrustedData::new(
                    format!("{}:{}:{}", ev.channel_id, ev.target.chat_type, ev.target.name),
                    &ev.text,
                ),
                snap.capabilities.supports_vision,
                exp_tier,
                &expert_tag,
            );
            let exp_req = ModelRequest {
                system_prompt: exp_compiled.system_prompt,
                user_prompt: exp_compiled.user_prompt,
                tier: exp_tier,
                timeout_secs: snap.profile.smart_timeout,
                temperature: snap.profile.temperature,
                max_tokens: snap.profile.max_tokens.max(1200),
                image_paths: ev.image_paths.clone(),
                history_image_paths: exp_history_images,
                attachment_paths: ev.attachment_paths.clone(),
                enable_tools: true,
            };
            let mut exp_turn = turn.clone();
            exp_turn.ai_tag = expert_tag;
            exp_turn.enable_memes = false;
            match state.model_manager.invoke(exp_req).await {
                Ok(exp_resp) => {
                    if let Ok(exp_plan) = parse_llm_reply_json(
                        &exp_resp.text,
                        &exp_turn,
                        exp_tier,
                        format!("{}:{}", exp_resp.provider_id, exp_resp.model_name),
                        expert_skill.name.clone(),
                        resp.latency_ms + exp_resp.latency_ms,
                    ) {
                        state.memory.add_trace_event(
                            &ev.channel_id,
                            tid,
                            "info",
                            "llm",
                            &ev.target.name,
                            &format!(
                                "专家模式续答返回成功：{}（effort={}，耗时 {}ms）",
                                exp_resp.model_name, exp_resp.effort, exp_resp.latency_ms
                            ),
                            &serde_json::json!({
                                "provider": exp_resp.provider_id,
                                "model": exp_resp.model_name,
                                "effort": exp_resp.effort,
                                "latency_ms": exp_resp.latency_ms,
                                "expert_followup": true,
                            })
                            .to_string(),
                        );
                        plan = exp_plan;
                    }
                }
                Err(e) => {
                    error!(target = %ev.target.name, error = %e, "expert follow-up generation failed");
                    state.memory.add_trace_event(
                        &ev.channel_id,
                        tid,
                        "error",
                        "llm",
                        &ev.target.name,
                        &format!("专家模式续答失败：{e}"),
                        "{}",
                    );
                    return;
                }
            }
        }
    }

    if is_expert_run {
        expert_tracker.lock().expect("expert lock").mark_completed(&cd_key);
    } else if is_expert_followup_check {
        expert_tracker.lock().expect("expert lock").clear(&cd_key);
    }

    // Feed LLM semantic peer-AI score back into tracker (zero extra API calls)
    if zone == TrustZoneKind::UntrustedZone {
        peer_ai_tracker.lock().expect("peer_ai lock").record_llm_likelihood(
            &cd_key,
            plan.peer_ai_likelihood,
            &plan.peer_ai_reason,
            Instant::now(),
        );
        if let Some(pct) = plan.peer_ai_likelihood {
            if pct >= 60 {
                state.memory.add_trace_event(
                    &ev.channel_id,
                    tid,
                    "info",
                    "peer_ai_guard",
                    &ev.target.name,
                    &format!(
                        "模型语义评估对端疑似 AI 概率 {}%{}",
                        pct,
                        if plan.peer_ai_reason.is_empty() {
                            String::new()
                        } else {
                            format!("（{}）", plan.peer_ai_reason)
                        }
                    ),
                    &serde_json::json!({
                        "llm_likelihood": pct,
                        "llm_reason": plan.peer_ai_reason,
                    })
                    .to_string(),
                );
            }
        }
        // On graceful wrap-up turn, keep a single concise farewell bubble with no meme
        if matches!(
            peer_ai_assessment.as_ref().map(|a| &a.disposition),
            Some(PeerAiDisposition::GracefulWrapUp { .. })
        ) {
            plan.meme_text.clear();
            if plan.bubbles.len() > 1 {
                plan.bubbles.truncate(1);
            }
        }
    }

    // 4b. 1-hop Self-Escalation: if a lightweight Helium/Flash reply explicitly marks
    // `"escalate": true` and target policy permits flagship escalation, silently upgrade once to T3-high (Neon).
    if plan.escalate
        && matches!(tier, RouteTier::Low | RouteTier::Medium)
        && ev.target.model_policy != "economy"
    {
        let esc_tier = RouteTier::High;
        state.memory.add_trace_event(
            &ev.channel_id,
            tid,
            "info",
            "skill",
            &ev.target.name,
            &format!(
                "轻量模型（{}）自省申请升档 → 自动切至 {} 重新生成",
                resp.model_name,
                esc_tier.as_str()
            ),
            &serde_json::json!({"from_model": resp.model_name, "to_tier": esc_tier.as_str()}).to_string(),
        );
        let (esc_recent, esc_history_images) = state
            .memory
            .recent_turns_with_media(&ev.channel_id, &ev.target.name, esc_tier.history_window())
            .unwrap_or_default();
        let esc_compiled = state.compiler.compile(
            zone,
            &mem_snap,
            &ev.channel_id,
            &ev.target.name,
            &ev.target.chat_type,
            &ev.target.custom_note,
            &esc_recent,
            &UntrustedData::new(
                format!("{}:{}:{}", ev.channel_id, ev.target.chat_type, ev.target.name),
                &ev.text,
            ),
            snap.capabilities.supports_vision,
            esc_tier,
            &ai_tag,
        );
        let esc_req = ModelRequest {
            system_prompt: esc_compiled.system_prompt,
            user_prompt: esc_compiled.user_prompt,
            tier: esc_tier,
            timeout_secs: snap.profile.smart_timeout,
            temperature: snap.profile.temperature,
            max_tokens: snap.profile.max_tokens,
            image_paths: ev.image_paths.clone(),
            history_image_paths: esc_history_images,
            attachment_paths: ev.attachment_paths.clone(),
            enable_tools: is_expert_run,
        };
        if let Ok(esc_resp) = state.model_manager.invoke(esc_req).await {
            if let Ok(esc_plan) = parse_llm_reply_json(
                &esc_resp.text,
                &turn,
                esc_tier,
                format!("{}:{}", esc_resp.provider_id, esc_resp.model_name),
                skill.name.clone(),
                resp.latency_ms + esc_resp.latency_ms,
            ) {
                state.memory.add_trace_event(
                    &ev.channel_id,
                    tid,
                    "info",
                    "llm",
                    &ev.target.name,
                    &format!(
                        "自省升档返回成功：{}（effort={}，耗时 {}ms）",
                        esc_resp.model_name, esc_resp.effort, esc_resp.latency_ms
                    ),
                    &serde_json::json!({
                        "provider": esc_resp.provider_id,
                        "model": esc_resp.model_name,
                        "effort": esc_resp.effort,
                        "latency_ms": esc_resp.latency_ms,
                        "escalated": true,
                    })
                    .to_string(),
                );
                plan = esc_plan;
            }
        }
    }

    // 4b-2. Live Voice Self-Contradiction Guard:
    // If this turn WILL be delivered as a real WeChat voice bubble (not sensitive, not skipped)
    // yet the draft still self-denies voice capability ("我是纯文字发不了语音" / "没有麦克风"),
    // perform 1 live regeneration retry with an explicit corrective prompt (never a canned template!).
    if voice_cap_ctx.will_send_voice_this_turn
        && !plan.skip
        && !plan.sensitive
        && detect_voice_denial_contradiction(&plan.bubbles)
    {
        let retry_tier = match tier {
            RouteTier::Low => RouteTier::Medium,
            other => other,
        };
        warn!(
            target = %ev.target.name,
            draft = %plan.bubbles.join(" | "),
            "detected voice self-denial contradiction on voice-triggered turn; triggering 1-hop live rewrite"
        );
        state.memory.add_trace_event(
            &ev.channel_id,
            tid,
            "warn",
            "voice_guard",
            &ev.target.name,
            "检测到语音自知冲突（草稿误称不能发语音），已触发实时纠偏重写",
            &serde_json::json!({
                "draft": plan.bubbles,
                "retry_tier": retry_tier.as_str(),
            })
            .to_string(),
        );
        let mut guard_mem = mem_snap.clone();
        if !guard_mem.extra_prompt.trim().is_empty() {
            guard_mem.extra_prompt.push('\n');
        }
        guard_mem.extra_prompt.push_str(
            "【纠偏重写指令】你刚才的草稿误称“不能发语音/只能打字/纯文字”，但本轮系统马上就会把你的回复直接合成微信原生绿色语音条发出去！请彻底重写为自然生动、直接用口语说话的回复（严禁再说发不了语音、纯文字、没麦克风；若对方让你唱歌，直接用语音念/说唱两句并俏皮自嘲五音不全即可）。",
        );
        let guard_compiled = state.compiler.compile(
            zone,
            &guard_mem,
            &ev.channel_id,
            &ev.target.name,
            &ev.target.chat_type,
            &ev.target.custom_note,
            &recent,
            &UntrustedData::new(
                format!("{}:{}:{}", ev.channel_id, ev.target.chat_type, ev.target.name),
                &ev.text,
            ),
            snap.capabilities.supports_vision,
            retry_tier,
            &ai_tag,
        );
        let guard_req = ModelRequest {
            system_prompt: guard_compiled.system_prompt,
            user_prompt: guard_compiled.user_prompt,
            tier: retry_tier,
            timeout_secs: snap.profile.smart_timeout,
            temperature: snap.profile.temperature,
            max_tokens: snap.profile.max_tokens,
            image_paths: ev.image_paths.clone(),
            history_image_paths: history_images.clone(),
            attachment_paths: ev.attachment_paths.clone(),
            enable_tools: false,
        };
        if let Ok(guard_resp) = state.model_manager.invoke(guard_req).await {
            if let Ok(guard_plan) = parse_llm_reply_json(
                &guard_resp.text,
                &turn,
                retry_tier,
                format!("{}:{}", guard_resp.provider_id, guard_resp.model_name),
                skill.name.clone(),
                plan.latency_ms + guard_resp.latency_ms,
            ) {
                state.memory.add_trace_event(
                    &ev.channel_id,
                    tid,
                    "info",
                    "voice_guard",
                    &ev.target.name,
                    &format!("语音自知纠偏重写完成：{}", guard_plan.bubbles.join(" | ")),
                    &serde_json::json!({"rewritten": guard_plan.bubbles}).to_string(),
                );
                plan = guard_plan;
            }
        }
    }

    // 4c. Smart Group Chime-In Skip: allow model to stay gracefully silent on filler or mid-thought banter
    if plan.skip {
        mark_all_seen(&state.memory, &ev);
        info!(target = %ev.target.name, reason = %plan.skip_reason, "model chose graceful silent skip");
        state.memory.add_trace_event(
            &ev.channel_id,
            tid,
            "info",
            "gate",
            &ev.target.name,
            &format!("智能评估选择静默潜水（不打断/不刷屏）：{}", plan.skip_reason),
            &serde_json::json!({
                "skipped": true,
                "reason": plan.skip_reason,
                "engine": plan.engine,
            })
            .to_string(),
        );
        return;
    }

    // 5. Post-generation Persona & Leak Quality Gate
    let checked = match state.persona.inspect_outbound_bubbles_with_cap(
        &plan.bubbles,
        "wechat-auto",
        zone == TrustZoneKind::UntrustedZone,
        if is_expert_run { Some(1400) } else { None },
    ) {
        Ok(r) => r,
        Err(e) => {
            error!(target = %ev.target.name, error = %e, "persona/security quality gate blocked outbound reply");
            state.memory.add_trace_event(
                &ev.channel_id,
                tid,
                "error",
                "gate",
                &ev.target.name,
                &format!("人设/安全质检拦截：{e}"),
                "{}",
            );
            return;
        }
    };
    state.memory.add_trace_event(
        &ev.channel_id,
        tid,
        if checked.warnings.is_empty() { "info" } else { "warn" },
        "gate",
        &ev.target.name,
        &format!(
            "质检通过（{} 条气泡，{} 条清洗提示）：{}",
            checked.sanitized_bubbles.len(),
            checked.warnings.len(),
            checked.sanitized_bubbles.join(" | ")
        ),
        &serde_json::json!({
            "bubbles": checked.sanitized_bubbles,
            "warnings": checked.warnings,
            "meme_text": plan.meme_text,
        })
        .to_string(),
    );

    let mut owner_bubbles = checked.sanitized_bubbles.clone();

    // 5a. OwnerZone-ONLY Whitelist Config Actions (`config_actions`)
    if zone == TrustZoneKind::OwnerZone && allow_send && !plan.config_actions.is_empty() {
        for ca in &plan.config_actions {
            let tname = ca.target.trim().to_string();
            if tname.is_empty() {
                continue;
            }
            let updated = state.config_store.update(|c| {
                let mut triggers = vec!["@Mochi".to_string(), "Mochi".to_string()];
                if !c.self_wechat_name.trim().is_empty() {
                    triggers.insert(0, format!("@{}", c.self_wechat_name.trim()));
                }
                if let Some(ex) = c.targets.iter_mut().find(|t| t.name == tname) {
                    if let Some(ref ct) = ca.chat_type {
                        if ct == "user" || ct == "group" {
                            ex.chat_type = ct.clone();
                        }
                    }
                    if let Some(ref rm) = ca.reply_mode {
                        if rm == "auto" || rm == "draft" {
                            ex.reply_mode = rm.clone();
                        }
                    }
                    if let Some(ref tm) = ca.trigger_mode {
                        if tm == "all" || tm == "keyword" {
                            ex.trigger_mode = tm.clone();
                        }
                    }
                    if let Some(ref sk) = ca.skill_name {
                        ex.skill_name = sk.trim().to_string();
                    }
                    if let Some(en) = ca.enabled {
                        ex.enabled = en;
                    }
                } else {
                    let is_grp = ca.chat_type.as_deref() == Some("group");
                    c.targets.push(MonitorTarget {
                        name: tname.clone(),
                        channel_id: ev.channel_id.clone(),
                        chat_type: if is_grp { "group".into() } else { "user".into() },
                        enabled: ca.enabled.unwrap_or(true),
                        reply_mode: ca.reply_mode.clone().unwrap_or_else(|| "auto".into()),
                        trigger_mode: ca
                            .trigger_mode
                            .clone()
                            .unwrap_or_else(|| if is_grp { "keyword".into() } else { "all".into() }),
                        triggers: if is_grp { triggers } else { Vec::new() },
                        important_keywords: vec!["@所有人".into(), "重要".into(), "通知".into(), "救命".into()],
                        cooldown_seconds: if is_grp { 10 } else { 5 },
                        custom_note: "主人指令配置白名单".into(),
                        skill_name: ca.skill_name.clone().unwrap_or_default(),
                        model_policy: "balanced".into(),
                        ai_tag: c.default_ai_tag.clone(),
                        multi_bubble: true,
                        enable_mentions: is_grp,
                        enable_memes: true,
                        enable_scroll_catchup: true,
                        introduced: false,
                        auto_expert_on_serious: None,
                        allow_voice_reply: None,
                    });
                }
            });
            if let Ok(new_cfg) = updated {
                let mut allowed: Vec<String> = new_cfg
                    .targets
                    .iter()
                    .filter(|t| t.enabled && t.channel_id == ev.channel_id)
                    .map(|t| t.name.clone())
                    .collect();
                for o in &new_cfg.owner_channels {
                    if !allowed.iter().any(|x| x == o) {
                        allowed.push(o.clone());
                    }
                }
                driver.sync_whitelist(allowed);
                state.memory.add_trace_event(
                    &ev.channel_id,
                    tid,
                    "info",
                    "whitelist",
                    &tname,
                    &format!("主人自然语言指令已更新「{}」配置", tname),
                    &serde_json::to_string(ca).unwrap_or_else(|_| "{}".into()),
                );
            }
        }
    }

    // 5b. OwnerZone-ONLY Cross-Session Action Dispatch (3rd-person orchestration!)
    if zone == TrustZoneKind::OwnerZone && allow_send && !plan.cross_actions.is_empty() {
        let mut cross_failures: Vec<String> = Vec::new();
        for act in &plan.cross_actions {
            let target_name = act.target.trim().to_string();
            if target_name.is_empty() || target_name == ev.target.name {
                continue;
            }
            let is_group = infer_cross_is_group(&act.chat_type, &target_name);
            if act.ensure_whitelist {
                let updated = state.config_store.update(|c| {
                    let mut triggers = vec!["@Mochi".to_string(), "Mochi".to_string()];
                    if !c.self_wechat_name.trim().is_empty() {
                        triggers.insert(0, format!("@{}", c.self_wechat_name.trim()));
                    }
                    if let Some(ex) = c.targets.iter_mut().find(|t| t.name == target_name) {
                        ex.enabled = true;
                        ex.reply_mode = "auto".into();
                        if ex.chat_type == "group" && ex.triggers.is_empty() {
                            ex.triggers = triggers;
                        }
                    } else {
                        c.targets.push(MonitorTarget {
                            name: target_name.clone(),
                            channel_id: ev.channel_id.clone(),
                            chat_type: if is_group { "group".into() } else { "user".into() },
                            enabled: true,
                            reply_mode: "auto".into(),
                            trigger_mode: if is_group { "keyword".into() } else { "all".into() },
                            triggers: if is_group { triggers } else { Vec::new() },
                            important_keywords: vec![
                                "@所有人".into(),
                                "重要".into(),
                                "通知".into(),
                                "救命".into(),
                            ],
                            cooldown_seconds: if is_group { 10 } else { 6 },
                            custom_note: if is_group {
                                "主人跨会话指令自动放行群聊（仅@我回复）".into()
                            } else {
                                "主人跨会话指令自动放行私聊".into()
                            },
                            skill_name: String::new(),
                            model_policy: "balanced".into(),
                            ai_tag: c.default_ai_tag.clone(),
                            multi_bubble: true,
                            enable_mentions: is_group,
                            enable_memes: true,
                            enable_scroll_catchup: true,
                            introduced: true,
                            auto_expert_on_serious: None,
                            allow_voice_reply: None,
                        });
                    }
                });
                if let Ok(new_cfg) = updated {
                    let mut allowed: Vec<String> = new_cfg
                        .targets
                        .iter()
                        .filter(|t| t.enabled && t.channel_id == ev.channel_id)
                        .map(|t| t.name.clone())
                        .collect();
                    for o in &new_cfg.owner_channels {
                        if !allowed.iter().any(|x| x == o) {
                            allowed.push(o.clone());
                        }
                    }
                    driver.sync_whitelist(allowed);
                }
            }

            let mut cross_bubbles = act.bubbles.clone();
            append_ai_tag(&mut cross_bubbles, &ai_tag);
            let checked_cross = match state
                .persona
                .inspect_outbound_bubbles(&cross_bubbles, "wechat-auto", true)
            {
                Ok(c) => c,
                Err(e) => {
                    warn!(target = %target_name, error = %e, "cross-session outbound blocked by quality gate");
                    cross_failures.push(format!("「{target_name}」被安全质检拦截：{e}"));
                    continue;
                }
            };

            let mut cross_atts = Vec::new();
            if !act.meme_text.is_empty() {
                let expr = if act.meme_expr.is_empty() { "happy" } else { &act.meme_expr };
                if let Ok(mp) = generate_meme_card(
                    &state.meme_dir,
                    state.avatar_path.as_deref(),
                    &act.meme_text,
                    expr,
                ) {
                    cross_atts.push(mp);
                }
            }

            state.memory.add_trace_event(
                &ev.channel_id,
                tid,
                "info",
                "cross_send",
                &target_name,
                &format!(
                    "开始执行主人跨会话调度 → 目标「{}」（{} 条气泡，{} 张配图）",
                    target_name,
                    checked_cross.sanitized_bubbles.len(),
                    cross_atts.len()
                ),
                &serde_json::json!({
                    "origin": ev.target.name,
                    "target": target_name,
                    "bubbles": checked_cross.sanitized_bubbles,
                    "ensure_whitelist": act.ensure_whitelist,
                })
                .to_string(),
            );

            let cross_intent = ActionIntent::SendReply {
                thread_id: target_name.clone(),
                thread_title: target_name.clone(),
                segments: checked_cross.sanitized_bubbles.clone(),
                mentions: act.mentions.clone(),
                attachments: cross_atts.clone(),
                ai_tag: Some(ai_tag.clone()),
                voice_wav_path: None,
                voice_duration_secs: None,
            };
            match driver.execute(cross_intent).await {
                Ok(receipt) => {
                    let cross_key = format!("{}::{}", ev.channel_id, target_name);
                    anti_loop.lock().expect("anti_loop lock").record_outbound(
                        &cross_key,
                        &checked_cross.sanitized_bubbles,
                        false,
                    );
                    let _ = state.memory.record_message(
                        &ev.channel_id,
                        &target_name,
                        "out",
                        "Mochi",
                        &checked_cross.sanitized_bubbles.join(" | "),
                    );
                    info!(origin = %ev.target.name, target = %target_name, detail = %receipt.detail, "cross-session dispatch succeeded");
                    state.memory.add_trace_event(
                        &ev.channel_id,
                        tid,
                        "info",
                        "cross_send",
                        &target_name,
                        &format!("跨会话发送成功：{}", receipt.detail),
                        &serde_json::json!({
                            "sent_count": receipt.sent_count,
                            "attachments": cross_atts.len(),
                            "detail": receipt.detail,
                        })
                        .to_string(),
                    );
                }
                Err(e) => {
                    error!(origin = %ev.target.name, target = %target_name, error = %e, "cross-session dispatch failed");
                    state.memory.add_trace_event(
                        &ev.channel_id,
                        tid,
                        "error",
                        "cross_send",
                        &target_name,
                        &format!("跨会话发送失败：{e}"),
                        "{}",
                    );
                    cross_failures.push(format!("「{target_name}」发送失败：{e}"));
                }
            }
        }
        if !cross_failures.is_empty() {
            owner_bubbles.push(format!(
                "（实话汇报：刚才跨会话执行有异常 — {}）",
                cross_failures.join("；")
            ));
        }
    }

    // 5c. OwnerZone-ONLY Active Thread Inspection (`inspect_targets`)
    if zone == TrustZoneKind::OwnerZone && allow_send && !plan.inspect_targets.is_empty() {
        let mut inspect_notes: Vec<String> = Vec::new();
        for target_raw in &plan.inspect_targets {
            let target_name = target_raw.trim().to_string();
            if target_name.is_empty() || target_name == ev.target.name {
                continue;
            }
            let is_grp = infer_cross_is_group("", &target_name);
            if let Ok(new_cfg) = state.config_store.update(|c| {
                if let Some(ex) = c.targets.iter_mut().find(|t| t.name == target_name) {
                    ex.enabled = true;
                } else {
                    c.targets.push(MonitorTarget {
                        name: target_name.clone(),
                        channel_id: ev.channel_id.clone(),
                        chat_type: if is_grp { "group".into() } else { "user".into() },
                        enabled: true,
                        reply_mode: "auto".into(),
                        trigger_mode: if is_grp { "keyword".into() } else { "all".into() },
                        triggers: Vec::new(),
                        important_keywords: vec!["@所有人".into(), "重要".into(), "通知".into(), "救命".into()],
                        cooldown_seconds: if is_grp { 10 } else { 5 },
                        custom_note: "主人主动巡检加入白名单".into(),
                        skill_name: String::new(),
                        model_policy: "balanced".into(),
                        ai_tag: c.default_ai_tag.clone(),
                        multi_bubble: true,
                        enable_mentions: is_grp,
                        enable_memes: true,
                        enable_scroll_catchup: true,
                        introduced: false,
                        auto_expert_on_serious: None,
                        allow_voice_reply: None,
                    });
                }
            }) {
                let mut allowed: Vec<String> = new_cfg
                    .targets
                    .iter()
                    .filter(|t| t.enabled && t.channel_id == ev.channel_id)
                    .map(|t| t.name.clone())
                    .collect();
                for o in &new_cfg.owner_channels {
                    if !allowed.iter().any(|x| x == o) {
                        allowed.push(o.clone());
                    }
                }
                driver.sync_whitelist(allowed);
            }

            match driver.inspect_thread(&target_name).await {
                Ok(found) if !found.is_empty() => {
                    let preview: String = found
                        .iter()
                        .map(|e| e.combined_text())
                        .collect::<Vec<_>>()
                        .join(" / ");
                    state.memory.add_trace_event(
                        &ev.channel_id,
                        tid,
                        "info",
                        "inspect",
                        &target_name,
                        &format!("主动切窗口巡检「{}」发现 {} 条待回消息：{}", target_name, found.len(), preview),
                        &serde_json::json!({"target": target_name, "found": found.len(), "preview": preview}).to_string(),
                    );
                    if let Some(tx) = requeue_tx {
                        for fev in found {
                            let _ = tx.send(fev);
                        }
                    }
                    inspect_notes.push(format!("已切去「{}」看到新消息「{}」，正在自动回复", target_name, preview.chars().take(36).collect::<String>()));
                }
                Ok(_) => {
                    state.memory.add_trace_event(
                        &ev.channel_id,
                        tid,
                        "info",
                        "inspect",
                        &target_name,
                        &format!("主动切窗口巡检「{}」完成：当前未发现新的未回复消息", target_name),
                        &serde_json::json!({"target": target_name, "found": 0}).to_string(),
                    );
                    inspect_notes.push(format!("刚切进「{}」看过，目前没有新的未回复消息", target_name));
                }
                Err(e) => {
                    state.memory.add_trace_event(
                        &ev.channel_id,
                        tid,
                        "error",
                        "inspect",
                        &target_name,
                        &format!("主动切窗口巡检「{}」失败：{e}", target_name),
                        "{}",
                    );
                    inspect_notes.push(format!("巡检「{}」失败：{e}", target_name));
                }
            }
        }
        if !inspect_notes.is_empty() {
            owner_bubbles.push(format!("（巡检实况：{}）", inspect_notes.join("；")));
        }
    }

    let mut attachments = Vec::new();
    if !plan.meme_text.is_empty() && ev.target.enable_memes && !is_self_chat_name(&ev.target.name) {
        if let Ok(mp) = generate_meme_card(
            &state.meme_dir,
            state.avatar_path.as_deref(),
            &plan.meme_text,
            &plan.meme_expr,
        ) {
            attachments.push(mp);
        }
    }

    let _ = state.memory.record_message(
        &ev.channel_id,
        &ev.target.name,
        "out",
        "Mochi",
        &owner_bubbles.join(" | "),
    );

    info!(
        channel = %ev.channel_id,
        target = %ev.target.name,
        tier = %plan.tier,
        effort = %plan.effort,
        skill = %plan.skill_used,
        engine = %plan.engine,
        latency_ms = plan.latency_ms,
        allow_send = allow_send,
        cross_actions = plan.cross_actions.len(),
        "live skill-driven reply ready"
    );

    if allow_send {
        let mut final_segments = owner_bubbles.clone();
        let mut voice_wav_path: Option<PathBuf> = None;
        let mut voice_duration_secs: Option<f32> = None;

        if let Some((trigger_reason, text_dialect)) = evaluate_voice_trigger(
            cfg.voice.enabled,
            ev.target.allows_voice_reply(),
            driver.capabilities().supports_voice_send,
            plan.sensitive,
            ev.inbound_has_voice,
            &ev.text,
        ) {
            let dialect = if !plan.reply_dialect.trim().is_empty() {
                Some(plan.reply_dialect.trim().to_string())
            } else {
                text_dialect
            };
            let (speech_text, follow_up_bubbles) = prepare_voice_and_text_delivery(
                &owner_bubbles,
                is_expert_run,
                cfg.voice.max_voice_chars,
                cfg.voice.long_summary_chars,
            );
            state.memory.add_trace_event(
                &ev.channel_id,
                tid,
                "info",
                "voice_trigger",
                &ev.target.name,
                &format!(
                    "命中语音回复触发（原因={}，方言={}，朗读字数={}，补发文字气泡={}）",
                    trigger_reason,
                    dialect.as_deref().unwrap_or("普通话"),
                    speech_text.chars().count(),
                    follow_up_bubbles.len()
                ),
                &serde_json::json!({
                    "trigger_reason": trigger_reason,
                    "dialect": dialect,
                    "spoken_preview": speech_text,
                    "follow_up_text_count": follow_up_bubbles.len(),
                })
                .to_string(),
            );

            let tts = EdgeFreeTtsProvider::new(&cfg.voice.default_voice);
            let req = TtsRequest {
                text: speech_text,
                dialect: dialect.clone(),
                voice_override: None,
                max_chars: cfg.voice.max_voice_chars,
                timeout_secs: cfg.voice.timeout_secs,
            };
            match tts.synthesize(&req).await {
                Ok(tts_out) => {
                    state.memory.add_trace_event(
                        &ev.channel_id,
                        tid,
                        "info",
                        "tts_synth",
                        &ev.target.name,
                        &format!(
                            "Edge-TTS 合成成功（音色={}，时长={:.1}s）：{}",
                            tts_out.voice_id, tts_out.duration_secs, tts_out.spoken_text
                        ),
                        &serde_json::json!({
                            "provider": tts_out.provider_id,
                            "voice_id": tts_out.voice_id,
                            "duration_secs": tts_out.duration_secs,
                            "spoken_text": tts_out.spoken_text,
                        })
                        .to_string(),
                    );
                    voice_wav_path = Some(tts_out.wav_path);
                    voice_duration_secs = Some(tts_out.duration_secs);
                    final_segments = follow_up_bubbles;
                }
                Err(e) => {
                    warn!(target = %ev.target.name, error = %e, "Edge-TTS failed; explicitly falling back to text bubbles as approved");
                    state.memory.add_trace_event(
                        &ev.channel_id,
                        tid,
                        "warn",
                        "tts_synth",
                        &ev.target.name,
                        &format!("Edge-TTS 合成失败，已按约定显式降级为文字回复：{e}"),
                        &serde_json::json!({"error": e.to_string(), "fallback": "text"}).to_string(),
                    );
                }
            }
        }

        let tried_voice = voice_wav_path.is_some();
        if zone == TrustZoneKind::UntrustedZone && !tried_voice {
            if let Some(first_bubble) = final_segments.first() {
                let typing_wait_ms = compute_typing_supplement_ms(
                    &cfg.humanize,
                    first_bubble,
                    plan.latency_ms,
                    jitter_seed ^ 0x5A5A,
                );
                if typing_wait_ms > 0 {
                    tokio::time::sleep(Duration::from_millis(typing_wait_ms)).await;
                }
            }
        }
        let intent = ActionIntent::SendReply {
            thread_id: ev.target.name.clone(),
            thread_title: ev.target.name.clone(),
            segments: final_segments.clone(),
            mentions: plan.mentions.clone(),
            attachments: attachments.clone(),
            ai_tag: Some(ai_tag.clone()),
            voice_wav_path,
            voice_duration_secs,
        };
        let mut exec_res = driver.execute(intent).await;
        if let Err(ref e) = exec_res {
            let err_str = e.to_string();
            let is_voice_err = tried_voice
                && (err_str.contains("录音") || err_str.contains("麦克风") || err_str.contains("播音"));
            if is_voice_err && !owner_bubbles.is_empty() {
                warn!(
                    target = %ev.target.name,
                    error = %err_str,
                    "WeChat voice bubble recording failed; explicitly falling back to text bubbles as approved"
                );
                state.memory.add_trace_event(
                    &ev.channel_id,
                    tid,
                    "warn",
                    "voice_send",
                    &ev.target.name,
                    &format!("微信原生语音发送失败，已按约定显式降级为文字回复：{err_str}"),
                    &serde_json::json!({"error": err_str, "fallback": "text"}).to_string(),
                );
                let fallback_intent = ActionIntent::SendReply {
                    thread_id: ev.target.name.clone(),
                    thread_title: ev.target.name.clone(),
                    segments: owner_bubbles.clone(),
                    mentions: plan.mentions,
                    attachments: attachments.clone(),
                    ai_tag: Some(ai_tag),
                    voice_wav_path: None,
                    voice_duration_secs: None,
                };
                exec_res = driver.execute(fallback_intent).await;
            }
        }
        match exec_res {
            Ok(receipt) => {
                mark_all_seen(&state.memory, &ev);
                let cd_key = format!("{}::{}", ev.channel_id, ev.target.name);
                if let Some(cd_map) = cooldowns {
                    cd_map.lock().expect("cooldown lock").insert(cd_key.clone(), Instant::now());
                }
                let count_unprompted = zone == TrustZoneKind::UntrustedZone
                    && ev.target.chat_type == "group"
                    && !ev.explicit_mention;
                anti_loop.lock().expect("anti_loop lock").record_outbound(
                    &cd_key,
                    &owner_bubbles,
                    count_unprompted,
                );
                if zone == TrustZoneKind::UntrustedZone {
                    let disp = peer_ai_assessment
                        .as_ref()
                        .map(|a| a.disposition.clone())
                        .unwrap_or(PeerAiDisposition::Normal);
                    peer_ai_tracker.lock().expect("peer_ai lock").record_outbound(
                        &cd_key,
                        &disp,
                        &cfg.humanize,
                        Instant::now(),
                    );
                    if matches!(disp, PeerAiDisposition::GracefulWrapUp { .. }) {
                        state.memory.add_trace_event(
                            &ev.channel_id,
                            tid,
                            "warn",
                            "peer_ai_guard",
                            &ev.target.name,
                            &format!(
                                "已向疑似 AI 会话「{}」发出自然收尾语并进入 {} 分钟静默冷却（主理人发 /ai-guard reset {} 可提前解除）",
                                ev.target.name,
                                cfg.humanize.peer_ai_cooldown_minutes,
                                ev.target.name
                            ),
                            &serde_json::json!({
                                "disposition": "cooldown_entered",
                                "cooldown_minutes": cfg.humanize.peer_ai_cooldown_minutes,
                            })
                            .to_string(),
                        );
                    }
                }
                state.memory.add_trace_event(
                    &ev.channel_id,
                    tid,
                    "info",
                    "send",
                    &ev.target.name,
                    &format!("发送成功：{}", receipt.detail),
                    &serde_json::json!({
                        "sent_count": receipt.sent_count,
                        "attachments": attachments.len(),
                        "detail": receipt.detail,
                    })
                    .to_string(),
                );
            }
            Err(e) => {
                error!(error = %e, channel = %ev.channel_id, target = %ev.target.name, "driver atomic send failed");
                state.memory.add_trace_event(
                    &ev.channel_id,
                    tid,
                    "error",
                    "send",
                    &ev.target.name,
                    &format!("微信发送失败/拦截：{e}"),
                    "{}",
                );
            }
        }
    } else {
        mark_all_seen(&state.memory, &ev);
        state.memory.add_trace_event(
            &ev.channel_id,
            tid,
            "warn",
            "send",
            &ev.target.name,
            &format!(
                "草稿/观察模式未发送（会话模式={}，全局模式={}）",
                ev.target.reply_mode, cfg.global_mode
            ),
            "{}",
        );
    }
}

async fn heartbeat_loop(state: Arc<ControlPlaneState>, cancel: CancellationToken) {
    let mins = state.config_store.get().heartbeat_interval_minutes.max(1);
    let mut ticker = tokio::time::interval(Duration::from_secs(mins * 60));
    loop {
        tokio::select! {
            _ = cancel.cancelled() => break,
            _ = ticker.tick() => {
                let n = state.heartbeat_count.fetch_add(1, Ordering::Relaxed) + 1;
                let stats = state.memory.stats();
                info!(
                    heartbeat = n,
                    messages = stats.total_messages,
                    pending_approvals = stats.pending_approvals,
                    "HEARTBEAT_OK"
                );
            }
        }
    }
}

fn is_owner_trigger(text: &str, configured_triggers: &[String]) -> bool {
    let t = text.trim();
    t.starts_with('/')
        || t.starts_with("记住：")
        || t.starts_with("记住:")
        || t == "帮助"
        || configured_triggers.iter().any(|kw| t.contains(kw))
}

/// Smartly infers whether a cross-session target is a group chat vs 1:1 DM.
fn infer_cross_is_group(raw_chat_type: &str, target_name: &str) -> bool {
    match raw_chat_type.trim().to_lowercase().as_str() {
        "user" | "dm" | "friend" => false,
        "group" => true,
        _ => {
            target_name.contains('群')
                || target_name.contains("大家庭")
                || target_name.contains("聚集地")
                || target_name.contains("资料库")
                || target_name.contains('(')
                || target_name.contains('（')
        }
    }
}

/// Platform-agnostic driver polling loop consuming `CanonicalEvent`s from all registered `ChannelDriver`s.
async fn driver_poll_loop(
    state: Arc<ControlPlaneState>,
    drivers: Vec<Arc<dyn ChannelDriver>>,
    dispatcher: Arc<LaneDispatcher>,
    mut requeue_rx: mpsc::UnboundedReceiver<CanonicalEvent>,
    cancel: CancellationToken,
) {
    loop {
        let cfg = state.config_store.get();

        while let Ok(insp_ev) = requeue_rx.try_recv() {
            let latest_cfg = state.config_store.get();
            route_canonical_event(&state, &latest_cfg, &dispatcher, insp_ev).await;
        }

        let mochi_mode = cfg.mcp.effective_mode();
        if mochi_mode == "desktop-mcp" {
            *state.agent_state.write().expect("agent_state lock") = "DESKTOP_MCP_ONLY".into();
        } else if state.mcp.arbitrator.is_mcp_holding_desktop() {
            *state.agent_state.write().expect("agent_state lock") = "PAUSED_BY_MCP".into();
        } else {
            for driver in &drivers {
                let cid = driver.channel_id().to_string();

                // Strict whitelist synchronization per channel
                let allowed: Vec<String> = cfg
                    .targets
                    .iter()
                    .filter(|t| t.enabled && (t.channel_id.is_empty() || t.channel_id == cid))
                    .map(|t| t.name.clone())
                    .collect();
                driver.sync_whitelist(allowed);

                match driver.poll_events().await {
                    Ok(events) => {
                        state.poll_count.fetch_add(1, Ordering::Relaxed);
                        let health = driver.health().await;
                        let next_agent_state = match health.status {
                            DriverStatus::Ready => "RUNNING",
                            DriverStatus::LoginRequired => "WAITING_LOGIN",
                            DriverStatus::NotRunning => "WAITING_DRIVER",
                            DriverStatus::Error => "DRIVER_ERROR",
                        };
                        state
                            .drivers
                            .write()
                            .expect("drivers lock")
                            .insert(cid.clone(), health);
                        *state.agent_state.write().expect("agent_state lock") = next_agent_state.into();

                        for ev in events {
                            route_canonical_event(&state, &cfg, &dispatcher, ev).await;
                        }
                    }
                    Err(e) => {
                        warn!(channel = %cid, error = %e, "driver poll error");
                    }
                }
            }
        }

        let wait = Duration::from_secs_f64(cfg.poll_interval_seconds.clamp(1.5, 30.0));
        tokio::select! {
            _ = cancel.cancelled() => break,
            maybe_insp = requeue_rx.recv() => {
                if let Some(insp_ev) = maybe_insp {
                    let latest_cfg = state.config_store.get();
                    route_canonical_event(&state, &latest_cfg, &dispatcher, insp_ev).await;
                }
            }
            _ = tokio::time::sleep(wait) => {}
        }
    }
}

async fn route_canonical_event(
    state: &Arc<ControlPlaneState>,
    cfg: &yuzu_core::AgentConfig,
    dispatcher: &Arc<LaneDispatcher>,
    ev: CanonicalEvent,
) {
    // Strict whitelist lookup
    let Some(target) = cfg.targets.iter().find(|t| {
        t.enabled
            && (t.channel_id.is_empty() || t.channel_id == ev.channel_id)
            && t.name == ev.thread_title
    }) else {
        return;
    };

    let image_paths = ev.image_paths();
    let attachment_paths = ev.file_paths();
    let text_clean = ev.combined_text();
    let text_clean = text_clean.trim();
    if text_clean.is_empty() && image_paths.is_empty() && attachment_paths.is_empty() {
        return;
    }

    let zone = classify_trust_zone(&target.name, &target.chat_type, &cfg.owner_channels);
    let is_self_chat = is_self_chat_name(&target.name);
    if is_self_chat && is_bot_reply_text(text_clean) {
        return;
    }

    let img_key = image_paths
        .iter()
        .filter_map(|p| std::path::Path::new(p).file_name().and_then(|n| n.to_str()))
        .collect::<Vec<_>>()
        .join(",");
    let anchor = ev.turn_anchor.trim();
    let hash = match (anchor.is_empty(), img_key.is_empty()) {
        (true, true) => format!("{}::{}", target.name, text_clean),
        (true, false) => format!("{}::{}::{}", target.name, text_clean, img_key),
        (false, true) => format!("{}::{}::{}", target.name, anchor, text_clean),
        (false, false) => format!("{}::{}::{}::{}", target.name, anchor, text_clean, img_key),
    };
    if state
        .memory
        .is_seen(&ev.channel_id, &hash)
        .unwrap_or(false)
    {
        return;
    }
    let flight_key = format!("{}::{}", ev.channel_id, hash);
    if !dispatcher.try_claim_in_flight(&flight_key) {
        return;
    }

    let self_at = if !cfg.self_wechat_name.trim().is_empty() {
        Some(format!("@{}", cfg.self_wechat_name.trim()))
    } else {
        None
    };
    let explicit_mention = target.triggers.iter().any(|kw| text_clean.contains(kw))
        || self_at.as_deref().is_some_and(|at| text_clean.contains(at));

    let should_trigger = if zone == TrustZoneKind::OwnerZone {
        if !is_self_chat && target.trigger_mode == "all" {
            true
        } else {
            is_owner_trigger(text_clean, &target.triggers)
        }
    } else {
        match target.trigger_mode.as_str() {
            "all" => true,
            _ => explicit_mention,
        }
    };
    let short_trace = uuid::Uuid::new_v4().to_string()[..8].to_string();

    if !should_trigger {
        let _ = state.memory.mark_seen(&ev.channel_id, &hash, &target.name);
        dispatcher.release_in_flight(&flight_key);
        state.memory.add_trace_event(
            &ev.channel_id,
            &short_trace,
            "info",
            "detect",
            &target.name,
            &format!(
                "检测到白名单新消息但未命中触发条件（trigger_mode={}）：{}",
                target.trigger_mode, text_clean
            ),
            &serde_json::json!({
                "ocr_text": text_clean,
                "trigger_mode": target.trigger_mode,
                "triggered": false,
            })
            .to_string(),
        );
        return;
    }

    let detect_msg = if image_paths.is_empty() {
        format!("检测到新消息（OCR 识别内容）：{}", text_clean)
    } else {
        format!(
            "检测到多模态新消息（含 {} 张图片/表情包）：{}",
            image_paths.len(),
            text_clean
        )
    };
    state.memory.add_trace_event(
        &ev.channel_id,
        &short_trace,
        "info",
        "detect",
        &target.name,
        &detect_msg,
        &serde_json::json!({
            "ocr_text": text_clean,
            "image_paths": image_paths,
            "event_id": ev.event_id,
            "triggered": true,
        })
        .to_string(),
    );

    info!(
        trace_id = %short_trace,
        channel = %ev.channel_id,
        target = %target.name,
        zone = ?zone,
        images = image_paths.len(),
        text = %text_clean,
        "dispatching canonical event to session lane"
    );

    let inbound_has_voice = ev.has_voice_input();
    dispatcher
        .dispatch(LaneEvent {
            trace_id: short_trace,
            dedup_hash: hash,
            extra_dedup_hashes: Vec::new(),
            channel_id: ev.channel_id.clone(),
            target: target.clone(),
            text: text_clean.to_string(),
            image_paths,
            attachment_paths,
            senders: if ev.sender_name.is_empty() {
                Vec::new()
            } else {
                vec![ev.sender_name]
            },
            explicit_mention,
            inbound_has_voice,
        })
        .await;
}

fn resolve_persona_root() -> Result<PathBuf> {
    if let Ok(env_dir) = std::env::var("MOCHI_PERSONA_DIR").or_else(|_| std::env::var("YUZU_PERSONA_DIR")) {
        let p = PathBuf::from(env_dir);
        if p.join("persona.yaml").exists() {
            return Ok(p);
        }
    }
    for cand in [
        PathBuf::from("/app/persona"),
        PathBuf::from("persona"),
        PathBuf::from("/app/examples/persona"),
        PathBuf::from("examples/persona"),
    ] {
        if cand.join("persona.yaml").exists() {
            return Ok(cand);
        }
    }
    anyhow::bail!("未找到必需的 persona/persona.yaml（已检查 MOCHI_PERSONA_DIR、/app/persona、./persona、./examples/persona）")
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "info,yuzu_daemon=info,yuzu_control_plane=info,yuzu_channel_wechat=info".into()),
        )
        .init();

    let data_dir = PathBuf::from(
        std::env::var("MOCHI_DATA_DIR")
            .or_else(|_| std::env::var("YUZU_DATA_DIR"))
            .unwrap_or_else(|_| "/app/data".into()),
    );
    let config_path = data_dir.join("config.json");
    let brain_dir = data_dir.join("brain");
    let workspace_dir = data_dir.join("workspace");
    let meme_dir = data_dir.join("memes");

    let config_store = Arc::new(ConfigStore::load_or_create(&config_path)?);
    let initial_cfg = config_store.get();

    // Strict Persona SSOT loading (no silent fallback to hardcoded prompt)
    let persona_root = resolve_persona_root()?;
    let persona = Arc::new(PersonaEngine::load_strict(&persona_root, "wechat-auto")?);
    let compiled_soul = persona.compile_soul_prompt("wechat-auto");

    let model_manager = Arc::new(ModelRuntimeManager::new(&initial_cfg.llm));
    let memory = Arc::new(BrainMemoryStore::open(&brain_dir, Some(&compiled_soul))?);

    let skill_roots = vec![
        brain_dir.join("skills"),
        PathBuf::from("/app/skills"),
        PathBuf::from("skills"),
        PathBuf::from("/app/examples/brain/skills"),
        PathBuf::from("examples/brain/skills"),
    ];
    let skills = Arc::new(SkillRegistry::discover(&skill_roots));

    // Verify required default reply skill exists at startup
    skills
        .resolve_reply_skill(
            &initial_cfg.default_reply_skill,
            &initial_cfg.default_reply_skill,
            TrustZoneKind::UntrustedZone,
        )
        .with_context(|| {
            format!(
                "启动校验失败：默认回复技能 `{}` 不存在或不合规，请检查 data/brain/skills/",
                initial_cfg.default_reply_skill
            )
        })?;

    let compiler = Arc::new(ContextCompiler::new(workspace_dir.join("scratch")));
    let sandbox = Arc::new(SandboxExecutor::new(&workspace_dir));

    // Plug in Driver #1: WeChatDriver (future drivers simply register into `driver_list`)
    let wechat_driver = Arc::new(WeChatDriver::with_media_dir(
        initial_cfg.ui_geometry.clone(),
        initial_cfg.owner_channels.clone(),
        data_dir.join("inbound_media"),
    ));
    let driver_list: Vec<Arc<dyn ChannelDriver>> = vec![wechat_driver];
    let mut driver_map: HashMap<String, Arc<dyn ChannelDriver>> = HashMap::new();
    let mut driver_handles_map: BTreeMap<String, Arc<dyn ChannelDriver>> = BTreeMap::new();
    let mut initial_health: BTreeMap<String, yuzu_core::DriverHealth> = BTreeMap::new();
    for d in &driver_list {
        driver_map.insert(d.channel_id().to_string(), d.clone());
        driver_handles_map.insert(d.channel_id().to_string(), d.clone());
        initial_health.insert(d.channel_id().to_string(), d.health().await);
    }

    let mut avatar_candidates = Vec::new();
    if let Ok(env_av) = std::env::var("MOCHI_AVATAR_PATH") {
        avatar_candidates.push(PathBuf::from(env_av));
    }
    avatar_candidates.extend([
        PathBuf::from("/app/assets/avatar.png"),
        PathBuf::from("assets/avatar.png"),
        data_dir.join("avatar/avatar.png"),
    ]);
    let avatar_path = avatar_candidates.into_iter().find(|p| p.exists());

    let arbitrator = Arc::new(yuzu_desktop::DesktopArbitrator::new());
    let mcp_runtime = Arc::new(yuzu_mcp::McpRuntime::new(
        config_store.clone(),
        memory.clone(),
        arbitrator,
        workspace_dir.clone(),
    ));

    let state = Arc::new(ControlPlaneState {
        config_store: config_store.clone(),
        model_manager: model_manager.clone(),
        memory: memory.clone(),
        skills: skills.clone(),
        persona,
        compiler,
        meme_dir,
        avatar_path,
        poll_count: AtomicU64::new(0),
        heartbeat_count: AtomicU64::new(0),
        drivers: RwLock::new(initial_health),
        driver_handles: RwLock::new(driver_handles_map),
        agent_state: RwLock::new("STARTING".into()),
        mcp: mcp_runtime,
    });

    let cancel = CancellationToken::new();
    let (requeue_tx, requeue_rx) = mpsc::unbounded_channel::<CanonicalEvent>();
    let dispatcher = Arc::new(LaneDispatcher::new(
        Arc::new(driver_map),
        state.clone(),
        sandbox.clone(),
        requeue_tx,
        cancel.clone(),
    ));

    tokio::spawn(heartbeat_loop(state.clone(), cancel.clone()));
    tokio::spawn(driver_poll_loop(
        state.clone(),
        driver_list,
        dispatcher.clone(),
        requeue_rx,
        cancel.clone(),
    ));

    let host = std::env::var("AGENT_HOST").unwrap_or_else(|_| initial_cfg.host.clone());
    let port: u16 = std::env::var("AGENT_PORT")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(initial_cfg.port);
    let addr = format!("{host}:{port}");

    info!(
        addr = %addr,
        active_provider = %model_manager.active_snapshot().provider_id,
        default_reply_skill = %initial_cfg.default_reply_skill,
        discovered_skills = skills.list().len(),
        "yuzu-agent (Mochi Personal Agent OS) listening"
    );

    let listener = tokio::net::TcpListener::bind(&addr).await?;
    let app = build_router(state);
    axum::serve(listener, app)
        .with_graceful_shutdown(async move {
            let _ = tokio::signal::ctrl_c().await;
            cancel.cancel();
            info!("yuzu-agent received shutdown signal");
        })
        .await?;

    Ok(())
}

/// Detects explicit user requests asking the Agent to reply with a voice message,
/// honoring explicit negations ("别发语音", "不用语音", "打字就行") and strictly
/// avoiding false positives on unrelated phrases like "Python语言" or "自然语言".
fn detect_explicit_voice_request(text: &str) -> bool {
    let low = text.trim().to_lowercase();
    if low.is_empty() {
        return false;
    }
    const NEGATIONS: &[&str] = &[
        "别发语音", "不要发语音", "不用发语音", "别用语音", "不要用语音", "不用语音",
        "别发声音", "不要发声音", "打字就行", "发文字就行", "发字就行", "文字回我",
        "文字回复", "别发条语音", "no voice", "don't send voice", "dont send voice",
    ];
    if NEGATIONS.iter().any(|n| low.contains(n)) {
        return false;
    }
    const PATTERNS: &[&str] = &[
        "发语音", "发条语音", "发个语音", "发段语音", "来条语音", "来个语音", "来段语音",
        "回条语音", "回个语音", "用语音", "语音回复", "语音回我", "语音说", "语音讲",
        "语音聊", "说给我听", "念给我听", "读给我听", "讲给我听", "唱给我听", "给我唱",
        "唱首歌给我", "唱一首给我", "发段话给我听", "说两句给我听", "讲两句给我听",
        "开口说", "听听你的声音", "听你声音", "用粤语说", "用粤语回", "用粤语讲",
        "用粤语聊", "用广东话说", "用东北话说", "用东北话回", "用东北话讲",
        "用陕西话说", "用陕西话回", "用台湾腔说", "用台湾腔回", "send voice", "voice reply",
    ];
    PATTERNS.iter().any(|p| low.contains(p))
}

/// Detects blatant voice self-denial contradictions when a turn is actually scheduled
/// to be delivered as a native WeChat voice bubble (while allowing honest singing/melody jokes).
fn detect_voice_denial_contradiction(bubbles: &[String]) -> bool {
    let joined = bubbles.join(" ").to_lowercase();
    const CONTRADICTIONS: &[&str] = &[
        "发不了语音", "不能发语音", "无法发语音", "不会发语音", "没法发语音",
        "不支持发语音", "发不出语音", "不能用语音", "只能发文字", "只能打字",
        "纯文字ai", "纯文字打工人", "纯文字助手", "没有麦克风", "没麦克风",
        "cannot send voice", "can't send voice", "text-only",
    ];
    CONTRADICTIONS.iter().any(|p| joined.contains(p))
}

/// Detects Chinese dialect cues from explicit requests or unmistakable lexical footprints.
fn detect_requested_dialect(text: &str) -> Option<String> {
    let t = text.trim();
    if t.is_empty() {
        return None;
    }
    if ["粤语", "广东话", "白话", "香港话", "唔该", "食咗", "喺边度", "咩事", "搞掂", "冇"]
        .iter()
        .any(|k| t.contains(k))
    {
        return Some("粤语".into());
    }
    if ["东北话", "东北味", "嘎哈", "干哈", "贼拉", "埋汰", "咋整"]
        .iter()
        .any(|k| t.contains(k))
    {
        return Some("东北话".into());
    }
    if ["陕西话", "西安话", "关中话", "额滴神", "嘹咋咧"]
        .iter()
        .any(|k| t.contains(k))
    {
        return Some("陕西话".into());
    }
    if ["台湾腔", "台湾话", "台语", "机车", "拍谢"]
        .iter()
        .any(|k| t.contains(k))
    {
        return Some("台湾腔".into());
    }
    None
}

fn evaluate_voice_trigger(
    cfg_voice_enabled: bool,
    target_allows_voice: bool,
    driver_supports_voice: bool,
    is_sensitive: bool,
    inbound_has_voice: bool,
    text: &str,
) -> Option<(&'static str, Option<String>)> {
    if !cfg_voice_enabled || !target_allows_voice || !driver_supports_voice || is_sensitive {
        return None;
    }
    if inbound_has_voice {
        return Some(("inbound_voice", detect_requested_dialect(text)));
    }
    if detect_explicit_voice_request(text) {
        return Some(("explicit_request", detect_requested_dialect(text)));
    }
    None
}

fn prepare_voice_and_text_delivery(
    owner_bubbles: &[String],
    is_expert_run: bool,
    max_voice_chars: usize,
    long_summary_chars: usize,
) -> (String, Vec<String>) {
    let joined = owner_bubbles.join(" ");
    let full_clean = sanitize_text_for_speech(&joined, max_voice_chars.saturating_mul(4).max(200));
    if !is_expert_run && full_clean.chars().count() <= max_voice_chars {
        (full_clean, Vec::new())
    } else {
        let summary = sanitize_text_for_speech(&joined, long_summary_chars);
        (summary, owner_bubbles.to_vec())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_incomplete_human_multi_bubble_thoughts() {
        assert!(looks_incomplete_thought("背了一天的书，出来吃顿饭想整点"));
        assert!(looks_incomplete_thought("被学校做局了"));
        assert!(looks_incomplete_thought("刚打开冰箱，结果"));
        assert!(!looks_incomplete_thought("今天天气真不错，开心！"));
        assert!(!looks_incomplete_thought("结果发现两天前到现在一直没有进货，太离谱了。"));

        let (q_inc, cap) = compute_debounce_window("group", "被学校做局了", false);
        assert_eq!(q_inc, Duration::from_secs(9));
        assert_eq!(cap, Duration::from_secs(16));

        let (q_done, _) = compute_debounce_window("group", "今天终于搞定啦，开心！", false);
        assert_eq!(q_done, Duration::from_secs(5));

        let (q_img_dm, cap_img_dm) = compute_debounce_window("user", "[对方发来一张表情包/图片]", true);
        assert_eq!(q_img_dm, Duration::from_secs(9));
        assert_eq!(cap_img_dm, Duration::from_secs(22));
        assert!(is_image_only_bubble("[图片] [对方发来一张表情包/图片]", true));
        assert!(!is_image_only_bubble("你帮我看看这是什么意思", true));
        assert!(is_material_dump_bubble("【紧急通知】接区委组织部通知，现需开展摸排", false, false));
        assert!(is_material_dump_bubble("帮我看下 https://example.com/notice", false, false));
        assert!(is_material_dump_bubble("看附件", false, true));
        assert!(!is_material_dump_bubble("今晚吃啥", false, false));
    }

    #[test]
    fn owner_error_diagnostics_distinguish_timeout_from_auth() {
        let t = format_owner_generation_error("agy CLI 调用超时（62s，model=gemini-helium-medium）");
        assert!(t.contains("超时"));
        assert!(t.contains("无需重登"));

        let a = format_owner_generation_error("agy CLI 返回错误: 401 unauthorized");
        assert!(a.contains("重新登录"));
    }

    #[test]
    fn expert_mode_triggers_and_single_turn_followup_lifecycle() {
        assert_eq!(detect_expert_trigger("开启专家模式", false), ExpertTrigger::ExplicitOnOnly);
        assert_eq!(detect_expert_trigger("请启用专家模式回复", false), ExpertTrigger::ExplicitOnOnly);
        assert_eq!(
            detect_expert_trigger("用专家模式帮我看看上面这条通知什么意思", false),
            ExpertTrigger::ExplicitOnWithQuery
        );
        assert_eq!(
            detect_expert_trigger("开启专家模式", true),
            ExpertTrigger::ExplicitOnWithQuery
        );
        assert_eq!(detect_expert_trigger("关闭专家模式", false), ExpertTrigger::ExplicitOff);
        assert_eq!(detect_expert_trigger("今晚吃啥", false), ExpertTrigger::None);
        assert_eq!(format_expert_ai_tag("【Mochi Agent】"), "【Mochi Agent · 专家模式】");

        let mut tracker = ExpertModeTracker::default();
        tracker.arm("wechat::family");
        assert!(tracker.take_armed("wechat::family"));
        assert!(!tracker.take_armed("wechat::family"));

        tracker.mark_completed("wechat::family");
        assert!(tracker.is_completed_just_now("wechat::family"));
        tracker.clear("wechat::family");
        assert!(!tracker.is_completed_just_now("wechat::family"));
    }

    #[test]
    fn anti_loop_guard_blocks_self_echo_and_caps_unprompted_group_replies() {
        let mut guard = AntiLoopGuard::default();
        let key = "wechat::demo_group";
        let sent = vec!["【Mochi Agent】\n哈哈哈这也太离谱了吧，两天没进货直接空军".to_string()];
        guard.record_outbound(key, &sent, true);

        assert!(guard.is_recent_self_echo(key, "哈哈哈这也太离谱了吧，两天没进货直接空军"));
        assert!(!guard.is_recent_self_echo(key, "晚上去哪吃火锅"));

        assert_eq!(guard.check_group_budget_exceeded(key, false), None);
        guard.record_outbound(key, &sent, true);
        guard.record_outbound(key, &sent, true);
        guard.record_outbound(key, &sent, true);
        // 4 unprompted replies in 5m -> circuit-break unprompted, but still allow explicit @mention
        assert_eq!(guard.check_group_budget_exceeded(key, false), Some(4));
        assert_eq!(guard.check_group_budget_exceeded(key, true), None);
    }

    #[test]
    fn voice_trigger_matches_inbound_voice_and_explicit_request_while_blocking_sensitive() {
        let r1 = evaluate_voice_trigger(true, true, true, false, true, "你今天食咗饭未呀");
        assert_eq!(r1, Some(("inbound_voice", Some("粤语".to_string()))));

        let r2 = evaluate_voice_trigger(true, true, true, false, false, "用东北话发语音跟我唠两句");
        assert_eq!(r2, Some(("explicit_request", Some("东北话".to_string()))));

        assert_eq!(
            evaluate_voice_trigger(true, true, true, false, false, "你觉得用Python语言还是Rust好？"),
            None
        );

        assert_eq!(
            evaluate_voice_trigger(true, true, true, true, true, "快给我转账500块"),
            None
        );

        assert_eq!(
            evaluate_voice_trigger(true, false, true, false, true, "哈喽"),
            None
        );
    }

    #[test]
    fn long_reply_and_expert_mode_split_into_short_voice_summary_plus_full_text() {
        let short = vec!["【AI - Mochi】\n好嘞，今晚七点不见不散呀！".to_string()];
        let (spoken, follow) = prepare_voice_and_text_delivery(&short, false, 80, 60);
        assert_eq!(spoken, "好嘞，今晚七点不见不散呀！");
        assert!(follow.is_empty());

        let long_expert = vec![
            "【AI - Mochi · 专家模式】\n核心结论：这份摸底表只针对近两年未就业毕业生，你已经工作交社保了，完全不用填。".to_string(),
            "详细拆解：1. 背景是常规摸底；2. 不填无任何后果；3. 切勿在群里发身份证号。".to_string(),
        ];
        let (spoken2, follow2) = prepare_voice_and_text_delivery(&long_expert, true, 80, 60);
        assert!(spoken2.chars().count() <= 60);
        assert_eq!(follow2.len(), 2);
    }

    #[test]
    fn voice_request_respects_negations_natural_dialect_phrasings_and_denial_guard() {
        assert!(!detect_explicit_voice_request("今天在开会别发语音，打字就行"));
        assert!(!detect_explicit_voice_request("不用发语音了"));
        assert!(detect_explicit_voice_request("来条语音跟我打个招呼"));
        assert!(detect_explicit_voice_request("用粤语回我两句"));
        assert!(detect_explicit_voice_request("唱给我听听看"));

        assert!(detect_voice_denial_contradiction(&[
            "哈哈我是纯文字AI，发不了语音啦～".to_string()
        ]));
        assert!(detect_voice_denial_contradiction(&[
            "抱歉我现在没有麦克风只能打字".to_string()
        ]));
        assert!(!detect_voice_denial_contradiction(&[
            "语音条能直接开口念给你听，不过咱五音不全带不动旋律哈哈！".to_string()
        ]));
    }
}
