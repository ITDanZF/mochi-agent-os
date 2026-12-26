//! High-quality studio-grade native Rust `<40ms` WeChat sticker & meme compositor.
//! Supports optional custom character expression packs (`expr-01-happy.jpg` .. `expr-06-cta.jpg`
//! placed in `assets/expressions/` or `MOCHI_ASSETS_DIR`) and renders clean minimalist cream cards
//! when no artwork pack is present, with anti-aliased rounded borders, frosted caption ribbons,
//! stroke-outlined bold CJK typography, pill mood badges, and a `MOCHI_OS` cyber status HUD mode.

use ab_glyph::{Font, FontRef, PxScale, ScaleFont};
use anyhow::{Context, Result};
use chrono::Local;
use image::{imageops, DynamicImage, GenericImageView, Rgba, RgbaImage};
use std::fs;
use std::path::{Path, PathBuf};

const FONT_CANDIDATES: &[&str] = &[
    "/usr/share/fonts/opentype/noto/NotoSansCJK-Bold.ttc",
    "/usr/share/fonts/truetype/noto/NotoSansCJK-Bold.ttc",
    "/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc",
    "/usr/share/fonts/truetype/noto/NotoSansCJK-Regular.ttc",
    "/usr/share/fonts/truetype/wqy/wqy-zenhei.ttc",
    "C:/Windows/Fonts/msyhbd.ttc",
    "C:/Windows/Fonts/simhei.ttf",
    "C:/Windows/Fonts/msyh.ttc",
];

// Little Yuzu signature palette
const C_CREAM: [u8; 3] = [255, 253, 246];
const C_WHITE: [u8; 3] = [255, 255, 255];
const C_BROWN: [u8; 3] = [74, 52, 40];
const C_INK: [u8; 3] = [43, 33, 27];
const C_MINT_BORDER: [u8; 3] = [126, 214, 184];
const C_MINT_DARK: [u8; 3] = [46, 139, 112];
const C_YUZU_BORDER: [u8; 3] = [247, 206, 92];
const C_BLUSH: [u8; 3] = [245, 110, 148];
const C_ALERT: [u8; 3] = [235, 77, 75];
const C_HUD_BG: [u8; 3] = [28, 44, 42];

fn load_cjk_font_bytes() -> Result<Vec<u8>> {
    for p in FONT_CANDIDATES {
        let path = Path::new(p);
        if path.exists() {
            if let Ok(bytes) = fs::read(path) {
                return Ok(bytes);
            }
        }
    }
    anyhow::bail!("未找到可用的中文字体（NotoSansCJK / 微软雅黑）")
}

/// Resolves the best matching expression key from explicit LLM `expr` + caption semantics.
fn normalize_expr_key(expr: &str, caption: &str) -> &'static str {
    let e = expr.trim().to_lowercase();
    match e.as_str() {
        "shock" | "blush" => return "shock",
        "exhausted" => return "exhausted",
        "smug" | "tsundere" => return "smug",
        "typing" => return "typing",
        "cta" => return "cta",
        _ => {}
    }
    // Semantic inference when LLM left expr generic ("happy" or empty)
    let c = caption.to_lowercase();
    if c.contains("过热") || c.contains("脸红") || c.contains("害羞") || c.contains("震惊") || c.contains("cpu") || c.contains("直球") {
        "shock"
    } else if c.contains("冒烟") || c.contains("电量") || c.contains("见底") || c.contains("加班") || c.contains("宕机") || c.contains("显存") || c.contains("累") {
        "exhausted"
    } else if c.contains("拿捏") || c.contains("嘴硬") || c.contains("战犯") || c.contains("破案") || c.contains("卧底") || c.contains("暗号") {
        "smug"
    } else if c.contains("排查") || c.contains("代码") || c.contains("修bug") || c.contains("线程") || c.contains("赶工") || c.contains("安排") {
        "typing"
    } else if c.contains("比心") || c.contains("贴贴") || c.contains("谢谢") || c.contains("爱") || c.contains("夸") {
        "cta"
    } else {
        "happy"
    }
}

fn expression_filename(key: &str) -> &'static str {
    match key {
        "shock" => "expr-02-shock.jpg",
        "exhausted" => "expr-03-exhausted.jpg",
        "smug" => "expr-04-smug.jpg",
        "typing" => "expr-05-typing.jpg",
        "cta" => "expr-06-cta.jpg",
        _ => "expr-01-happy.jpg",
    }
}

fn load_expression_art(expr_key: &str, avatar_path: Option<&Path>) -> Option<DynamicImage> {
    let file_name = expression_filename(expr_key);
    let mut dirs: Vec<PathBuf> = Vec::new();
    if let Ok(env_dir) = std::env::var("MOCHI_ASSETS_DIR").or_else(|_| std::env::var("YUZU_ASSETS_DIR")) {
        dirs.push(PathBuf::from(env_dir));
    }
    if let Some(av) = avatar_path {
        if let Some(parent) = av.parent() {
            dirs.push(parent.join("expressions"));
            dirs.push(parent.join("assets"));
        }
    }
    dirs.push(PathBuf::from("/app/assets/expressions"));
    dirs.push(PathBuf::from("assets/expressions"));
    dirs.push(PathBuf::from("./assets/expressions"));

    for d in dirs {
        let cand = d.join(file_name);
        if cand.exists() {
            if let Ok(img) = image::open(&cand) {
                return Some(img);
            }
        }
    }
    if let Some(av) = avatar_path {
        if av.exists() {
            if let Ok(img) = image::open(av) {
                return Some(img);
            }
        }
    }
    None
}

#[inline]
fn blend_pixel(canvas: &mut RgbaImage, x: i32, y: i32, rgb: [u8; 3], alpha: f32) {
    if x < 0 || y < 0 || x >= canvas.width() as i32 || y >= canvas.height() as i32 || alpha <= 0.005 {
        return;
    }
    let a = alpha.clamp(0.0, 1.0);
    let bg = canvas.get_pixel(x as u32, y as u32);
    let mix = |f: u8, b: u8| ((f as f32 * a) + (b as f32 * (1.0 - a))).round() as u8;
    canvas.put_pixel(
        x as u32,
        y as u32,
        Rgba([mix(rgb[0], bg[0]), mix(rgb[1], bg[1]), mix(rgb[2], bg[2]), 255]),
    );
}

/// Signed distance to a rounded rectangle centered at `[x0..x1, y0..y1]`. Negative = inside.
#[inline]
fn sdf_rounded_rect(px: f32, py: f32, x0: f32, y0: f32, x1: f32, y1: f32, radius: f32) -> f32 {
    let cx = (x0 + x1) * 0.5;
    let cy = (y0 + y1) * 0.5;
    let hx = ((x1 - x0) * 0.5 - radius).max(0.0);
    let hy = ((y1 - y0) * 0.5 - radius).max(0.0);
    let dx = (px - cx).abs() - hx;
    let dy = (py - cy).abs() - hy;
    let outside = (dx.max(0.0).powi(2) + dy.max(0.0).powi(2)).sqrt();
    let inside = dx.max(dy).min(0.0);
    outside + inside - radius
}

fn draw_rounded_box(
    canvas: &mut RgbaImage,
    x0: i32,
    y0: i32,
    x1: i32,
    y1: i32,
    radius: f32,
    fill: Option<([u8; 3], f32)>,
    stroke: Option<([u8; 3], f32, f32)>, // (rgb, alpha, width)
) {
    let pad = stroke.map(|s| s.2.ceil() as i32 + 2).unwrap_or(2);
    let min_x = (x0 - pad).max(0);
    let max_x = (x1 + pad).min(canvas.width() as i32 - 1);
    let min_y = (y0 - pad).max(0);
    let max_y = (y1 + pad).min(canvas.height() as i32 - 1);

    for y in min_y..=max_y {
        for x in min_x..=max_x {
            let d = sdf_rounded_rect(
                x as f32 + 0.5,
                y as f32 + 0.5,
                x0 as f32,
                y0 as f32,
                x1 as f32,
                y1 as f32,
                radius,
            );
            if let Some((rgb, a)) = fill {
                let cov = (0.5 - d).clamp(0.0, 1.0);
                if cov > 0.0 {
                    blend_pixel(canvas, x, y, rgb, a * cov);
                }
            }
            if let Some((rgb, a, sw)) = stroke {
                // Border band from d in [-sw, 0]
                let inner_cov = (0.5 - d).clamp(0.0, 1.0);
                let hole_cov = (0.5 - (d + sw)).clamp(0.0, 1.0);
                let ring = (inner_cov - hole_cov).clamp(0.0, 1.0);
                if ring > 0.0 {
                    blend_pixel(canvas, x, y, rgb, a * ring);
                }
            }
        }
    }
}

fn measure_text_width(font: &FontRef<'_>, text: &str, scale_px: f32) -> f32 {
    let scaled = font.as_scaled(PxScale::from(scale_px));
    let mut total_w = 0.0f32;
    let mut prev = None;
    for ch in text.chars() {
        let gid = scaled.glyph_id(ch);
        if let Some(p) = prev {
            total_w += scaled.kern(p, gid);
        }
        total_w += scaled.h_advance(gid);
        prev = Some(gid);
    }
    total_w
}

fn wrap_caption(font: &FontRef<'_>, text: &str, scale_px: f32, max_w: f32) -> Vec<String> {
    let clean = text.trim();
    if clean.is_empty() {
        return vec!["Mochi 在线中~".into()];
    }
    if measure_text_width(font, clean, scale_px) <= max_w {
        return vec![clean.to_string()];
    }
    let mut lines = Vec::new();
    let mut cur = String::new();
    for ch in clean.chars() {
        if ch == '\n' {
            if !cur.is_empty() {
                lines.push(std::mem::take(&mut cur));
            }
            continue;
        }
        let mut next = cur.clone();
        next.push(ch);
        if !cur.is_empty() && measure_text_width(font, &next, scale_px) > max_w {
            lines.push(cur);
            cur = ch.to_string();
        } else {
            cur = next;
        }
    }
    if !cur.is_empty() {
        lines.push(cur);
    }
    lines.truncate(2);
    lines
}

fn draw_text_line(
    canvas: &mut RgbaImage,
    font: &FontRef<'_>,
    text: &str,
    start_x: f32,
    baseline_y: f32,
    scale_px: f32,
    color: [u8; 3],
    alpha: f32,
) {
    let scale = PxScale::from(scale_px);
    let scaled = font.as_scaled(scale);
    let mut cursor_x = start_x;
    let mut prev = None;
    for ch in text.chars() {
        let gid = scaled.glyph_id(ch);
        if let Some(p) = prev {
            cursor_x += scaled.kern(p, gid);
        }
        let glyph = gid.with_scale_and_position(scale, ab_glyph::point(cursor_x, baseline_y));
        if let Some(outlined) = font.outline_glyph(glyph) {
            let bounds = outlined.px_bounds();
            outlined.draw(|gx, gy, cov| {
                if cov > 0.02 {
                    let px = bounds.min.x as i32 + gx as i32;
                    let py = bounds.min.y as i32 + gy as i32;
                    blend_pixel(canvas, px, py, color, cov * alpha);
                }
            });
        }
        cursor_x += scaled.h_advance(gid);
        prev = Some(gid);
    }
}

/// Renders crisp outlined bold CJK text (circular stroke + subtle drop shadow + fill).
fn draw_outlined_centered_text(
    canvas: &mut RgbaImage,
    font: &FontRef<'_>,
    text: &str,
    center_x: f32,
    baseline_y: f32,
    scale_px: f32,
    fill: [u8; 3],
    stroke: [u8; 3],
    stroke_radius: i32,
) {
    let tw = measure_text_width(font, text, scale_px);
    let sx = center_x - tw * 0.5;

    // Subtle soft drop shadow for studio sticker depth
    draw_text_line(canvas, font, text, sx + 2.0, baseline_y + 3.0, scale_px, C_BROWN, 0.22);

    // Circular stroke offsets
    if stroke_radius > 0 {
        let r2 = (stroke_radius * stroke_radius) as f32 + 0.5;
        for dy in -stroke_radius..=stroke_radius {
            for dx in -stroke_radius..=stroke_radius {
                if dx == 0 && dy == 0 {
                    continue;
                }
                if ((dx * dx + dy * dy) as f32) <= r2 {
                    draw_text_line(
                        canvas,
                        font,
                        text,
                        sx + dx as f32,
                        baseline_y + dy as f32,
                        scale_px,
                        stroke,
                        0.96,
                    );
                }
            }
        }
    }

    draw_text_line(canvas, font, text, sx, baseline_y, scale_px, fill, 1.0);
}

fn draw_pill_badge(
    canvas: &mut RgbaImage,
    font: &FontRef<'_>,
    badge_text: &str,
    right_x: i32,
    top_y: i32,
    bg: [u8; 3],
) {
    let scale = 22.0;
    let tw = measure_text_width(font, badge_text, scale);
    let pad_x = 18;
    let bw = (tw.ceil() as i32) + pad_x * 2;
    let bh = 38;
    let x0 = (right_x - bw).max(20);
    let y0 = top_y;
    draw_rounded_box(
        canvas,
        x0,
        y0,
        x0 + bw,
        y0 + bh,
        bh as f32 * 0.5,
        Some((bg, 0.96)),
        Some((C_BROWN, 0.92, 3.0)),
    );
    draw_text_line(
        canvas,
        font,
        badge_text,
        x0 as f32 + pad_x as f32,
        y0 as f32 + 27.0,
        scale,
        C_WHITE,
        1.0,
    );
}

fn draw_cyber_status_hud(
    canvas: &mut RgbaImage,
    font: &FontRef<'_>,
    caption: &str,
    expr_key: &str,
) {
    let w = canvas.width() as i32;
    let (label, pct, bar_color) = if caption.contains("过热") || caption.contains("85") || caption.contains("冒烟") {
        ("MOCHI_OS // TEMP 89°C", 0.92f32, C_ALERT)
    } else if caption.contains("电量") || caption.contains("见底") || caption.contains("显存") || expr_key == "exhausted" {
        ("MOCHI_OS // BATTERY 5%", 0.10f32, C_ALERT)
    } else {
        ("MOCHI_OS // OVERCLOCK", 0.88f32, C_MINT_BORDER)
    };

    // Translucent dark-mint frosted HUD bar at top
    draw_rounded_box(
        canvas,
        24,
        20,
        w - 24,
        74,
        16.0,
        Some((C_HUD_BG, 0.84)),
        Some((C_MINT_BORDER, 0.90, 2.5)),
    );
    draw_text_line(canvas, font, label, 42.0, 54.0, 20.0, C_WHITE, 0.96);

    // Mini glowing status progress bar on the right side of the HUD
    let bar_x0 = w - 210;
    let bar_x1 = w - 42;
    let bar_y0 = 38;
    let bar_y1 = 56;
    draw_rounded_box(
        canvas,
        bar_x0,
        bar_y0,
        bar_x1,
        bar_y1,
        9.0,
        Some(([60, 80, 78], 0.95)),
        None,
    );
    let fill_w = (((bar_x1 - bar_x0) as f32) * pct).round().max(16.0) as i32;
    draw_rounded_box(
        canvas,
        bar_x0,
        bar_y0,
        (bar_x0 + fill_w).min(bar_x1),
        bar_y1,
        9.0,
        Some((bar_color, 0.98)),
        None,
    );
}

fn fit_cover_square(src: &DynamicImage, size: u32, zoom: f32) -> RgbaImage {
    let (sw, sh) = src.dimensions();
    let min_side = sw.min(sh) as f32;
    let crop_side = (min_side / zoom.max(1.0)).round().max(32.0) as u32;
    let cx = sw.saturating_sub(crop_side) / 2;
    // Slight upward framing so the character face stays prominent above bottom ribbon
    let cy = ((sh.saturating_sub(crop_side) as f32) * 0.36).round() as u32;
    let cropped = src.crop_imm(cx, cy, crop_side.min(sw - cx), crop_side.min(sh - cy));
    imageops::resize(&cropped.to_rgba8(), size, size, imageops::FilterType::Lanczos3)
}

pub fn generate_meme_card(
    output_dir: impl AsRef<Path>,
    avatar_path: Option<&Path>,
    text: &str,
    expr: &str,
) -> Result<PathBuf> {
    let out_dir = output_dir.as_ref();
    fs::create_dir_all(out_dir)?;

    let caption_clean: String = text.trim().chars().take(18).collect();
    let caption = if caption_clean.is_empty() {
        "Mochi 在线值守中~".to_string()
    } else {
        caption_clean
    };
    let expr_key = normalize_expr_key(expr, &caption);

    let size = 640u32;
    let mut canvas = if let Some(art) = load_expression_art(expr_key, avatar_path) {
        let zoom = match expr_key {
            "shock" | "smug" => 1.08,
            _ => 1.02,
        };
        fit_cover_square(&art, size, zoom)
    } else {
        RgbaImage::from_pixel(size, size, Rgba([C_CREAM[0], C_CREAM[1], C_CREAM[2], 255]))
    };

    // Subtle soft bottom gradient vignette for natural figure-ground separation
    for y in (size - 165)..size {
        let t = (y - (size - 165)) as f32 / 165.0;
        let a = t * t * 0.22;
        for x in 0..size {
            blend_pixel(&mut canvas, x as i32, y as i32, C_BROWN, a);
        }
    }

    // Crisp outer sticker border tuned to mood
    let border_rgb = match expr_key {
        "shock" => C_BLUSH,
        "smug" => C_YUZU_BORDER,
        "exhausted" => [154, 194, 232],
        _ => C_MINT_BORDER,
    };
    draw_rounded_box(
        &mut canvas,
        6,
        6,
        (size - 6) as i32,
        (size - 6) as i32,
        28.0,
        None,
        Some((border_rgb, 0.95, 7.0)),
    );

    let font_bytes = load_cjk_font_bytes().context("load CJK font for meme")?;
    let font = FontRef::try_from_slice(&font_bytes).context("parse CJK font")?;

    // Auto-select MOCHI_OS Cyber Status HUD vs Cute Pill Badge
    let is_cyber_status = [
        "CPU", "cpu", "过热", "冒烟", "显存", "电量", "Token", "token", "宕机", "线程", "bug",
    ]
    .iter()
    .any(|k| caption.contains(k));

    if is_cyber_status {
        draw_cyber_status_hud(&mut canvas, &font, &caption, expr_key);
    } else {
        let (badge_txt, badge_bg) = match expr_key {
            "shock" => ("CPU 85°C", C_BLUSH),
            "exhausted" => ("低电量中", [96, 134, 178]),
            "smug" => ("已拿捏", C_MINT_DARK),
            "typing" => ("8线程赶工", C_MINT_DARK),
            "cta" => ("比心心", C_BLUSH),
            _ => ("Mochi", C_MINT_DARK),
        };
        draw_pill_badge(&mut canvas, &font, badge_txt, (size - 24) as i32, 24, badge_bg);
    }

    // Auto-fit crisp bottom caption inside frosted cream ribbon
    let max_text_w = (size - 108) as f32;
    let mut scale_px = if caption.chars().count() <= 6 {
        50.0
    } else if caption.chars().count() <= 10 {
        44.0
    } else {
        38.0
    };
    let mut lines = wrap_caption(&font, &caption, scale_px, max_text_w);
    while lines.len() > 2 && scale_px > 28.0 {
        scale_px -= 3.0;
        lines = wrap_caption(&font, &caption, scale_px, max_text_w);
    }

    let line_h = (scale_px * 1.24).round();
    let max_line_w = lines
        .iter()
        .map(|l| measure_text_width(&font, l, scale_px))
        .fold(160.0f32, f32::max);
    let block_h = (lines.len() as f32) * line_h;
    let ribbon_h = (block_h + 28.0).round() as i32;
    let ribbon_y1 = (size - 24) as i32;
    let ribbon_y0 = ribbon_y1 - ribbon_h;
    let half_w = ((max_line_w * 0.5) + 34.0).round().min((size as f32) * 0.5 - 24.0) as i32;
    let cx = (size / 2) as i32;

    draw_rounded_box(
        &mut canvas,
        cx - half_w,
        ribbon_y0,
        cx + half_w,
        ribbon_y1,
        22.0,
        Some((C_CREAM, 0.90)),
        Some((C_BROWN, 0.88, 3.5)),
    );

    let first_baseline = ribbon_y0 as f32 + 14.0 + scale_px * 0.86;
    for (idx, line) in lines.iter().enumerate() {
        draw_outlined_centered_text(
            &mut canvas,
            &font,
            line,
            cx as f32,
            first_baseline + (idx as f32) * line_h,
            scale_px,
            C_INK,
            C_WHITE,
            3,
        );
    }

    let stamp = Local::now().format("%Y%m%d_%H%M%S");
    let safe_expr: String = expr_key
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .take(12)
        .collect();
    // Genuine RGB PNG matching `xclip -t image/png`
    let file_path = out_dir.join(format!("yuzu_rs_{stamp}_{safe_expr}.png"));
    DynamicImage::ImageRgba8(canvas)
        .to_rgb8()
        .save_with_format(&file_path, image::ImageFormat::Png)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&file_path, fs::Permissions::from_mode(0o644));
    }
    Ok(file_path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_expressions_and_semantics_to_correct_artwork() {
        assert_eq!(normalize_expr_key("shock", "哈哈"), "shock");
        assert_eq!(normalize_expr_key("blush", "别夸了"), "shock");
        assert_eq!(normalize_expr_key("happy", "CPU过热啦"), "shock");
        assert_eq!(normalize_expr_key("happy", "解码器冒烟中"), "exhausted");
        assert_eq!(normalize_expr_key("tsundere", "拿捏"), "smug");
        assert_eq!(normalize_expr_key("cta", "贴贴"), "cta");
    }

    #[test]
    fn generates_studio_quality_meme_png() {
        if load_cjk_font_bytes().is_err() {
            return;
        }
        let out = std::env::temp_dir().join("mochi_rs_meme_studio_test");
        let path = generate_meme_card(&out, None, "CPU过热到85°C啦", "shock").unwrap();
        assert!(path.exists());
        assert_eq!(path.extension().and_then(|s| s.to_str()), Some("png"));
        let bytes = fs::read(&path).unwrap();
        assert!(bytes.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]));
        assert!(bytes.len() > 8000);
        let _ = fs::remove_dir_all(&out);
    }
}
