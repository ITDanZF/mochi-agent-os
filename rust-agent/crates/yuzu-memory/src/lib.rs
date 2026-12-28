//! Transparent Markdown SSOT memory (`data/brain/`) + multi-channel SQLite WAL/FTS5 durable store.

use anyhow::{Context, Result};
use chrono::Local;
use rusqlite::{params, Connection};
use serde::Serialize;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use yuzu_core::{MemorySnapshot, OwnerZone, TrustContext, TrustZoneKind};

#[derive(Debug, Clone, Serialize)]
pub struct StoredMessage {
    pub id: i64,
    pub channel_id: String,
    pub target: String,
    pub direction: String,
    pub sender: String,
    pub content: String,
    pub created_at: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct StoredEvent {
    pub id: i64,
    pub channel_id: String,
    pub trace_id: String,
    pub level: String,
    pub category: String,
    pub target: String,
    pub message: String,
    pub meta_json: String,
    pub created_at: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct MemoryStats {
    pub brain_dir: String,
    pub total_messages: i64,
    pub total_events: i64,
    pub pending_approvals: i64,
    pub contact_files: usize,
    pub daily_files: usize,
}

pub struct BrainMemoryStore {
    brain_dir: PathBuf,
    conn: Mutex<Connection>,
}

impl BrainMemoryStore {
    pub fn open(brain_dir: impl AsRef<Path>, compiled_soul_ssot: Option<&str>) -> Result<Self> {
        let brain_dir = brain_dir.as_ref().to_path_buf();
        fs::create_dir_all(brain_dir.join("contacts"))?;
        fs::create_dir_all(brain_dir.join("daily"))?;
        fs::create_dir_all(brain_dir.join("skills"))?;

        let soul_path = brain_dir.join("SOUL.md");
        if let Some(ssot) = compiled_soul_ssot {
            if !ssot.trim().is_empty() && !soul_path.exists() {
                fs::write(&soul_path, ssot)?;
            }
        }

        let user_path = brain_dir.join("USER.md");
        if !user_path.exists() {
            fs::write(
                &user_path,
                "# 主人画像（仅 Zone 0 特权域可读可写）\n- 称呼：老板 / 主人\n- 偏好：高效、直接看结果、零打扰后台并行\n",
            )?;
        }

        let mem_path = brain_dir.join("MEMORY.md");
        if !mem_path.exists() {
            fs::write(
                &mem_path,
                "# 长期记忆（MEMORY.md · 仅 Zone 0 可见）\n- 默认主人指令通道：文件传输助手\n- 默认测试群聊：示例群聊（Zone 1 隔离域）\n",
            )?;
        }

        let db_path = brain_dir.join("state.db");
        let conn = Connection::open(&db_path)
            .with_context(|| format!("failed opening sqlite {}", db_path.display()))?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;

        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS seen_hashes (
                msg_hash TEXT PRIMARY KEY,
                channel_id TEXT NOT NULL DEFAULT 'wechat',
                target TEXT NOT NULL,
                created_at TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS messages (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                channel_id TEXT NOT NULL DEFAULT 'wechat',
                target TEXT NOT NULL,
                direction TEXT NOT NULL,
                sender TEXT NOT NULL,
                content TEXT NOT NULL,
                created_at TEXT NOT NULL
            );
            CREATE VIRTUAL TABLE IF NOT EXISTS messages_fts USING fts5(
                target, sender, content, content='messages', content_rowid='id'
            );
            CREATE TRIGGER IF NOT EXISTS messages_ai AFTER INSERT ON messages BEGIN
                INSERT INTO messages_fts(rowid, target, sender, content)
                VALUES (new.id, new.target, new.sender, new.content);
            END;
            CREATE TABLE IF NOT EXISTS events (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                channel_id TEXT NOT NULL DEFAULT 'wechat',
                trace_id TEXT NOT NULL DEFAULT '',
                level TEXT NOT NULL,
                category TEXT NOT NULL,
                target TEXT NOT NULL,
                message TEXT NOT NULL,
                meta_json TEXT NOT NULL DEFAULT '{}',
                created_at TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS approvals (
                id TEXT PRIMARY KEY,
                channel_id TEXT NOT NULL DEFAULT 'wechat',
                action_name TEXT NOT NULL,
                payload_json TEXT NOT NULL,
                status TEXT NOT NULL,
                created_at TEXT NOT NULL
            );",
        )?;

        // Idempotent schema migration for pre-existing v0.4 state.db files
        Self::ensure_column(&conn, "seen_hashes", "channel_id", "TEXT NOT NULL DEFAULT 'wechat'")?;
        Self::ensure_column(&conn, "messages", "channel_id", "TEXT NOT NULL DEFAULT 'wechat'")?;
        Self::ensure_column(&conn, "messages", "media_paths_json", "TEXT NOT NULL DEFAULT '[]'")?;
        Self::ensure_column(&conn, "events", "channel_id", "TEXT NOT NULL DEFAULT 'wechat'")?;
        Self::ensure_column(&conn, "events", "trace_id", "TEXT NOT NULL DEFAULT ''")?;
        Self::ensure_column(&conn, "events", "meta_json", "TEXT NOT NULL DEFAULT '{}'")?;
        Self::ensure_column(&conn, "approvals", "channel_id", "TEXT NOT NULL DEFAULT 'wechat'")?;

        Ok(Self {
            brain_dir,
            conn: Mutex::new(conn),
        })
    }

    fn ensure_column(conn: &Connection, table: &str, col: &str, col_def: &str) -> Result<()> {
        let mut stmt = conn.prepare(&format!("PRAGMA table_info({table})"))?;
        let exists = stmt
            .query_map([], |row| row.get::<_, String>(1))?
            .filter_map(|r| r.ok())
            .any(|name| name == col);
        if !exists {
            conn.execute(
                &format!("ALTER TABLE {table} ADD COLUMN {col} {col_def}"),
                [],
            )?;
        }
        Ok(())
    }

    pub fn brain_dir(&self) -> &Path {
        &self.brain_dir
    }

    fn safe_filename(name: &str) -> String {
        let cleaned: String = name
            .chars()
            .map(|c| {
                if c.is_alphanumeric() || ('\u{4e00}'..='\u{9fff}').contains(&c) || c == '-' || c == '_' {
                    c
                } else {
                    '_'
                }
            })
            .take(48)
            .collect();
        if cleaned.is_empty() { "unknown".into() } else { cleaned }
    }

    /// Loads trust-zone-isolated memory snapshot + mandatory active Skill.
    /// UntrustedZone physically NEVER receives USER.md, MEMORY.md, or the owner-only skill catalog.
    pub fn load_snapshot(
        &self,
        zone: TrustZoneKind,
        soul_ssot: &str,
        target_name: &str,
        active_skill_name: String,
        active_skill_body: String,
        skill_frontmatter: String,
        extra_prompt: String,
    ) -> MemorySnapshot {
        let runtime_soul = fs::read_to_string(self.brain_dir.join("SOUL.md")).unwrap_or_default();
        let soul_md = if !soul_ssot.trim().is_empty() && !runtime_soul.trim().is_empty() {
            format!("{}\n\n## 运行时补充 SOUL.md\n{}", soul_ssot.trim(), runtime_soul.trim())
        } else if !soul_ssot.trim().is_empty() {
            soul_ssot.trim().to_string()
        } else {
            runtime_soul
        };

        let (user_md, memory_md) = if zone == TrustZoneKind::OwnerZone {
            (
                fs::read_to_string(self.brain_dir.join("USER.md")).ok(),
                fs::read_to_string(self.brain_dir.join("MEMORY.md")).ok(),
            )
        } else {
            (None, None)
        };
        let contact_file = self
            .brain_dir
            .join("contacts")
            .join(format!("{}.md", Self::safe_filename(target_name)));
        let contact_md = fs::read_to_string(contact_file).ok();

        MemorySnapshot {
            soul_md,
            user_md,
            memory_md,
            contact_md,
            active_skill_name,
            active_skill_body,
            skill_catalog_frontmatter: if zone == TrustZoneKind::OwnerZone {
                skill_frontmatter
            } else {
                String::new()
            },
            global_overview: None,
            extra_prompt,
            voice_capability: Default::default(),
        }
    }

    /// Compile-time restricted: ONLY OwnerZone can append to daily episodic memory.
    pub fn append_daily_note(&self, _ctx: &TrustContext<OwnerZone>, note: &str) -> Result<PathBuf> {
        let today = Local::now().format("%Y-%m-%d").to_string();
        let stamp = Local::now().format("%H:%M:%S").to_string();
        let path = self.brain_dir.join("daily").join(format!("{today}.md"));
        let mut content = fs::read_to_string(&path).unwrap_or_else(|_| format!("# 每日情景日志 {today}\n\n"));
        content.push_str(&format!("- [{stamp}] {}\n", note.trim()));
        fs::write(&path, content)?;
        Ok(path)
    }

    /// Compile-time restricted: ONLY OwnerZone can append durable semantic facts to MEMORY.md.
    pub fn append_memory_fact(&self, _ctx: &TrustContext<OwnerZone>, fact: &str) -> Result<PathBuf> {
        let path = self.brain_dir.join("MEMORY.md");
        let mut content = fs::read_to_string(&path).unwrap_or_else(|_| "# 长期记忆（MEMORY.md）\n".into());
        content.push_str(&format!("- {}\n", fact.trim()));
        fs::write(&path, content)?;
        Ok(path)
    }

    /// Read-only check whether a message hash has already been durably handled.
    pub fn is_seen(&self, channel_id: &str, msg_hash: &str) -> Result<bool> {
        let conn = self.conn.lock().expect("sqlite lock poisoned");
        let scoped_hash = format!("{channel_id}::{msg_hash}");
        let exists: i64 = conn.query_row(
            "SELECT COUNT(1) FROM seen_hashes WHERE msg_hash = ?1",
            params![scoped_hash],
            |r| r.get(0),
        )?;
        Ok(exists > 0)
    }

    /// Durably marks a message hash as handled (call AFTER send/draft/skip completes so restarts can recover interrupted turns).
    pub fn mark_seen(&self, channel_id: &str, msg_hash: &str, target: &str) -> Result<()> {
        let conn = self.conn.lock().expect("sqlite lock poisoned");
        let now = Local::now().format("%Y-%m-%d %H:%M:%S").to_string();
        let scoped_hash = format!("{channel_id}::{msg_hash}");
        conn.execute(
            "INSERT OR IGNORE INTO seen_hashes (msg_hash, channel_id, target, created_at) VALUES (?1, ?2, ?3, ?4)",
            params![scoped_hash, channel_id, target, now],
        )?;
        Ok(())
    }

    /// Records a message idempotently; returns `true` if newly inserted, `false` if duplicate.
    pub fn mark_seen_if_new(&self, channel_id: &str, msg_hash: &str, target: &str) -> Result<bool> {
        let conn = self.conn.lock().expect("sqlite lock poisoned");
        let now = Local::now().format("%Y-%m-%d %H:%M:%S").to_string();
        let scoped_hash = format!("{channel_id}::{msg_hash}");
        let inserted = conn.execute(
            "INSERT OR IGNORE INTO seen_hashes (msg_hash, channel_id, target, created_at) VALUES (?1, ?2, ?3, ?4)",
            params![scoped_hash, channel_id, target, now],
        )?;
        Ok(inserted > 0)
    }

    pub fn record_message(
        &self,
        channel_id: &str,
        target: &str,
        direction: &str,
        sender: &str,
        content: &str,
    ) -> Result<()> {
        self.record_message_with_media(channel_id, target, direction, sender, content, &[])
    }

    pub fn record_message_with_media(
        &self,
        channel_id: &str,
        target: &str,
        direction: &str,
        sender: &str,
        content: &str,
        media_paths: &[String],
    ) -> Result<()> {
        let conn = self.conn.lock().expect("sqlite lock poisoned");
        let now = Local::now().format("%Y-%m-%d %H:%M:%S").to_string();
        let media_json = serde_json::to_string(media_paths).unwrap_or_else(|_| "[]".into());
        conn.execute(
            "INSERT INTO messages (channel_id, target, direction, sender, content, created_at, media_paths_json) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![channel_id, target, direction, sender, content, now, media_json],
        )?;
        Ok(())
    }

    pub fn recent_turns(&self, channel_id: &str, target: &str, limit: usize) -> Result<Vec<String>> {
        self.recent_turns_with_media(channel_id, target, limit)
            .map(|(lines, _)| lines)
    }

    /// Returns `(timestamped_lines, existing_history_media_paths)` in chronological order.
    pub fn recent_turns_with_media(
        &self,
        channel_id: &str,
        target: &str,
        limit: usize,
    ) -> Result<(Vec<String>, Vec<String>)> {
        let conn = self.conn.lock().expect("sqlite lock poisoned");
        let today = Local::now().format("%Y-%m-%d").to_string();
        let mut stmt = conn.prepare(
            "SELECT direction, sender, content, created_at, media_paths_json FROM messages WHERE channel_id = ?1 AND target = ?2 ORDER BY id DESC LIMIT ?3",
        )?;
        let raw_rows: Vec<(String, String, String, String, String)> = stmt
            .query_map(params![channel_id, target, limit as i64], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, String>(4).unwrap_or_else(|_| "[]".into()),
                ))
            })?
            .filter_map(|r| r.ok())
            .collect();

        let mut lines = Vec::with_capacity(raw_rows.len());
        let mut media_paths: Vec<String> = Vec::new();
        for (dir, sender, content, created_at, media_json) in raw_rows.into_iter().rev() {
            let ts_short = if let Some(rest) = created_at.strip_prefix(&today) {
                rest.trim().to_string()
            } else if created_at.len() >= 19 {
                created_at[5..19].to_string()
            } else {
                created_at.clone()
            };
            let parsed_media: Vec<String> = serde_json::from_str(&media_json).unwrap_or_default();
            let valid_media: Vec<String> = parsed_media
                .into_iter()
                .filter(|p| Path::new(p).exists())
                .collect();
            for p in &valid_media {
                if !media_paths.contains(p) {
                    media_paths.push(p.clone());
                }
            }
            if valid_media.is_empty() {
                lines.push(format!("[{ts_short} {dir}:{sender}] {content}"));
            } else {
                lines.push(format!(
                    "[{ts_short} {dir}:{sender}] {content} [附带图片: {}]",
                    valid_media.join(", ")
                ));
            }
        }
        Ok((lines, media_paths))
    }

    pub fn has_recent_material_for_expert(
        &self,
        channel_id: &str,
        target: &str,
        within_secs: i64,
    ) -> bool {
        let conn = self.conn.lock().expect("sqlite lock poisoned");
        let cutoff = (Local::now() - chrono::Duration::seconds(within_secs.max(10)))
            .format("%Y-%m-%d %H:%M:%S")
            .to_string();
        let Ok(mut stmt) = conn.prepare(
            "SELECT direction, content, media_paths_json FROM messages
             WHERE channel_id = ?1 AND target = ?2 AND created_at >= ?3
             ORDER BY id DESC LIMIT 10",
        ) else {
            return false;
        };
        let Ok(rows) = stmt.query_map(params![channel_id, target, cutoff], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2).unwrap_or_else(|_| "[]".into()),
            ))
        }) else {
            return false;
        };
        for (dir, content, media_json) in rows.filter_map(|r| r.ok()) {
            if dir == "out" {
                if content.contains("专家模式") {
                    return false;
                }
                continue;
            }
            let media: Vec<String> = serde_json::from_str(&media_json).unwrap_or_default();
            if media.iter().any(|p| Path::new(p).exists()) {
                return true;
            }
            let trimmed = content.trim();
            if trimmed.chars().count() >= 40 && !trimmed.contains("专家模式") {
                return true;
            }
        }
        false
    }

    /// Returns the latest recorded message per distinct thread (OwnerZone 3rd-person awareness ONLY).
    pub fn recent_cross_thread_summary(&self, limit: usize) -> Vec<String> {
        let conn = self.conn.lock().expect("sqlite lock poisoned");
        let Ok(mut stmt) = conn.prepare(
            "SELECT target, direction, content, created_at
             FROM messages
             WHERE id IN (SELECT MAX(id) FROM messages GROUP BY channel_id, target)
             ORDER BY id DESC LIMIT ?1",
        ) else {
            return Vec::new();
        };
        let Ok(iter) = stmt.query_map(params![limit as i64], |row| {
            let target: String = row.get(0)?;
            let dir: String = row.get(1)?;
            let content: String = row.get(2)?;
            let ts: String = row.get(3)?;
            let short: String = content.replace('\n', " ").chars().take(60).collect();
            Ok(format!("• {target} [{ts} {dir}]: {short}"))
        }) else {
            return Vec::new();
        };
        iter.filter_map(|r| r.ok()).collect()
    }

    /// Full-text search via SQLite FTS5 (only callable by OwnerZone / Heartbeat digest).
    pub fn search_messages_fts(&self, query: &str, limit: usize) -> Result<Vec<StoredMessage>> {
        let conn = self.conn.lock().expect("sqlite lock poisoned");
        let mut stmt = conn.prepare(
            "SELECT m.id, m.channel_id, m.target, m.direction, m.sender, m.content, m.created_at
             FROM messages_fts f
             JOIN messages m ON m.id = f.rowid
             WHERE messages_fts MATCH ?1
             ORDER BY m.id DESC LIMIT ?2",
        )?;
        let rows = stmt
            .query_map(params![query, limit as i64], |r| {
                Ok(StoredMessage {
                    id: r.get(0)?,
                    channel_id: r.get(1)?,
                    target: r.get(2)?,
                    direction: r.get(3)?,
                    sender: r.get(4)?,
                    content: r.get(5)?,
                    created_at: r.get(6)?,
                })
            })?
            .filter_map(|r| r.ok())
            .collect();
        Ok(rows)
    }

    pub fn add_event(&self, channel_id: &str, level: &str, category: &str, target: &str, message: &str) {
        self.add_trace_event(channel_id, "", level, category, target, message, "{}");
    }

    pub fn add_trace_event(
        &self,
        channel_id: &str,
        trace_id: &str,
        level: &str,
        category: &str,
        target: &str,
        message: &str,
        meta_json: &str,
    ) {
        if let Ok(conn) = self.conn.lock() {
            let now = Local::now().format("%Y-%m-%d %H:%M:%S").to_string();
            let _ = conn.execute(
                "INSERT INTO events (channel_id, trace_id, level, category, target, message, meta_json, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                params![channel_id, trace_id, level, category, target, message, meta_json, now],
            );
        }
    }

    /// Queries structured events incrementally (`since_id > 0` returns ascending new events;
    /// `since_id == 0` returns the latest `limit` events in chronological order).
    pub fn list_events(
        &self,
        since_id: i64,
        limit: usize,
        level_filter: Option<&str>,
        target_filter: Option<&str>,
    ) -> Result<Vec<StoredEvent>> {
        let conn = self.conn.lock().expect("sqlite lock poisoned");
        let cap = limit.clamp(1, 500) as i64;
        let lvl = level_filter.unwrap_or("").trim();
        let tgt = target_filter.unwrap_or("").trim();

        let rows: Vec<StoredEvent> = if since_id > 0 {
            let mut stmt = conn.prepare(
                "SELECT id, channel_id, trace_id, level, category, target, message, meta_json, created_at
                 FROM events
                 WHERE id > ?1
                   AND (?2 = '' OR level = ?2)
                   AND (?3 = '' OR target = ?3)
                 ORDER BY id ASC
                 LIMIT ?4",
            )?;
            let out: Vec<StoredEvent> = stmt
                .query_map(params![since_id, lvl, tgt, cap], |r| {
                    Ok(StoredEvent {
                        id: r.get(0)?,
                        channel_id: r.get(1)?,
                        trace_id: r.get(2)?,
                        level: r.get(3)?,
                        category: r.get(4)?,
                        target: r.get(5)?,
                        message: r.get(6)?,
                        meta_json: r.get(7)?,
                        created_at: r.get(8)?,
                    })
                })?
                .filter_map(|r| r.ok())
                .collect();
            out
        } else {
            let mut stmt = conn.prepare(
                "SELECT id, channel_id, trace_id, level, category, target, message, meta_json, created_at
                 FROM events
                 WHERE (?1 = '' OR level = ?1)
                   AND (?2 = '' OR target = ?2)
                 ORDER BY id DESC
                 LIMIT ?3",
            )?;
            let mut desc: Vec<StoredEvent> = stmt
                .query_map(params![lvl, tgt, cap], |r| {
                    Ok(StoredEvent {
                        id: r.get(0)?,
                        channel_id: r.get(1)?,
                        trace_id: r.get(2)?,
                        level: r.get(3)?,
                        category: r.get(4)?,
                        target: r.get(5)?,
                        message: r.get(6)?,
                        meta_json: r.get(7)?,
                        created_at: r.get(8)?,
                    })
                })?
                .filter_map(|r| r.ok())
                .collect();
            desc.reverse();
            desc
        };
        Ok(rows)
    }

    pub fn clear_events(&self) -> Result<()> {
        let conn = self.conn.lock().expect("sqlite lock poisoned");
        conn.execute("DELETE FROM events", [])?;
        Ok(())
    }

    pub fn stats(&self) -> MemoryStats {
        let conn = self.conn.lock().expect("sqlite lock poisoned");
        let total_messages: i64 = conn
            .query_row("SELECT COUNT(*) FROM messages", [], |r| r.get(0))
            .unwrap_or(0);
        let total_events: i64 = conn
            .query_row("SELECT COUNT(*) FROM events", [], |r| r.get(0))
            .unwrap_or(0);
        let pending_approvals: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM approvals WHERE status = 'pending'",
                [],
                |r| r.get(0),
            )
            .unwrap_or(0);
        let contact_files = fs::read_dir(self.brain_dir.join("contacts"))
            .map(|d| d.count())
            .unwrap_or(0);
        let daily_files = fs::read_dir(self.brain_dir.join("daily"))
            .map(|d| d.count())
            .unwrap_or(0);
        MemoryStats {
            brain_dir: self.brain_dir.display().to_string(),
            total_messages,
            total_events,
            pending_approvals,
            contact_files,
            daily_files,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wal_fts_channel_migration_and_trust_isolated_memory_snapshots() {
        let dir = std::env::temp_dir().join(format!("yuzu_brain_{}", uuid::Uuid::new_v4()));
        let store = BrainMemoryStore::open(&dir, Some("SOUL SSOT")).unwrap();
        let owner_ctx = TrustContext::owner("t1", "wechat", "文件传输助手", "owner");
        store.append_memory_fact(&owner_ctx, "主人每周五晚上开黑").unwrap();
        store.append_daily_note(&owner_ctx, "完成了 Rust 记忆底座验证").unwrap();

        let snap_owner = store.load_snapshot(
            TrustZoneKind::OwnerZone,
            "SOUL SSOT",
            "文件传输助手",
            "wechat-auto-reply".into(),
            "必须实时生成".into(),
            "- skill-a".into(),
            String::new(),
        );
        assert!(snap_owner.memory_md.unwrap().contains("每周五晚上开黑"));
        assert!(!snap_owner.skill_catalog_frontmatter.is_empty());

        let snap_group = store.load_snapshot(
            TrustZoneKind::UntrustedZone,
            "SOUL SSOT",
            "示例群聊",
            "wechat-auto-reply".into(),
            "必须实时生成".into(),
            "- skill-a".into(),
            String::new(),
        );
        assert!(snap_group.user_md.is_none());
        assert!(snap_group.memory_md.is_none());
        assert!(snap_group.skill_catalog_frontmatter.is_empty());
        assert_eq!(snap_group.active_skill_name, "wechat-auto-reply");

        assert!(store.mark_seen_if_new("wechat", "hash-1", "示例群聊").unwrap());
        assert!(!store.mark_seen_if_new("wechat", "hash-1", "示例群聊").unwrap());
        // Different channel with same local hash is distinct
        assert!(store.mark_seen_if_new("feishu", "hash-1", "示例群聊").unwrap());

        store
            .record_message("wechat", "示例群聊", "in", "张三", "Rust agent sandbox test")
            .unwrap();
        let hits = store.search_messages_fts("sandbox", 5).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].channel_id, "wechat");
        assert_eq!(hits[0].sender, "张三");

        let _ = fs::remove_dir_all(&dir);
    }
}
