//! Anthropic Agent Skills 3-stage Progressive Disclosure loader (`SKILL.md`).
//! Stage 1 (Discovery): Parse YAML frontmatter into catalog index.
//! Stage 2 (Activation): Mandatory full-body `SKILL.md` activation for every live reply,
//!   enforcing CaMeL TrustZone boundaries (UntrustedZone may only activate safe reply skills).
//! Stage 3 (Execution): Safely resolve bundled references/ or scripts/ without path traversal.

use anyhow::{bail, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use yuzu_core::TrustZoneKind;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SkillFrontmatter {
    pub name: String,
    #[serde(default)]
    pub description: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct SkillMeta {
    pub name: String,
    pub description: String,
    pub root_dir: PathBuf,
    pub skill_md_path: PathBuf,
}

#[derive(Debug, Clone)]
pub struct ActivatedSkill {
    pub name: String,
    pub body: String,
    pub source_path: PathBuf,
}

/// Skills explicitly safe to activate in `UntrustedZone` (external whitelisted chats).
const UNTRUSTED_SAFE_REPLY_SKILLS: &[&str] = &[
    "wechat-auto-reply",
    "wechat-expert-advisor",
    "tieba-banter-style",
    "humanizer-zh",
];

pub struct SkillRegistry {
    skills: BTreeMap<String, SkillMeta>,
}

impl SkillRegistry {
    /// Stage 1: Scan skill directories and load YAML frontmatter.
    /// Later roots do not overwrite earlier roots (so `data/brain/skills/` takes precedence).
    pub fn discover(roots: &[PathBuf]) -> Self {
        let mut skills = BTreeMap::new();
        for root in roots {
            if !root.exists() {
                continue;
            }
            let Ok(entries) = fs::read_dir(root) else { continue };
            for entry in entries.flatten() {
                let dir = entry.path();
                if !dir.is_dir() {
                    continue;
                }
                let md = dir.join("SKILL.md");
                if !md.exists() {
                    continue;
                }
                if let Ok(raw) = fs::read_to_string(&md) {
                    if let Some(fm) = parse_yaml_frontmatter(&raw) {
                        let name = fm.name.trim().to_string();
                        if !name.is_empty() && !skills.contains_key(&name) {
                            skills.insert(
                                name.clone(),
                                SkillMeta {
                                    name,
                                    description: fm.description.trim().to_string(),
                                    root_dir: dir,
                                    skill_md_path: md,
                                },
                            );
                        }
                    }
                }
            }
        }
        Self { skills }
    }

    pub fn list(&self) -> Vec<SkillMeta> {
        self.skills.values().cloned().collect()
    }

    /// Compact Stage-1 prompt catalog (~25-40 tokens per skill).
    pub fn render_frontmatter_catalog(&self) -> String {
        if self.skills.is_empty() {
            return String::new();
        }
        self.skills
            .values()
            .map(|s| format!("- `{}`: {}", s.name, s.description))
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Stage 2: Load full SKILL.md body on demand.
    pub fn activate_body(&self, skill_name: &str) -> Result<String> {
        let meta = self
            .skills
            .get(skill_name)
            .ok_or_else(|| anyhow::anyhow!("必需的回复技能未找到：{skill_name}"))?;
        let body = fs::read_to_string(&meta.skill_md_path)?;
        if body.trim().is_empty() {
            bail!("技能文件为空：{skill_name}");
        }
        Ok(body)
    }

    /// Mandatory Skill resolver for every live reply.
    /// Enforces trust-zone safety and fails explicitly if the configured skill does not exist.
    pub fn resolve_reply_skill(
        &self,
        preferred_skill: &str,
        fallback_default_skill: &str,
        zone: TrustZoneKind,
    ) -> Result<ActivatedSkill> {
        let requested = if !preferred_skill.trim().is_empty() {
            preferred_skill.trim()
        } else {
            fallback_default_skill.trim()
        };
        if requested.is_empty() {
            bail!("未配置回复技能（default_reply_skill 为空），拒绝无技能回复");
        }
        if zone == TrustZoneKind::UntrustedZone && !UNTRUSTED_SAFE_REPLY_SKILLS.contains(&requested) {
            bail!(
                "安全拦截：不可信域禁止激活非白名单回复技能 `{requested}`（允许列表：{}）",
                UNTRUSTED_SAFE_REPLY_SKILLS.join(", ")
            );
        }
        let meta = self
            .skills
            .get(requested)
            .ok_or_else(|| anyhow::anyhow!("必需的回复技能 `{requested}` 未在工作区技能目录中发现"))?;
        let body = self.activate_body(requested)?;
        Ok(ActivatedSkill {
            name: meta.name.clone(),
            body,
            source_path: meta.skill_md_path.clone(),
        })
    }

    /// Stage 3: Resolve a bundled file inside the skill directory, blocking path traversal.
    pub fn resolve_asset(&self, skill_name: &str, relative: &str) -> Result<PathBuf> {
        let meta = self
            .skills
            .get(skill_name)
            .ok_or_else(|| anyhow::anyhow!("未找到技能：{skill_name}"))?;
        let candidate = meta.root_dir.join(relative);
        let canonical_root = meta.root_dir.canonicalize()?;
        let canonical_target = candidate.canonicalize()?;
        if !canonical_target.starts_with(&canonical_root) {
            bail!("安全拦截：拒绝越权路径访问 {relative}");
        }
        Ok(canonical_target)
    }
}

pub fn parse_yaml_frontmatter(raw: &str) -> Option<SkillFrontmatter> {
    let trimmed = raw.trim_start_matches('\u{feff}');
    let rest = trimmed.strip_prefix("---")?;
    let end = rest.find("\n---")?;
    let yaml_block = rest[..end].trim();
    serde_yaml::from_str::<SkillFrontmatter>(yaml_block).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_skill_frontmatter_and_enforces_untrusted_allowlist() {
        let dir = std::env::temp_dir().join(format!("yuzu_skills_{}", std::process::id()));
        let safe_dir = dir.join("wechat-auto-reply");
        let priv_dir = dir.join("dangerous-ops");
        let _ = fs::create_dir_all(&safe_dir);
        let _ = fs::create_dir_all(&priv_dir);
        fs::write(
            safe_dir.join("SKILL.md"),
            "---\nname: wechat-auto-reply\ndescription: 微信实时回复技能\n---\n# 规范\n必须实时生成",
        )
        .unwrap();
        fs::write(
            priv_dir.join("SKILL.md"),
            "---\nname: dangerous-ops\ndescription: 高权运维\n---\n# 运维",
        )
        .unwrap();

        let reg = SkillRegistry::discover(&[dir.clone()]);
        let ok = reg
            .resolve_reply_skill("wechat-auto-reply", "wechat-auto-reply", TrustZoneKind::UntrustedZone)
            .unwrap();
        assert!(ok.body.contains("必须实时生成"));

        // UntrustedZone cannot activate non-allowlisted skill
        assert!(reg
            .resolve_reply_skill("dangerous-ops", "wechat-auto-reply", TrustZoneKind::UntrustedZone)
            .is_err());

        // OwnerZone CAN activate any discovered skill
        assert!(reg
            .resolve_reply_skill("dangerous-ops", "wechat-auto-reply", TrustZoneKind::OwnerZone)
            .is_ok());

        let _ = fs::remove_dir_all(&dir);
    }
}
