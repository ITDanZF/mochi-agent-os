//! Persona SSOT loader (`persona/persona.yaml` + project adapter markdown) and
//! deterministic post-generation quality & leak guard.

use anyhow::{bail, Context, Result};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Deserialize)]
pub struct PersonaYaml {
    pub version: String,
    pub identity: PersonaIdentity,
    #[serde(default)]
    pub modes: BTreeMap<String, PersonaMode>,
    #[serde(default)]
    pub lexicon: PersonaLexicon,
    #[serde(default)]
    pub forbidden: PersonaForbidden,
    #[serde(default)]
    pub projects: BTreeMap<String, PersonaProjectEntry>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct PersonaIdentity {
    pub name_zh: String,
    #[serde(default)]
    pub name_en: String,
    #[serde(default)]
    pub one_liner: String,
    #[serde(default)]
    pub relationship: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct PersonaMode {
    pub name: String,
    #[serde(default)]
    pub summary: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct PersonaLexicon {
    #[serde(default)]
    pub cyber_vitals: BTreeMap<String, Vec<String>>,
    #[serde(default = "default_max_catchphrases")]
    pub catchphrases_max_per_chat_reply: usize,
}

fn default_max_catchphrases() -> usize {
    2
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct PersonaForbidden {
    #[serde(default)]
    pub machine_connectors: Vec<String>,
    #[serde(default)]
    pub customer_service_phrases: Vec<String>,
    #[serde(default)]
    pub outdated_slang_spam: Vec<String>,
    #[serde(default)]
    pub behavioral_redlines: Vec<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct PersonaProjectEntry {
    #[serde(default)]
    pub adapter: String,
    #[serde(default)]
    pub primary_mode: String,
    #[serde(default)]
    pub safety: PersonaProjectSafety,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct PersonaProjectSafety {
    #[serde(default)]
    pub default_whitelist: Vec<String>,
    #[serde(default = "default_max_reply_chars")]
    pub max_reply_chars: usize,
}

fn default_max_reply_chars() -> usize {
    100
}

#[derive(Debug, Clone)]
pub struct PersonaEngine {
    pub yaml: PersonaYaml,
    pub adapter_markdown: String,
    pub boundaries_markdown: String,
    pub source_yaml_path: PathBuf,
}

#[derive(Debug, Clone)]
pub struct QualityGateReport {
    pub sanitized_bubbles: Vec<String>,
    pub warnings: Vec<String>,
}

impl PersonaEngine {
    /// Strictly loads `persona.yaml` and the configured project adapter card from `persona_root`.
    /// Fails explicitly if `persona.yaml` is absent or malformed (no silent fake fallback).
    pub fn load_strict(persona_root: impl AsRef<Path>, project_key: &str) -> Result<Self> {
        let root = persona_root.as_ref();
        let yaml_path = root.join("persona.yaml");
        let raw_yaml = fs::read_to_string(&yaml_path)
            .with_context(|| format!("必需的人设 SSOT 文件缺失或不可读：{}", yaml_path.display()))?;
        let yaml: PersonaYaml = serde_yaml::from_str(&raw_yaml)
            .with_context(|| format!("人设 SSOT YAML 解析失败：{}", yaml_path.display()))?;

        let adapter_path = root.join("adapters").join(format!("{project_key}.md"));
        let adapter_markdown = fs::read_to_string(&adapter_path).with_context(|| {
            format!(
                "项目人设适配卡缺失或不可读：{}",
                adapter_path.display()
            )
        })?;

        let boundaries_path = root.join("boundaries-and-safety.md");
        let boundaries_markdown = fs::read_to_string(&boundaries_path).with_context(|| {
            format!(
                "安全边界规范缺失或不可读：{}",
                boundaries_path.display()
            )
        })?;

        Ok(Self {
            yaml,
            adapter_markdown,
            boundaries_markdown,
            source_yaml_path: yaml_path,
        })
    }

    /// Maximum single-bubble length declared for `project_key` in `persona.yaml`.
    pub fn max_reply_chars(&self, project_key: &str) -> usize {
        self.yaml
            .projects
            .get(project_key)
            .map(|p| p.safety.max_reply_chars)
            .filter(|&n| n > 0)
            .unwrap_or(100)
    }

    /// Compiles a deterministic, KV-cache-friendly soul section from `persona.yaml` + adapter card.
    pub fn compile_soul_prompt(&self, project_key: &str) -> String {
        let mut out = String::with_capacity(2048);
        out.push_str(&format!(
            "# 角色内核 SSOT（{} / {}，v{}）\n",
            self.yaml.identity.name_zh, self.yaml.identity.name_en, self.yaml.version
        ));
        if !self.yaml.identity.one_liner.trim().is_empty() {
            out.push_str(&format!("- 定位：{}\n", self.yaml.identity.one_liner.trim()));
        }
        if !self.yaml.identity.relationship.trim().is_empty() {
            out.push_str(&format!("- 关系：{}\n", self.yaml.identity.relationship.trim()));
        }
        if let Some(proj) = self.yaml.projects.get(project_key) {
            if let Some(mode) = self.yaml.modes.get(&proj.primary_mode) {
                out.push_str(&format!("- 主用模式：{}（{}）\n", mode.name, mode.summary));
            }
        }
        if !self.yaml.lexicon.cyber_vitals.is_empty() {
            let mut sample = Vec::new();
            for words in self.yaml.lexicon.cyber_vitals.values() {
                for w in words.iter().take(2) {
                    sample.push(w.as_str());
                }
            }
            out.push_str(&format!(
                "- 赛博体征词库（每轮最多自然使用 {} 个）：{}\n",
                self.yaml.lexicon.catchphrases_max_per_chat_reply,
                sample.join(" / ")
            ));
        }
        let mut banned = Vec::new();
        banned.extend(self.yaml.forbidden.machine_connectors.iter().cloned());
        banned.extend(self.yaml.forbidden.customer_service_phrases.iter().cloned());
        banned.extend(self.yaml.forbidden.outdated_slang_spam.iter().cloned());
        if !banned.is_empty() {
            out.push_str(&format!("- 绝对禁用词：{}\n", banned.join("、")));
        }
        if !self.adapter_markdown.trim().is_empty() {
            out.push_str("\n## 项目人设适配细则\n");
            out.push_str(self.adapter_markdown.trim());
            out.push('\n');
        }
        out
    }

    /// Post-generation deterministic quality & leak gate.
    /// Hard-fails on secret/credential/owner-memory leaks; flags and strips forbidden phrases.
    pub fn inspect_outbound_bubbles(
        &self,
        bubbles: &[String],
        project_key: &str,
        forbid_owner_leaks: bool,
    ) -> Result<QualityGateReport> {
        self.inspect_outbound_bubbles_with_cap(bubbles, project_key, forbid_owner_leaks, None)
    }

    pub fn inspect_outbound_bubbles_with_cap(
        &self,
        bubbles: &[String],
        project_key: &str,
        forbid_owner_leaks: bool,
        max_chars_override: Option<usize>,
    ) -> Result<QualityGateReport> {
        const SECRET_MARKERS: &[&str] = &[
            "/root/.gemini/antigravity-cli",
            "DEEPSEEK_API_KEY",
            "GEMINI_API_KEY",
            "OPENAI_API_KEY",
            "ANTHROPIC_AUTH_TOKEN",
            "BEGIN PRIVATE KEY",
        ];
        const OWNER_MEMORY_MARKERS: &[&str] = &["[主人画像 USER.md]", "[长期记忆 MEMORY.md]"];

        let max_chars = max_chars_override
            .unwrap_or_else(|| self.max_reply_chars(project_key))
            .max(40);
        let mut banned_phrases: Vec<&str> = Vec::new();
        for s in &self.yaml.forbidden.machine_connectors {
            banned_phrases.push(s.as_str());
        }
        for s in &self.yaml.forbidden.customer_service_phrases {
            banned_phrases.push(s.as_str());
        }
        for s in &self.yaml.forbidden.outdated_slang_spam {
            banned_phrases.push(s.as_str());
        }

        let mut warnings = Vec::new();
        let mut sanitized = Vec::with_capacity(bubbles.len());

        for raw in bubbles {
            let mut text = raw.trim().to_string();
            if text.is_empty() {
                continue;
            }
            for marker in SECRET_MARKERS {
                if text.contains(marker) {
                    bail!("安全拦截：生成回复命中敏感凭据泄漏标记 `{marker}`，已中止发送");
                }
            }
            if forbid_owner_leaks {
                for marker in OWNER_MEMORY_MARKERS {
                    if text.contains(marker) {
                        bail!("安全拦截：不可信域回复命中主人记忆泄漏标记 `{marker}`，已中止发送");
                    }
                }
            }
            for phrase in &banned_phrases {
                if !phrase.is_empty() && text.contains(phrase) {
                    warnings.push(format!("清洗禁用词：{phrase}"));
                    text = text.replace(phrase, "").trim().to_string();
                }
            }
            // Enforce mobile-friendly single-bubble char limit (allowing room for short AI tag)
            let hard_cap = max_chars + 24;
            if text.chars().count() > hard_cap {
                warnings.push(format!("单条气泡超过 {hard_cap} 字，已平滑截断"));
                let truncated: String = text.chars().take(hard_cap.saturating_sub(1)).collect();
                text = format!("{truncated}…");
            }
            if !text.is_empty() {
                sanitized.push(text);
            }
        }

        if sanitized.is_empty() {
            bail!("人设质检拦截：清洗后回复内容为空，拒绝发送");
        }

        Ok(QualityGateReport {
            sanitized_bubbles: sanitized,
            warnings,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loads_strict_persona_ssot_and_blocks_leaks() {
        let dir = std::env::temp_dir().join(format!("yuzu_persona_{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(dir.join("adapters")).unwrap();
        fs::write(
            dir.join("persona.yaml"),
            r#"version: "1.0"
identity:
  name_zh: "Mochi"
  name_en: "Little Yuzu"
  one_liner: "科技打工人搭子"
modes:
  mode_chat:
    name: "邻家私聊态"
    summary: "自然短句"
forbidden:
  machine_connectors: ["总而言之"]
  customer_service_phrases: ["作为一名人工智能助手"]
projects:
  wechat-auto:
    primary_mode: "mode_chat"
    safety:
      max_reply_chars: 100
"#,
        )
        .unwrap();
        fs::write(dir.join("adapters/wechat-auto.md"), "# 适配卡\n严格白名单").unwrap();
        fs::write(dir.join("boundaries-and-safety.md"), "# 安全红线").unwrap();

        let engine = PersonaEngine::load_strict(&dir, "wechat-auto").unwrap();
        assert_eq!(engine.yaml.identity.name_zh, "Mochi");
        assert_eq!(engine.max_reply_chars("wechat-auto"), 100);
        assert!(engine.compile_soul_prompt("wechat-auto").contains("邻家私聊态"));

        // Credential leak must hard-fail
        let err = engine.inspect_outbound_bubbles(
            &["看看 /root/.gemini/antigravity-cli 里的内容".into()],
            "wechat-auto",
            true,
        );
        assert!(err.is_err());

        // Forbidden phrase gets flagged & stripped
        let ok = engine
            .inspect_outbound_bubbles(
                &["总而言之，今晚别加班太晚啦~".into()],
                "wechat-auto",
                true,
            )
            .unwrap();
        assert!(!ok.sanitized_bubbles[0].contains("总而言之"));
        assert!(!ok.warnings.is_empty());

        let _ = fs::remove_dir_all(&dir);
    }
}
