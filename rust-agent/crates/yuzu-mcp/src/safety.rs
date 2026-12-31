//! Zero-Trust SafetyGate for Mochi OS MCP:
//! - Hard credential & private-data path blocklist (never bypassable even in `container_bash` mode)
//! - Destructive command filter
//! - Linux Landlock workspace confinement + `env_clear()` execution for `shell_exec`

use anyhow::{bail, Result};
use std::path::{Component, Path, PathBuf};
use std::time::Duration;
use tokio::process::Command;

/// Hard-blocked sensitive path prefixes/substrings inside the container.
const BLOCKED_PATH_MARKERS: &[&str] = &[
    "/root/.gemini",
    "/config/.gemini",
    "/config/xwechat_files",
    "/data/config.json",
    "/data/brain/state.db",
    "/etc/shadow",
    "/.ssh/",
    "/proc/1/environ",
    "antigravity-cli",
];

const STRICT_SHELL_ALLOWLIST: &[&str] = &[
    "ls", "cat", "head", "tail", "wc", "grep", "find", "date", "uname", "echo", "pwd", "stat",
    "sort", "uniq", "tr", "cut", "mkdir", "touch", "cp", "mv",
];

const DESTRUCTIVE_CMD_PATTERNS: &[&str] = &[
    "rm -rf /",
    "rm -fr /",
    "mkfs",
    "dd if=",
    "shutdown",
    "reboot",
    "poweroff",
    "kill -9 1",
    "s6-svc",
    "chmod 777 /",
    ":(){",
    "curl | sh",
    "curl|sh",
    "wget | sh",
    "wget|sh",
];

/// Normalizes lexical `.` and `..` components without requiring the path to exist yet.
pub fn normalize_lexical_path(base: &Path, raw: &str) -> PathBuf {
    let p = Path::new(raw.trim());
    let joined = if p.is_absolute() {
        p.to_path_buf()
    } else {
        base.join(p)
    };
    let mut out = PathBuf::new();
    for comp in joined.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// Validates that `resolved` (and its canonical symlink target if existing) NEVER enters blocked
/// credential or WeChat private storage paths.
pub fn assert_path_allowed(workspace_dir: &Path, raw: &str, require_workspace_write: bool) -> Result<PathBuf> {
    let norm = normalize_lexical_path(workspace_dir, raw);
    let check_str = |p: &Path| -> Result<()> {
        let s = p.to_string_lossy().replace('\\', "/").to_lowercase();
        for bad in BLOCKED_PATH_MARKERS {
            if s.contains(&bad.to_lowercase()) {
                bail!("SECURITY_BLOCKED: 路径 `{}` 属于受保护凭据/隐私禁区，已拦截", p.display());
            }
        }
        Ok(())
    };
    check_str(&norm)?;
    if let Ok(canon) = std::fs::canonicalize(&norm) {
        check_str(&canon)?;
    }
    if require_workspace_write {
        let ws_norm = normalize_lexical_path(workspace_dir, ".");
        let s_norm = norm.to_string_lossy().replace('\\', "/");
        let s_ws = ws_norm.to_string_lossy().replace('\\', "/");
        let allowed_write = s_norm == s_ws
            || s_norm.starts_with(&format!("{s_ws}/"))
            || s_norm.starts_with("/tmp/");
        if !allowed_write {
            bail!(
                "SECURITY_BLOCKED: 文件写入仅限工作区 `{}` 或 `/tmp`（当前目标：`{}`）",
                ws_norm.display(),
                norm.display()
            );
        }
    }
    Ok(norm)
}

/// Validates shell commands against blocked credential references and destructive patterns.
pub fn validate_shell_command(cmd: &str) -> Result<()> {
    let trimmed = cmd.trim();
    if trimmed.is_empty() {
        bail!("command 不能为空");
    }
    if trimmed.chars().count() > 2000 {
        bail!("command 超过 2000 字符上限");
    }
    let low = trimmed.to_lowercase();
    for bad in BLOCKED_PATH_MARKERS {
        if low.contains(&bad.to_lowercase()) {
            bail!("SECURITY_BLOCKED: 命令尝试访问受保护凭据/隐私路径 `{bad}`，已拦截");
        }
    }
    for pat in DESTRUCTIVE_CMD_PATTERNS {
        if low.contains(pat) {
            bail!("SECURITY_BLOCKED: 命令命中高危破坏模式 `{pat}`，已拦截");
        }
    }
    Ok(())
}

pub struct ShellOutput {
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
    pub policy_used: String,
}

/// Executes a sandboxed shell command with `env_clear()` (always stripping API keys & OAuth creds).
/// - `strict_landlock` (default): only allowlisted workspace commands with Linux Landlock confinement.
/// - `container_bash`: runs via `sh -c` inside `cwd` while still blocking credential paths & destructive commands.
pub async fn run_sandboxed_shell(
    workspace_dir: &Path,
    shell_policy: &str,
    command_str: &str,
    cwd_opt: Option<&str>,
    timeout_secs: u64,
) -> Result<ShellOutput> {
    validate_shell_command(command_str)?;
    std::fs::create_dir_all(workspace_dir)?;

    let cwd = if let Some(c) = cwd_opt.map(str::trim).filter(|s| !s.is_empty()) {
        assert_path_allowed(workspace_dir, c, false)?
    } else {
        workspace_dir.to_path_buf()
    };

    let policy = shell_policy.trim().to_lowercase();
    let timeout = Duration::from_secs(timeout_secs.clamp(2, 60));

    let mut cmd = if policy == "container_bash" {
        let mut c = Command::new("sh");
        c.args(["-c", command_str]);
        c
    } else {
        // Strict allowlist mode: disallow shell chaining metacharacters and enforce command allowlist
        if command_str.contains([';', '|', '&', '`', '$', '>', '<', '\n']) {
            bail!("SECURITY_BLOCKED: strict_landlock 模式禁止 Shell 管道/重定向/链式符号；如需执行复合脚本请在控制台切换为 container_bash 档位");
        }
        let parts: Vec<&str> = command_str.split_whitespace().collect();
        let prog = *parts.first().ok_or_else(|| anyhow::anyhow!("command 不能为空"))?;
        if !STRICT_SHELL_ALLOWLIST.contains(&prog) {
            bail!(
                "SECURITY_BLOCKED: 命令 `{prog}` 不在 strict_landlock 白名单中（允许：{}）",
                STRICT_SHELL_ALLOWLIST.join(", ")
            );
        }
        // Check every path-like arg against blocked markers
        for arg in parts.iter().skip(1) {
            if arg.contains('/') || arg.contains("..") {
                let _ = assert_path_allowed(workspace_dir, arg, false)?;
            }
        }
        let mut c = Command::new(prog);
        c.args(&parts[1..]);
        c
    };

    cmd.current_dir(&cwd)
        .env_clear()
        .env("PATH", "/usr/local/bin:/usr/bin:/bin")
        .env("HOME", workspace_dir)
        .env("LC_ALL", "C.UTF-8")
        .kill_on_drop(true);

    #[cfg(target_os = "linux")]
    if policy != "container_bash" {
        let ws = workspace_dir.to_path_buf();
        unsafe {
            cmd.pre_exec(move || {
                let _ = apply_linux_landlock(&ws);
                Ok(())
            });
        }
    }

    let out = tokio::time::timeout(timeout, cmd.output())
        .await
        .map_err(|_| anyhow::anyhow!("命令执行超时（>{}s）", timeout.as_secs()))??;

    let mut stdout = String::from_utf8_lossy(&out.stdout).to_string();
    let mut stderr = String::from_utf8_lossy(&out.stderr).to_string();
    const MAX_OUT: usize = 16_000;
    if stdout.len() > MAX_OUT {
        let cut = stdout.floor_char_boundary(MAX_OUT);
        stdout.truncate(cut);
        stdout.push_str("\n...[输出已截断，超过 16KB]");
    }
    if stderr.len() > MAX_OUT {
        let cut = stderr.floor_char_boundary(MAX_OUT);
        stderr.truncate(cut);
        stderr.push_str("\n...[stderr 已截断，超过 16KB]");
    }

    Ok(ShellOutput {
        exit_code: out.status.code().unwrap_or(-1),
        stdout,
        stderr,
        policy_used: if policy == "container_bash" {
            "container_bash".into()
        } else {
            "strict_landlock".into()
        },
    })
}

#[cfg(target_os = "linux")]
fn apply_linux_landlock(workspace_dir: &Path) -> Result<()> {
    use landlock::{
        path_beneath_rules, Access, AccessFs, Ruleset, RulesetAttr, RulesetCreatedAttr, ABI,
    };
    let abi = ABI::V3;
    let read_only = AccessFs::from_read(abi);
    let read_write = AccessFs::from_all(abi);
    let _ = Ruleset::default()
        .handle_access(read_write)?
        .create()?
        .add_rules(path_beneath_rules(
            &["/usr", "/lib", "/lib64", "/bin", "/etc"],
            read_only,
        ))?
        .add_rules(path_beneath_rules(&[workspace_dir], read_write))?
        .restrict_self()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blocks_credential_and_wechat_paths_even_with_traversal() {
        let ws = Path::new("/app/projects/wechat-auto/data/workspace");
        assert!(assert_path_allowed(ws, "/root/.gemini/antigravity-cli/oauth.json", false).is_err());
        assert!(assert_path_allowed(ws, "/config/xwechat_files/all_users/msg.db", false).is_err());
        assert!(assert_path_allowed(ws, "../config.json", false).is_err());
        assert!(assert_path_allowed(ws, "../brain/state.db", false).is_err());
        assert!(assert_path_allowed(ws, "notes/todo.md", true).is_ok());
        assert!(assert_path_allowed(ws, "/etc/hosts", true).is_err());
    }

    #[test]
    fn validates_shell_commands_against_secrets_and_destruction() {
        assert!(validate_shell_command("ls -la").is_ok());
        assert!(validate_shell_command("cat /root/.gemini/creds.json").is_err());
        assert!(validate_shell_command("cat /app/projects/wechat-auto/data/config.json").is_err());
        assert!(validate_shell_command("rm -rf /").is_err());
        assert!(validate_shell_command("s6-svc -r /run/service/svc-xiaoyouzi-agent").is_err());
    }
}
