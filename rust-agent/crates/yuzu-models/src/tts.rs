//! Pluggable Text-to-Speech (`TtsProvider`) layer.
//! Currently ships with zero-cost, zero-GPU, zero-ffmpeg `EdgeFreeTtsProvider`
//! (invoking the container's `/usr/local/bin/yuzu-edge-tts` helper with free
//! Microsoft Edge neural voices including regional Chinese dialects).

use anyhow::{bail, Context, Result};
use async_trait::async_trait;
use regex::Regex;
use serde::Deserialize;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::process::Command;

#[derive(Debug, Clone)]
pub struct TtsRequest {
    pub text: String,
    pub dialect: Option<String>,
    pub voice_override: Option<String>,
    pub max_chars: usize,
    pub timeout_secs: u64,
}

#[derive(Debug, Clone)]
pub struct TtsOutput {
    pub wav_path: PathBuf,
    pub duration_secs: f32,
    pub voice_id: String,
    pub spoken_text: String,
    pub provider_id: String,
}

#[async_trait]
pub trait TtsProvider: Send + Sync {
    fn provider_id(&self) -> &str;
    async fn synthesize(&self, req: &TtsRequest) -> Result<TtsOutput>;
}

/// Maps an optional Chinese dialect cue to Microsoft Edge's free built-in regional neural voices.
pub fn select_edge_voice_for_dialect(dialect: Option<&str>, default_voice: &str) -> String {
    let fallback = if default_voice.trim().is_empty() {
        "zh-CN-XiaoyiNeural"
    } else {
        default_voice.trim()
    };
    let Some(raw) = dialect.map(str::trim).filter(|s| !s.is_empty()) else {
        return fallback.to_string();
    };
    let low = raw.to_lowercase();
    if low.contains("粤") || low.contains("广东") || low.contains("白话") || low.contains("香港") || low.contains("cantonese") || low.contains("yue") {
        return "zh-HK-HiuGaaiNeural".to_string();
    }
    if low.contains("东北") || low.contains("辽宁") || low.contains("沈阳") || low.contains("哈尔滨") || low.contains("dongbei") {
        return "zh-CN-liaoning-XiaobeiNeural".to_string();
    }
    if low.contains("陕西") || low.contains("西安") || low.contains("关中") || low.contains("shaanxi") {
        return "zh-CN-shaanxi-XiaoniNeural".to_string();
    }
    if low.contains("台湾") || low.contains("台北") || low.contains("台语") || low.contains("taiwan") {
        return "zh-TW-HsiaoChenNeural".to_string();
    }
    fallback.to_string()
}

/// Cleans reply text before speech synthesis so TTS never reads out AI prefix tags,
/// URLs, Markdown punctuation, or noisy symbol strings, and truncates cleanly within `max_chars`.
pub fn sanitize_text_for_speech(raw: &str, max_chars: usize) -> String {
    static RE_AI_TAG: OnceLock<Regex> = OnceLock::new();
    static RE_URL: OnceLock<Regex> = OnceLock::new();
    static RE_MD: OnceLock<Regex> = OnceLock::new();
    static RE_WS: OnceLock<Regex> = OnceLock::new();

    let re_ai_tag = RE_AI_TAG.get_or_init(|| {
        Regex::new(r"(?m)^\s*(?:【[^】]{2,32}】|\[(?:Gemini|DeepSeek|AI|Claude|Neon)[^\]]{0,24}\])\s*").unwrap()
    });
    let re_url = RE_URL.get_or_init(|| {
        Regex::new(r#"https?://[^\s<>"'`\u{3000}，。！？；：（）【】《》“”‘’]+"#).unwrap()
    });
    let re_md = RE_MD.get_or_init(|| Regex::new(r"[`*_~#>|•◆▪■●]+").unwrap());
    let re_ws = RE_WS.get_or_init(|| Regex::new(r"\s+").unwrap());

    let s = re_ai_tag.replace_all(raw, "");
    let s = re_url.replace_all(&s, "");
    let s = re_md.replace_all(&s, " ");
    // Strip emoji/pictographs so TTS doesn't pause oddly or vocalize unicode names
    let no_emoji: String = s
        .chars()
        .filter(|&c| {
            let cp = c as u32;
            !(0x1F300..=0x1FAFF).contains(&cp) && !(0x2600..=0x27BF).contains(&cp)
        })
        .collect();
    let compact = re_ws.replace_all(&no_emoji, " ").trim().to_string();

    let limit = max_chars.max(12);
    let chars: Vec<char> = compact.chars().collect();
    if chars.len() <= limit {
        return compact;
    }

    // Prefer cutting cleanly at the last sentence boundary before `limit` (UTF-8 char-safe)
    let slice: String = chars[..limit].iter().collect();
    if let Some((byte_idx, ch)) = slice
        .char_indices()
        .rev()
        .find(|(_, c)| matches!(c, '。' | '！' | '？' | '!' | '?' | '；' | '～' | '~'))
    {
        if byte_idx >= slice.len() / 2 {
            return slice[..byte_idx + ch.len_utf8()].trim().to_string();
        }
    }
    slice.trim_end_matches(['，', ',', '、', '：', ':']).trim().to_string()
}

pub struct EdgeFreeTtsProvider {
    helper_path: PathBuf,
    default_voice: String,
}

impl EdgeFreeTtsProvider {
    pub fn new(default_voice: impl Into<String>) -> Self {
        let helper_path = std::env::var("YUZU_EDGE_TTS_BIN")
            .map(PathBuf::from)
            .unwrap_or_else(|_| PathBuf::from("/usr/local/bin/yuzu-edge-tts"));
        Self {
            helper_path,
            default_voice: default_voice.into(),
        }
    }
}

#[derive(Debug, Deserialize)]
struct HelperResponse {
    ok: bool,
    wav_path: Option<String>,
    duration_secs: Option<f32>,
    voice: Option<String>,
    error: Option<String>,
}

#[async_trait]
impl TtsProvider for EdgeFreeTtsProvider {
    fn provider_id(&self) -> &str {
        "edge_tts"
    }

    async fn synthesize(&self, req: &TtsRequest) -> Result<TtsOutput> {
        let spoken_text = sanitize_text_for_speech(&req.text, req.max_chars);
        if spoken_text.is_empty() {
            bail!("语音合成文本清洗后为空");
        }
        if !self.helper_path.exists() {
            bail!("未找到 Edge-TTS 助手脚本：{}", self.helper_path.display());
        }

        let voice = req
            .voice_override
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .map(|s| s.trim().to_string())
            .unwrap_or_else(|| select_edge_voice_for_dialect(req.dialect.as_deref(), &self.default_voice));

        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis();
        let out_wav = Path::new("/tmp").join(format!("yuzu_tts_{ts}.wav"));

        let py_bin = if Path::new("/lsiopy/bin/python3").exists() {
            "/lsiopy/bin/python3"
        } else if which::which("python3").is_ok() {
            "python3"
        } else {
            "python"
        };

        let mut cmd = Command::new(py_bin);
        cmd.arg(&self.helper_path)
            .arg("--text")
            .arg(&spoken_text)
            .arg("--voice")
            .arg(&voice)
            .arg("--out")
            .arg(&out_wav)
            .kill_on_drop(true);

        let timeout = Duration::from_secs(req.timeout_secs.clamp(4, 25));
        let output = tokio::time::timeout(timeout, cmd.output())
            .await
            .with_context(|| format!("Edge-TTS 合成超时（>{}s）", timeout.as_secs()))?
            .context("启动 Edge-TTS 子进程失败")?;

        let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        let parsed: HelperResponse = serde_json::from_str(&stdout).with_context(|| {
            format!(
                "Edge-TTS 返回异常（status={}, stderr={}）",
                output.status,
                stderr.chars().take(180).collect::<String>()
            )
        })?;
        if !parsed.ok {
            bail!(
                "Edge-TTS 合成失败：{}",
                parsed.error.unwrap_or_else(|| "未知错误".into())
            );
        }

        let wav_path = parsed
            .wav_path
            .map(PathBuf::from)
            .unwrap_or(out_wav);
        if !wav_path.exists() {
            bail!("Edge-TTS 未生成有效 WAV 文件");
        }

        Ok(TtsOutput {
            wav_path,
            duration_secs: parsed.duration_secs.unwrap_or(3.0),
            voice_id: parsed.voice.unwrap_or(voice),
            spoken_text,
            provider_id: self.provider_id().to_string(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_chinese_dialects_to_free_edge_neural_voices() {
        assert_eq!(select_edge_voice_for_dialect(None, "zh-CN-XiaoyiNeural"), "zh-CN-XiaoyiNeural");
        assert_eq!(select_edge_voice_for_dialect(Some("粤语"), "zh-CN-XiaoyiNeural"), "zh-HK-HiuGaaiNeural");
        assert_eq!(select_edge_voice_for_dialect(Some("广东白话"), "zh-CN-XiaoyiNeural"), "zh-HK-HiuGaaiNeural");
        assert_eq!(select_edge_voice_for_dialect(Some("东北话"), "zh-CN-XiaoyiNeural"), "zh-CN-liaoning-XiaobeiNeural");
        assert_eq!(select_edge_voice_for_dialect(Some("陕西话"), "zh-CN-XiaoyiNeural"), "zh-CN-shaanxi-XiaoniNeural");
        assert_eq!(select_edge_voice_for_dialect(Some("台湾腔"), "zh-CN-XiaoyiNeural"), "zh-TW-HsiaoChenNeural");
        assert_eq!(select_edge_voice_for_dialect(Some("普通话"), "zh-CN-XiaoyiNeural"), "zh-CN-XiaoyiNeural");
    }

    #[test]
    fn sanitizes_ai_tags_urls_markdown_emojis_and_truncates_cleanly() {
        let raw = "【AI - Mochi · 专家模式】\n💡 **大白话结论**：明天上午截止，详情见 https://example.com/a，你不用填！🚀";
        let clean = sanitize_text_for_speech(raw, 80);
        assert!(!clean.contains("Gemini"));
        assert!(!clean.contains("https://"));
        assert!(!clean.contains("**"));
        assert!(!clean.contains('🚀'));
        assert!(clean.contains("大白话结论"));
        assert!(clean.contains("你不用填"));

        let long = "第一句很简单。第二句稍微长一点点，专门用来测试会在句号处优雅截断而不是生硬切半句话。第三句会被裁掉。";
        let cut = sanitize_text_for_speech(long, 45);
        assert!(cut.chars().count() <= 45);
        assert!(cut.ends_with('。'));
    }
}
