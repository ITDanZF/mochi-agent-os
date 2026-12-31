//! Cross-platform testable X11 desktop primitives + PrivacyMasker + visual grid/guide overlays.
//! On Linux, uses `x11rb` for zero-subprocess frame capture / window tree / pointer queries,
//! and `xdotool` / `xclip` for mouse, keyboard, and UTF-8 safe Chinese input.

use crate::arbitrator::LastViewport;
use anyhow::{bail, Context, Result};
use image::{imageops, DynamicImage, GenericImageView, Rgba};
use serde::{Deserialize, Serialize};
use std::io::Cursor;

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct ScreenSize {
    pub width: u32,
    pub height: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DesktopWindow {
    pub win_id: u32,
    pub title: String,
    pub wm_class: String,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub active: bool,
    pub privacy_masked: bool,
}

#[derive(Debug, Clone)]
pub struct CaptureResult {
    pub image: DynamicImage,
    pub viewport: LastViewport,
    pub screen: ScreenSize,
    pub windows: Vec<DesktopWindow>,
    pub masked_windows: Vec<String>,
    pub active_window: String,
}

pub fn window_matches_privacy_list(title: &str, wm_class: &str, masked_apps: &[String]) -> bool {
    let tl = title.to_lowercase();
    let cl = wm_class.to_lowercase();
    masked_apps.iter().any(|pat| {
        let p = pat.trim().to_lowercase();
        if p.is_empty() {
            return false;
        }
        if p == "wechat" || p == "weixin" {
            return cl.contains("wechat")
                || cl.contains("weixin")
                || tl.contains("wechat")
                || tl.contains("weixin")
                || title.contains("微信");
        }
        tl.contains(&p) || cl.contains(&p)
    })
}

/// Paints solid crimson-bordered privacy masks over every `privacy_masked` window intersecting
/// the captured image so external models physically CANNOT see WeChat or other protected windows.
pub fn apply_privacy_masks(
    img: &mut DynamicImage,
    offset_x: i32,
    offset_y: i32,
    windows: &[DesktopWindow],
) -> Vec<String> {
    let mut rgba = img.to_rgba8();
    let (iw, ih) = rgba.dimensions();
    let mut masked_names = Vec::new();

    for w in windows.iter().filter(|w| w.privacy_masked) {
        let x0 = (w.x - offset_x).max(0).min(iw as i32) as u32;
        let y0 = (w.y - offset_y).max(0).min(ih as i32) as u32;
        let x1 = (w.x + w.width as i32 - offset_x).max(0).min(iw as i32) as u32;
        let y1 = (w.y + w.height as i32 - offset_y).max(0).min(ih as i32) as u32;
        if x1 <= x0 + 4 || y1 <= y0 + 4 {
            continue;
        }
        masked_names.push(if w.title.is_empty() {
            w.wm_class.clone()
        } else {
            w.title.clone()
        });

        let fill = Rgba([22, 25, 32, 255]);
        let stripe = Rgba([34, 39, 50, 255]);
        let border = Rgba([239, 68, 68, 255]);

        for y in y0..y1 {
            for x in x0..x1 {
                let on_border = x < x0 + 3 || x + 3 >= x1 || y < y0 + 3 || y + 3 >= y1;
                let px = if on_border {
                    border
                } else if ((x + y) % 24) < 3 {
                    stripe
                } else {
                    fill
                };
                rgba.put_pixel(x, y, px);
            }
        }
    }

    if !masked_names.is_empty() {
        *img = DynamicImage::ImageRgba8(rgba);
    }
    masked_names
}

/// Inspects windows in top-to-bottom Z-order (reverse of X11 bottom-to-top stacking order).
/// If the topmost visible window at `(abs_x, abs_y)` is privacy-masked, blocks input immediately!
pub fn check_point_privacy_blocked(
    abs_x: i32,
    abs_y: i32,
    windows_bottom_to_top: &[DesktopWindow],
) -> Result<()> {
    for w in windows_bottom_to_top.iter().rev() {
        if abs_x >= w.x
            && abs_x < w.x + w.width as i32
            && abs_y >= w.y
            && abs_y < w.y + w.height as i32
        {
            if w.privacy_masked {
                let label = if w.title.is_empty() { &w.wm_class } else { &w.title };
                bail!("PRIVACY_BLOCKED: 目标坐标 ({abs_x},{abs_y}) 位于隐私保护窗口「{label}」内，已拒绝操作");
            }
            // A non-masked window is on top at this point -> allowed!
            return Ok(());
        }
    }
    Ok(())
}

/// Overlays a semi-transparent coordinate grid (every `step_px`, e.g. 100px) onto a scaled screenshot
/// to boost multimodal coordinate accuracy without external GPU vision models.
pub fn draw_coordinate_grid(img: &mut DynamicImage, step_px: u32) {
    let step = step_px.clamp(50, 400);
    let mut rgba = img.to_rgba8();
    let (w, h) = rgba.dimensions();

    let blend = |p: Rgba<u8>, r: u8, g: u8, b: u8, alpha: f32| -> Rgba<u8> {
        let inv = 1.0 - alpha;
        Rgba([
            (p[0] as f32 * inv + r as f32 * alpha) as u8,
            (p[1] as f32 * inv + g as f32 * alpha) as u8,
            (p[2] as f32 * inv + b as f32 * alpha) as u8,
            255,
        ])
    };

    for x in (step..w).step_by(step as usize) {
        for y in 0..h {
            let p = *rgba.get_pixel(x, y);
            rgba.put_pixel(x, y, blend(p, 56, 189, 248, 0.32));
        }
        // Bright top ruler tick
        for y in 0..10u32.min(h) {
            rgba.put_pixel(x, y, Rgba([56, 189, 248, 255]));
        }
    }
    for y in (step..h).step_by(step as usize) {
        for x in 0..w {
            let p = *rgba.get_pixel(x, y);
            rgba.put_pixel(x, y, blend(p, 56, 189, 248, 0.32));
        }
        // Bright left ruler tick
        for x in 0..10u32.min(w) {
            rgba.put_pixel(x, y, Rgba([56, 189, 248, 255]));
        }
    }
    *img = DynamicImage::ImageRgba8(rgba);
}

/// Draws a bright red target crosshair & ring for `guide` execution mode (shows intended click without acting).
pub fn draw_guide_marker(img: &mut DynamicImage, cx: u32, cy: u32) {
    let mut rgba = img.to_rgba8();
    let (w, h) = rgba.dimensions();
    let cx = cx.min(w.saturating_sub(1)) as i32;
    let cy = cy.min(h.saturating_sub(1)) as i32;
    let red = Rgba([239, 68, 68, 255]);
    let white = Rgba([255, 255, 255, 255]);

    for dy in -22i32..=22 {
        for dx in -22i32..=22 {
            let px = cx + dx;
            let py = cy + dy;
            if px < 0 || py < 0 || px >= w as i32 || py >= h as i32 {
                continue;
            }
            let r2 = dx * dx + dy * dy;
            let is_ring = (260..=360).contains(&r2);
            let is_inner = (30..=70).contains(&r2);
            let is_cross = (dx.abs() <= 1 && dy.abs() <= 20) || (dy.abs() <= 1 && dx.abs() <= 20);
            if is_ring || is_cross {
                rgba.put_pixel(px as u32, py as u32, red);
            } else if is_inner {
                rgba.put_pixel(px as u32, py as u32, white);
            }
        }
    }
    *img = DynamicImage::ImageRgba8(rgba);
}

/// Resizes an image proportionally so its longest edge is `<= max_edge` (when `max_edge > 0`),
/// then encodes as JPEG (quality 82) or PNG. Returns `(bytes, mime_type, img_w, img_h)`.
pub fn encode_screenshot(
    img: &DynamicImage,
    max_edge: u32,
    format: &str,
) -> Result<(Vec<u8>, String, u32, u32)> {
    let (orig_w, orig_h) = img.dimensions();
    let scaled = if max_edge > 0 && orig_w.max(orig_h) > max_edge {
        let ratio = max_edge as f32 / orig_w.max(orig_h) as f32;
        let nw = ((orig_w as f32 * ratio).round() as u32).max(1);
        let nh = ((orig_h as f32 * ratio).round() as u32).max(1);
        DynamicImage::ImageRgba8(imageops::resize(
            &img.to_rgba8(),
            nw,
            nh,
            imageops::FilterType::Triangle,
        ))
    } else {
        img.clone()
    };
    let (iw, ih) = scaled.dimensions();
    let mut bytes = Vec::new();
    let fmt = format.trim().to_lowercase();
    if fmt == "png" {
        scaled.to_rgb8().write_to(&mut Cursor::new(&mut bytes), image::ImageFormat::Png)?;
        Ok((bytes, "image/png".into(), iw, ih))
    } else {
        let rgb = scaled.to_rgb8();
        let mut enc = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut bytes, 82);
        enc.encode_image(&rgb)?;
        Ok((bytes, "image/jpeg".into(), iw, ih))
    }
}

/// Redacts obvious credentials from clipboard contents so external models cannot exfiltrate API keys.
pub fn redact_sensitive_clipboard(raw: &str) -> (String, bool) {
    const MARKERS: &[&str] = &[
        "mochi_mcp_",
        "sk-",
        "AIza",
        "BEGIN PRIVATE KEY",
        "BEGIN RSA PRIVATE KEY",
        "ghp_",
        "gho_",
    ];
    if MARKERS.iter().any(|m| raw.contains(m)) {
        (
            "[CLIPBOARD_REDACTED: 剪贴板包含敏感凭据/密钥格式，已由安全策略拦截]".into(),
            true,
        )
    } else {
        (raw.to_string(), false)
    }
}

#[cfg(target_os = "linux")]
pub fn query_screen_size() -> Result<ScreenSize> {
    use x11rb::connection::Connection;
    let (conn, screen_num) = x11rb::connect(None).context("连接 X11 失败")?;
    let screen = &conn.setup().roots[screen_num];
    Ok(ScreenSize {
        width: screen.width_in_pixels as u32,
        height: screen.height_in_pixels as u32,
    })
}

#[cfg(not(target_os = "linux"))]
pub fn query_screen_size() -> Result<ScreenSize> {
    Ok(ScreenSize {
        width: 1280,
        height: 720,
    })
}

#[cfg(target_os = "linux")]
pub fn query_pointer() -> Result<(i32, i32)> {
    use x11rb::connection::Connection;
    use x11rb::protocol::xproto::ConnectionExt;
    let (conn, screen_num) = x11rb::connect(None).context("连接 X11 失败")?;
    let root = conn.setup().roots[screen_num].root;
    let reply = conn.query_pointer(root)?.reply()?;
    Ok((reply.root_x as i32, reply.root_y as i32))
}

#[cfg(not(target_os = "linux"))]
pub fn query_pointer() -> Result<(i32, i32)> {
    Ok((0, 0))
}

#[cfg(target_os = "linux")]
pub fn list_windows(
    privacy_masked_apps: &[String],
    privacy_mask_enabled: bool,
) -> Result<Vec<DesktopWindow>> {
    use x11rb::connection::Connection;
    use x11rb::protocol::xproto::{AtomEnum, ConnectionExt, MapState};

    let (conn, screen_num) = x11rb::connect(None).context("连接 X11 失败")?;
    let root = conn.setup().roots[screen_num].root;

    let net_active = conn
        .intern_atom(false, b"_NET_ACTIVE_WINDOW")
        .ok()
        .and_then(|c| c.reply().ok())
        .map(|r| r.atom);
    let net_wm_name = conn
        .intern_atom(false, b"_NET_WM_NAME")
        .ok()
        .and_then(|c| c.reply().ok())
        .map(|r| r.atom);
    let utf8_string = conn
        .intern_atom(false, b"UTF8_STRING")
        .ok()
        .and_then(|c| c.reply().ok())
        .map(|r| r.atom);

    let active_win_id: u32 = net_active
        .and_then(|atom| {
            conn.get_property(false, root, atom, AtomEnum::WINDOW, 0, 1)
                .ok()
                .and_then(|c| c.reply().ok())
                .and_then(|r| r.value32().and_then(|mut it| it.next()))
        })
        .unwrap_or(0);

    // DFS in X11 child order preserves bottom-to-top stacking order!
    fn walk(
        conn: &impl x11rb::connection::Connection,
        root: u32,
        parent: u32,
        depth: u8,
        active_win_id: u32,
        net_wm_name: Option<u32>,
        utf8_string: Option<u32>,
        privacy_masked_apps: &[String],
        privacy_mask_enabled: bool,
        out: &mut Vec<DesktopWindow>,
    ) {
        if depth >= 4 {
            return;
        }
        let Ok(tree_c) = conn.query_tree(parent) else { return };
        let Ok(tree) = tree_c.reply() else { return };
        for win in tree.children {
            let Ok(attrs_c) = conn.get_window_attributes(win) else { continue };
            let Ok(attrs) = attrs_c.reply() else { continue };
            if attrs.map_state != MapState::VIEWABLE {
                continue;
            }
            let Ok(geom_c) = conn.get_geometry(win) else { continue };
            let Ok(geom) = geom_c.reply() else { continue };
            if geom.width >= 80 && geom.height >= 40 {
                let mut title = String::new();
                if let (Some(natom), Some(uatom)) = (net_wm_name, utf8_string) {
                    if let Ok(c) = conn.get_property(false, win, natom, uatom, 0, 256) {
                        if let Ok(r) = c.reply() {
                            if !r.value.is_empty() {
                                title = String::from_utf8_lossy(&r.value).trim().to_string();
                            }
                        }
                    }
                }
                if title.is_empty() {
                    title = conn
                        .get_property(false, win, AtomEnum::WM_NAME, AtomEnum::STRING, 0, 256)
                        .ok()
                        .and_then(|c| c.reply().ok())
                        .map(|r| String::from_utf8_lossy(&r.value).trim().to_string())
                        .unwrap_or_default();
                }
                let wm_class = conn
                    .get_property(false, win, AtomEnum::WM_CLASS, AtomEnum::STRING, 0, 256)
                    .ok()
                    .and_then(|c| c.reply().ok())
                    .map(|r| {
                        String::from_utf8_lossy(&r.value)
                            .replace('\0', " ")
                            .trim()
                            .to_string()
                    })
                    .unwrap_or_default();

                let is_desktop_chrome = wm_class.to_lowercase().contains("openbox")
                    || wm_class.to_lowercase().contains("xfce4-panel")
                    || wm_class.to_lowercase().contains("selkies")
                    || wm_class.to_lowercase().contains("wechatappex")
                    || title.eq_ignore_ascii_case("desktop");

                if (!title.is_empty() || !wm_class.is_empty()) && !is_desktop_chrome {
                    let (abs_x, abs_y) = conn
                        .translate_coordinates(win, root, 0, 0)
                        .ok()
                        .and_then(|c| c.reply().ok())
                        .map(|r| (r.dst_x as i32, r.dst_y as i32))
                        .unwrap_or((geom.x as i32, geom.y as i32));
                    let privacy_masked = privacy_mask_enabled
                        && window_matches_privacy_list(&title, &wm_class, privacy_masked_apps);
                    out.push(DesktopWindow {
                        win_id: win,
                        title,
                        wm_class,
                        x: abs_x,
                        y: abs_y,
                        width: geom.width as u32,
                        height: geom.height as u32,
                        active: win == active_win_id,
                        privacy_masked,
                    });
                }
            }
            walk(
                conn,
                root,
                win,
                depth + 1,
                active_win_id,
                net_wm_name,
                utf8_string,
                privacy_masked_apps,
                privacy_mask_enabled,
                out,
            );
        }
    }

    let mut windows = Vec::new();
    walk(
        &conn,
        root,
        root,
        0,
        active_win_id,
        net_wm_name,
        utf8_string,
        privacy_masked_apps,
        privacy_mask_enabled,
        &mut windows,
    );
    Ok(windows)
}

#[cfg(not(target_os = "linux"))]
pub fn list_windows(
    _privacy_masked_apps: &[String],
    _privacy_mask_enabled: bool,
) -> Result<Vec<DesktopWindow>> {
    Ok(Vec::new())
}

#[cfg(target_os = "linux")]
pub fn capture_screen_or_window(
    target_window: Option<&str>,
    privacy_masked_apps: &[String],
    privacy_mask_enabled: bool,
) -> Result<CaptureResult> {
    use image::RgbaImage;
    use x11rb::connection::Connection;
    use x11rb::protocol::xproto::{ConnectionExt, ImageFormat};

    let screen = query_screen_size()?;
    let windows = list_windows(privacy_masked_apps, privacy_mask_enabled)?;
    let active_window = windows
        .iter()
        .find(|w| w.active)
        .map(|w| w.title.clone())
        .unwrap_or_default();

    let (conn, screen_num) = x11rb::connect(None).context("连接 X11 失败")?;
    let root = conn.setup().roots[screen_num].root;

    let (drawable, offset_x, offset_y, cap_w, cap_h) = if let Some(target) =
        target_window.map(str::trim).filter(|s| !s.is_empty())
    {
        let found = find_matching_window(&windows, target)
            .ok_or_else(|| anyhow::anyhow!("未找到匹配 `{target}` 的可见窗口"))?;
        if found.privacy_masked {
            bail!(
                "PRIVACY_BLOCKED: 目标窗口「{}」处于隐私保护模式，禁止截取",
                found.title
            );
        }
        (
            found.win_id,
            found.x,
            found.y,
            found.width.max(1),
            found.height.max(1),
        )
    } else {
        (root, 0, 0, screen.width.max(1), screen.height.max(1))
    };

    let reply = conn
        .get_image(
            ImageFormat::Z_PIXMAP,
            drawable,
            0,
            0,
            cap_w as u16,
            cap_h as u16,
            u32::MAX,
        )?
        .reply()?;

    let mut rgba = RgbaImage::new(cap_w, cap_h);
    let data = &reply.data;
    for (i, pixel) in rgba.pixels_mut().enumerate() {
        let off = i * 4;
        if off + 3 < data.len() {
            *pixel = Rgba([data[off + 2], data[off + 1], data[off], 255]);
        }
    }
    let mut img = DynamicImage::ImageRgba8(rgba);
    let masked_windows = if privacy_mask_enabled {
        apply_privacy_masks(&mut img, offset_x, offset_y, &windows)
    } else {
        Vec::new()
    };

    let viewport = LastViewport {
        offset_x,
        offset_y,
        real_width: cap_w,
        real_height: cap_h,
        image_width: cap_w,
        image_height: cap_h,
    };

    Ok(CaptureResult {
        image: img,
        viewport,
        screen,
        windows,
        masked_windows,
        active_window,
    })
}

#[cfg(not(target_os = "linux"))]
pub fn capture_screen_or_window(
    _target_window: Option<&str>,
    _privacy_masked_apps: &[String],
    _privacy_mask_enabled: bool,
) -> Result<CaptureResult> {
    bail!("X11 桌面截屏仅在 Linux 容器环境内可用")
}

pub fn find_matching_window<'a>(
    windows: &'a [DesktopWindow],
    target: &str,
) -> Option<&'a DesktopWindow> {
    let t = target.trim();
    if let Ok(id) = t.parse::<u32>() {
        if let Some(w) = windows.iter().find(|w| w.win_id == id) {
            return Some(w);
        }
    }
    let tl = t.to_lowercase();
    windows
        .iter()
        .rev()
        .find(|w| w.title.to_lowercase().contains(&tl) || w.wm_class.to_lowercase().contains(&tl))
}

#[cfg(target_os = "linux")]
pub async fn mouse_click(abs_x: i32, abs_y: i32, button: &str, clicks: u32) -> Result<()> {
    use std::process::Stdio;
    use tokio::process::Command;
    let btn = match button.trim().to_lowercase().as_str() {
        "" | "left" => "1",
        "middle" => "2",
        "right" => "3",
        other => bail!("不支持的鼠标按键 `{other}`（支持 left / right / middle）"),
    };
    let repeat = clicks.clamp(1, 3).to_string();
    let status = Command::new("xdotool")
        .args([
            "mousemove",
            "--sync",
            &abs_x.to_string(),
            &abs_y.to_string(),
            "click",
            "--repeat",
            &repeat,
            "--delay",
            "80",
            btn,
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .await?;
    if !status.success() {
        bail!("xdotool 鼠标点击执行失败");
    }
    Ok(())
}

#[cfg(not(target_os = "linux"))]
pub async fn mouse_click(_abs_x: i32, _abs_y: i32, _button: &str, _clicks: u32) -> Result<()> {
    bail!("鼠标点击仅在 Linux 容器环境内可用")
}

#[cfg(target_os = "linux")]
pub async fn mouse_move(abs_x: i32, abs_y: i32) -> Result<()> {
    use std::process::Stdio;
    use tokio::process::Command;
    let status = Command::new("xdotool")
        .args(["mousemove", "--sync", &abs_x.to_string(), &abs_y.to_string()])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .await?;
    if !status.success() {
        bail!("xdotool 鼠标移动执行失败");
    }
    Ok(())
}

#[cfg(not(target_os = "linux"))]
pub async fn mouse_move(_abs_x: i32, _abs_y: i32) -> Result<()> {
    bail!("鼠标移动仅在 Linux 容器环境内可用")
}

#[cfg(target_os = "linux")]
pub async fn mouse_drag(
    from_x: i32,
    from_y: i32,
    to_x: i32,
    to_y: i32,
    duration_ms: u64,
) -> Result<()> {
    use std::process::Stdio;
    use tokio::process::Command;
    let steps = 12i32;
    let step_delay = (duration_ms.clamp(80, 3000) / steps as u64).max(10);

    let _ = Command::new("xdotool")
        .args([
            "mousemove",
            "--sync",
            &from_x.to_string(),
            &from_y.to_string(),
            "mousedown",
            "1",
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .await;

    for i in 1..=steps {
        let nx = from_x + ((to_x - from_x) * i) / steps;
        let ny = from_y + ((to_y - from_y) * i) / steps;
        let _ = Command::new("xdotool")
            .args(["mousemove", "--sync", &nx.to_string(), &ny.to_string()])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .await;
        tokio::time::sleep(std::time::Duration::from_millis(step_delay)).await;
    }

    let _ = Command::new("xdotool")
        .args(["mouseup", "1"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .await;
    Ok(())
}

#[cfg(not(target_os = "linux"))]
pub async fn mouse_drag(
    _from_x: i32,
    _from_y: i32,
    _to_x: i32,
    _to_y: i32,
    _duration_ms: u64,
) -> Result<()> {
    bail!("鼠标拖拽仅在 Linux 容器环境内可用")
}

#[cfg(target_os = "linux")]
pub async fn mouse_scroll(abs_x: i32, abs_y: i32, direction: &str, steps: u32) -> Result<()> {
    use std::process::Stdio;
    use tokio::process::Command;
    let btn = match direction.trim().to_lowercase().as_str() {
        "up" => "4",
        "down" => "5",
        "left" => "6",
        "right" => "7",
        other => bail!("不支持的滚动方向 `{other}`（支持 up / down / left / right）"),
    };
    let repeat = steps.clamp(1, 20).to_string();
    let status = Command::new("xdotool")
        .args([
            "mousemove",
            "--sync",
            &abs_x.to_string(),
            &abs_y.to_string(),
            "click",
            "--repeat",
            &repeat,
            "--delay",
            "45",
            btn,
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .await?;
    if !status.success() {
        bail!("xdotool 鼠标滚轮执行失败");
    }
    Ok(())
}

#[cfg(not(target_os = "linux"))]
pub async fn mouse_scroll(_abs_x: i32, _abs_y: i32, _direction: &str, _steps: u32) -> Result<()> {
    bail!("鼠标滚轮仅在 Linux 容器环境内可用")
}

#[cfg(target_os = "linux")]
async fn raw_clipboard_read() -> Option<String> {
    use tokio::process::Command;
    let out = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        Command::new("xclip")
            .args(["-o", "-selection", "clipboard"])
            .output(),
    )
    .await
    .ok()?
    .ok()?;
    if out.status.success() {
        Some(String::from_utf8_lossy(&out.stdout).to_string())
    } else {
        None
    }
}

#[cfg(target_os = "linux")]
async fn raw_clipboard_write(text: &str) -> Result<()> {
    use std::process::Stdio;
    use tokio::io::AsyncWriteExt;
    use tokio::process::Command;
    let mut child = Command::new("xclip")
        .args(["-selection", "clipboard"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(text.as_bytes()).await?;
    }
    let _ = tokio::time::timeout(std::time::Duration::from_secs(2), child.wait()).await;
    Ok(())
}

#[cfg(target_os = "linux")]
pub async fn clipboard_get() -> Result<(String, bool)> {
    let raw = raw_clipboard_read().await.unwrap_or_default();
    Ok(redact_sensitive_clipboard(&raw))
}

#[cfg(not(target_os = "linux"))]
pub async fn clipboard_get() -> Result<(String, bool)> {
    bail!("剪贴板读取仅在 Linux 容器环境内可用")
}

#[cfg(target_os = "linux")]
pub async fn clipboard_set(text: &str) -> Result<()> {
    raw_clipboard_write(text).await
}

#[cfg(not(target_os = "linux"))]
pub async fn clipboard_set(_text: &str) -> Result<()> {
    bail!("剪贴板写入仅在 Linux 容器环境内可用")
}

/// UTF-8 / Chinese-safe typing: backs up clipboard -> writes via `xclip` -> pastes via `ctrl+v`
/// (with `ctrl+shift+v` fallback awareness not needed for GUI apps, or `xdotool type` for short pure ASCII)
/// -> restores previous clipboard cleanly.
#[cfg(target_os = "linux")]
pub async fn keyboard_type(text: &str, clear_first: bool, submit: bool) -> Result<()> {
    use std::process::Stdio;
    use tokio::process::Command;
    if text.chars().count() > 4000 {
        bail!("单次输入文本超过 4000 字上限");
    }
    if clear_first {
        let _ = Command::new("xdotool")
            .args(["key", "--clearmodifiers", "ctrl+a", "BackSpace"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .await;
        tokio::time::sleep(std::time::Duration::from_millis(60)).await;
    }

    if !text.is_empty() {
        let is_simple_ascii = text.is_ascii()
            && text.len() <= 80
            && !text.contains('\n')
            && !text.contains('\r');
        if is_simple_ascii {
            let _ = Command::new("xdotool")
                .args(["type", "--clearmodifiers", "--delay", "18", "--", text])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .await;
        } else {
            let prev = raw_clipboard_read().await;
            raw_clipboard_write(text).await?;
            tokio::time::sleep(std::time::Duration::from_millis(40)).await;
            let _ = Command::new("xdotool")
                .args(["key", "--clearmodifiers", "ctrl+v"])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .await;
            tokio::time::sleep(std::time::Duration::from_millis(90)).await;
            if let Some(old) = prev {
                let _ = raw_clipboard_write(&old).await;
            }
        }
    }

    if submit {
        tokio::time::sleep(std::time::Duration::from_millis(60)).await;
        let _ = Command::new("xdotool")
            .args(["key", "--clearmodifiers", "Return"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .await;
    }
    Ok(())
}

#[cfg(not(target_os = "linux"))]
pub async fn keyboard_type(_text: &str, _clear_first: bool, _submit: bool) -> Result<()> {
    bail!("键盘输入仅在 Linux 容器环境内可用")
}

pub fn is_blocked_key_combo(keys: &str) -> bool {
    let low = keys.trim().to_lowercase().replace(' ', "");
    matches!(
        low.as_str(),
        "ctrl+alt+backspace"
            | "control+alt+backspace"
            | "ctrl+alt+delete"
            | "control+alt+delete"
            | "ctrl+alt+f1"
            | "ctrl+alt+f2"
            | "super+l"
    )
}

#[cfg(target_os = "linux")]
pub async fn keyboard_press(keys: &str, repeat: u32) -> Result<()> {
    use std::process::Stdio;
    use tokio::process::Command;
    let k = keys.trim();
    if k.is_empty() {
        bail!("keys 不能为空");
    }
    if is_blocked_key_combo(k) {
        bail!("安全拦截：组合键 `{k}` 属于系统级危险热键，已拒绝执行");
    }
    let rep = repeat.clamp(1, 10).to_string();
    let status = Command::new("xdotool")
        .args(["key", "--clearmodifiers", "--repeat", &rep, "--delay", "60", k])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .await?;
    if !status.success() {
        bail!("xdotool 按键 `{k}` 执行失败");
    }
    Ok(())
}

#[cfg(not(target_os = "linux"))]
pub async fn keyboard_press(_keys: &str, _repeat: u32) -> Result<()> {
    bail!("按键操作仅在 Linux 容器环境内可用")
}

/// Releases any held modifier keys immediately on Emergency Stop (Freefall kill-switch pattern).
#[cfg(target_os = "linux")]
pub async fn release_all_modifiers() {
    use std::process::Stdio;
    use tokio::process::Command;
    let _ = Command::new("xdotool")
        .args([
            "keyup",
            "Control_L",
            "Control_R",
            "Shift_L",
            "Shift_R",
            "Alt_L",
            "Alt_R",
            "Super_L",
            "Super_R",
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .await;
}

#[cfg(not(target_os = "linux"))]
pub async fn release_all_modifiers() {}

#[cfg(target_os = "linux")]
pub async fn window_manage(
    target: &str,
    action: &str,
    geom: Option<(i32, i32, u32, u32)>,
    privacy_masked_apps: &[String],
    privacy_mask_enabled: bool,
) -> Result<DesktopWindow> {
    use std::process::Stdio;
    use tokio::process::Command;

    let windows = list_windows(privacy_masked_apps, privacy_mask_enabled)?;
    let found = find_matching_window(&windows, target)
        .ok_or_else(|| anyhow::anyhow!("未找到匹配 `{target}` 的可见窗口"))?
        .clone();
    if found.privacy_masked {
        bail!(
            "PRIVACY_BLOCKED: 窗口「{}」处于隐私保护模式，禁止操控",
            found.title
        );
    }
    let wid = found.win_id.to_string();
    match action.trim().to_lowercase().as_str() {
        "focus" => {
            let _ = Command::new("xdotool")
                .args(["windowactivate", "--sync", &wid])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .await;
        }
        "minimize" => {
            let _ = Command::new("xdotool")
                .args(["windowminimize", &wid])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .await;
        }
        "maximize" => {
            let sc = query_screen_size()?;
            let mw = sc.width.saturating_sub(12).max(400);
            let mh = sc.height.saturating_sub(48).max(300);
            let _ = Command::new("xdotool")
                .args([
                    "windowactivate",
                    "--sync",
                    &wid,
                    "windowmove",
                    "--sync",
                    &wid,
                    "6",
                    "8",
                    "windowsize",
                    "--sync",
                    &wid,
                    &mw.to_string(),
                    &mh.to_string(),
                ])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .await;
        }
        "move_resize" => {
            let (x, y, w, h) =
                geom.ok_or_else(|| anyhow::anyhow!("move_resize 需要提供 x, y, w, h 参数"))?;
            let _ = Command::new("xdotool")
                .args([
                    "windowactivate",
                    "--sync",
                    &wid,
                    "windowmove",
                    "--sync",
                    &wid,
                    &x.to_string(),
                    &y.to_string(),
                    "windowsize",
                    "--sync",
                    &wid,
                    &w.max(200).to_string(),
                    &h.max(160).to_string(),
                ])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .await;
        }
        "close" => {
            let _ = Command::new("xdotool")
                .args(["windowclose", &wid])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .await;
        }
        other => bail!("不支持的窗口动作 `{other}`（支持 focus / maximize / minimize / move_resize / close）"),
    }
    Ok(found)
}

#[cfg(not(target_os = "linux"))]
pub async fn window_manage(
    _target: &str,
    _action: &str,
    _geom: Option<(i32, i32, u32, u32)>,
    _privacy_masked_apps: &[String],
    _privacy_mask_enabled: bool,
) -> Result<DesktopWindow> {
    bail!("窗口操控仅在 Linux 容器环境内可用")
}

/// Strictly allowlisted desktop application launcher inside the container.
#[cfg(target_os = "linux")]
pub async fn app_launch(app: &str, url_or_path: Option<&str>) -> Result<String> {
    use std::process::Stdio;
    use tokio::process::Command;

    let arg = url_or_path.map(str::trim).filter(|s| !s.is_empty());
    let (program, args): (&str, Vec<String>) = match app.trim().to_lowercase().as_str() {
        "chromium" | "browser" => {
            let mut a = vec![
                "--no-sandbox".into(),
                "--disable-gpu".into(),
                "--disable-dev-shm-usage".into(),
            ];
            if let Some(u) = arg {
                if !u.starts_with("http://") && !u.starts_with("https://") && !u.starts_with("about:") {
                    bail!("安全拦截：chromium 仅允许打开 http:// 或 https:// 网址");
                }
                a.push(u.to_string());
            }
            ("chromium", a)
        }
        "terminal" => {
            let mut a = Vec::new();
            if let Some(dir) = arg {
                a.push("--working-directory".into());
                a.push(dir.to_string());
            }
            ("xfce4-terminal", a)
        }
        "files" | "caja" => {
            let mut a = Vec::new();
            if let Some(dir) = arg {
                a.push(dir.to_string());
            }
            ("caja", a)
        }
        "wechat" => ("/usr/bin/wechat", Vec::new()),
        other => bail!("安全拦截：应用 `{other}` 不在允许白名单中（仅支持 chromium / terminal / files / wechat）"),
    };

    let mut cmd = Command::new(program);
    cmd.args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // Clear sensitive credentials for launched user apps
    cmd.env_remove("OPENAI_API_KEY")
        .env_remove("ANTHROPIC_API_KEY")
        .env_remove("GEMINI_API_KEY")
        .env_remove("DEEPSEEK_API_KEY");
    let _child = cmd
        .spawn()
        .with_context(|| format!("启动应用 `{program}` 失败"))?;
    tokio::time::sleep(std::time::Duration::from_millis(450)).await;
    Ok(format!("已启动应用 `{program}`"))
}

#[cfg(not(target_os = "linux"))]
pub async fn app_launch(_app: &str, _url_or_path: Option<&str>) -> Result<String> {
    bail!("应用启动仅在 Linux 容器环境内可用")
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{Rgb, RgbImage};

    #[test]
    fn privacy_mask_paints_blacklisted_window_and_blocks_clicks_inside_it() {
        let mut img = DynamicImage::ImageRgb8(RgbImage::from_pixel(800, 600, Rgb([240, 240, 240])));
        let windows = vec![
            DesktopWindow {
                win_id: 1,
                title: "微信".into(),
                wm_class: "wechat wechat".into(),
                x: 50,
                y: 40,
                width: 300,
                height: 400,
                active: false,
                privacy_masked: true,
            },
            DesktopWindow {
                win_id: 2,
                title: "Chromium".into(),
                wm_class: "chromium".into(),
                x: 250,
                y: 100,
                width: 400,
                height: 300,
                active: true,
                privacy_masked: false,
            },
        ];

        // Visual mask covers WeChat rect
        let masked = apply_privacy_masks(&mut img, 0, 0, &windows);
        assert_eq!(masked, vec!["微信".to_string()]);
        let px_inside = img.to_rgb8().get_pixel(100, 100).0;
        assert!(px_inside[0] < 60 && px_inside[1] < 60);
        let px_outside = img.to_rgb8().get_pixel(700, 500).0;
        assert_eq!(px_outside, [240, 240, 240]);

        // Clicking exposed WeChat region (100, 100) is BLOCKED
        assert!(check_point_privacy_blocked(100, 100, &windows).is_err());
        // Clicking overlapping Chromium window on top of WeChat (300, 200) is ALLOWED
        assert!(check_point_privacy_blocked(300, 200, &windows).is_ok());
        // Clicking desktop outside WeChat (700, 500) is ALLOWED
        assert!(check_point_privacy_blocked(700, 500, &windows).is_ok());
    }

    #[test]
    fn redacts_clipboard_secrets_and_blocks_dangerous_hotkeys() {
        let (_, redacted) = redact_sensitive_clipboard("Bearer mochi_mcp_abc123456");
        assert!(redacted);
        let (safe, redacted2) = redact_sensitive_clipboard("你好世界 hello");
        assert!(!redacted2);
        assert_eq!(safe, "你好世界 hello");

        assert!(is_blocked_key_combo("ctrl+alt+BackSpace"));
        assert!(!is_blocked_key_combo("ctrl+l"));
    }

    #[test]
    fn encodes_scaled_screenshot_within_max_edge() {
        let img = DynamicImage::ImageRgb8(RgbImage::from_pixel(1920, 1080, Rgb([30, 40, 50])));
        let (bytes, mime, iw, ih) = encode_screenshot(&img, 1280, "jpeg").unwrap();
        assert_eq!(mime, "image/jpeg");
        assert_eq!((iw, ih), (1280, 720));
        assert!(!bytes.is_empty());
    }
}
