//! Pluggable OCR engine trait with zero-Python native `tesseract` TSV bounding-box backend
//! and automatic Dark Mode inversion + contrast normalization for WeChat Dark Theme.

use anyhow::{Context, Result};
use async_trait::async_trait;
use image::{imageops, DynamicImage, GrayImage, Luma};
use std::io::Cursor;
use std::process::Stdio;
use tokio::io::AsyncWriteExt;
use tokio::process::Command;

#[derive(Debug, Clone)]
pub struct OcrLine {
    pub text: String,
    pub score: f32,
    pub left: f32,
    pub top: f32,
    pub right: f32,
    pub bottom: f32,
}

impl OcrLine {
    pub fn cx(&self) -> f32 {
        (self.left + self.right) * 0.5
    }
}

#[async_trait]
pub trait OcrEngine: Send + Sync {
    async fn recognize(&self, img: &DynamicImage) -> Result<Vec<OcrLine>>;

    /// Dedicated single-line sidebar row title OCR (3x upscale + `-l chi_sim --psm 7` by default
    /// in `TesseractOcrEngine`), avoiding `+eng` ASCII hijacking of short CJK chat names.
    async fn recognize_sidebar_title(&self, img: &DynamicImage) -> Result<String> {
        let lines = self.recognize(img).await?;
        Ok(lines
            .iter()
            .map(|l| l.text.trim())
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join(" "))
    }
}

pub const OCR_PAD_PX: u32 = 16;
pub const OCR_SCALE: u32 = 2;

/// Preprocesses a WeChat UI crop for optimal Tesseract CJK LSTM accuracy:
/// - Upscales 2x with sharp CatmullRom bicubic resampling (puts 13px Linux WeChat CJK into Tesseract's ~28px sweet spot).
/// - If dark-mode (mean luminance < 115), inverts to clean black-on-white with contrast stretch.
/// - Adds a white border (`OCR_PAD_PX * OCR_SCALE`).
pub fn preprocess_for_tesseract(img: &DynamicImage) -> DynamicImage {
    preprocess_for_tesseract_scaled(img, OCR_SCALE)
}

/// Configurable-scale version of `preprocess_for_tesseract` (e.g. `scale = 3` for tiny single-line sidebar titles).
pub fn preprocess_for_tesseract_scaled(img: &DynamicImage, scale: u32) -> DynamicImage {
    let scale = scale.max(1);
    let gray = img.to_luma8();
    let (w, h) = gray.dimensions();
    if w == 0 || h == 0 {
        return img.clone();
    }
    let mut sum: u64 = 0;
    let mut count: u64 = 0;
    for y in (0..h).step_by(2) {
        for x in (0..w).step_by(2) {
            sum += gray.get_pixel(x, y)[0] as u64;
            count += 1;
        }
    }
    let mean = sum as f32 / count.max(1) as f32;
    // Detect dark-mode gray/black OR WeChat active green sidebar row (#07C160, white text on green bg)
    let rgb = img.to_rgb8();
    let mut green_bg_px: u64 = 0;
    let mut sample_px: u64 = 0;
    for y in (0..h).step_by(2) {
        for x in (0..w).step_by(2) {
            let p = rgb.get_pixel(x, y);
            sample_px += 1;
            if p[1] >= 130 && (p[1] as i32 - p[0] as i32) >= 50 {
                green_bg_px += 1;
            }
        }
    }
    let is_wechat_green = sample_px > 0 && (green_bg_px * 100 / sample_px) >= 40;
    let is_dark = mean < 115.0 || is_wechat_green;

    let sw = w * scale;
    let sh = h * scale;
    let upscaled = imageops::resize(&gray, sw, sh, imageops::FilterType::CatmullRom);
    let pad = OCR_PAD_PX * scale;
    let mut out = GrayImage::from_pixel(sw + pad * 2, sh + pad * 2, Luma([255]));
    for (x, y, p) in upscaled.enumerate_pixels() {
        let v = if is_wechat_green {
            // WeChat active green row (#07C160, luma ~126) carries white text (luma ~235..255).
            // Map green background directly to pure white (255) and bright white text to pure black (0).
            if p[0] <= 175 {
                255
            } else if p[0] >= 215 {
                0
            } else {
                (((215 - p[0]) as u32 * 255) / 40) as u8
            }
        } else if is_dark {
            let inv = 255u8.saturating_sub(p[0]);
            if inv >= 198 {
                255
            } else if inv <= 88 {
                0
            } else {
                (((inv - 88) as u32 * 255) / 110) as u8
            }
        } else {
            p[0]
        };
        out.put_pixel(x + pad, y + pad, Luma([v]));
    }
    DynamicImage::ImageLuma8(out)
}

/// Zero-Python native OCR backend invoking Linux `tesseract` (`chi_sim+eng`) via stdin/stdout TSV.
pub struct TesseractOcrEngine {
    lang: String,
}

impl Default for TesseractOcrEngine {
    fn default() -> Self {
        Self {
            lang: "chi_sim+eng".into(),
        }
    }
}

#[async_trait]
impl OcrEngine for TesseractOcrEngine {
    async fn recognize(&self, img: &DynamicImage) -> Result<Vec<OcrLine>> {
        let prepared = preprocess_for_tesseract(img);
        let mut png_bytes = Vec::new();
        prepared.write_to(&mut Cursor::new(&mut png_bytes), image::ImageFormat::Png)?;

        let mut child = Command::new("tesseract")
            .env("OMP_THREAD_LIMIT", "1")
            .args(["stdin", "stdout", "-l", &self.lang, "--psm", "6", "tsv"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .context("failed spawning native tesseract binary")?;

        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(&png_bytes).await;
        }
        let out = tokio::time::timeout(std::time::Duration::from_secs(6), child.wait_with_output())
            .await
            .context("tesseract OCR timeout")??;

        let tsv = String::from_utf8_lossy(&out.stdout);
        let pad = (OCR_PAD_PX * OCR_SCALE) as f32;
        let inv_scale = 1.0 / (OCR_SCALE as f32);
        let mut lines = parse_tesseract_tsv(&tsv);
        for l in &mut lines {
            l.left = ((l.left - pad) * inv_scale).max(0.0);
            l.top = ((l.top - pad) * inv_scale).max(0.0);
            l.right = ((l.right - pad) * inv_scale).max(l.left);
            l.bottom = ((l.bottom - pad) * inv_scale).max(l.top);
        }
        Ok(lines)
    }

    async fn recognize_sidebar_title(&self, img: &DynamicImage) -> Result<String> {
        let prepared = preprocess_for_tesseract_scaled(img, 3);
        let mut png_bytes = Vec::new();
        prepared.write_to(&mut Cursor::new(&mut png_bytes), image::ImageFormat::Png)?;

        // Use pure `chi_sim` with `--psm 7` (single text line): natively reads both CJK and
        // Latin/ASCII (e.g. "Mochi 用户", "AI助手") without `+eng` hijacking short CJK names
        // into unrelated English tokens.
        let mut child = Command::new("tesseract")
            .env("OMP_THREAD_LIMIT", "1")
            .args(["stdin", "stdout", "-l", "chi_sim", "--psm", "7"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .context("failed spawning native tesseract binary for sidebar title")?;

        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(&png_bytes).await;
        }
        let out = tokio::time::timeout(std::time::Duration::from_secs(4), child.wait_with_output())
            .await
            .context("tesseract sidebar title OCR timeout")??;

        let text = String::from_utf8_lossy(&out.stdout)
            .lines()
            .map(|l| l.trim())
            .filter(|l| !l.is_empty())
            .collect::<Vec<_>>()
            .join(" ");
        Ok(text)
    }
}

/// Groups word-level Tesseract TSV boxes into line-level `OcrLine` entries.
pub fn parse_tesseract_tsv(tsv: &str) -> Vec<OcrLine> {
    use std::collections::BTreeMap;
    // Key: (block_num, par_num, line_num)
    let mut groups: BTreeMap<(i32, i32, i32), Vec<(String, f32, f32, f32, f32, f32)>> = BTreeMap::new();

    for line in tsv.lines().skip(1) {
        let cols: Vec<&str> = line.split('\t').collect();
        if cols.len() < 12 {
            continue;
        }
        let text = cols[11].trim();
        if text.is_empty() {
            continue;
        }
        let block: i32 = cols[2].parse().unwrap_or(0);
        let par: i32 = cols[3].parse().unwrap_or(0);
        let lnum: i32 = cols[4].parse().unwrap_or(0);
        let left: f32 = cols[6].parse().unwrap_or(0.0);
        let top: f32 = cols[7].parse().unwrap_or(0.0);
        let width: f32 = cols[8].parse().unwrap_or(0.0);
        let height: f32 = cols[9].parse().unwrap_or(0.0);
        let conf: f32 = cols[10].parse().unwrap_or(0.0);
        if conf < 35.0 {
            continue;
        }
        groups
            .entry((block, par, lnum))
            .or_default()
            .push((text.to_string(), conf / 100.0, left, top, left + width, top + height));
    }

    let mut result = Vec::with_capacity(groups.len());
    for (_, words) in groups {
        let mut combined = String::new();
        let mut min_l = f32::MAX;
        let mut min_t = f32::MAX;
        let mut max_r = 0.0f32;
        let mut max_b = 0.0f32;
        let mut score_sum = 0.0f32;
        for (idx, (w, sc, l, t, r, b)) in words.iter().enumerate() {
            if idx > 0 {
                let prev_ascii = combined.chars().last().is_some_and(|c| c.is_ascii_alphanumeric());
                let next_ascii = w.chars().next().is_some_and(|c| c.is_ascii_alphanumeric());
                if prev_ascii && next_ascii {
                    combined.push(' ');
                }
            }
            combined.push_str(w);
            min_l = min_l.min(*l);
            min_t = min_t.min(*t);
            max_r = max_r.max(*r);
            max_b = max_b.max(*b);
            score_sum += *sc;
        }
        if !combined.is_empty() {
            let normalized = collapse_cjk_spaces(&combined);
            result.push(OcrLine {
                text: normalized,
                score: score_sum / words.len() as f32,
                left: min_l,
                top: min_t,
                right: max_r,
                bottom: max_b,
            });
        }
    }
    result.sort_by(|a, b| a.top.partial_cmp(&b.top).unwrap_or(std::cmp::Ordering::Equal));
    result
}

fn is_cjk(c: char) -> bool {
    ('\u{4e00}'..='\u{9fff}').contains(&c)
        || ('\u{3000}'..='\u{303f}').contains(&c)
        || ('\u{ff00}'..='\u{ffef}').contains(&c)
}

fn collapse_cjk_spaces(s: &str) -> String {
    let chars: Vec<char> = s.chars().collect();
    let mut out = String::with_capacity(s.len());
    for (i, &c) in chars.iter().enumerate() {
        if c == ' ' && i > 0 && i + 1 < chars.len() && (is_cjk(chars[i - 1]) || is_cjk(chars[i + 1])) {
            continue;
        }
        out.push(c);
    }
    out.trim().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{Rgb, RgbImage};

    #[test]
    fn dark_mode_crop_auto_inverts_to_light_bg_for_tesseract() {
        let mut dark = RgbImage::from_pixel(40, 20, Rgb([26, 26, 26]));
        for y in 8..12 {
            for x in 18..22 {
                dark.put_pixel(x, y, Rgb([240, 240, 240]));
            }
        }
        let pre = preprocess_for_tesseract(&DynamicImage::ImageRgb8(dark)).to_luma8();
        let pad = OCR_PAD_PX * OCR_SCALE;
        assert_eq!(pre.dimensions(), (40 * OCR_SCALE + pad * 2, 20 * OCR_SCALE + pad * 2));
        // Background + padding become bright white, text becomes solid black
        assert_eq!(pre.get_pixel(0, 0)[0], 255);
        assert_eq!(pre.get_pixel(20 * OCR_SCALE + pad, 10 * OCR_SCALE + pad)[0], 0);
    }

    #[test]
    fn wechat_green_active_row_maps_green_bg_to_white_and_white_text_to_black() {
        let mut green = RgbImage::from_pixel(60, 24, Rgb([7, 193, 96]));
        for y in 8..16 {
            for x in 20..36 {
                green.put_pixel(x, y, Rgb([248, 248, 248]));
            }
        }
        let pre = preprocess_for_tesseract(&DynamicImage::ImageRgb8(green)).to_luma8();
        let pad = OCR_PAD_PX * OCR_SCALE;
        // Green background pixel becomes pure white (255) instead of dark gray
        assert_eq!(pre.get_pixel(4 * OCR_SCALE + pad, 4 * OCR_SCALE + pad)[0], 255);
        // White text on green becomes pure black (0)
        assert_eq!(pre.get_pixel(28 * OCR_SCALE + pad, 12 * OCR_SCALE + pad)[0], 0);
    }
}
