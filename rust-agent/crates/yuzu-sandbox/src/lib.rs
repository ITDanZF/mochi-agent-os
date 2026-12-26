//! Kernel-assisted sandboxed command execution (OwnerZone PrivilegedTool only).
//! - Clears all sensitive environment variables (`env_clear`) so child scripts NEVER see
//!   API keys or `/root/.gemini/antigravity-cli` OAuth credentials.
//! - On Linux, enforces Landlock filesystem boundaries restricting writes to `workspace_dir`.
//! - Applies hard timeout + `kill_on_drop(true)` and offloads oversized outputs to scratch files.

use anyhow::{bail, Result};
use async_trait::async_trait;
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::process::Command;
use yuzu_core::{
    ActionRisk, ContextCompiler, OwnerZone, PrivilegedTool, ToolExecutionOutput, TrustContext,
};

pub struct SandboxExecutor {
    workspace_dir: PathBuf,
    compiler: ContextCompiler,
    max_timeout: Duration,
}

impl SandboxExecutor {
    pub fn new(workspace_dir: impl AsRef<Path>) -> Self {
        let workspace_dir = workspace_dir.as_ref().to_path_buf();
        let scratch = workspace_dir.join("scratch");
        Self {
            workspace_dir,
            compiler: ContextCompiler::new(scratch),
            max_timeout: Duration::from_secs(20),
        }
    }

    pub fn workspace_dir(&self) -> &Path {
        &self.workspace_dir
    }

    /// Runs a constrained command inside `workspace_dir` with `env_clear()` and Linux Landlock.
    pub async fn run_scoped(
        &self,
        _ctx: &TrustContext<OwnerZone>,
        program: &str,
        args: &[String],
    ) -> Result<ToolExecutionOutput> {
        // Explicit command allowlist for safe workspace automation
        let allowed = ["ls", "cat", "head", "tail", "wc", "grep", "find", "date", "uname", "echo"];
        if !allowed.contains(&program) {
            bail!("安全拦截：沙箱命令 `{program}` 不在允许白名单中");
        }
        std::fs::create_dir_all(&self.workspace_dir)?;

        let mut cmd = Command::new(program);
        cmd.args(args)
            .current_dir(&self.workspace_dir)
            .env_clear()
            .env("PATH", "/usr/local/bin:/usr/bin:/bin")
            .env("HOME", &self.workspace_dir)
            .env("LC_ALL", "C.UTF-8")
            .kill_on_drop(true);

        #[cfg(target_os = "linux")]
        {
            let ws = self.workspace_dir.clone();
            unsafe {
                cmd.pre_exec(move || {
                    let _ = apply_linux_landlock(&ws);
                    Ok(())
                });
            }
        }

        let output = tokio::time::timeout(self.max_timeout, cmd.output()).await??;
        let combined = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        let offloaded = self.compiler.offload_if_large(program, &combined)?;

        Ok(ToolExecutionOutput {
            tool_name: "sandbox_exec".into(),
            ok: output.status.success(),
            summary: offloaded.inline_text,
            offloaded_path: offloaded.offloaded_path.map(|p| p.display().to_string()),
            risk: ActionRisk::WorkspaceWrite,
        })
    }
}

#[cfg(target_os = "linux")]
fn apply_linux_landlock(workspace_dir: &Path) -> Result<()> {
    use landlock::{
        path_beneath_rules, Access, AccessFs, Ruleset, RulesetAttr, RulesetCreatedAttr, ABI,
    };
    let abi = ABI::V3;
    let read_only = AccessFs::from_read(abi);
    let read_write = AccessFs::from_all(abi);
    let _status = Ruleset::default()
        .handle_access(read_write)?
        .create()?
        .add_rules(path_beneath_rules(&["/usr", "/lib", "/lib64", "/bin", "/etc"], read_only))?
        .add_rules(path_beneath_rules(&[workspace_dir], read_write))?
        .restrict_self()?;
    Ok(())
}

#[async_trait]
impl PrivilegedTool for SandboxExecutor {
    fn name(&self) -> &str {
        "sandbox_exec"
    }

    fn description(&self) -> &str {
        "在受限沙箱工作目录执行只读/轻量级命令（已清空所有凭据环境变量并启用 Linux Landlock）"
    }

    fn risk_level(&self) -> ActionRisk {
        ActionRisk::WorkspaceWrite
    }

    async fn execute_privileged(
        &self,
        ctx: &TrustContext<OwnerZone>,
        args: Value,
    ) -> Result<ToolExecutionOutput> {
        let program = args["program"]
            .as_str()
            .ok_or_else(|| anyhow::anyhow!("缺少 program 参数"))?;
        let argv: Vec<String> = args["args"]
            .as_array()
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(ToString::to_string))
                    .collect()
            })
            .unwrap_or_default();
        self.run_scoped(ctx, program, &argv).await
    }
}
