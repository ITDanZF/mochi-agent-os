//! Headless Antigravity CLI (`agy`) adapter with Linux PTY `--no-browser` OAuth login manager.

use crate::types::{now_str, ModelAdapter, ModelCapabilities, ModelHealth, ModelRequest, ModelResponse};
use anyhow::{bail, Context, Result};
use async_trait::async_trait;
use regex::Regex;
use std::collections::HashMap;
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};
use tokio::process::Command;
use yuzu_core::ModelProfile;

pub fn find_agy_executable(custom_path: &str) -> Option<PathBuf> {
    let custom = custom_path.trim();
    if !custom.is_empty() {
        let p = PathBuf::from(custom);
        if p.exists() {
            return Some(p);
        }
    }
    for name in ["agy", "agy.exe", "agy.cmd"] {
        if let Ok(found) = which::which(name) {
            return Some(found);
        }
    }
    let candidates = [
        PathBuf::from("/usr/local/bin/agy"),
        PathBuf::from("/root/.local/bin/agy"),
    ];
    for c in candidates {
        if c.exists() {
            return Some(c);
        }
    }
    None
}

pub fn is_tcp_reachable(proxy_url: &str) -> bool {
    let stripped = proxy_url
        .trim()
        .trim_start_matches("http://")
        .trim_start_matches("https://")
        .trim_start_matches("socks5://")
        .trim_start_matches("socks5h://");
    let host_port = stripped.split('/').next().unwrap_or("");
    if host_port.is_empty() || !host_port.contains(':') {
        return false;
    }
    use std::net::ToSocketAddrs;
    let Ok(mut addrs) = host_port.to_socket_addrs() else {
        return false;
    };
    let Some(addr) = addrs.next() else {
        return false;
    };
    TcpStream::connect_timeout(&addr, Duration::from_millis(600)).is_ok()
}

pub fn build_agy_env(profile: &ModelProfile) -> (HashMap<String, String>, String) {
    let mut env: HashMap<String, String> = std::env::vars().collect();
    let old_path = env.get("PATH").cloned().unwrap_or_default();
    env.insert("PATH".into(), format!("/usr/local/bin:/root/.local/bin:{old_path}"));
    if Path::new("/root").exists() && !cfg!(windows) {
        // Always pin HOME=/root inside container so agy consistently uses the mounted
        // `agy_auth:/root/.gemini/antigravity-cli` volume (ignoring LinuxServer's HOME=/config).
        env.insert("HOME".into(), "/root".into());
    }
    let raw_proxy = if !profile.proxy_url.trim().is_empty() {
        profile.proxy_url.trim().to_string()
    } else {
        std::env::var("LLM_PROXY_URL").unwrap_or_default().trim().to_string()
    };
    let mut active_proxy = String::new();
    if !raw_proxy.is_empty() && is_tcp_reachable(&raw_proxy) {
        active_proxy = raw_proxy.clone();
        env.insert("HTTP_PROXY".into(), raw_proxy.clone());
        env.insert("HTTPS_PROXY".into(), raw_proxy.clone());
        env.insert("ALL_PROXY".into(), raw_proxy);
        env.insert(
            "NO_PROXY".into(),
            "127.0.0.1,localhost,.weixin.qq.com,.wx.qq.com,.qpic.cn".into(),
        );
    }
    (env, active_proxy)
}

fn strip_ansi(input: &str) -> String {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| Regex::new(r"\x1b\[[0-9;]*[A-Za-z]").expect("valid ansi regex"));
    re.replace_all(input, "").to_string()
}

fn extract_https_url(input: &str) -> Option<String> {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| Regex::new(r#"https://[^\s\x1b"'<>]+"#).expect("valid url regex"));
    re.find(input).map(|m| {
        m.as_str()
            .trim_end_matches(|c| matches!(c, '.' | ',' | ')' | ';' | ']'))
            .to_string()
    })
}

#[cfg(target_os = "linux")]
struct PtySession {
    child: std::process::Child,
    master: std::os::fd::OwnedFd,
    output_buf: String,
    auth_url: String,
}

#[cfg(not(target_os = "linux"))]
struct PtySession;

pub struct AgyLoginSessionManager {
    inner: Mutex<Option<PtySession>>,
}

impl Default for AgyLoginSessionManager {
    fn default() -> Self {
        Self {
            inner: Mutex::new(None),
        }
    }
}

impl AgyLoginSessionManager {
    #[cfg(not(target_os = "linux"))]
    pub fn start(&self, _agy_bin: &Path, _profile: &ModelProfile) -> serde_json::Value {
        serde_json::json!({
            "ok": false,
            "message": "Windows 宿主机请在 PowerShell 直接运行 `agy login` 完成授权。",
            "auth_url": "",
            "output": ""
        })
    }

    #[cfg(not(target_os = "linux"))]
    pub fn complete(&self, _code: &str) -> serde_json::Value {
        serde_json::json!({
            "ok": false,
            "message": "Windows 宿主机请直接通过 `agy login` 完成授权。"
        })
    }

    #[cfg(target_os = "linux")]
    pub fn start(&self, agy_bin: &Path, profile: &ModelProfile) -> serde_json::Value {
        use nix::poll::{poll, PollFd, PollFlags, PollTimeout};
        use nix::pty::openpty;
        use nix::unistd::read;
        use std::os::fd::{AsFd, AsRawFd, FromRawFd};
        use std::process::Stdio;

        let mut guard = self.inner.lock().expect("pty lock poisoned");
        if let Some(mut old) = guard.take() {
            let _ = old.child.kill();
            let _ = old.child.wait();
        }

        let pty = match openpty(None, None) {
            Ok(p) => p,
            Err(e) => {
                return serde_json::json!({
                    "ok": false,
                    "message": format!("创建 PTY 失败：{e}"),
                    "auth_url": "",
                    "output": ""
                });
            }
        };

        let slave_raw = pty.slave.as_raw_fd();
        let dup_in = unsafe { libc_dup(slave_raw) };
        let dup_out = unsafe { libc_dup(slave_raw) };
        let dup_err = unsafe { libc_dup(slave_raw) };
        if dup_in < 0 || dup_out < 0 || dup_err < 0 {
            return serde_json::json!({
                "ok": false,
                "message": "复制 PTY 描述符失败",
                "auth_url": "",
                "output": ""
            });
        }

        let (env, active_proxy) = build_agy_env(profile);
        let mut cmd = std::process::Command::new(agy_bin);
        cmd.args(["login", "--no-browser"])
            .env_clear()
            .envs(&env)
            .stdin(unsafe { Stdio::from_raw_fd(dup_in) })
            .stdout(unsafe { Stdio::from_raw_fd(dup_out) })
            .stderr(unsafe { Stdio::from_raw_fd(dup_err) });

        let child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => {
                return serde_json::json!({
                    "ok": false,
                    "message": format!("启动 agy login 失败：{e}"),
                    "auth_url": "",
                    "output": ""
                });
            }
        };
        drop(pty.slave);

        let mut sess = PtySession {
            child,
            master: pty.master,
            output_buf: String::new(),
            auth_url: String::new(),
        };

        let deadline = Instant::now() + Duration::from_secs(12);
        let mut buf = [0u8; 4096];
        while Instant::now() < deadline {
            let mut fds = [PollFd::new(sess.master.as_fd(), PollFlags::POLLIN)];
            if poll(&mut fds, PollTimeout::from(250u16)).unwrap_or(0) > 0 {
                match read(sess.master.as_raw_fd(), &mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        sess.output_buf.push_str(&String::from_utf8_lossy(&buf[..n]));
                        if let Some(url) = extract_https_url(&sess.output_buf) {
                            sess.auth_url = url;
                            break;
                        }
                    }
                    Err(_) => break,
                }
            } else if !sess.auth_url.is_empty() {
                break;
            }
        }

        let clean = strip_ansi(&sess.output_buf).trim().to_string();
        let tail: String = clean.chars().rev().take(600).collect::<String>().chars().rev().collect();
        let running = sess.child.try_wait().ok().flatten().is_none();
        let auth_url = sess.auth_url.clone();
        let ok = !auth_url.is_empty() || running;
        *guard = Some(sess);

        serde_json::json!({
            "ok": ok,
            "auth_url": auth_url,
            "proxy_used": active_proxy,
            "output": tail
        })
    }

    #[cfg(target_os = "linux")]
    pub fn complete(&self, code: &str) -> serde_json::Value {
        use nix::poll::{poll, PollFd, PollFlags, PollTimeout};
        use nix::unistd::{read, write};
        use std::os::fd::{AsFd, AsRawFd};

        let clean_code = code.trim();
        if clean_code.is_empty() {
            return serde_json::json!({
                "ok": false,
                "message": "请粘贴浏览器授权后返回的验证码或回调链接。"
            });
        }
        let mut guard = self.inner.lock().expect("pty lock poisoned");
        let Some(mut sess) = guard.take() else {
            return serde_json::json!({
                "ok": false,
                "message": "当前没有进行中的授权会话，请先点击「授权登录 agy」。"
            });
        };

        let payload = format!("{clean_code}\n");
        if let Err(e) = write(sess.master.as_fd(), payload.as_bytes()) {
            let _ = sess.child.kill();
            return serde_json::json!({
                "ok": false,
                "message": format!("写入授权码失败：{e}")
            });
        }

        // Google OAuth token exchange + Antigravity account verification can take 8-20s.
        // Do NOT kill prematurely at 6s (which leaves behind .tmp token files!).
        let deadline = Instant::now() + Duration::from_secs(30);
        let mut buf = [0u8; 4096];
        let mut exit_code: Option<i32> = None;
        while Instant::now() < deadline {
            let mut fds = [PollFd::new(sess.master.as_fd(), PollFlags::POLLIN)];
            if poll(&mut fds, PollTimeout::from(250u16)).unwrap_or(0) > 0 {
                match read(sess.master.as_raw_fd(), &mut buf) {
                    Ok(0) => {
                        if let Ok(Some(st)) = sess.child.try_wait() {
                            exit_code = st.code();
                        }
                        break;
                    }
                    Ok(n) => sess.output_buf.push_str(&String::from_utf8_lossy(&buf[..n])),
                    Err(_) => {
                        if let Ok(Some(st)) = sess.child.try_wait() {
                            exit_code = st.code();
                            break;
                        }
                    }
                }
            }
            if let Ok(Some(st)) = sess.child.try_wait() {
                exit_code = st.code();
                break;
            }
        }
        if exit_code.is_none() {
            exit_code = sess
                .child
                .try_wait()
                .ok()
                .flatten()
                .and_then(|s| s.code());
        }
        if exit_code.is_none() {
            let _ = sess.child.kill();
            let _ = sess.child.wait();
        }
        let clean = strip_ansi(&sess.output_buf).trim().to_string();
        let tail: String = clean.chars().rev().take(900).collect::<String>().chars().rev().collect();
        let message = if exit_code == Some(0) {
            "agy OAuth 授权已完成".to_string()
        } else if exit_code.is_none() {
            "agy 授权提交超时（30s），请检查网络或代理后重试".to_string()
        } else {
            format!("agy 授权进程退出（code={:?}）：{}", exit_code, tail)
        };
        serde_json::json!({
            "ok": exit_code == Some(0),
            "exit_code": exit_code,
            "message": message,
            "output": tail
        })
    }
}

#[cfg(target_os = "linux")]
unsafe fn libc_dup(fd: std::os::fd::RawFd) -> std::os::fd::RawFd {
    nix::unistd::dup(fd).unwrap_or(-1)
}

#[derive(Default)]
pub struct AgyHeadlessAdapter {
    pub login_sessions: AgyLoginSessionManager,
}

impl AgyHeadlessAdapter {
    async fn check_login_status(
        &self,
        agy_bin: &Path,
        env: &HashMap<String, String>,
    ) -> (bool, String) {
        let mut cmd = Command::new(agy_bin);
        cmd.args(["login", "--status"])
            .env_clear()
            .envs(env)
            .kill_on_drop(true);
        let res = tokio::time::timeout(Duration::from_secs(20), cmd.output()).await;
        match res {
            Ok(Ok(out)) => {
                let combined = format!(
                    "{} {}",
                    String::from_utf8_lossy(&out.stdout),
                    String::from_utf8_lossy(&out.stderr)
                );
                let trimmed = strip_ansi(&combined).trim().to_string();
                let low = trimmed.to_lowercase();
                let signed_in = out.status.success()
                    && !["not signed in", "not logged in", "not authenticated", "unauthenticated", "no active"]
                        .iter()
                        .any(|k| low.contains(k));
                let msg = if trimmed.is_empty() {
                    if signed_in {
                        "已登录 Antigravity 账号".to_string()
                    } else {
                        "尚未登录 agy（请点击「授权登录 agy」完成一次 OAuth）".to_string()
                    }
                } else {
                    trimmed.chars().take(180).collect()
                };
                (signed_in, msg)
            }
            Ok(Err(e)) => (false, format!("执行 agy 失败：{e}")),
            Err(_) => (false, "检查 agy 登录态超时（20s）".into()),
        }
    }
}

#[async_trait]
impl ModelAdapter for AgyHeadlessAdapter {
    fn provider_id(&self) -> &'static str {
        "agy"
    }

    fn capabilities(&self) -> ModelCapabilities {
        ModelCapabilities {
            supports_vision: true,
            supports_json_mode: true,
            supports_tool_calls: true,
            requires_proxy: true,
            auth_mode: "oauth_cli".into(),
            display_name: "Gemini Helium + Neon 混合路由（无头 agy CLI）".into(),
            badge: "T1/T2 Helium 轻快主力 · T3/T4 Neon 兜底".into(),
        }
    }

    fn resolve_model_name(&self, profile: &ModelProfile, tier: yuzu_core::RouteTier) -> String {
        match tier {
            yuzu_core::RouteTier::Low | yuzu_core::RouteTier::Medium => {
                let cand = profile.fast_model.trim();
                let low = cand.to_lowercase();
                if low.is_empty() || low.contains("helium") {
                    match tier {
                        yuzu_core::RouteTier::Low => "gemini-helium-low".to_string(),
                        _ => "gemini-helium-medium".to_string(),
                    }
                } else if low.contains("hydrogen") {
                    match tier {
                        yuzu_core::RouteTier::Low => "gemini-4-hydrogen-low".to_string(),
                        _ => "gemini-4-hydrogen-medium".to_string(),
                    }
                } else if low.contains("neon") {
                    match tier {
                        yuzu_core::RouteTier::Low => "gemini-4-neon-low".to_string(),
                        _ => "gemini-4-neon-medium".to_string(),
                    }
                } else {
                    cand.to_string()
                }
            }
            yuzu_core::RouteTier::High | yuzu_core::RouteTier::XHigh => {
                let cand = profile.smart_model.trim();
                let low = cand.to_lowercase();
                if low.is_empty() || low.contains("neon") {
                    // Default hybrid matrix: T3 High -> neon-medium, T4 XHigh -> neon-high
                    // (avoid burning neon-high unless truly XHigh, or user explicitly pinned xhigh)
                    if low.ends_with("-xhigh") {
                        match tier {
                            yuzu_core::RouteTier::High => "gemini-4-neon-high".to_string(),
                            _ => "gemini-4-neon-xhigh".to_string(),
                        }
                    } else {
                        match tier {
                            yuzu_core::RouteTier::High => "gemini-4-neon-medium".to_string(),
                            _ => "gemini-4-neon-high".to_string(),
                        }
                    }
                } else if low.contains("helium") {
                    match tier {
                        yuzu_core::RouteTier::High => "gemini-helium-high".to_string(),
                        _ => "gemini-helium-xhigh".to_string(),
                    }
                } else if low.contains("carbon") {
                    match tier {
                        yuzu_core::RouteTier::High => "gemini-4-carbon-medium".to_string(),
                        _ => "gemini-4-carbon-high".to_string(),
                    }
                } else {
                    cand.to_string()
                }
            }
        }
    }

    async fn health_check(&self, profile: &ModelProfile, run_ping: bool) -> ModelHealth {
        let t0 = Instant::now();
        let Some(agy_bin) = find_agy_executable(&profile.agy_path) else {
            return ModelHealth {
                provider_id: "agy".into(),
                status: "UNCONFIGURED".into(),
                ok: false,
                message: "未检测到 agy CLI 二进制（请检查容器预装 /usr/local/bin/agy）".into(),
                latency_ms: 0,
                model_name: self.resolve_model_name(profile, yuzu_core::RouteTier::Low),
                checked_at: now_str(),
            };
        };

        let (env, active_proxy) = build_agy_env(profile);
        let (signed_in, status_msg) = self.check_login_status(&agy_bin, &env).await;
        let model = self.resolve_model_name(profile, yuzu_core::RouteTier::Low);
        if !signed_in {
            return ModelHealth {
                provider_id: "agy".into(),
                status: "NEED_LOGIN".into(),
                ok: false,
                message: status_msg,
                latency_ms: t0.elapsed().as_millis() as u64,
                model_name: model,
                checked_at: now_str(),
            };
        }

        if !run_ping {
            let proxy_note = if active_proxy.is_empty() {
                "直连/TUN".to_string()
            } else {
                format!("代理 {active_proxy}")
            };
            return ModelHealth {
                provider_id: "agy".into(),
                status: "READY".into(),
                ok: true,
                message: format!("无头 agy 已登录就绪（{} · {}）", model, proxy_note),
                latency_ms: t0.elapsed().as_millis() as u64,
                model_name: model,
                checked_at: now_str(),
            };
        }

        let ping_req = ModelRequest {
            system_prompt: r#"只返回JSON：{"pong":true}"#.into(),
            user_prompt: "ping".into(),
            tier: yuzu_core::RouteTier::Low,
            timeout_secs: profile.fast_timeout.min(24.0),
            temperature: 0.1,
            max_tokens: 32,
            image_paths: Vec::new(),
            history_image_paths: Vec::new(),
            attachment_paths: Vec::new(),
            enable_tools: false,
        };
        match self.generate(profile, &ping_req).await {
            Ok(resp) => ModelHealth {
                provider_id: "agy".into(),
                status: "READY".into(),
                ok: true,
                message: format!("无头 agy 探活成功（{}，{}ms）", resp.model_name, resp.latency_ms),
                latency_ms: resp.latency_ms,
                model_name: resp.model_name,
                checked_at: now_str(),
            },
            Err(e) => ModelHealth {
                provider_id: "agy".into(),
                status: "ERROR".into(),
                ok: false,
                message: format!("无头 agy 探活失败：{e}"),
                latency_ms: t0.elapsed().as_millis() as u64,
                model_name: model,
                checked_at: now_str(),
            },
        }
    }

    async fn generate(&self, profile: &ModelProfile, req: &ModelRequest) -> Result<ModelResponse> {
        let t0 = Instant::now();
        let agy_bin = find_agy_executable(&profile.agy_path)
            .context("未找到 agy CLI 可执行文件")?;
        let (env, _) = build_agy_env(profile);
        let model = self.resolve_model_name(profile, req.tier);
        let effort = if model.ends_with("-xhigh") {
            "xhigh"
        } else if model.ends_with("-high") {
            "high"
        } else if model.ends_with("-medium") {
            "medium"
        } else if model.ends_with("-low") {
            "low"
        } else {
            self.resolve_effort(req.tier)
        };
        let mut combined_prompt = format!("{}\n\n{}", req.system_prompt, req.user_prompt);
        let mut add_dirs: Vec<String> = Vec::new();
        let existing_images: Vec<&String> = req
            .image_paths
            .iter()
            .filter(|p| Path::new(p.as_str()).exists())
            .collect();
        let existing_history_images: Vec<&String> = req
            .history_image_paths
            .iter()
            .filter(|p| Path::new(p.as_str()).exists() && !existing_images.contains(&p))
            .collect();
        if !existing_images.is_empty() {
            combined_prompt.push_str("\n\n[多模态看图与防“看图说话”指令]\n对方本轮发来了以下本地图片/表情包，请先调用读取文件工具真实查看图片（严禁凭空编造），但回复时**严禁像机器人一样播报或解释表情包画面细节**，严格按三类自然处理：\n1) 礼貌收尾/确认型表情包（如「好的」「OK」「收到」「👍」「嗯嗯」「谢谢」）：如果上一轮对话已经自然结束、对方只是礼貌确认，直接返回 `{\"bubbles\":[],\"skip\":true,\"skip_reason\":\"对方发来收尾确认表情，自然结束当前回合\"}` 静默收尾；\n2) 情绪/搞笑/斗图表情包：只顺着背后的情绪或意图自然接一句；\n3) 实拍图/报错截图/通知截图/信息图：结合上方可能发过的关联消息与图片综合理解完整含义，直接给出清晰结论或建议，同样不念“我看到图片里…”。\n最终只输出要求的 JSON 对象，且 bubbles 气泡正文中严禁出现文件路径或 Markdown 链接：\n");
            for img_p in &existing_images {
                combined_prompt.push_str(&format!("- {img_p}\n"));
                if let Some(parent) = Path::new(img_p.as_str()).parent() {
                    let s = parent.display().to_string();
                    if !add_dirs.contains(&s) {
                        add_dirs.push(s);
                    }
                }
            }
        }
        if !existing_history_images.is_empty() {
            combined_prompt.push_str("\n\n[历史关联图片（按需自主回看）]\n上方近期上下文中出现过以下历史图片路径，已开放只读访问权限。请结合时间线自主判断：若当前消息是在补充、追问或延续前面涉及图片的话题（或前一条带图消息未能成功回复），请按需调用读图工具回看对应的一张或多张历史图片并整合理解；若当前已切换至无关新话题，则无需读图，直接回复即可（bubbles 中严禁泄露文件路径）：\n");
            for img_p in &existing_history_images {
                combined_prompt.push_str(&format!("- {img_p}\n"));
                if let Some(parent) = Path::new(img_p.as_str()).parent() {
                    let s = parent.display().to_string();
                    if !add_dirs.contains(&s) {
                        add_dirs.push(s);
                    }
                }
            }
        }

        let existing_attachments: Vec<&String> = req
            .attachment_paths
            .iter()
            .filter(|p| {
                Path::new(p.as_str()).exists()
                    && !existing_images.contains(&p)
                    && !existing_history_images.contains(&p)
            })
            .collect();
        let mut audio_attachments: Vec<&String> = Vec::new();
        let mut doc_attachments: Vec<&String> = Vec::new();
        for att_p in existing_attachments {
            let ext = Path::new(att_p.as_str())
                .extension()
                .and_then(|e| e.to_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            if matches!(ext.as_str(), "wav" | "mp3" | "ogg" | "m4a" | "flac") {
                audio_attachments.push(att_p);
            } else {
                doc_attachments.push(att_p);
            }
        }
        if !audio_attachments.is_empty() {
            combined_prompt.push_str("\n\n[微信原生语音原声直听指令（多模态直听，支持粤语/东北话/陕西话/台湾腔/普通话）]\n对方本轮发来真实微信语音原声音频，请**务必先调用读文件工具直接聆听下方音频文件**，听清对方说的每一个字、所用方言和语气情绪（严禁不听音频凭空猜测，严禁误称对方语音没转出来）！\n- 若对方讲的是**粤语 / 东北话 / 陕西话 / 台湾腔**，请在返回的 JSON 中填写 `\"reply_dialect\":\"粤语\"`（或对应方言名），并直接用该方言的地道口语在 `bubbles` 中自然回应（系统会自动匹配对应免费方言音色发出微信绿色语音条）；普通话则 `reply_dialect` 留空 `\"\"`。\n- bubbles 气泡正文中严禁泄露任何本地文件路径：\n");
            for aud_p in &audio_attachments {
                combined_prompt.push_str(&format!("- {aud_p}\n"));
                if let Some(parent) = Path::new(aud_p.as_str()).parent() {
                    let s = parent.display().to_string();
                    if !add_dirs.contains(&s) {
                        add_dirs.push(s);
                    }
                }
            }
        }
        if !doc_attachments.is_empty() {
            combined_prompt.push_str("\n\n[本地只读文档与网页全文摘录（按需查阅）]\n对方发来的文档附件或网页全文已安全隔离归档在以下只读路径。文本摘要已在上方提供；若需要查看完整表格、PDF页面或文章细节，请直接调用读文件工具查看（bubbles 回复中严禁泄露本地文件路径）：\n");
            for att_p in &doc_attachments {
                combined_prompt.push_str(&format!("- {att_p}\n"));
                if let Some(parent) = Path::new(att_p.as_str()).parent() {
                    let s = parent.display().to_string();
                    if !add_dirs.contains(&s) {
                        add_dirs.push(s);
                    }
                }
            }
        }

        let timeout_secs = req.timeout_secs.max(10.0).ceil() as u64;
        let print_timeout = format!("{timeout_secs}s");
        let print_arg = format!("--print={combined_prompt}");

        let mut args: Vec<String> = vec![
            "--output-format".into(),
            "text".into(),
            "--model".into(),
            model.clone(),
            "--effort".into(),
            effort.to_string(),
            "--no-server".into(),
            "--disable-slash-commands".into(),
            "--print-timeout".into(),
            print_timeout,
        ];
        if !add_dirs.is_empty() || req.enable_tools {
            args.push("--mode".into());
            args.push("auto".into());
            for dir in add_dirs {
                args.push("--add-dir".into());
                args.push(dir);
            }
        }
        args.push(print_arg);

        let mut cmd = Command::new(&agy_bin);
        cmd.args(&args)
            .env_clear()
            .envs(&env)
            .kill_on_drop(true);

        let timeout = Duration::from_secs(timeout_secs + 4);
        let out = tokio::time::timeout(timeout, cmd.output())
            .await
            .with_context(|| {
                format!(
                    "agy CLI 调用超时（{}s，model={model}，effort={effort}，images={}）",
                    timeout_secs + 4,
                    existing_images.len()
                )
            })?
            .context("启动 agy CLI 子进程失败")?;

        let stdout = strip_ansi(&String::from_utf8_lossy(&out.stdout)).trim().to_string();
        let stderr = strip_ansi(&String::from_utf8_lossy(&out.stderr)).trim().to_string();
        if !out.status.success() {
            bail!(
                "agy CLI 返回错误 ({}, model={model}, effort={effort}): {}",
                out.status.code().unwrap_or(-1),
                if stderr.is_empty() { stdout } else { stderr }
            );
        }
        if stdout.is_empty() {
            bail!("agy CLI 返回空响应 (model={model}, effort={effort})");
        }
        Ok(ModelResponse {
            text: stdout,
            provider_id: "agy".into(),
            model_name: model,
            effort: effort.into(),
            latency_ms: t0.elapsed().as_millis() as u64,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use yuzu_core::{default_profile_for, RouteTier};

    #[test]
    fn resolves_helium_plus_neon_hybrid_matrix_by_default() {
        let adapter = AgyHeadlessAdapter::default();
        let profile = default_profile_for("agy");
        assert_eq!(adapter.resolve_model_name(&profile, RouteTier::Low), "gemini-helium-low");
        assert_eq!(adapter.resolve_model_name(&profile, RouteTier::Medium), "gemini-helium-medium");
        assert_eq!(adapter.resolve_model_name(&profile, RouteTier::High), "gemini-4-neon-medium");
        assert_eq!(adapter.resolve_model_name(&profile, RouteTier::XHigh), "gemini-4-neon-high");
    }
}
