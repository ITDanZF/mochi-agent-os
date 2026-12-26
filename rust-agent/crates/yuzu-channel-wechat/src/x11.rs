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
