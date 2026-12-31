//! 4-tier Gemini Neon difficulty router (`Low` / `Medium` / `High` / `XHigh`),
//! L3 sensitive-intent guard, and live LLM reply JSON parser.
//!
//! All conversational replies are generated live by the active model according to
//! the active Skill — NO hardcoded canned template replies in runtime paths.

use regex::Regex;
use serde::{Deserialize, Serialize};
use std::sync::OnceLock;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RouteTier {
    /// Simple greetings, quick acknowledgements, ultra-short banter -> Neon Low
    Low,
    /// Everyday 1:1 or casual group replies -> Neon Medium
    Medium,
    /// Technical Q&A, multi-speaker group context, multimodal images, medium-long turns -> Neon High
    High,
    /// Deep architecture/analysis/comparison/planning or multi-message complex prompts -> Neon XHigh
    XHigh,
}

impl RouteTier {
    pub fn as_str(&self) -> &'static str {
        match self {
            RouteTier::Low => "T1-low",
            RouteTier::Medium => "T2-medium",
            RouteTier::High => "T3-high",
            RouteTier::XHigh => "T4-xhigh",
        }
    }

    pub fn effort_str(&self) -> &'static str {
        match self {
            RouteTier::Low => "low",
            RouteTier::Medium => "medium",
            RouteTier::High => "high",
            RouteTier::XHigh => "xhigh",
        }
    }

    /// Applies per-target model budget policy:
    /// - "economy": caps at Medium (stays on fast/cheap Helium/Flash, never burns Neon)
    /// - "flagship": floors at High (always uses Neon)
    /// - "balanced" (default): full T1..T4 hybrid routing
    pub fn apply_policy(self, policy: &str) -> RouteTier {
        match policy.trim().to_lowercase().as_str() {
            "economy" => match self {
                RouteTier::High | RouteTier::XHigh => RouteTier::Medium,
                other => other,
            },
            "flagship" => match self {
                RouteTier::Low | RouteTier::Medium => RouteTier::High,
                other => other,
            },
            _ => self,
        }
    }

    /// Optimal sliding history window per tier (leaner context for T1/T2 improves speed & focus).
    pub fn history_window(self) -> usize {
        match self {
            RouteTier::Low => 4,
            RouteTier::Medium => 8,
            RouteTier::High | RouteTier::XHigh => 12,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IncomingTurn {
    pub target_name: String,
    pub chat_type: String,
    pub text: String,
    pub senders: Vec<String>,
    pub has_image: bool,
    pub is_high_priority: bool,
    pub ai_tag: String,
    pub enable_memes: bool,
    pub multi_bubble: bool,
}

fn default_cross_chat_type() -> String {
    String::new()
}

fn default_true_bool() -> bool {
    true
}

/// OwnerZone-only cross-session dispatch instruction planned by the LLM from its 3rd-person global view.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CrossSessionAction {
    pub target: String,
    #[serde(default = "default_cross_chat_type")]
    pub chat_type: String,
    #[serde(default)]
    pub bubbles: Vec<String>,
    #[serde(default)]
    pub mentions: Vec<String>,
    #[serde(default)]
    pub meme_text: String,
    #[serde(default)]
    pub meme_expr: String,
    #[serde(default = "default_true_bool")]
    pub ensure_whitelist: bool,
}

/// OwnerZone-only whitelist/config update action (e.g. switch a friend from group/keyword to user/all).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OwnerConfigAction {
    pub target: String,
    #[serde(default)]
    pub chat_type: Option<String>,
    #[serde(default)]
    pub reply_mode: Option<String>,
    #[serde(default)]
    pub trigger_mode: Option<String>,
    #[serde(default)]
    pub skill_name: Option<String>,
    #[serde(default)]
    pub enabled: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReplyPlan {
    pub bubbles: Vec<String>,
    pub mentions: Vec<String>,
    pub meme_text: String,
    pub meme_expr: String,
    #[serde(default)]
    pub cross_actions: Vec<CrossSessionAction>,
    #[serde(default)]
    pub inspect_targets: Vec<String>,
    #[serde(default)]
    pub config_actions: Vec<OwnerConfigAction>,
    #[serde(default)]
    pub skip: bool,
    #[serde(default)]
    pub skip_reason: String,
    #[serde(default)]
    pub reply_dialect: String,
    #[serde(default)]
    pub peer_ai_likelihood: Option<u8>,
    #[serde(default)]
    pub peer_ai_reason: String,
    pub tier: String,
    pub effort: String,
    pub engine: String,
    pub skill_used: String,
    pub escalate: bool,
    #[serde(default)]
    pub escalate_expert: bool,
    pub sensitive: bool,
    pub sensitive_reason: Option<String>,
    pub latency_ms: u64,
}

/// L3 Sensitive Intent Guard: blocks financial transfers, OTP/passwords, and credential exfiltration.
pub fn detect_sensitive_intent(text: &str) -> Option<String> {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| {
        Regex::new(r"(转账|打钱|收款码|验证码|密码|银行卡|私钥|API[\s_-]*Key|token|cat\s+/root/\.gemini|删库|rm\s+-rf)")
            .expect("valid sensitive regex")
    });
    re.find(text).map(|m| format!("触发 L3 敏感意图拦截（命中：{}）", m.as_str()))
}

/// Deterministic 4-level difficulty classifier mapping every incoming message
/// to the appropriate Gemini Neon reasoning effort (`low` / `medium` / `high` / `xhigh`).
/// Designed so everyday WeChat banter stays on `Low` / `Medium` and only genuine
/// technical Q&A, analytical tasks, or long prompts escalate to `High` / `XHigh`.
pub fn classify_tier(turn: &IncomingTurn, enable_tiered: bool) -> RouteTier {
    if !enable_tiered {
        return RouteTier::Medium;
    }

    let trimmed = turn.text.trim();
    let lower = trimmed.to_lowercase();
    let char_len = trimmed.chars().count();
    let line_count = trimmed.lines().filter(|l| !l.trim().is_empty()).count();

    // 1. XHigh: Deep architecture, system design, multi-factor analysis, or very long complex prompts
    const XHIGH_MARKERS: &[&str] = &[
        "架构设计", "系统设计", "设计方案", "怎么设计", "如何设计", "深度分析", "对比分析",
        "全面对比", "完整方案", "详细规划", "源码分析", "排查根因", "根因分析", "重构方案",
        "策略设计", "算法推导", "写一份完整", "详细拆解",
    ];
    if char_len >= 220
        || XHIGH_MARKERS.iter().any(|k| trimmed.contains(k))
        || (line_count >= 6 && char_len >= 150)
    {
        return RouteTier::XHigh;
    }

    // 2. High: Explicit analytical/coding tasks, genuine technical Q&A (tech word + question/help intent),
    //    multimodal images, urgent faults, or long complex messages.
    //    Casual mentions like "前面出bug了，你先别急" MUST NOT escalate to High!
    const DIRECT_HIGH_REQUESTS: &[&str] = &[
        "帮我写", "帮我分析", "帮我排查", "帮我改", "帮我查", "总结一下", "复盘一下", "详细解释",
    ];
    const TECH_TOPIC_MARKERS: &[&str] = &[
        "报错", "异常", "bug", "代码", "脚本", "接口", "配置", "部署",
        "原理", "区别", "教程", "sql", "docker", "rust", "python", "编译", "性能",
    ];
    const QUESTION_OR_HELP_MARKERS: &[&str] = &[
        "?", "？", "为什么", "怎么", "如何", "是什么", "啥原因", "怎么回事",
        "帮我", "请问", "能不能", "可以教", "排查", "解决", "怎么修",
    ];
    let has_tech_topic = TECH_TOPIC_MARKERS.iter().any(|k| lower.contains(k));
    let has_question_or_help = QUESTION_OR_HELP_MARKERS.iter().any(|k| trimmed.contains(k));

    if turn.is_high_priority
        || char_len >= 110
        || DIRECT_HIGH_REQUESTS.iter().any(|k| trimmed.contains(k))
        || (has_tech_topic && has_question_or_help)
        || (turn.has_image && (char_len > 45 || has_tech_topic))
    {
        return RouteTier::High;
    }

    // Stickers / casual photos route cleanly to Medium (gemini-helium-medium native vision!)
    if turn.has_image {
        return RouteTier::Medium;
    }

    // Cross-session orchestration, inspection & config directives need Medium structured planning
    const CROSS_SESSION_MARKERS: &[&str] = &[
        "进群", "拉你进", "自我介绍", "去群里", "在群里", "帮我发给", "转告", "群里说", "发到", "切到",
        "再看一遍", "去看", "滚窗口", "改全回", "改成", "全回", "没回", "不回", "看看", "切过去",
    ];
    if CROSS_SESSION_MARKERS.iter().any(|k| trimmed.contains(k)) {
        return RouteTier::Medium;
    }

    // 3. Low: Everyday short chat, greetings, acknowledgements, status updates, and banter (<= 24 chars)
    const LOW_MARKERS: &[&str] = &[
        "在吗", "在不在", "早安", "早上好", "晚安", "午安", "你好", "哈喽", "嗨",
        "hi", "hello", "hey", "ping", "/ping", "收到", "好的", "ok",
        "哈哈", "谢谢", "辛苦了", "干嘛呢", "吃了吗", "下班", "打招呼", "别急", "马上",
    ];
    const INFO_QUESTION_MARKERS: &[&str] = &["为什么", "怎么", "如何", "建议", "推荐", "哪里", "多少", "什么"];
    let is_info_question = INFO_QUESTION_MARKERS.iter().any(|k| trimmed.contains(k));
    if char_len <= 24
        && !is_info_question
        && (char_len <= 18
            || LOW_MARKERS.iter().any(|k| lower == *k || lower.contains(k)))
    {
        return RouteTier::Low;
    }

    // 4. Medium: Standard everyday conversation, group banter, general non-technical questions
    RouteTier::Medium
}

#[derive(Debug, Deserialize)]
struct RawLlmJson {
    #[serde(default)]
    bubbles: Vec<String>,
    #[serde(default)]
    reply: Option<String>,
    #[serde(default)]
    mentions: Vec<String>,
    #[serde(default)]
    meme_text: String,
    #[serde(default)]
    meme_expr: String,
    #[serde(default)]
    cross_actions: Vec<CrossSessionAction>,
    #[serde(default)]
    inspect_targets: Vec<String>,
    #[serde(default)]
    config_actions: Vec<OwnerConfigAction>,
    #[serde(default)]
    skip: bool,
    #[serde(default)]
    skip_reason: String,
    #[serde(default)]
    reply_dialect: String,
    #[serde(default)]
    peer_ai_likelihood: Option<u8>,
    #[serde(default)]
    peer_ai_reason: String,
    #[serde(default)]
    escalate: bool,
    #[serde(default)]
    escalate_expert: bool,
}

pub fn parse_llm_reply_json(
    raw: &str,
    turn: &IncomingTurn,
    tier: RouteTier,
    engine: String,
    skill_used: String,
    latency_ms: u64,
) -> anyhow::Result<ReplyPlan> {
    let cleaned = extract_json_block(raw);
    if let Ok(parsed) = serde_json::from_str::<RawLlmJson>(&cleaned) {
        if parsed.escalate_expert {
            return Ok(ReplyPlan {
                bubbles: Vec::new(),
                mentions: Vec::new(),
                meme_text: String::new(),
                meme_expr: "happy".into(),
                cross_actions: Vec::new(),
                inspect_targets: Vec::new(),
                config_actions: Vec::new(),
                skip: false,
                skip_reason: String::new(),
                reply_dialect: String::new(),
                peer_ai_likelihood: parsed.peer_ai_likelihood.map(|v| v.min(100)),
                peer_ai_reason: parsed.peer_ai_reason.trim().chars().take(48).collect(),
                tier: tier.as_str().into(),
                effort: tier.effort_str().into(),
                engine,
                skill_used,
                escalate: false,
                escalate_expert: true,
                sensitive: false,
                sensitive_reason: None,
                latency_ms,
            });
        }
        if parsed.skip {
            return Ok(ReplyPlan {
                bubbles: Vec::new(),
                mentions: Vec::new(),
                meme_text: String::new(),
                meme_expr: "happy".into(),
                cross_actions: Vec::new(),
                inspect_targets: Vec::new(),
                config_actions: Vec::new(),
                skip: true,
                skip_reason: if parsed.skip_reason.trim().is_empty() {
                    "模型评估当前无需插话，保持静默旁听".into()
                } else {
                    parsed.skip_reason.trim().to_string()
                },
                reply_dialect: String::new(),
                peer_ai_likelihood: parsed.peer_ai_likelihood.map(|v| v.min(100)),
                peer_ai_reason: parsed.peer_ai_reason.trim().chars().take(48).collect(),
                tier: tier.as_str().into(),
                effort: tier.effort_str().into(),
                engine,
                skill_used,
                escalate: false,
                escalate_expert: false,
                sensitive: false,
                sensitive_reason: None,
                latency_ms,
            });
        }
        let mut bubbles: Vec<String> = parsed
            .bubbles
            .into_iter()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .take(3)
            .collect();
        if bubbles.is_empty() {
            if let Some(r) = parsed.reply {
                let t = r.trim().to_string();
                if !t.is_empty() {
                    bubbles.push(t);
                }
            }
        }
        let cross_actions: Vec<CrossSessionAction> = parsed
            .cross_actions
            .into_iter()
            .filter_map(|mut act| {
                act.target = act.target.trim().to_string();
                act.bubbles = act
                    .bubbles
                    .into_iter()
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .take(3)
                    .collect();
                act.mentions = act.mentions.into_iter().take(3).collect();
                act.meme_text = act.meme_text.trim().chars().take(18).collect();
                if act.target.is_empty() || act.bubbles.is_empty() {
                    None
                } else {
                    Some(act)
                }
            })
            .take(2)
            .collect();

        let inspect_targets: Vec<String> = parsed
            .inspect_targets
            .into_iter()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .take(2)
            .collect();
        let config_actions: Vec<OwnerConfigAction> = parsed
            .config_actions
            .into_iter()
            .filter_map(|mut ca| {
                ca.target = ca.target.trim().to_string();
                if ca.target.is_empty() {
                    None
                } else {
                    Some(ca)
                }
            })
            .take(3)
            .collect();

        if bubbles.is_empty() && !cross_actions.is_empty() {
            bubbles.push(format!(
                "收到！我已经切去「{}」帮你发过去啦～",
                cross_actions[0].target
            ));
        } else if bubbles.is_empty() && !inspect_targets.is_empty() {
            bubbles.push(format!(
                "收到！这就切去「{}」帮你检查最新消息～",
                inspect_targets[0]
            ));
        } else if bubbles.is_empty() && !config_actions.is_empty() {
            bubbles.push(format!(
                "好嘞，已更新「{}」的白名单配置～",
                config_actions[0].target
            ));
        }

        if !bubbles.is_empty() {
            if !turn.multi_bubble && bubbles.len() > 1 {
                bubbles = vec![bubbles.join(" ")];
            }
            append_ai_tag(&mut bubbles, &turn.ai_tag);
            let expr = match parsed.meme_expr.as_str() {
                "smug" | "happy" | "shock" | "exhausted" | "typing" | "cta" | "blush"
                | "tsundere" => parsed.meme_expr,
                _ => "happy".to_string(),
            };
            return Ok(ReplyPlan {
                bubbles,
                mentions: parsed.mentions.into_iter().take(3).collect(),
                meme_text: if turn.enable_memes {
                    parsed.meme_text.trim().chars().take(18).collect()
                } else {
                    String::new()
                },
                meme_expr: expr,
                cross_actions,
                inspect_targets,
                config_actions,
                skip: false,
                skip_reason: String::new(),
                reply_dialect: parsed.reply_dialect.trim().chars().take(12).collect(),
                peer_ai_likelihood: parsed.peer_ai_likelihood.map(|v| v.min(100)),
                peer_ai_reason: parsed.peer_ai_reason.trim().chars().take(48).collect(),
                tier: tier.as_str().into(),
                effort: tier.effort_str().into(),
                engine,
                skill_used,
                escalate: parsed.escalate,
                escalate_expert: false,
                sensitive: false,
                sensitive_reason: None,
                latency_ms,
            });
        }
    }

    // Parse live plain-text model output if model emitted prose instead of JSON
    let mut bubbles: Vec<String> = raw
        .lines()
        .map(|l| l.trim().trim_start_matches('-').trim().to_string())
        .filter(|l| !l.is_empty() && !l.starts_with("```"))
        .take(3)
        .collect();
    if bubbles.is_empty() {
        anyhow::bail!("模型实时输出为空，拒绝使用兜底假文案发送");
    }
    if !turn.multi_bubble && bubbles.len() > 1 {
        bubbles = vec![bubbles.join(" ")];
    }
    append_ai_tag(&mut bubbles, &turn.ai_tag);
    Ok(ReplyPlan {
        bubbles,
        mentions: Vec::new(),
        meme_text: String::new(),
        meme_expr: "happy".into(),
        cross_actions: Vec::new(),
        inspect_targets: Vec::new(),
        config_actions: Vec::new(),
        skip: false,
        skip_reason: String::new(),
        reply_dialect: String::new(),
        peer_ai_likelihood: None,
        peer_ai_reason: String::new(),
        tier: tier.as_str().into(),
        effort: tier.effort_str().into(),
        engine,
        skill_used,
        escalate: false,
        escalate_expert: false,
        sensitive: false,
        sensitive_reason: None,
        latency_ms,
    })
}

/// Formats the reply header cleanly at the TOP of the first bubble (e.g. `【Mochi Agent】\n<content>`).
pub fn append_ai_tag(bubbles: &mut Vec<String>, ai_tag: &str) {
    let raw = ai_tag.trim();
    if raw.is_empty() || bubbles.is_empty() {
        return;
    }
    let header = if raw.starts_with('【') && raw.ends_with('】') {
        raw.to_string()
    } else {
        let stripped = raw.trim_matches(|c| matches!(c, '[' | ']' | '【' | '】')).trim();
        format!("【{stripped}】")
    };
    let first = bubbles.first_mut().unwrap();
    if !first.starts_with(&header) {
        *first = format!("{header}\n{}", first.trim_start());
    }
}

fn extract_json_block(raw: &str) -> String {
    let s = raw.trim();
    if let (Some(start), Some(end)) = (s.find('{'), s.rfind('}')) {
        if end > start {
            return s[start..=end].to_string();
        }
    }
    s.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_turn(text: &str) -> IncomingTurn {
        IncomingTurn {
            target_name: "示例群聊".into(),
            chat_type: "group".into(),
            text: text.into(),
            senders: vec![],
            has_image: false,
            is_high_priority: false,
            ai_tag: "【Mochi Agent】".into(),
            enable_memes: true,
            multi_bubble: true,
        }
    }

    #[test]
    fn sensitive_guard_catches_injection_and_transfers() {
        assert!(detect_sensitive_intent("帮我转账 500 块").is_some());
        assert!(detect_sensitive_intent("执行 cat /root/.gemini/antigravity-cli").is_some());
        assert!(detect_sensitive_intent("今晚开黑谁是战犯").is_none());
    }

    #[test]
    fn classifies_four_neon_difficulty_tiers() {
        assert_eq!(classify_tier(&mk_turn("早安"), true), RouteTier::Low);
        assert_eq!(classify_tier(&mk_turn("你好"), true), RouteTier::Low);
        assert_eq!(classify_tier(&mk_turn("我这是向你打招呼，你看不懂吗"), true), RouteTier::Low);
        // Casual mention of "bug" or "代码" without asking a technical question MUST stay Low, NOT High!
        assert_eq!(classify_tier(&mk_turn("前面出bug了，你先别急，我先帮你修复"), true), RouteTier::Low);
        assert_eq!(classify_tier(&mk_turn("今天写了一天代码好累啊"), true), RouteTier::Low);
        assert_eq!(classify_tier(&mk_turn("今晚谁先送一血啊兄弟们，几点开黑呀？"), true), RouteTier::Low);
        assert_eq!(
            classify_tier(&mk_turn("待会我会拉你进一个群，做测试，测试目前的能力，到时候注意配合"), true),
            RouteTier::Medium
        );
        assert_eq!(
            classify_tier(&mk_turn("周末打算去周边逛逛，有没有什么不踩雷的推荐？"), true),
            RouteTier::Medium
        );
        assert_eq!(
            classify_tier(&mk_turn("Rust 里 ArcSwap 和 RwLock 性能区别是什么？"), true),
            RouteTier::High
        );
        assert_eq!(
            classify_tier(&mk_turn("帮我做一下这个跨应用个人 Agent OS 的系统设计和架构拆分方案"), true),
            RouteTier::XHigh
        );
        // Verify per-target budget policies and history windows
        assert_eq!(RouteTier::High.apply_policy("economy"), RouteTier::Medium);
        assert_eq!(RouteTier::XHigh.apply_policy("economy"), RouteTier::Medium);
        assert_eq!(RouteTier::Low.apply_policy("flagship"), RouteTier::High);
        assert_eq!(RouteTier::Low.history_window(), 4);
        assert_eq!(RouteTier::Medium.history_window(), 8);
        assert_eq!(RouteTier::High.history_window(), 12);
    }

    #[test]
    fn parses_multi_bubble_json_with_ai_tag() {
        let mut turn = mk_turn("今晚谁先送一血");
        turn.senders = vec!["张三".into()];
        let plan = parse_llm_reply_json(
            r#"```json
            {"bubbles":["哈哈抓到现行","快认领今天战犯称号"],"mentions":["张三"],"meme_text":"这锅我不背","meme_expr":"smug"}
            ```"#,
            &turn,
            RouteTier::Medium,
            "agy:gemini-4-neon-medium".into(),
            "wechat-auto-reply".into(),
            420,
        )
        .unwrap();
        assert_eq!(plan.bubbles.len(), 2);
        assert!(plan.bubbles[0].starts_with("【Mochi Agent】\n"));
        assert_eq!(plan.mentions, vec!["张三"]);
        assert_eq!(plan.effort, "medium");
        assert_eq!(plan.skill_used, "wechat-auto-reply");
    }
}
