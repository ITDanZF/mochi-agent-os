//! Pure Rust X11 window detection (Openbox recursive tree walk), zero-disturbance capture,
//! sidebar click/search navigation, scroll catchup, and focused input-box clipboard paste.

use anyhow::{bail, Result};
use image::{DynamicImage, RgbaImage};
use std::path::Path;
use std::process::Stdio;

#[derive(Debug, Clone, Copy)]
pub struct WindowRect {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

#[cfg(target_os = "linux")]
pub fn find_wechat_window() -> Result<Option<(u32, WindowRect)>> {
    use std::collections::VecDeque;
    use x11rb::connection::Connection;
    use x11rb::protocol::xproto::{AtomEnum, ConnectionExt, MapState};

    let (conn, screen_num) = x11rb::connect(None)?;
    let root = conn.setup().roots[screen_num].root;

    let mut queue: VecDeque<(u32, u8)> = VecDeque::new();
    queue.push_back((root, 0));

    let mut best: Option<(u32, WindowRect, u64)> = None;
    while let Some((parent, depth)) = queue.pop_front() {
        if depth >= 4 {
            continue;
        }
        let Ok(tree_cookie) = conn.query_tree(parent) else { continue };
        let Ok(tree) = tree_cookie.reply() else { continue };
        for win in tree.children {
            queue.push_back((win, depth + 1));

            let Ok(geom_cookie) = conn.get_geometry(win) else { continue };
            let Ok(geom) = geom_cookie.reply() else { continue };
            if geom.width < 200 || geom.height < 200 {
                continue;
            }
            let Ok(attrs_cookie) = conn.get_window_attributes(win) else { continue };
            let Ok(attrs) = attrs_cookie.reply() else { continue };
            if attrs.map_state != MapState::VIEWABLE {
                continue;
            }

            let name = conn
                .get_property(false, win, AtomEnum::WM_NAME, AtomEnum::STRING, 0, 256)
                .ok()
                .and_then(|c| c.reply().ok())
                .map(|r| String::from_utf8_lossy(&r.value).to_string())
                .unwrap_or_default();
            let class = conn
                .get_property(false, win, AtomEnum::WM_CLASS, AtomEnum::STRING, 0, 256)
                .ok()
                .and_then(|c| c.reply().ok())
                .map(|r| String::from_utf8_lossy(&r.value).to_lowercase())
                .unwrap_or_default();

            let is_wechat = class.contains("wechat")
                || class.contains("weixin")
                || name.contains("WeChat")
                || name.contains("微信");
            let is_helper = class.contains("wechatappex")
                || class.contains("selkies")
                || class.contains("imageview")
                || name.contains("图片查看")
                || name.contains("ImageViewer")
                || name.contains("图片和视频");
            if is_wechat && !is_helper && geom.width >= 300 && geom.height >= 240 {
                let (abs_x, abs_y) = conn
                    .translate_coordinates(win, root, 0, 0)
                    .ok()
                    .and_then(|c| c.reply().ok())
                    .map(|r| (r.dst_x as i32, r.dst_y as i32))
                    .unwrap_or((geom.x as i32, geom.y as i32));
                let area = (geom.width as u64) * (geom.height as u64);
                if best.map_or(true, |(_, _, a)| area > a) {
                    best = Some((
                        win,
                        WindowRect {
                            x: abs_x,
                            y: abs_y,
                            width: geom.width as u32,
                            height: geom.height as u32,
                        },
                        area,
                    ));
                }
            }
        }
    }
    Ok(best.map(|(w, r, _)| (w, r)))
}

#[cfg(not(target_os = "linux"))]
pub fn find_wechat_window() -> Result<Option<(u32, WindowRect)>> {
    Ok(None)
}

#[cfg(target_os = "linux")]
pub fn capture_window_bg(win: u32, rect: WindowRect) -> Result<DynamicImage> {
    use x11rb::protocol::xproto::{ConnectionExt, ImageFormat};

    let capture_once = |target_win: u32, target_rect: WindowRect| -> Result<DynamicImage> {
        let (conn, _) = x11rb::connect(None)?;
        let reply = conn
            .get_image(
                ImageFormat::Z_PIXMAP,
                target_win,
                0,
                0,
                target_rect.width as u16,
                target_rect.height as u16,
                u32::MAX,
            )?
            .reply()?;

        let mut rgba = RgbaImage::new(target_rect.width, target_rect.height);
        let data = &reply.data;
        for (i, pixel) in rgba.pixels_mut().enumerate() {
            let off = i * 4;
            if off + 3 < data.len() {
                *pixel = image::Rgba([data[off + 2], data[off + 1], data[off], 255]);
            }
        }
        Ok(DynamicImage::ImageRgba8(rgba))
    };

    match capture_once(win, rect) {
        Ok(img) => Ok(img),
        Err(first_err) => {
            std::thread::sleep(std::time::Duration::from_millis(120));
            if let Ok(Some((fresh_win, fresh_rect))) = find_wechat_window() {
                if let Ok(img) = capture_once(fresh_win, fresh_rect) {
                    return Ok(img);
                }
            }
            Err(first_err)
        }
    }
}

#[cfg(not(target_os = "linux"))]
pub fn capture_window_bg(_win: u32, _rect: WindowRect) -> Result<DynamicImage> {
    bail!("x11 capture is only available inside the Linux sandbox container")
}

#[cfg(target_os = "linux")]
async fn set_clipboard_text(text: &str) -> Result<()> {
    use tokio::io::AsyncWriteExt;
    use tokio::process::Command;

    let mut clip = Command::new("xclip")
        .args(["-selection", "clipboard"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    if let Some(mut stdin) = clip.stdin.take() {
        stdin.write_all(text.as_bytes()).await?;
    }
    let _ = tokio::time::timeout(std::time::Duration::from_secs(2), clip.wait()).await;
    Ok(())
}

#[cfg(target_os = "linux")]
pub async fn click_window_rel(win: u32, rect: WindowRect, rel_x: i32, rel_y: i32) -> Result<()> {
    use tokio::process::Command;
    let abs_x = rect.x + rel_x.clamp(4, rect.width as i32 - 4);
    let abs_y = rect.y + rel_y.clamp(4, rect.height as i32 - 4);
    let _ = Command::new("xdotool")
        .args([
            "windowactivate",
            "--sync",
            &win.to_string(),
            "mousemove",
            "--sync",
            &abs_x.to_string(),
            &abs_y.to_string(),
            "click",
            "1",
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .await;
    tokio::time::sleep(std::time::Duration::from_millis(240)).await;
    Ok(())
}

#[cfg(not(target_os = "linux"))]
pub async fn click_window_rel(_win: u32, _rect: WindowRect, _rel_x: i32, _rel_y: i32) -> Result<()> {
    bail!("x11 click is only available inside the Linux sandbox container")
}

/// Switches WeChat active conversation via Ctrl+F global search.
/// Caller MUST still verify the opened chat header via OCR before sending anything.
#[cfg(target_os = "linux")]
pub async fn search_and_open_chat(win: u32, rect: WindowRect, target: &str) -> Result<()> {
    use tokio::process::Command;

    let _ = Command::new("xdotool")
        .args(["windowactivate", "--sync", &win.to_string()])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .await;
    tokio::time::sleep(std::time::Duration::from_millis(120)).await;

    let _ = Command::new("xdotool")
        .args(["key", "--clearmodifiers", "ctrl+f"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .await;
    tokio::time::sleep(std::time::Duration::from_millis(180)).await;

    let _ = Command::new("xdotool")
        .args(["key", "--clearmodifiers", "ctrl+a", "BackSpace"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .await;

    set_clipboard_text(target).await?;
    let _ = Command::new("xdotool")
        .args(["key", "--clearmodifiers", "ctrl+v"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .await;
    tokio::time::sleep(std::time::Duration::from_millis(420)).await;

    let _ = Command::new("xdotool")
        .args(["key", "--clearmodifiers", "Return"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .await;
    tokio::time::sleep(std::time::Duration::from_millis(320)).await;

    // Click message pane area to dismiss any search overlay cleanly
    let _ = rect;
    Ok(())
}

#[cfg(not(target_os = "linux"))]
pub async fn search_and_open_chat(_win: u32, _rect: WindowRect, _target: &str) -> Result<()> {
    bail!("x11 search navigation is only available inside the Linux sandbox container")
}

#[cfg(target_os = "linux")]
async fn focus_wechat_input_box(win: u32, rect: WindowRect) {
    use tokio::process::Command;
    let input_x = rect.x + (rect.width as f32 * 0.65) as i32;
    let input_y = rect.y + (rect.height as i32 - 75).max(80);
    let _ = Command::new("xdotool")
        .args([
            "windowactivate",
            "--sync",
            &win.to_string(),
            "mousemove",
            "--sync",
            &input_x.to_string(),
            &input_y.to_string(),
            "click",
            "1",
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .await;
    tokio::time::sleep(std::time::Duration::from_millis(120)).await;
}

/// Non-blocking clipboard paste (avoids xclip pipe-inheritance hang by using Stdio::null()).
#[cfg(target_os = "linux")]
pub async fn paste_text_and_send(win: u32, rect: WindowRect, text: &str) -> Result<()> {
    use tokio::process::Command;

    focus_wechat_input_box(win, rect).await;
    set_clipboard_text(text).await?;

    let _ = Command::new("xdotool")
        .args(["key", "--clearmodifiers", "ctrl+v"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .await;
    tokio::time::sleep(std::time::Duration::from_millis(150)).await;
    let _ = Command::new("xdotool")
        .args(["key", "--clearmodifiers", "Return"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .await;
    Ok(())
}

#[cfg(not(target_os = "linux"))]
pub async fn paste_text_and_send(_win: u32, _rect: WindowRect, _text: &str) -> Result<()> {
    bail!("x11 paste is only available inside the Linux sandbox container")
}

#[cfg(target_os = "linux")]
pub async fn paste_image_and_send(win: u32, rect: WindowRect, path: &Path) -> Result<()> {
    use std::io::Cursor;
    use tokio::io::AsyncWriteExt;
    use tokio::process::Command;

    // Guarantee genuine PNG bytes for `xclip -t image/png` regardless of source file extension,
    // preventing Linux WeChat 4.1 from rejecting mismatched JPEG-as-PNG clipboard payloads with red `!`.
    let raw_bytes = std::fs::read(path)?;
    let is_png = raw_bytes.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]);
    let png_bytes = if is_png {
        raw_bytes
    } else {
        let img = image::load_from_memory(&raw_bytes)?;
        let mut buf = Vec::new();
        img.to_rgb8()
            .write_to(&mut Cursor::new(&mut buf), image::ImageFormat::Png)?;
        buf
    };

    focus_wechat_input_box(win, rect).await;

    let mut clip = Command::new("xclip")
        .args(["-selection", "clipboard", "-t", "image/png", "-i"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    if let Some(mut stdin) = clip.stdin.take() {
        stdin.write_all(&png_bytes).await?;
    }
    let _ = tokio::time::timeout(std::time::Duration::from_secs(2), clip.wait()).await;
    tokio::time::sleep(std::time::Duration::from_millis(180)).await;
    let _ = Command::new("xdotool")
        .args(["key", "--clearmodifiers", "ctrl+v"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .await;
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    let _ = Command::new("xdotool")
        .args(["key", "--clearmodifiers", "Return"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .await;
    tokio::time::sleep(std::time::Duration::from_millis(350)).await;
    Ok(())
}

#[cfg(not(target_os = "linux"))]
pub async fn paste_image_and_send(_win: u32, _rect: WindowRect, _path: &Path) -> Result<()> {
    bail!("x11 image paste is only available inside the Linux sandbox container")
}

/// Trims WeChat Image Viewer window chrome (top titlebar + bottom toolbar) and uniform dark
/// pillarbox/letterbox borders so the vision model receives crisp, high-resolution image pixels.
pub fn trim_viewer_chrome(img: &DynamicImage) -> DynamicImage {
    use image::GenericImageView;
    let (w, h) = img.dimensions();
    if w < 180 || h < 220 {
        return img.clone();
    }
    let top_bar = 44u32.min(h / 6);
    let bot_bar = 54u32.min(h / 5);
    let inner_h = h.saturating_sub(top_bar + bot_bar).max(100);
    let cropped = img.crop_imm(0, top_bar, w, inner_h);
    let rgb = cropped.to_rgb8();
    let (cw, ch) = rgb.dimensions();

    let is_dark_bg = |x: u32, y: u32| -> bool {
        let p = rgb.get_pixel(x, y);
        let max_c = p[0].max(p[1]).max(p[2]);
        let min_c = p[0].min(p[1]).min(p[2]);
        max_c <= 48 && (max_c - min_c) <= 10
    };

    let col_is_bg = |x: u32| -> bool {
        let mut bg = 0u32;
        let mut tot = 0u32;
        for y in (0..ch).step_by(4) {
            tot += 1;
            if is_dark_bg(x, y) {
                bg += 1;
            }
        }
        tot > 0 && bg * 100 >= tot * 96
    };

    let row_is_bg = |y: u32| -> bool {
        let mut bg = 0u32;
        let mut tot = 0u32;
        for x in (0..cw).step_by(4) {
            tot += 1;
            if is_dark_bg(x, y) {
                bg += 1;
            }
        }
        tot > 0 && bg * 100 >= tot * 96
    };

    let mut left = 0u32;
    while left + 120 < cw && col_is_bg(left) {
        left += 2;
    }
    let mut right = cw;
    while right > left + 120 && col_is_bg(right - 1) {
        right -= 2;
    }
    let mut top = 0u32;
    while top + 120 < ch && row_is_bg(top) {
        top += 2;
    }
    let mut bottom = ch;
    while bottom > top + 120 && row_is_bg(bottom - 1) {
        bottom -= 2;
    }

    let fw = right.saturating_sub(left).max(120).min(cw);
    let fh = bottom.saturating_sub(top).max(120).min(ch);
    cropped.crop_imm(left, top, fw, fh)
}

#[cfg(target_os = "linux")]
pub fn find_wechat_viewer_window(main_win: u32) -> Result<Option<(u32, WindowRect)>> {
    use std::collections::VecDeque;
    use x11rb::connection::Connection;
    use x11rb::protocol::xproto::{AtomEnum, ConnectionExt, MapState};

    let (conn, screen_num) = x11rb::connect(None)?;
    let root = conn.setup().roots[screen_num].root;

    let mut queue: VecDeque<(u32, u8)> = VecDeque::new();
    queue.push_back((root, 0));

    let mut best: Option<(u32, WindowRect, u64)> = None;
    while let Some((parent, depth)) = queue.pop_front() {
        if depth >= 4 {
            continue;
        }
        let Ok(tree_cookie) = conn.query_tree(parent) else { continue };
        let Ok(tree) = tree_cookie.reply() else { continue };
        for win in tree.children {
            queue.push_back((win, depth + 1));
            if win == main_win {
                continue;
            }
            let Ok(geom_cookie) = conn.get_geometry(win) else { continue };
            let Ok(geom) = geom_cookie.reply() else { continue };
            if geom.width < 260 || geom.height < 260 {
                continue;
            }
            let Ok(attrs_cookie) = conn.get_window_attributes(win) else { continue };
            let Ok(attrs) = attrs_cookie.reply() else { continue };
            if attrs.map_state != MapState::VIEWABLE {
                continue;
            }
            let name = conn
                .get_property(false, win, AtomEnum::WM_NAME, AtomEnum::STRING, 0, 256)
                .ok()
                .and_then(|c| c.reply().ok())
                .map(|r| String::from_utf8_lossy(&r.value).to_string())
                .unwrap_or_default();
            let class = conn
                .get_property(false, win, AtomEnum::WM_CLASS, AtomEnum::STRING, 0, 256)
                .ok()
                .and_then(|c| c.reply().ok())
                .map(|r| String::from_utf8_lossy(&r.value).to_lowercase())
                .unwrap_or_default();

            let is_wechat_win = class.contains("wechat")
                || class.contains("weixin")
                || name.contains("WeChat")
                || name.contains("微信")
                || name.contains("图片");
            let is_helper = class.contains("wechatappex") || class.contains("selkies");
            if is_wechat_win && !is_helper {
                let (abs_x, abs_y) = conn
                    .translate_coordinates(win, root, 0, 0)
                    .ok()
                    .and_then(|c| c.reply().ok())
                    .map(|r| (r.dst_x as i32, r.dst_y as i32))
                    .unwrap_or((geom.x as i32, geom.y as i32));
                let area = (geom.width as u64) * (geom.height as u64);
                if best.map_or(true, |(_, _, a)| area > a) {
                    best = Some((
                        win,
                        WindowRect {
                            x: abs_x,
                            y: abs_y,
                            width: geom.width as u32,
                            height: geom.height as u32,
                        },
                        area,
                    ));
                }
            }
        }
    }
    Ok(best.map(|(w, r, _)| (w, r)))
}

/// Clicks an incoming photo thumbnail in a whitelisted WeChat chat to open the official
/// WeChat Image Viewer, captures the crisp full-resolution image, trims viewer chrome,
/// and closes the viewer cleanly with Escape so WeChat returns to normal monitoring.
#[cfg(target_os = "linux")]
pub async fn capture_wechat_image_viewer_hd(
    main_win: u32,
    main_rect: WindowRect,
    click_rel_x: i32,
    click_rel_y: i32,
) -> Result<Option<DynamicImage>> {
    use tokio::process::Command;

    click_window_rel(main_win, main_rect, click_rel_x, click_rel_y).await?;

    let mut viewer: Option<(u32, WindowRect)> = None;
    for _ in 0..8 {
        tokio::time::sleep(std::time::Duration::from_millis(160)).await;
        if let Ok(Some(found)) = find_wechat_viewer_window(main_win) {
            viewer = Some(found);
            break;
        }
    }

    let Some((vwin, vrect)) = viewer else {
        return Ok(None);
    };

    // Wait briefly for full-res image decoding inside the viewer window
    tokio::time::sleep(std::time::Duration::from_millis(450)).await;
    // Re-read viewer geometry in case it auto-resized after decoding the image
    let (vwin, vrect) = find_wechat_viewer_window(main_win)?.unwrap_or((vwin, vrect));
    let captured = capture_window_bg(vwin, vrect).ok().map(|raw| trim_viewer_chrome(&raw));

    // Cleanly dismiss viewer via Escape (and windowclose fallback if still open)
    let _ = Command::new("xdotool")
        .args(["windowactivate", "--sync", &vwin.to_string(), "key", "--clearmodifiers", "Escape"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .await;
    tokio::time::sleep(std::time::Duration::from_millis(220)).await;
    if let Ok(Some((still_win, _))) = find_wechat_viewer_window(main_win) {
        let _ = Command::new("xdotool")
            .args(["windowclose", &still_win.to_string()])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .await;
        tokio::time::sleep(std::time::Duration::from_millis(180)).await;
    }
    let _ = Command::new("xdotool")
        .args(["windowactivate", "--sync", &main_win.to_string()])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .await;

    Ok(captured)
}

#[cfg(not(target_os = "linux"))]
pub async fn capture_wechat_image_viewer_hd(
    _main_win: u32,
    _main_rect: WindowRect,
    _click_rel_x: i32,
    _click_rel_y: i32,
) -> Result<Option<DynamicImage>> {
    Ok(None)
}

/// Captures a bounded rectangle from the X11 root window (seeing override-redirect Qt popup menus
/// such as WeChat's right-click context menu for "转文字" and "复制链接").
#[cfg(target_os = "linux")]
pub fn capture_root_region_bg(x: i32, y: i32, width: u32, height: u32) -> Result<(DynamicImage, i32, i32)> {
    use x11rb::connection::Connection;
    use x11rb::protocol::xproto::{ConnectionExt, ImageFormat};

    let (conn, screen_num) = x11rb::connect(None)?;
    let screen = &conn.setup().roots[screen_num];
    let root = screen.root;
    let sw = screen.width_in_pixels as i32;
    let sh = screen.height_in_pixels as i32;

    let rx = x.clamp(0, (sw - 1).max(0));
    let ry = y.clamp(0, (sh - 1).max(0));
    let rw = (width as i32).min(sw - rx).max(1) as u16;
    let rh = (height as i32).min(sh - ry).max(1) as u16;

    let reply = conn
        .get_image(ImageFormat::Z_PIXMAP, root, rx as i16, ry as i16, rw, rh, u32::MAX)?
        .reply()?;

    let mut rgba = RgbaImage::new(rw as u32, rh as u32);
    let data = &reply.data;
    for (i, pixel) in rgba.pixels_mut().enumerate() {
        let off = i * 4;
        if off + 3 < data.len() {
            *pixel = image::Rgba([data[off + 2], data[off + 1], data[off], 255]);
        }
    }
    Ok((DynamicImage::ImageRgba8(rgba), rx, ry))
}

#[cfg(not(target_os = "linux"))]
pub fn capture_root_region_bg(_x: i32, _y: i32, _width: u32, _height: u32) -> Result<(DynamicImage, i32, i32)> {
    bail!("x11 root capture is only available inside the Linux sandbox container")
}

#[cfg(target_os = "linux")]
pub async fn right_click_window_rel(win: u32, rect: WindowRect, rel_x: i32, rel_y: i32) -> Result<(i32, i32)> {
    use tokio::process::Command;
    let abs_x = rect.x + rel_x.clamp(4, rect.width as i32 - 4);
    let abs_y = rect.y + rel_y.clamp(4, rect.height as i32 - 4);
    let _ = Command::new("xdotool")
        .args([
            "windowactivate",
            "--sync",
            &win.to_string(),
            "mousemove",
            "--sync",
            &abs_x.to_string(),
            &abs_y.to_string(),
            "click",
            "3",
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .await;
    tokio::time::sleep(std::time::Duration::from_millis(280)).await;
    Ok((abs_x, abs_y))
}

#[cfg(not(target_os = "linux"))]
pub async fn right_click_window_rel(_win: u32, _rect: WindowRect, _rel_x: i32, _rel_y: i32) -> Result<(i32, i32)> {
    bail!("x11 right-click is only available inside the Linux sandbox container")
}

#[cfg(target_os = "linux")]
pub async fn click_abs_screen(abs_x: i32, abs_y: i32) -> Result<()> {
    use tokio::process::Command;
    let _ = Command::new("xdotool")
        .args([
            "mousemove",
            "--sync",
            &abs_x.to_string(),
            &abs_y.to_string(),
            "click",
            "1",
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .await;
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    Ok(())
}

#[cfg(not(target_os = "linux"))]
pub async fn click_abs_screen(_abs_x: i32, _abs_y: i32) -> Result<()> {
    bail!("x11 abs click is only available inside the Linux sandbox container")
}

#[cfg(target_os = "linux")]
pub async fn press_escape_key() {
    use tokio::process::Command;
    let _ = Command::new("xdotool")
        .args(["key", "--clearmodifiers", "Escape"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .await;
    tokio::time::sleep(std::time::Duration::from_millis(120)).await;
}

#[cfg(not(target_os = "linux"))]
pub async fn press_escape_key() {}

#[cfg(target_os = "linux")]
pub async fn read_clipboard_text() -> Result<String> {
    use tokio::process::Command;
    let mut cmd = Command::new("xclip");
    cmd.args(["-o", "-selection", "clipboard"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    let out = tokio::time::timeout(std::time::Duration::from_secs(2), cmd.output()).await??;
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

#[cfg(not(target_os = "linux"))]
pub async fn read_clipboard_text() -> Result<String> {
    Ok(String::new())
}

#[cfg(target_os = "linux")]
async fn run_pulse_shell(cmd_str: &str, timeout_secs: u64) -> Result<std::process::Output> {
    use tokio::process::Command;
    let use_abc = Path::new("/config/.XDG/pulse/native").exists();
    let mut cmd = if use_abc {
        let mut c = Command::new("su");
        c.args([
            "-s",
            "/bin/sh",
            "abc",
            "-c",
            &format!("export XDG_RUNTIME_DIR=/config/.XDG; {cmd_str}"),
        ]);
        c
    } else {
        let mut c = Command::new("sh");
        c.args(["-c", cmd_str]);
        c
    };
    cmd.stdin(Stdio::null()).kill_on_drop(true);
    let out = tokio::time::timeout(std::time::Duration::from_secs(timeout_secs), cmd.output())
        .await
        .map_err(|_| anyhow::anyhow!("PulseAudio 命令执行超时（>{timeout_secs}s）"))??;
    Ok(out)
}

/// Verifies the container's PulseAudio virtual microphone (`yuzu_voice_sink` ->
/// `alsa_input.pci-0000_00_1f.3.analog-stereo`) is active and selected as default source.
#[cfg(target_os = "linux")]
pub async fn ensure_virtual_mic_ready() -> Result<()> {
    let setup = concat!(
        "if ! pactl list short sinks | grep -q yuzu_voice_sink; then ",
        "pactl load-module module-null-sink sink_name=yuzu_voice_sink sink_properties=device.description=Yuzu_Voice_Sink >/dev/null; ",
        "fi; ",
        "if ! pactl list short sources | grep -q alsa_input.pci-0000_00_1f.3.analog-stereo; then ",
        "pactl load-module module-virtual-source source_name=alsa_input.pci-0000_00_1f.3.analog-stereo ",
        "master=yuzu_voice_sink.monitor ",
        "'source_properties=\"device.description=Built-in_Audio_Analog_Stereo device.class=sound device.form_factor=microphone device.bus=pci device.bus_path=pci-0000:00:1f.3 device.api=alsa\"' >/dev/null; ",
        "fi; ",
        "pactl set-default-source alsa_input.pci-0000_00_1f.3.analog-stereo >/dev/null"
    );
    let out = run_pulse_shell(setup, 6).await?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        bail!("PulseAudio 虚拟麦克风初始化失败：{err}");
    }
    Ok(())
}

#[cfg(not(target_os = "linux"))]
pub async fn ensure_virtual_mic_ready() -> Result<()> {
    bail!("virtual mic is only available inside the Linux sandbox container")
}

/// Inspects a 16-bit PCM WAV file and returns `true` if it contains genuine audible speech
/// (peak amplitude > 200 and >= 400 non-quiet samples), rejecting silent/empty captures.
pub fn wav_has_audible_signal(wav_path: &Path) -> bool {
    let Ok(bytes) = std::fs::read(wav_path) else {
        return false;
    };
    if bytes.len() < 44 + 800 || &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
        return false;
    }
    let mut peak: i32 = 0;
    let mut active: usize = 0;
    for chunk in bytes[44..].chunks_exact(2) {
        let sample = i16::from_le_bytes([chunk[0], chunk[1]]) as i32;
        let mag = sample.abs();
        if mag > peak {
            peak = mag;
        }
        if mag > 200 {
            active += 1;
        }
    }
    peak > 200 && active >= 400
}

/// Captures genuine WeChat inbound voice playback directly from the container's PulseAudio
/// `output.monitor` sink into a 16kHz mono PCM WAV file by clicking the voice bubble center.
/// Works for ALL Chinese dialects (Cantonese, Dongbei, Shaanxi, Taiwanese, Mandarin), English,
/// and short clips — completely independent of Linux WeChat's limited `转文字` ASR!
#[cfg(target_os = "linux")]
pub async fn capture_wechat_voice_playback_wav(
    win: u32,
    rect: WindowRect,
    rel_x: i32,
    rel_y: i32,
    duration_secs: u32,
    out_wav: &Path,
) -> Result<bool> {
    use tokio::process::Command;

    if let Some(parent) = out_wav.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let _ = std::fs::remove_file(out_wav);

    let abs_x = rect.x + rel_x.clamp(4, rect.width as i32 - 4);
    let abs_y = rect.y + rel_y.clamp(4, rect.height as i32 - 4);
    let cap_secs = (duration_secs.clamp(1, 60) + 2).clamp(3, 62);
    let tmp_wav = Path::new("/tmp").join(format!(
        "yuzu_cap_{}.wav",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0)
    ));
    let _ = std::fs::remove_file(&tmp_wav);
    let quoted_tmp = tmp_wav.display().to_string().replace('\'', "'\\''");

    let mut rec_child = Command::new("su")
        .args([
            "-s",
            "/bin/sh",
            "abc",
            "-c",
            &format!(
                "export XDG_RUNTIME_DIR=/config/.XDG; timeout {cap_secs} parec --device=output.monitor --rate=16000 --channels=1 --format=s16le --file-format=wav '{quoted_tmp}'"
            ),
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()?;

    tokio::time::sleep(std::time::Duration::from_millis(260)).await;
    let _ = Command::new("xdotool")
        .args([
            "windowactivate",
            "--sync",
            &win.to_string(),
            "mousemove",
            "--sync",
            &abs_x.to_string(),
            &abs_y.to_string(),
            "click",
            "1",
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .await;

    let _ = tokio::time::timeout(
        std::time::Duration::from_secs((cap_secs as u64) + 3),
        rec_child.wait(),
    )
    .await;

    if wav_has_audible_signal(&tmp_wav) {
        let copied = std::fs::copy(&tmp_wav, out_wav).is_ok();
        let _ = std::fs::remove_file(&tmp_wav);
        Ok(copied)
    } else {
        let _ = std::fs::remove_file(&tmp_wav);
        Ok(false)
    }
}

#[cfg(not(target_os = "linux"))]
pub async fn capture_wechat_voice_playback_wav(
    _win: u32,
    _rect: WindowRect,
    _rel_x: i32,
    _rel_y: i32,
    _duration_secs: u32,
    _out_wav: &Path,
) -> Result<bool> {
    Ok(false)
}

/// Verifies that WeChat actually entered native voice-recording mode after clicking `((•))`
/// by checking for the bright WeChat-green `#07C160` `↑` send button in the bottom-right strip.
/// Prevents false-positive sends when WeChat pops up "未检查到麦克风设备".
pub fn has_wechat_voice_recording_bar(img: &DynamicImage) -> bool {
    let rgb = img.to_rgb8();
    let (w, h) = rgb.dimensions();
    if w < 120 || h < 80 {
        return false;
    }
    let x0 = w.saturating_sub(72);
    let x1 = w.saturating_sub(12);
    let y0 = h.saturating_sub(54);
    let y1 = h.saturating_sub(12);
    let mut green_px = 0u32;
    for y in (y0..y1).step_by(2) {
        for x in (x0..x1).step_by(2) {
            let p = rgb.get_pixel(x, y);
            let (r, g, b) = (p[0] as i32, p[1] as i32, p[2] as i32);
            if g >= 130 && (g - r) >= 50 && (g - b) >= 25 {
                green_px += 1;
            }
        }
    }
    green_px >= 35
}

/// Records and sends a genuine native WeChat 4.1 voice message bubble by:
/// 1) Clicking bottom-right `((•))` button to start WeChat's official 16kHz recorder;
/// 2) Verifying the green `↑` recording send button actually appeared (catches missing-mic toast!);
/// 3) Streaming the synthesized WAV into `yuzu_voice_sink` via `paplay`;
/// 4) Clicking green `↑` to send (or `✕` to discard cleanly on any playback failure).
#[cfg(target_os = "linux")]
pub async fn record_and_send_voice_wav(
    win: u32,
    rect: WindowRect,
    wav_path: &Path,
    duration_secs: f32,
) -> Result<()> {
    use tokio::process::Command;

    if !wav_path.exists() {
        bail!("待发送语音 WAV 文件不存在：{}", wav_path.display());
    }
    ensure_virtual_mic_ready().await?;

    let start_x = rect.x + (rect.width as i32 - 93).max(40);
    let start_y = rect.y + (rect.height as i32 - 32).max(40);
    let cancel_x = rect.x + (rect.width as i32 - 243).max(40);
    let send_x = rect.x + (rect.width as i32 - 38).max(40);

    // 1. Activate WeChat window & click `((•))` to begin recording
    let _ = Command::new("xdotool")
        .args([
            "windowactivate",
            "--sync",
            &win.to_string(),
            "mousemove",
            "--sync",
            &start_x.to_string(),
            &start_y.to_string(),
            "click",
            "1",
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .await;
    tokio::time::sleep(std::time::Duration::from_millis(480)).await;

    // 1b. Hard visual verification: confirm green `↑` recording send button actually appeared!
    let frame = capture_window_bg(win, rect)?;
    if !has_wechat_voice_recording_bar(&frame) {
        bail!(
            "微信未能进入录音状态（可能弹出「未检查到麦克风设备」；需在虚拟麦克风就绪后重启微信客户端进程）"
        );
    }

    // 2. Stream WAV into virtual mic sink with bounded timeout
    let quoted_path = wav_path.display().to_string().replace('\'', "'\\''");
    let play_timeout = ((duration_secs.max(1.0).ceil() as u64) + 8).clamp(6, 35);
    let play_res = run_pulse_shell(
        &format!("paplay --device=yuzu_voice_sink '{quoted_path}'"),
        play_timeout,
    )
    .await;

    let ok = match &play_res {
        Ok(out) => out.status.success(),
        Err(_) => false,
    };

    if !ok {
        // Always discard broken/empty recording cleanly via `✕`
        let _ = Command::new("xdotool")
            .args([
                "mousemove",
                "--sync",
                &cancel_x.to_string(),
                &start_y.to_string(),
                "click",
                "1",
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .await;
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
        let detail = match play_res {
            Ok(o) => String::from_utf8_lossy(&o.stderr).trim().to_string(),
            Err(e) => e.to_string(),
        };
        bail!("虚拟麦克风播音失败（已自动取消录音）：{detail}");
    }

    // 3. Brief settle & click green `↑` send button
    tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    let _ = Command::new("xdotool")
        .args([
            "mousemove",
            "--sync",
            &send_x.to_string(),
            &start_y.to_string(),
            "click",
            "1",
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .await;
    tokio::time::sleep(std::time::Duration::from_millis(650)).await;
    Ok(())
}

#[cfg(not(target_os = "linux"))]
pub async fn record_and_send_voice_wav(
    _win: u32,
    _rect: WindowRect,
    _wav_path: &Path,
    _duration_secs: f32,
) -> Result<()> {
    bail!("x11 voice recording is only available inside the Linux sandbox container")
}

/// Computes the OCR-optimal WeChat main window rectangle for any Selkies/X11 screen size:
/// roomy enough that titles, cards, bubbles, and buttons never crowd, while staying strictly
/// inside the visible desktop viewport above the bottom taskbar.
pub fn compute_optimal_wechat_rect(screen_w: u32, screen_h: u32) -> WindowRect {
    let usable_w = screen_w.saturating_sub(24).max(640);
    let usable_h = screen_h.saturating_sub(68).max(520);
    let target_w = if usable_w >= 820 {
        usable_w.clamp(820, 1120)
    } else {
        usable_w
    };
    let target_h = if usable_h >= 680 {
        usable_h.clamp(680, 860)
    } else {
        usable_h
    };
    let x = ((screen_w.saturating_sub(target_w)) / 2).max(8) as i32;
    let y = 16i32;
    WindowRect {
        x,
        y,
        width: target_w,
        height: target_h,
    }
}

/// Returns `true` ONLY when an already-logged-in WeChat main window (`width >= 520`) has
/// genuinely abnormal or off-screen geometry that harms OCR accuracy.
pub fn window_needs_auto_fit(rect: WindowRect, screen_w: u32, screen_h: u32) -> bool {
    if rect.width < 520 || screen_w < 640 || screen_h < 500 {
        return false;
    }
    let too_narrow = rect.width < 800 && screen_w >= 840;
    let too_short = rect.height < 580 && screen_h >= 650;
    let oversized = rect.width > 1440 || rect.height > 1020;
    let off_screen = rect.x < 0
        || rect.y < 0
        || (rect.x as u32 + rect.width) > screen_w.saturating_add(8)
        || (rect.y as u32 + rect.height) > screen_h.saturating_sub(28);
    too_narrow || too_short || oversized || off_screen
}

#[cfg(target_os = "linux")]
pub async fn get_display_geometry() -> Result<(u32, u32)> {
    use tokio::process::Command;
    let out = Command::new("xdotool")
        .arg("getdisplaygeometry")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .await?;
    let s = String::from_utf8_lossy(&out.stdout);
    let parts: Vec<u32> = s
        .split_whitespace()
        .filter_map(|p| p.parse::<u32>().ok())
        .collect();
    if parts.len() >= 2 && parts[0] >= 320 && parts[1] >= 240 {
        Ok((parts[0], parts[1]))
    } else {
        Ok((1280, 900))
    }
}

#[cfg(not(target_os = "linux"))]
pub async fn get_display_geometry() -> Result<(u32, u32)> {
    Ok((1280, 900))
}

#[cfg(target_os = "linux")]
pub async fn fit_wechat_window_to_screen(win: u32) -> Result<WindowRect> {
    use tokio::process::Command;
    let (sw, sh) = get_display_geometry().await?;
    let target = compute_optimal_wechat_rect(sw, sh);
    let _ = Command::new("xdotool")
        .args([
            "windowactivate",
            "--sync",
            &win.to_string(),
            "windowmove",
            "--sync",
            &win.to_string(),
            &target.x.to_string(),
            &target.y.to_string(),
            "windowsize",
            "--sync",
            &win.to_string(),
            &target.width.to_string(),
            &target.height.to_string(),
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .await;
    tokio::time::sleep(std::time::Duration::from_millis(280)).await;
    Ok(target)
}

#[cfg(not(target_os = "linux"))]
pub async fn fit_wechat_window_to_screen(_win: u32) -> Result<WindowRect> {
    bail!("window auto-fit is only available inside the Linux sandbox container")
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{Rgb, RgbImage};

    #[test]
    fn trims_viewer_chrome_and_dark_pillarbox_preserving_photo() {
        let mut rgb = RgbImage::from_pixel(600, 700, Rgb([26, 26, 26]));
        // Draw bright phone screenshot centered inside [150..450, 60..630]
        for y in 60..630 {
            for x in 150..450 {
                rgb.put_pixel(x, y, Rgb([242, 242, 242]));
            }
        }
        let trimmed = trim_viewer_chrome(&DynamicImage::ImageRgb8(rgb));
        assert!(trimmed.width() >= 290 && trimmed.width() <= 310, "w={}", trimmed.width());
        assert!(trimmed.height() >= 560 && trimmed.height() <= 605, "h={}", trimmed.height());
    }

    #[test]
    fn computes_optimal_wechat_rect_for_various_viewports_and_flags_abnormal_windows() {
        // Selkies 986x936 viewport -> fits cleanly inside without overflowing
        let r_selkies = compute_optimal_wechat_rect(986, 936);
        assert_eq!(r_selkies.width, 962);
        assert_eq!(r_selkies.height, 860);
        assert!(r_selkies.x >= 8 && (r_selkies.x as u32 + r_selkies.width) <= 986);
        assert!(!window_needs_auto_fit(r_selkies, 986, 936));

        // 1920x1080 monitor -> caps at OCR golden window 1120x860
        let r_1080 = compute_optimal_wechat_rect(1920, 1080);
        assert_eq!(r_1080.width, 1120);
        assert_eq!(r_1080.height, 860);

        // Login window (< 520px) is NEVER auto-resized
        assert!(!window_needs_auto_fit(
            WindowRect { x: 100, y: 100, width: 320, height: 420 },
            986,
            936
        ));

        // Narrow or off-screen main window triggers auto-fit
        assert!(window_needs_auto_fit(
            WindowRect { x: 20, y: 20, width: 700, height: 640 },
            986,
            936
        ));
        assert!(window_needs_auto_fit(
            WindowRect { x: -40, y: 20, width: 880, height: 640 },
            986,
            936
        ));
    }

    #[test]
    fn detects_green_voice_recording_send_button_and_rejects_idle_toolbar() {
        let idle = DynamicImage::ImageRgb8(RgbImage::from_pixel(962, 860, Rgb([30, 30, 30])));
        assert!(!has_wechat_voice_recording_bar(&idle));

        let mut rec = RgbImage::from_pixel(962, 860, Rgb([30, 30, 30]));
        for y in 816..844 {
            for x in 910..944 {
                rec.put_pixel(x, y, Rgb([7, 193, 96]));
            }
        }
        assert!(has_wechat_voice_recording_bar(&DynamicImage::ImageRgb8(rec)));
    }

    #[test]
    fn verifies_pcm_wav_audibility_and_rejects_silence() {
        let dir = std::env::temp_dir().join("yuzu_wav_test");
        let _ = std::fs::create_dir_all(&dir);
        let make_wav = |name: &str, amp: i16| {
            let p = dir.join(name);
            let mut buf = Vec::with_capacity(44 + 2000);
            buf.extend_from_slice(b"RIFF");
            buf.extend_from_slice(&(36u32 + 2000).to_le_bytes());
            buf.extend_from_slice(b"WAVEfmt ");
            buf.extend_from_slice(&16u32.to_le_bytes());
            buf.extend_from_slice(&1u16.to_le_bytes());
            buf.extend_from_slice(&1u16.to_le_bytes());
            buf.extend_from_slice(&16000u32.to_le_bytes());
            buf.extend_from_slice(&32000u32.to_le_bytes());
            buf.extend_from_slice(&2u16.to_le_bytes());
            buf.extend_from_slice(&16u16.to_le_bytes());
            buf.extend_from_slice(b"data");
            buf.extend_from_slice(&2000u32.to_le_bytes());
            for i in 0..1000 {
                let s = if i % 2 == 0 { amp } else { -amp };
                buf.extend_from_slice(&s.to_le_bytes());
            }
            std::fs::write(&p, buf).unwrap();
            p
        };
        let silent = make_wav("silent.wav", 0);
        let speech = make_wav("speech.wav", 8500);
        assert!(!wav_has_audible_signal(&silent));
        assert!(wav_has_audible_signal(&speech));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
