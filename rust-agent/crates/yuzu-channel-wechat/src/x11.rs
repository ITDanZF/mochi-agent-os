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
            let is_helper = class.contains("wechatappex") || class.contains("selkies");
            if is_wechat && !is_helper {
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
    use x11rb::connection::Connection;
    use x11rb::protocol::xproto::{ConnectionExt, ImageFormat};

    let (conn, _) = x11rb::connect(None)?;
    let reply = conn
        .get_image(
            ImageFormat::Z_PIXMAP,
            win,
            0,
            0,
            rect.width as u16,
            rect.height as u16,
            u32::MAX,
        )?
        .reply()?;

    let mut rgba = RgbaImage::new(rect.width, rect.height);
    let data = &reply.data;
    for (i, pixel) in rgba.pixels_mut().enumerate() {
        let off = i * 4;
        if off + 3 < data.len() {
            *pixel = image::Rgba([data[off + 2], data[off + 1], data[off], 255]);
        }
    }
    Ok(DynamicImage::ImageRgba8(rgba))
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
}
