//! Platform-agnostic safe multimodal content ingestion engine:
//! 1. Strict document quarantine & text extraction (`.pdf`, `.xlsx`, `.docx`, `.pptx`, `.txt`, `.md`, `.csv`, `.json`, `.log`)
//!    with hard extension allowlist, 15MB cap, read-only copies, zero-pip Python stdlib Office parsing, and large-text offloading.
//! 2. Anti-SSRF public URL web fetcher with private/link-local/loopback IP blocking on EVERY redirect hop,
//!    explicit anti-bot/login-wall detection (NEVER bypassing CAPTCHAs), HTML cleaning, and text offloading.

use anyhow::{bail, Context, Result};
use regex::Regex;
use reqwest::redirect::Policy;
use std::fs;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{Duration, SystemTime};
use tokio::process::Command;

pub const MAX_FILE_BYTES: u64 = 15 * 1024 * 1024; // 15 MB hard ceiling
pub const MAX_WEB_BYTES: usize = 2 * 1024 * 1024; // 2 MB HTML ceiling
pub const INLINE_EXCERPT_CHARS: usize = 1600;
pub const OFFLOAD_MAX_CHARS: usize = 16_000;

pub const ALLOWED_FILE_EXTS: &[&str] = &[
    "pdf", "xlsx", "docx", "pptx", "txt", "md", "csv", "json", "log",
];

#[derive(Debug, Clone)]
pub struct IngestedFile {
    pub quarantined_path: PathBuf,
    /// Path to either the readable text excerpt (`.extracted.txt`) or the `.pdf`/`.txt` itself
    /// so `agy --add-dir` can inspect the full document on demand.
    pub readable_path: PathBuf,
    pub file_name: String,
    pub ext: String,
    pub size_bytes: u64,
    pub excerpt: String,
    pub offloaded_full_text: bool,
}

#[derive(Debug, Clone)]
pub struct FetchedWebPage {
    pub url: String,
    pub final_url: String,
    pub title: String,
    pub excerpt: String,
    pub offloaded_path: Option<PathBuf>,
    pub blocked_reason: Option<String>,
}

fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for &b in bytes {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

pub fn sanitize_filename(name: &str) -> String {
    let clean: String = name
        .chars()
        .map(|c| {
            if c.is_alphanumeric()
                || ('\u{4e00}'..='\u{9fff}').contains(&c)
                || matches!(c, '.' | '-' | '_')
            {
                c
            } else {
                '_'
            }
        })
        .take(80)
        .collect();
    let trimmed = clean.trim_matches(|c| c == '.' || c == '_');
    if trimmed.is_empty() {
        "document".to_string()
    } else {
        trimmed.to_string()
    }
}

pub fn is_allowed_file_ext(ext: &str) -> bool {
    let low = ext.trim().trim_start_matches('.').to_lowercase();
    ALLOWED_FILE_EXTS.contains(&low.as_str())
}

/// Best-effort cleanup of quarantined/offloaded files older than `max_age_days`.
pub fn cleanup_stale_files(dir: &Path, max_age_days: u64) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let cutoff = Duration::from_secs(max_age_days.saturating_mul(86_400));
    let now = SystemTime::now();
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        if let Ok(meta) = entry.metadata() {
            if let Ok(modified) = meta.modified() {
                if now.duration_since(modified).unwrap_or_default() > cutoff {
                    let _ = fs::remove_file(&path);
                }
            }
        }
    }
}

/// Validates a file against strict extension allowlist & 15MB ceiling, copies it read-only
/// into `dest_dir`, extracts clean text (using zero-pip Python3 stdlib for Office XML or
/// `pdftotext`/native PDF for PDFs), and offloads bulky text for on-demand LLM inspection.
pub async fn quarantine_and_extract_file(src: &Path, dest_dir: &Path) -> Result<IngestedFile> {
    if !src.exists() || !src.is_file() {
        bail!("文件不存在或不可读：{}", src.display());
    }
    let meta = fs::metadata(src).with_context(|| format!("无法读取文件元信息：{}", src.display()))?;
    let size_bytes = meta.len();
    if size_bytes == 0 {
        bail!("文件内容为空，已跳过");
    }
    if size_bytes > MAX_FILE_BYTES {
        bail!(
            "文件体积 {:.1} MB 超过安全上限（15 MB），拒绝自动解析",
            size_bytes as f64 / (1024.0 * 1024.0)
        );
    }

    let raw_name = src
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("unknown");
    let ext = src
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_lowercase();
    if !is_allowed_file_ext(&ext) {
        bail!(
            "安全拦截：文件类型 `.{}` 不在允许的文档白名单内（仅支持 pdf/xlsx/docx/pptx/txt/md/csv/json/log）",
            if ext.is_empty() { "unknown" } else { &ext }
        );
    }

    fs::create_dir_all(dest_dir)?;
    cleanup_stale_files(dest_dir, 7);

    let bytes = fs::read(src).with_context(|| format!("读取源文件失败：{}", src.display()))?;
    let hash = fnv1a64(&bytes);
    let safe_name = sanitize_filename(raw_name);
    let q_name = format!("wx_file_{hash:016x}_{safe_name}");
    let q_path = dest_dir.join(&q_name);
    if !q_path.exists() {
        fs::write(&q_path, &bytes)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&q_path, fs::Permissions::from_mode(0o444));
        }
    }

    let extracted_raw = extract_document_text(&q_path, &ext, &bytes).await;
    let cleaned = collapse_blank_lines(&extracted_raw);

    let mut readable_path = q_path.clone();
    let mut offloaded_full_text = false;
    let excerpt = if cleaned.is_empty() {
        if ext == "pdf" {
            "[PDF 文档已安全归档（可能为扫描件或含排版图表），可调用读文件工具直接查看页面内容]".to_string()
        } else {
            "[文档已安全归档，但未提取到可读纯文本内容]".to_string()
        }
    } else if cleaned.chars().count() > INLINE_EXCERPT_CHARS {
        let offload_path = dest_dir.join(format!("wx_file_{hash:016x}.extracted.txt"));
        if !offload_path.exists() {
            let capped: String = cleaned.chars().take(OFFLOAD_MAX_CHARS).collect();
            let _ = fs::write(&offload_path, capped);
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = fs::set_permissions(&offload_path, fs::Permissions::from_mode(0o444));
            }
        }
        readable_path = offload_path;
        offloaded_full_text = true;
        let head: String = cleaned.chars().take(INLINE_EXCERPT_CHARS).collect();
        format!(
            "{head}\n…（全文共 {} 字，已安全导出供按需深读）",
            cleaned.chars().count()
        )
    } else {
        if matches!(ext.as_str(), "xlsx" | "docx" | "pptx") {
            let offload_path = dest_dir.join(format!("wx_file_{hash:016x}.extracted.txt"));
            if !offload_path.exists() {
                let _ = fs::write(&offload_path, &cleaned);
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let _ = fs::set_permissions(&offload_path, fs::Permissions::from_mode(0o444));
                }
            }
            readable_path = offload_path;
        }
        cleaned
    };

    Ok(IngestedFile {
        quarantined_path: q_path,
        readable_path,
        file_name: raw_name.to_string(),
        ext,
        size_bytes,
        excerpt,
        offloaded_full_text,
    })
}

async fn extract_document_text(path: &Path, ext: &str, raw_bytes: &[u8]) -> String {
    match ext {
        "txt" | "md" | "csv" | "json" | "log" => {
            String::from_utf8_lossy(raw_bytes).chars().take(OFFLOAD_MAX_CHARS).collect()
        }
        "xlsx" | "docx" | "pptx" => extract_office_via_python_stdlib(path, ext).await,
        "pdf" => extract_pdf_via_pdftotext(path).await,
        _ => String::new(),
    }
}

async fn extract_pdf_via_pdftotext(path: &Path) -> String {
    let mut cmd = Command::new("pdftotext");
    cmd.args(["-l", "15", "-enc", "UTF-8"])
        .arg(path)
        .arg("-")
        .kill_on_drop(true);
    let Ok(Ok(out)) = tokio::time::timeout(Duration::from_secs(8), cmd.output()).await else {
        return String::new();
    };
    if !out.status.success() {
        return String::new();
    }
    String::from_utf8_lossy(&out.stdout)
        .chars()
        .take(OFFLOAD_MAX_CHARS)
        .collect()
}

/// Zero-pip Python 3 standard-library extractor for `.xlsx`, `.docx`, and `.pptx` OOXML containers.
async fn extract_office_via_python_stdlib(path: &Path, ext: &str) -> String {
    const PY_SCRIPT: &str = r#"
import sys, zipfile, xml.etree.ElementTree as ET
path, ext = sys.argv[1], sys.argv[2]
out = []
try:
    with zipfile.ZipFile(path, 'r') as z:
        if ext == 'docx':
            if 'word/document.xml' in z.namelist():
                root = ET.fromstring(z.read('word/document.xml'))
                for p in root.iter():
                    if p.tag.endswith('}p'):
                        txt = ''.join(t.text for t in p.iter() if t.tag.endswith('}t') and t.text)
                        if txt.strip():
                            out.append(txt.strip())
        elif ext == 'pptx':
            slides = sorted([n for n in z.namelist() if n.startswith('ppt/slides/slide') and n.endswith('.xml')])
            for i, s in enumerate(slides[:30], 1):
                root = ET.fromstring(z.read(s))
                texts = [t.text.strip() for t in root.iter() if t.tag.endswith('}t') and t.text and t.text.strip()]
                if texts:
                    out.append(f'[Slide {i}] ' + ' | '.join(texts))
        elif ext == 'xlsx':
            shared = []
            if 'xl/sharedStrings.xml' in z.namelist():
                sroot = ET.fromstring(z.read('xl/sharedStrings.xml'))
                for si in sroot.iter():
                    if si.tag.endswith('}si'):
                        shared.append(''.join(t.text for t in si.iter() if t.tag.endswith('}t') and t.text))
            sheets = sorted([n for n in z.namelist() if n.startswith('xl/worksheets/sheet') and n.endswith('.xml')])
            for si_idx, sh in enumerate(sheets[:4], 1):
                root = ET.fromstring(z.read(sh))
                rows = []
                for row in root.iter():
                    if row.tag.endswith('}row'):
                        vals = []
                        for c in row:
                            if not c.tag.endswith('}c'):
                                continue
                            ctype = c.attrib.get('t', '')
                            v = None
                            for ch in c:
                                if ch.tag.endswith('}v') and ch.text is not None:
                                    v = ch.text
                                elif ch.tag.endswith('}is'):
                                    v = ''.join(t.text for t in ch.iter() if t.tag.endswith('}t') and t.text)
                            if v is not None:
                                if ctype == 's':
                                    try:
                                        v = shared[int(v)]
                                    except Exception:
                                        pass
                                v = str(v).replace('\n', ' ').strip()
                                if v:
                                    vals.append(v)
                        if vals:
                            rows.append(' | '.join(vals[:16]))
                if rows:
                    out.append(f'### Sheet {si_idx} (共 {len(rows)} 行)')
                    out.extend(rows[:60])
except Exception:
    pass
print('\n'.join(out)[:16000])
"#;

    let py_bin = if Path::new("/lsiopy/bin/python3").exists() {
        "/lsiopy/bin/python3"
    } else if which::which("python3").is_ok() {
        "python3"
    } else {
        "python"
    };
    let mut cmd = Command::new(py_bin);
    cmd.args(["-c", PY_SCRIPT])
        .arg(path)
        .arg(ext)
        .kill_on_drop(true);
    let Ok(Ok(out)) = tokio::time::timeout(Duration::from_secs(8), cmd.output()).await else {
        return String::new();
    };
    if !out.status.success() {
        return String::new();
    }
    String::from_utf8_lossy(&out.stdout)
        .chars()
        .take(OFFLOAD_MAX_CHARS)
        .collect()
}

fn collapse_blank_lines(input: &str) -> String {
    let mut lines = Vec::new();
    let mut prev_blank = false;
    for line in input.lines() {
        let t = line.trim();
        if t.is_empty() {
            if !prev_blank && !lines.is_empty() {
                lines.push("");
                prev_blank = true;
            }
        } else {
            lines.push(t);
            prev_blank = false;
        }
    }
    lines.join("\n").trim().to_string()
}

// =========================================================================
// Safe Anti-SSRF Public URL Web Extractor
// =========================================================================

pub fn extract_urls_from_text(text: &str) -> Vec<String> {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| {
        Regex::new(r#"https?://[^\s<>"'`\u{3000}，。！？；：（）【】《》“”‘’]+"#)
            .expect("valid url regex")
    });
    let mut urls = Vec::new();
    for m in re.find_iter(text) {
        let cleaned = m
            .as_str()
            .trim_end_matches(|c| matches!(c, '.' | ',' | ';' | ':' | ')' | ']' | '}' | '!' | '?'))
            .to_string();
        if cleaned.len() >= 10 && !urls.contains(&cleaned) {
            urls.push(cleaned);
            if urls.len() >= 2 {
                break;
            }
        }
    }
    urls
}

/// Hard anti-SSRF IP check: blocks loopback, RFC1918 private networks, link-local / cloud metadata,
/// CGNAT, multicast, unspecified, and IPv4-mapped private IPv6 addresses.
pub fn is_forbidden_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_forbidden_v4(v4),
        IpAddr::V6(v6) => {
            if let Some(mapped) = v6.to_ipv4_mapped() {
                return is_forbidden_v4(mapped);
            }
            v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || is_unique_local_v6(v6)
                || is_unicast_link_local_v6(v6)
        }
    }
}

fn is_forbidden_v4(v4: Ipv4Addr) -> bool {
    let o = v4.octets();
    v4.is_loopback()
        || v4.is_private()
        || v4.is_link_local()
        || v4.is_broadcast()
        || v4.is_multicast()
        || v4.is_unspecified()
        || v4.is_documentation()
        // 100.64.0.0/10 (CGNAT / Tailscale / internal cloud VPCs)
        || (o[0] == 100 && (o[1] & 0b1100_0000) == 64)
        // 0.0.0.0/8
        || o[0] == 0
}

fn is_unique_local_v6(v6: Ipv6Addr) -> bool {
    (v6.segments()[0] & 0xfe00) == 0xfc00
}

fn is_unicast_link_local_v6(v6: Ipv6Addr) -> bool {
    (v6.segments()[0] & 0xffc0) == 0xfe80
}

async fn validate_public_url(raw_url: &str) -> Result<reqwest::Url> {
    let parsed = reqwest::Url::parse(raw_url).with_context(|| format!("非法 URL：{raw_url}"))?;
    let scheme = parsed.scheme();
    if scheme != "http" && scheme != "https" {
        bail!("安全拦截：仅允许 http/https 链接（拒绝 `{scheme}://`）");
    }
    let host = parsed
        .host_str()
        .ok_or_else(|| anyhow::anyhow!("URL 缺少有效主机名"))?;
    let host_low = host.to_lowercase();
    if host_low == "localhost"
        || host_low.ends_with(".localhost")
        || host_low.ends_with(".local")
        || host_low.ends_with(".internal")
    {
        bail!("安全拦截：禁止访问本地/内网域名 `{host}`");
    }

    if let Ok(ip) = host.trim_matches(|c| c == '[' || c == ']').parse::<IpAddr>() {
        if is_forbidden_ip(ip) {
            bail!("安全拦截：禁止访问私有或回环 IP `{ip}`");
        }
        return Ok(parsed);
    }

    let port = parsed.port_or_known_default().unwrap_or(80);
    let addrs = tokio::time::timeout(
        Duration::from_secs(4),
        tokio::net::lookup_host((host, port)),
    )
    .await
    .context("DNS 解析超时")?
    .with_context(|| format!("DNS 解析失败：{host}"))?;

    let mut count = 0usize;
    for addr in addrs {
        count += 1;
        if is_forbidden_ip(addr.ip()) {
            bail!(
                "安全拦截：域名 `{host}` 解析到受限内网地址 `{}`（防 SSRF）",
                addr.ip()
            );
        }
    }
    if count == 0 {
        bail!("DNS 未返回有效地址：{host}");
    }
    Ok(parsed)
}

/// Safely fetches a public web page (re-validating DNS/IP on every redirect hop, max 3 hops,
/// 8s timeout, 2MB cap, explicit anti-bot/login detection without bypassing CAPTCHAs).
pub async fn fetch_url_safely(raw_url: &str, offload_dir: &Path) -> Result<FetchedWebPage> {
    let mut current = validate_public_url(raw_url).await?;
    let client = reqwest::Client::builder()
        .redirect(Policy::none())
        .timeout(Duration::from_secs(8))
        .user_agent("Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/126.0.0.0 Safari/537.36")
        .build()?;

    let mut resp_opt = None;
    for _hop in 0..=3 {
        let resp = client
            .get(current.clone())
            .header("Accept", "text/html,application/xhtml+xml,text/plain;q=0.9,*/*;q=0.5")
            .header("Accept-Language", "zh-CN,zh;q=0.9,en;q=0.8")
            .send()
            .await
            .with_context(|| format!("访问链接失败：{}", current))?;

        let status = resp.status();
        if status.is_redirection() {
            if let Some(loc) = resp.headers().get(reqwest::header::LOCATION).and_then(|v| v.to_str().ok()) {
                let next_url = current.join(loc).context("无效重定向目标")?;
                current = validate_public_url(next_url.as_str()).await?;
                continue;
            }
        }
        resp_opt = Some(resp);
        break;
    }

    let resp = resp_opt.ok_or_else(|| anyhow::anyhow!("链接重定向次数过多（>3次）"))?;
    let status = resp.status();
    if status.as_u16() == 401 || status.as_u16() == 403 {
        return Ok(FetchedWebPage {
            url: raw_url.to_string(),
            final_url: current.to_string(),
            title: String::new(),
            excerpt: String::new(),
            offloaded_path: None,
            blocked_reason: Some(format!("目标网页返回 HTTP {}（需要登录或存在访问限制）", status.as_u16())),
        });
    }
    if !status.is_success() {
        return Ok(FetchedWebPage {
            url: raw_url.to_string(),
            final_url: current.to_string(),
            title: String::new(),
            excerpt: String::new(),
            offloaded_path: None,
            blocked_reason: Some(format!("目标网页返回 HTTP {}", status.as_u16())),
        });
    }

    let ctype = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_lowercase();
    if !ctype.is_empty()
        && !ctype.contains("text/")
        && !ctype.contains("html")
        && !ctype.contains("json")
        && !ctype.contains("xml")
    {
        return Ok(FetchedWebPage {
            url: raw_url.to_string(),
            final_url: current.to_string(),
            title: String::new(),
            excerpt: String::new(),
            offloaded_path: None,
            blocked_reason: Some(format!("该链接为非网页资源（Content-Type: {ctype}），未自动抓取")),
        });
    }

    let raw_bytes = resp.bytes().await.context("读取网页正文失败")?;
    let slice = &raw_bytes[..raw_bytes.len().min(MAX_WEB_BYTES)];
    let html = String::from_utf8_lossy(slice);
    let (title, body_text) = extract_html_title_and_text(&html);

    // Explicit anti-bot / login-wall detection (NEVER bypass CAPTCHAs or auth gates)
    if let Some(reason) = detect_web_gate_or_captcha(&title, &body_text) {
        return Ok(FetchedWebPage {
            url: raw_url.to_string(),
            final_url: current.to_string(),
            title,
            excerpt: String::new(),
            offloaded_path: None,
            blocked_reason: Some(reason),
        });
    }

    if body_text.trim().is_empty() {
        return Ok(FetchedWebPage {
            url: raw_url.to_string(),
            final_url: current.to_string(),
            title,
            excerpt: String::new(),
            offloaded_path: None,
            blocked_reason: Some("该页面依赖前端动态渲染或需要客户端登录，未能提取到正文".into()),
        });
    }

    let mut offloaded_path = None;
    let excerpt = if body_text.chars().count() > INLINE_EXCERPT_CHARS {
        let _ = fs::create_dir_all(offload_dir);
        let hash = fnv1a64(current.as_str().as_bytes());
        let p = offload_dir.join(format!("wx_web_{hash:016x}.txt"));
        let full_doc = format!(
            "URL: {}\n标题: {}\n\n{}",
            current,
            if title.is_empty() { "无标题" } else { &title },
            body_text.chars().take(OFFLOAD_MAX_CHARS).collect::<String>()
        );
        if fs::write(&p, full_doc).is_ok() {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = fs::set_permissions(&p, fs::Permissions::from_mode(0o444));
            }
            offloaded_path = Some(p);
        }
        let head: String = body_text.chars().take(INLINE_EXCERPT_CHARS).collect();
        format!("{head}\n…（网页正文共 {} 字，已安全导出供按需深读）", body_text.chars().count())
    } else {
        body_text
    };

    Ok(FetchedWebPage {
        url: raw_url.to_string(),
        final_url: current.to_string(),
        title,
        excerpt,
        offloaded_path,
        blocked_reason: None,
    })
}

fn detect_web_gate_or_captcha(title: &str, body: &str) -> Option<String> {
    let combined = format!("{title} {}", body.chars().take(400).collect::<String>());
    let low = combined.to_lowercase();
    if combined.contains("环境异常") && combined.contains("验证") {
        return Some("微信公众号触发人机安全验证（严禁绕过），建议截图或复制文章关键段落发我".into());
    }
    if combined.contains("请在微信客户端打开链接") {
        return Some("该页面仅限微信客户端内打开，无法直接抓取全文，建议截图或复制文字发我".into());
    }
    if low.contains("just a moment...")
        || low.contains("verify you are human")
        || low.contains("cloudflare") && low.contains("attention required")
        || low.contains("recaptcha") && body.chars().count() < 260
    {
        return Some("目标网页启用了人机验证/访问限制（严禁绕过），建议截图或复制正文发我".into());
    }
    None
}

pub fn extract_html_title_and_text(html: &str) -> (String, String) {
    static RE_SCRIPT: OnceLock<Regex> = OnceLock::new();
    static RE_TITLE: OnceLock<Regex> = OnceLock::new();
    static RE_OG_TITLE: OnceLock<Regex> = OnceLock::new();
    static RE_MP_BODY: OnceLock<Regex> = OnceLock::new();
    static RE_TAGS: OnceLock<Regex> = OnceLock::new();
    static RE_WS: OnceLock<Regex> = OnceLock::new();

    let re_script = RE_SCRIPT.get_or_init(|| {
        Regex::new(r"(?is)<(script|style|noscript|svg|head)\b[^>]*>.*?</(script|style|noscript|svg|head)>")
            .expect("valid script regex")
    });
    let re_title = RE_TITLE
        .get_or_init(|| Regex::new(r"(?is)<title[^>]*>(.*?)</title>").expect("valid title regex"));
    let re_og = RE_OG_TITLE.get_or_init(|| {
        Regex::new(r#"(?is)<meta[^>]+property=["']og:title["'][^>]+content=["']([^"']+)["']"#)
            .expect("valid og regex")
    });
    // WeChat Official Account (`mp.weixin.qq.com`) places clean article body inside `id="js_content"`.
    let re_mp_body = RE_MP_BODY.get_or_init(|| {
        Regex::new(r#"(?is)<div[^>]+id=["']js_content["'][^>]*>(.*?)</div>\s*<script"#)
            .expect("valid mp body regex")
    });
    let re_tags = RE_TAGS.get_or_init(|| Regex::new(r"(?is)<[^>]+>").expect("valid tag regex"));
    let re_ws = RE_WS.get_or_init(|| Regex::new(r"[ \t\r]+").expect("valid ws regex"));

    let raw_title = re_og
        .captures(html)
        .and_then(|c| c.get(1))
        .or_else(|| re_title.captures(html).and_then(|c| c.get(1)))
        .map(|m| decode_html_entities(m.as_str()).trim().to_string())
        .unwrap_or_default();

    let focused_html = re_mp_body
        .captures(html)
        .and_then(|c| c.get(1))
        .map(|m| m.as_str())
        .unwrap_or(html);

    // Remove scripts/styles/head, convert block endings to newlines, strip remaining tags
    let no_scripts = re_script.replace_all(focused_html, "\n");
    let block_breaks = no_scripts
        .replace("</p>", "\n")
        .replace("</div>", "\n")
        .replace("</li>", "\n")
        .replace("<br>", "\n")
        .replace("<br/>", "\n")
        .replace("<br />", "\n")
        .replace("</h1>", "\n")
        .replace("</h2>", "\n")
        .replace("</h3>", "\n");
    let stripped = re_tags.replace_all(&block_breaks, " ");
    let decoded = decode_html_entities(&stripped);
    let normalized = re_ws.replace_all(&decoded, " ");
    let clean_body = collapse_blank_lines(&normalized);

    (raw_title, clean_body)
}

fn decode_html_entities(s: &str) -> String {
    s.replace("&nbsp;", " ")
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&apos;", "'")
        .replace("&mdash;", "—")
        .replace("&ldquo;", "“")
        .replace("&rdquo;", "”")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn anti_ssrf_blocks_private_loopback_metadata_and_allows_public_ips() {
        assert!(is_forbidden_ip("127.0.0.1".parse().unwrap()));
        assert!(is_forbidden_ip("10.0.0.5".parse().unwrap()));
        assert!(is_forbidden_ip("172.16.10.1".parse().unwrap()));
        assert!(is_forbidden_ip("192.168.1.100".parse().unwrap()));
        assert!(is_forbidden_ip("169.254.169.254".parse().unwrap()));
        assert!(is_forbidden_ip("100.64.1.2".parse().unwrap()));
        assert!(is_forbidden_ip("::1".parse().unwrap()));
        assert!(is_forbidden_ip("fc00::1".parse().unwrap()));
        assert!(is_forbidden_ip("::ffff:127.0.0.1".parse().unwrap()));
        assert!(!is_forbidden_ip("1.1.1.1".parse().unwrap()));
        assert!(!is_forbidden_ip("93.184.216.34".parse().unwrap()));
    }

    #[test]
    fn extracts_urls_cleanly_from_chinese_messages() {
        let msg = "帮我看看这篇政策解读 https://example.com/news/2026?id=1，谢谢！顺便看下 http://docs.rs/tokio。";
        let urls = extract_urls_from_text(msg);
        assert_eq!(
            urls,
            vec![
                "https://example.com/news/2026?id=1".to_string(),
                "http://docs.rs/tokio".to_string()
            ]
        );
    }

    #[test]
    fn cleans_html_title_and_body_without_scripts() {
        let html = r#"<html><head><title>测试公告 &amp; 说明</title><style>.a{color:red}</style></head>
        <body><script>alert(1)</script><h1>重要通知</h1><p>请于12月31日前完成缴费。</p></body></html>"#;
        let (title, body) = extract_html_title_and_text(html);
        assert_eq!(title, "测试公告 & 说明");
        assert!(body.contains("重要通知"));
        assert!(body.contains("12月31日前完成缴费"));
        assert!(!body.contains("alert(1)"));
    }

    #[test]
    fn focuses_wechat_mp_js_content_body_and_og_title() {
        let html = r#"<html><head><meta property="og:title" content="示例市2026年度人才补贴申领指南" /><title>微信公众平台</title></head>
        <body><div class="nav">顶部无关导航菜单</div>
        <div class="rich_media_content" id="js_content"><p>符合条件的本科毕业生可申领生活补贴。</p><p>截止日期：2026年12月31日。</p></div>
        <script>var a=1;</script><div class="footer">底部广告</div></body></html>"#;
        let (title, body) = extract_html_title_and_text(html);
        assert_eq!(title, "示例市2026年度人才补贴申领指南");
        assert!(body.contains("符合条件的本科毕业生可申领生活补贴"));
        assert!(body.contains("截止日期：2026年12月31日"));
        assert!(!body.contains("顶部无关导航菜单"));
        assert!(!body.contains("底部广告"));
    }

    #[test]
    fn captcha_and_login_wall_detector_blocks_without_bypass() {
        assert!(detect_web_gate_or_captcha("微信公众平台", "当前环境异常，请完成验证后继续访问").is_some());
        assert!(detect_web_gate_or_captcha("提示", "请在微信客户端打开链接").is_some());
        assert!(detect_web_gate_or_captcha("Just a moment...", "Verify you are human").is_some());
        assert!(detect_web_gate_or_captcha("医保缴费通知", "2026年度城乡居民医保缴费标准为400元。").is_none());
    }

    #[test]
    fn extracts_urls_from_canonical_link_block_stripping_trailing_paren() {
        let combined = "[链接] 2026年度通知 (https://mp.weixin.qq.com/s/abc123_XYZ)";
        assert_eq!(
            extract_urls_from_text(combined),
            vec!["https://mp.weixin.qq.com/s/abc123_XYZ".to_string()]
        );
    }

    #[tokio::test]
    async fn fetch_url_safely_rejects_ssrf_and_non_http_schemes() {
        let tmp = std::env::temp_dir();
        for blocked in [
            "http://127.0.0.1:18765/api/health",
            "http://169.254.169.254/latest/meta-data",
            "http://10.0.0.1/internal",
            "http://localhost/admin",
            "file:///etc/passwd",
        ] {
            let err = fetch_url_safely(blocked, &tmp)
                .await
                .expect_err(&format!("expected SSRF/scheme block for {blocked}"));
            let msg = err.to_string();
            assert!(
                msg.contains("安全拦截"),
                "unexpected error message for {blocked}: {msg}"
            );
        }
    }

    #[tokio::test]
    async fn file_quarantine_enforces_extension_allowlist_and_extracts_text() {
        let dir = std::env::temp_dir().join(format!("yuzu_ingest_{}", uuid::Uuid::new_v4()));
        let src_dir = dir.join("src");
        let dst_dir = dir.join("dst");
        fs::create_dir_all(&src_dir).unwrap();

        // Blocked executable & macro workbook
        let bad_exe = src_dir.join("evil.exe");
        fs::write(&bad_exe, b"MZ").unwrap();
        assert!(quarantine_and_extract_file(&bad_exe, &dst_dir).await.is_err());

        let bad_macro = src_dir.join("macro.xlsm");
        fs::write(&bad_macro, b"PK").unwrap();
        assert!(quarantine_and_extract_file(&bad_macro, &dst_dir).await.is_err());

        // Allowed CSV/TXT document
        let good_csv = src_dir.join("台账样本.csv");
        fs::write(&good_csv, "姓名,学历,专业\n张三,本科,计算机\n").unwrap();
        let res = quarantine_and_extract_file(&good_csv, &dst_dir).await.unwrap();
        assert_eq!(res.ext, "csv");
        assert!(res.excerpt.contains("张三,本科,计算机"));
        assert!(res.quarantined_path.exists());

        let _ = fs::remove_dir_all(&dir);
    }
}
