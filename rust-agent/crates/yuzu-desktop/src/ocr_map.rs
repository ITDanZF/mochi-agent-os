//! Sparse-text Tesseract OCR element map (`desktop_ocr_map`) aligned to screenshot `image_px` space.
//! Enables text-only models to "see" UI labels & click coordinates, and lets vision models resolve small text.

use crate::arbitrator::LastViewport;
use anyhow::{Context, Result};
use image::{imageops, DynamicImage, GenericImageView, GrayImage, Luma};
use serde::Serialize;
use std::collections::BTreeMap;
use std::io::Cursor;
use std::process::Stdio;
use tokio::io::AsyncWriteExt;
use tokio::process::Command;

#[derive(Debug, Clone, Serialize)]
pub struct OcrElement {
    pub id: usize,
    pub text: String,
    pub x: f32,
    pub y: f32,
    pub bbox: [f32; 4],
    pub conf: f32,
}

fn preprocess_desktop_crop(img: &DynamicImage) -> (DynamicImage, u32, u32) {
    let gray = img.to_luma8();
    let (w, h) = gray.dimensions();
    if w == 0 || h == 0 {
        return (img.clone(), 1, 0);
    }
    let mut sum = 0u64;
    let mut cnt = 0u64;
    for y in (0..h).step_by(4) {
        for x in (0..w).step_by(4) {
            sum += gray.get_pixel(x, y)[0] as u64;
            cnt += 1;
        }
    }
    let is_dark = (sum as f32 / cnt.max(1) as f32) < 115.0;
    // Scale 2x for small crops, 1x for already large full-screen captures (fast & crisp)
    let scale: u32 = if w.max(h) <= 700 { 2 } else { 1 };
    let pad: u32 = 12 * scale;
    let sw = w * scale;
    let sh = h * scale;
    let base = if scale > 1 {
        imageops::resize(&gray, sw, sh, imageops::FilterType::CatmullRom)
    } else {
        gray
    };
    let mut out = GrayImage::from_pixel(sw + pad * 2, sh + pad * 2, Luma([255]));
    for (x, y, p) in base.enumerate_pixels() {
        let v = if is_dark {
            255u8.saturating_sub(p[0])
        } else {
            p[0]
        };
        out.put_pixel(x + pad, y + pad, Luma([v]));
    }
    (DynamicImage::ImageLuma8(out), scale, pad)
}

/// Runs Tesseract `--psm 11` (sparse desktop text) on `img` (or an optional `region` in `image_px` space)
/// and returns clickable element centers mapped back into the cached `viewport`'s `image_px` coordinate space.
pub async fn extract_ocr_map(
    img: &DynamicImage,
    viewport: LastViewport,
    region_image_px: Option<(u32, u32, u32, u32)>,
) -> Result<Vec<OcrElement>> {
    let (raw_w, raw_h) = img.dimensions();
    let scale_x = viewport.image_width.max(1) as f32 / raw_w.max(1) as f32;
    let scale_y = viewport.image_height.max(1) as f32 / raw_h.max(1) as f32;

    let (crop, reg_raw_x, reg_raw_y) = if let Some((rx, ry, rw, rh)) = region_image_px {
        let x0 = ((rx as f32 / scale_x).floor() as u32).min(raw_w.saturating_sub(1));
        let y0 = ((ry as f32 / scale_y).floor() as u32).min(raw_h.saturating_sub(1));
        let cw = ((rw as f32 / scale_x).ceil() as u32)
            .min(raw_w.saturating_sub(x0))
            .max(16);
        let ch = ((rh as f32 / scale_y).ceil() as u32)
            .min(raw_h.saturating_sub(y0))
            .max(16);
        (img.crop_imm(x0, y0, cw, ch), x0 as f32, y0 as f32)
    } else {
        (img.clone(), 0.0, 0.0)
    };

    let (prepared, up_scale, pad) = preprocess_desktop_crop(&crop);
    let mut png_bytes = Vec::new();
    prepared.write_to(&mut Cursor::new(&mut png_bytes), image::ImageFormat::Png)?;

    let mut child = Command::new("tesseract")
        .env("OMP_THREAD_LIMIT", "1")
        .args(["stdin", "stdout", "-l", "chi_sim+eng", "--psm", "11", "tsv"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .context("无法启动 tesseract 二进制")?;

    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(&png_bytes).await;
    }
    let out = tokio::time::timeout(std::time::Duration::from_secs(8), child.wait_with_output())
        .await
        .context("tesseract OCR 超时")??;
    let tsv = String::from_utf8_lossy(&out.stdout);

    Ok(parse_sparse_tsv(
        &tsv,
        up_scale as f32,
        pad as f32,
        reg_raw_x,
        reg_raw_y,
        scale_x,
        scale_y,
    ))
}

fn parse_sparse_tsv(
    tsv: &str,
    up_scale: f32,
    pad: f32,
    reg_raw_x: f32,
    reg_raw_y: f32,
    scale_x: f32,
    scale_y: f32,
) -> Vec<OcrElement> {
    let mut groups: BTreeMap<(i32, i32, i32), Vec<(String, f32, f32, f32, f32, f32)>> =
        BTreeMap::new();
    for line in tsv.lines().skip(1) {
        let cols: Vec<&str> = line.split('\t').collect();
        if cols.len() < 12 {
            continue;
        }
        let text = cols[11].trim();
        if text.is_empty() {
            continue;
        }
        let conf: f32 = cols[10].parse().unwrap_or(0.0);
        if conf < 38.0 {
            continue;
        }
        let blk: i32 = cols[2].parse().unwrap_or(0);
        let par: i32 = cols[3].parse().unwrap_or(0);
        let ln: i32 = cols[4].parse().unwrap_or(0);
        let l: f32 = cols[6].parse().unwrap_or(0.0);
        let t: f32 = cols[7].parse().unwrap_or(0.0);
        let w: f32 = cols[8].parse().unwrap_or(0.0);
        let h: f32 = cols[9].parse().unwrap_or(0.0);
        groups
            .entry((blk, par, ln))
            .or_default()
            .push((text.to_string(), conf / 100.0, l, t, l + w, t + h));
    }

    let mut elements = Vec::new();
    for (_, words) in groups {
        let mut combined = String::new();
        let mut min_l = f32::MAX;
        let mut min_t = f32::MAX;
        let mut max_r = 0.0f32;
        let mut max_b = 0.0f32;
        let mut conf_sum = 0.0f32;
        for (i, (w, sc, l, t, r, b)) in words.iter().enumerate() {
            if i > 0 {
                let prev_a = combined.chars().last().is_some_and(|c| c.is_ascii_alphanumeric());
                let next_a = w.chars().next().is_some_and(|c| c.is_ascii_alphanumeric());
                if prev_a && next_a {
                    combined.push(' ');
                }
            }
            combined.push_str(w);
            min_l = min_l.min(*l);
            min_t = min_t.min(*t);
            max_r = max_r.max(*r);
            max_b = max_b.max(*b);
            conf_sum += *sc;
        }
        let text = combined.trim().to_string();
        if text.is_empty() {
            continue;
        }
        let raw_l = ((min_l - pad) / up_scale).max(0.0) + reg_raw_x;
        let raw_t = ((min_t - pad) / up_scale).max(0.0) + reg_raw_y;
        let raw_r = ((max_r - pad) / up_scale).max(0.0) + reg_raw_x;
        let raw_b = ((max_b - pad) / up_scale).max(0.0) + reg_raw_y;

        let x0 = (raw_l * scale_x * 10.0).round() / 10.0;
        let y0 = (raw_t * scale_y * 10.0).round() / 10.0;
        let x1 = (raw_r * scale_x * 10.0).round() / 10.0;
        let y1 = (raw_b * scale_y * 10.0).round() / 10.0;

        elements.push(OcrElement {
            id: 0,
            text,
            x: ((x0 + x1) * 5.0).round() / 10.0,
            y: ((y0 + y1) * 5.0).round() / 10.0,
            bbox: [x0, y0, (x1 - x0).max(0.0), (y1 - y0).max(0.0)],
            conf: ((conf_sum / words.len() as f32) * 100.0).round() / 100.0,
        });
    }
    elements.sort_by(|a, b| a.y.partial_cmp(&b.y).unwrap_or(std::cmp::Ordering::Equal));
    for (idx, el) in elements.iter_mut().enumerate() {
        el.id = idx + 1;
    }
    elements
}
