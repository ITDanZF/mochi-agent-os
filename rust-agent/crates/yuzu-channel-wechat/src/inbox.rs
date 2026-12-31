//! Cross-platform WeChat UI vision helpers:
//! - Downsampled block FrameDiff (skips idle Tesseract OCR when pixels haven't changed)
//! - Tight top-right avatar corner unread red-dot detector (avoids red-avatar false positives)
//! - Row-title crop region so driver verifies whitelist BEFORE clicking any row (ZERO blind clicking)
//! - Strict pre-send header title matcher (prevents cross-chat misrouting)

use image::{DynamicImage, GenericImageView, Rgb, RgbImage};
use std::collections::VecDeque;
use yuzu_core::UiGeometryConfig;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnreadBadge {
    pub row_index: usize,
    pub click_x: i32,
    pub click_y: i32,
    /// Bounding box (x, y, w, h) of this row's title text for whitelist pre-check BEFORE clicking.
    pub title_crop: (u32, u32, u32, u32),
    pub red_pixels: u32,
}

/// Fast low-resolution grayscale frame differ to avoid redundant OCR on static screens.
#[derive(Default)]
pub struct FrameDiffer {
    last_grid: Option<Vec<u8>>,
}

impl FrameDiffer {
    const GRID_W: u32 = 32;
    const GRID_H: u32 = 24;

    pub fn compute_grid(img: &DynamicImage) -> Vec<u8> {
        let small = img.thumbnail_exact(Self::GRID_W, Self::GRID_H).to_luma8();
        small.into_raw()
    }

    /// Returns `true` if the frame changed globally (`mean >= min_mean_delta`) OR
    /// locally (at least 3 grid cells shifted by >= 18 luminance, catching short 2-char bubbles immediately).
    pub fn has_changed(&mut self, img: &DynamicImage, min_mean_delta: f32) -> bool {
        let grid = Self::compute_grid(img);
        let changed = match &self.last_grid {
            None => true,
            Some(prev) if prev.len() != grid.len() => true,
            Some(prev) => {
                let mut sum: u64 = 0;
                let mut hot_cells: u32 = 0;
                for (&a, &b) in prev.iter().zip(grid.iter()) {
                    let diff = (a as i32 - b as i32).unsigned_abs();
                    sum += diff as u64;
                    if diff >= 18 {
                        hot_cells += 1;
                    }
                }
                let mean = sum as f32 / grid.len().max(1) as f32;
                mean >= min_mean_delta || hot_cells >= 3
            }
        };
        if changed {
            self.last_grid = Some(grid);
        }
        changed
    }

    pub fn reset(&mut self) {
        self.last_grid = None;
    }
}

/// Dynamically calibrates WeChat UI pane boundaries directly from the live frame:
/// 1) Sidebar right edge & nav rail width: primary from active green row (`#07C160`),
///    fallback from vertical sidebar/chat-pane background step when no green row is visible.
/// 2) Chat header bottom seam (`header_bottom_px`) and input-box top seam (`input_height_px`)
///    from crisp horizontal divider lines across the chat pane.
pub fn calibrate_geometry_from_frame(
    img: &DynamicImage,
    base: &UiGeometryConfig,
) -> UiGeometryConfig {
    let (w, h) = img.dimensions();
    if w < 520 || h < 240 {
        return base.clone();
    }
    let rgb = img.to_rgb8();
    let max_scan_x = ((w as f32 * 0.45) as u32).min(460).min(w.saturating_sub(1));
    let mut col_green = vec![0u32; (max_scan_x + 1) as usize];
    for y in (72..h.saturating_sub(24)).step_by(3) {
        for x in 40..=max_scan_x {
            let p = rgb.get_pixel(x, y);
            let (r, g, b) = (p[0] as i32, p[1] as i32, p[2] as i32);
            if g >= 130 && (g - r) >= 50 && (g - b) >= 25 {
                col_green[x as usize] += 1;
            }
        }
    }

    // Active sidebar row is ~65px tall (~21 sampled rows at step 3); require >= 8 green samples per column.
    // Scan strictly along the FIRST contiguous green band starting at the nav-rail boundary (40..=100)
    // and stop on >= 12 consecutive non-green columns so green outgoing chat bubbles in the right pane
    // can NEVER pull `right_edge` across the sidebar/chat-pane gap!
    let mut left_edge: Option<u32> = None;
    let mut right_edge: Option<u32> = None;
    let mut gap_after_green = 0u32;
    for (x, &cnt) in col_green.iter().enumerate().skip(40) {
        if cnt >= 8 {
            if left_edge.is_none() {
                if x > 104 {
                    // Past the nav-rail zone without seeing a sidebar row: any green here is in the chat pane.
                    break;
                }
                left_edge = Some(x as u32);
            }
            right_edge = Some(x as u32);
            gap_after_green = 0;
        } else if left_edge.is_some() {
            gap_after_green += 1;
            if gap_after_green >= 12 {
                break;
            }
        }
    }

    let mut eff = base.clone();
    if let (Some(lx), Some(rx)) = (left_edge, right_edge) {
        if rx >= lx + 110 && rx <= max_scan_x {
            eff.sidebar_right_px = rx + 1;
            if (44..=96).contains(&lx) {
                eff.nav_rail_width_px = lx;
            }
        }
    } else {
        // Fallback when active green row is scrolled off-screen: detect crisp vertical divider
        // between left session list and right chat pane across x in 170..max_scan_x.
        let mut best_x: Option<(u32, u64)> = None;
        for x in 170..max_scan_x.saturating_sub(4) {
            let mut seam_hits = 0u32;
            let mut seam_score = 0u64;
            let mut total = 0u32;
            for y in (90..h.saturating_sub(40)).step_by(6) {
                total += 1;
                let pl = rgb.get_pixel(x - 1, y);
                let pm = rgb.get_pixel(x, y);
                let pr = rgb.get_pixel(x + 1, y);
                let lum_l = (pl[0] as i32 + pl[1] as i32 + pl[2] as i32) / 3;
                let lum_m = (pm[0] as i32 + pm[1] as i32 + pm[2] as i32) / 3;
                let lum_r = (pr[0] as i32 + pr[1] as i32 + pr[2] as i32) / 3;
                let dl = (lum_m - lum_l).abs();
                let dr = (lum_m - lum_r).abs();
                // Prefer exact 1px divider seam peaking above/below both neighbors, else crisp step
                if (dl >= 6 && dr >= 6) || (lum_l - lum_r).abs() >= 6 && (dl >= 6 || dr >= 6) {
                    seam_hits += 1;
                    seam_score += (dl + dr) as u64;
                }
            }
            if total > 10 && seam_hits * 100 >= total * 72 {
                if best_x.map_or(true, |(_, bs)| seam_score > bs) {
                    best_x = Some((x + 1, seam_score));
                }
            }
        }
        if let Some((div_x, _)) = best_x {
            eff.sidebar_right_px = div_x;
        }
    }

    // Helper: checks if horizontal row `y` across the chat pane is a uniform 1px divider seam
    let pane_x0 = (eff.sidebar_right_px + 24).min(w.saturating_sub(40));
    let pane_x1 = w.saturating_sub(24).max(pane_x0 + 20);
    let is_horizontal_divider = |y: u32| -> bool {
        if y < 4 || y + 4 >= h {
            return false;
        }
        let mut seam_hits = 0u32;
        let mut total = 0u32;
        for x in (pane_x0..pane_x1).step_by(6) {
            total += 1;
            let pa = rgb.get_pixel(x, y - 3);
            let pm = rgb.get_pixel(x, y);
            let pb = rgb.get_pixel(x, y + 3);
            let la = (pa[0] as i32 + pa[1] as i32 + pa[2] as i32) / 3;
            let lm = (pm[0] as i32 + pm[1] as i32 + pm[2] as i32) / 3;
            let lb = (pb[0] as i32 + pb[1] as i32 + pb[2] as i32) / 3;
            if (lm - la).abs() >= 6 && (lm - lb).abs() >= 6 && (la - lb).abs() <= 14 {
                seam_hits += 1;
            }
        }
        total >= 16 && seam_hits * 100 >= total * 72
    };

    // Detect chat header bottom divider (y in 58..=104)
    for y in 58..=104u32.min(h.saturating_sub(120)) {
        if is_horizontal_divider(y) {
            eff.header_bottom_px = y + 1;
            break;
        }
    }

    // Detect input box top divider (y in h-260..=h-105), scanning upward from bottom
    let in_min_y = h.saturating_sub(260).max(eff.header_bottom_px + 120);
    let in_max_y = h.saturating_sub(105);
    if in_max_y > in_min_y {
        for y in (in_min_y..=in_max_y).rev() {
            if is_horizontal_divider(y) {
                eff.input_height_px = h.saturating_sub(y);
                break;
            }
        }
    }

    eff
}

/// Scans the left session sidebar for WeChat unread red badges strictly in the top-right
/// corner of each row's avatar (avoiding red-logo avatar false positives), and returns the
/// row's title crop rect so the caller can OCR and verify whitelist BEFORE clicking.
pub fn detect_unread_badges(img: &DynamicImage, geom: &UiGeometryConfig) -> Vec<UnreadBadge> {
    let (w, h) = img.dimensions();
    let list_left = geom.nav_rail_width_px.min(w.saturating_sub(1));
    let list_right = geom.sidebar_right_px.min((w as f32 * 0.46) as u32).min(w);
    // Calibrated on Linux WeChat 4.1 (856x936): search bar ends at y=80, Row 0 starts at y=81, exact row height=65px
    let list_top = 81u32.min(h.saturating_sub(1));
    let row_h = geom.session_row_height_px.clamp(64, 66);

    if list_right <= list_left + 80 || h <= list_top + row_h {
        return Vec::new();
    }

    let rgb = img.to_rgb8();
    // Strictly target the top-right corner of the 44x44 avatar where WeChat draws the #FA5151 badge.
    // Scan up to list_left + 62 so wider numeric badges ("9", "99", "99+") have their exact right edge measured.
    let badge_x_start = list_left + 34;
    let badge_x_end = (list_left + 62).min(list_right);
    let click_x = ((list_left + list_right) / 2) as i32;

    let mut badges = Vec::new();
    let max_rows = ((h - list_top) / row_h).min(10) as usize;
    for row in 0..max_rows {
        let y0 = list_top + (row as u32) * row_h;
        let y1 = (y0 + 26).min(h);
        let mut red_px = 0u32;
        let mut badge_max_x = 0u32;
        for y in (y0 + 2..y1).step_by(2) {
            for x in (badge_x_start..badge_x_end).step_by(2) {
                let p = rgb.get_pixel(x, y);
                let (r, g, b) = (p[0] as i32, p[1] as i32, p[2] as i32);
                // WeChat unread red badge (#FA5151): bright saturated red, low green & blue
                if r >= 218 && g <= 95 && b <= 95 && (r - g) >= 132 && (r - b) >= 132 {
                    red_px += 1;
                    if x > badge_max_x {
                        badge_max_x = x;
                    }
                }
            }
        }
        // Reject red-background avatar photos (e.g. bright red object/chair filling right half of avatar):
        // genuine WeChat unread dots/pills sit strictly at top-right (y0+2..y0+24), never bleeding continuously
        // into the lower-right avatar interior (y0+28..y0+48).
        let mut lower_avatar_red_px = 0u32;
        let lower_y1 = (y0 + 48).min(h);
        for y in (y0 + 28..lower_y1).step_by(2) {
            for x in (badge_x_start..badge_x_end.min(list_left + 54)).step_by(2) {
                let p = rgb.get_pixel(x, y);
                let (r, g, b) = (p[0] as i32, p[1] as i32, p[2] as i32);
                if r >= 180 && g <= 95 && b <= 95 && (r - g) >= 95 && (r - b) >= 95 {
                    lower_avatar_red_px += 1;
                }
            }
        }
        // Real unread badge is a compact dot/pill (4..=140 sampled pixels) without a huge red avatar photo below it
        if (4..=140).contains(&red_px) && lower_avatar_red_px < 18 {
            // Physically clear the measured red badge right edge (+3px) so numeric pills ("1", "9", "99")
            // never bleed red pixels into the title OCR crop (title text starts cleanly at list_left + 58..60).
            let title_x = (badge_max_x + 3)
                .max(list_left + 57)
                .min(list_right.saturating_sub(1));
            let title_w = list_right.saturating_sub(title_x + 42).max(40);
            let title_y = (y0 + 10).min(h.saturating_sub(1));
            let title_h = 28u32.min(h.saturating_sub(title_y)).max(12);
            badges.push(UnreadBadge {
                row_index: row,
                click_x,
                click_y: (y0 + row_h / 2) as i32,
                title_crop: (title_x, title_y, title_w, title_h),
                red_pixels: red_px,
            });
        }
    }
    badges
}

/// Calibrated per-row sidebar crop geometry for independent per-row OCR (prevents green active row
/// luminance from washing out dark gray inactive rows and avoids cumulative row-height drift).
#[derive(Debug, Clone)]
pub struct SidebarRowCrop {
    pub row_index: usize,
    pub click_x: i32,
    pub click_y: i32,
    pub title_crop: (u32, u32, u32, u32),
    pub preview_crop: (u32, u32, u32, u32),
}

pub fn enumerate_sidebar_rows(img: &DynamicImage, geom: &UiGeometryConfig) -> Vec<SidebarRowCrop> {
    let (w, h) = img.dimensions();
    let list_left = geom.nav_rail_width_px.min(w.saturating_sub(1));
    let list_right = geom.sidebar_right_px.min((w as f32 * 0.46) as u32).min(w);
    // Calibrated pixel-exact on Linux WeChat 4.1: Row 0 spans y=81..145 (exact height 65px)
    let list_top = 81u32.min(h.saturating_sub(1));
    let row_h = 65u32;
    if list_right <= list_left + 100 || h <= list_top + row_h {
        return Vec::new();
    }
    let text_x = (list_left + 57).min(list_right.saturating_sub(1));
    let title_w = list_right.saturating_sub(text_x + 44).max(40);
    let preview_w = list_right.saturating_sub(text_x + 28).max(40);
    let click_x = ((list_left + list_right) / 2) as i32;
    let max_rows = ((h - list_top) / row_h).min(8) as usize;

    let mut rows = Vec::with_capacity(max_rows);
    for r in 0..max_rows {
        let y0 = list_top + (r as u32) * row_h;
        let title_y = (y0 + 7).min(h.saturating_sub(1));
        let title_h = 26u32.min(h.saturating_sub(title_y)).max(12);
        let prev_y = (y0 + 34).min(h.saturating_sub(1));
        let prev_h = 24u32.min(h.saturating_sub(prev_y)).max(12);
        rows.push(SidebarRowCrop {
            row_index: r,
            click_x,
            click_y: (y0 + row_h / 2) as i32,
            title_crop: (text_x, title_y, title_w, title_h),
            preview_crop: (text_x, prev_y, preview_w, prev_h),
        });
    }
    rows
}

/// Returns `true` when a sidebar preview line clearly begins with our own bot header/tag,
/// so preview-diff auto-switching never chases our own outbound replies.
pub fn preview_looks_like_self_reply(preview: &str) -> bool {
    let p = preview.trim();
    if p.is_empty() {
        return true;
    }
    const SELF_PREFIXES: &[&str] = &[
        "【Gemini", "【Mochi", "【DeepSeek", "【OpenAI", "【Claude", "【AI",
        "[Gemini", "[Mochi", "[DeepSeek", "[AI",
    ];
    SELF_PREFIXES.iter().any(|pref| p.starts_with(pref))
}

/// Strips trailing `HH:MM` or `昨天 HH:MM` timestamps that may appear on the right edge of a sidebar row title.
pub fn clean_sidebar_row_title(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let tokens: Vec<&str> = trimmed.split_whitespace().collect();
    let mut keep = tokens.len();
    while keep > 1 {
        let last = tokens[keep - 1];
        let is_clock = last.len() <= 5
            && last.contains(':')
            && last.chars().all(|c| c.is_ascii_digit() || c == ':');
        let is_day = matches!(last, "昨天" | "前天" | "星期一" | "星期二" | "星期三" | "星期四" | "星期五" | "星期六" | "星期日");
        if is_clock || is_day {
            keep -= 1;
        } else {
            break;
        }
    }
    tokens[..keep].join(" ").trim().to_string()
}

/// Normalizes a WeChat header title by stripping spaces and trailing group member counts like `(6)` or `（12）`.
pub fn normalize_chat_title(raw: &str) -> String {
    let mut s = raw.trim().replace(' ', "");
    for (open, close) in [('(', ')'), ('（', '）')] {
        if s.ends_with(close) {
            if let Some(idx) = s.rfind(open) {
                let inner = &s[idx + open.len_utf8()..s.len() - close.len_utf8()];
                if !inner.is_empty() && inner.chars().all(|c| c.is_ascii_digit()) {
                    s = s[..idx].to_string();
                }
            }
        }
    }
    s
}

/// Strict pre-send title match: exact match after removing spaces and trailing group counts.
/// Prevents dangerous partial matches (e.g. `"张三"` will NEVER match `"张三丰"`).
pub fn header_matches_target(header_title: &str, target: &str) -> bool {
    let h = normalize_chat_title(header_title);
    let t = normalize_chat_title(target);
    !h.is_empty() && !t.is_empty() && h == t
}

fn is_sidebar_edge_noise(c: char) -> bool {
    !c.is_alphanumeric() && !('\u{4E00}'..='\u{9FFF}').contains(&c)
}

fn char_levenshtein(a: &str, b: &str) -> usize {
    let av: Vec<char> = a.chars().collect();
    let bv: Vec<char> = b.chars().collect();
    let m = av.len();
    let n = bv.len();
    let mut prev: Vec<usize> = (0..=n).collect();
    let mut curr = vec![0usize; n + 1];
    for i in 1..=m {
        curr[0] = i;
        for j in 1..=n {
            let cost = usize::from(av[i - 1] != bv[j - 1]);
            curr[j] = (prev[j] + 1)
                .min(curr[j - 1] + 1)
                .min(prev[j - 1] + cost);
        }
        std::mem::swap(&mut prev, &mut curr);
    }
    prev[n]
}

/// Checks whether an OCR'd sidebar row title belongs to a whitelisted target.
/// Sidebar rows may truncate long names with `...`, include trailing timestamps like `17:25`,
/// or contain stray leading/trailing punctuation artifacts from OCR.
pub fn sidebar_row_matches_target(row_ocr: &str, target: &str) -> bool {
    let r = normalize_chat_title(row_ocr).to_lowercase();
    let t = normalize_chat_title(target).to_lowercase();
    let t_clean = t.trim_matches(is_sidebar_edge_noise);
    if r.is_empty() || t_clean.is_empty() {
        return false;
    }
    // Strip stray badge edge artifacts, trailing HH:MM time, and ellipsis
    let r_trimmed = r.trim_matches(is_sidebar_edge_noise);
    let r_no_time = r_trimmed.trim_end_matches(|c: char| c.is_ascii_digit() || c == ':');
    let clean = r_no_time
        .trim_end_matches("...")
        .trim_end_matches('…')
        .trim_matches(is_sidebar_edge_noise);
    if clean.is_empty() {
        return false;
    }
    if clean == t_clean {
        return true;
    }
    let clean_len = clean.chars().count();
    let target_len = t_clean.chars().count();
    if clean_len >= 3 && t_clean.starts_with(clean) {
        return true;
    }
    // Controlled 1-char OCR typo tolerance ONLY for longer names (>= 4 chars, length diff <= 1).
    // Short names (<= 3 chars, e.g. "张三" vs "张四" / "张三丰") remain strictly exact.
    if target_len >= 4
        && clean_len >= 4
        && target_len.abs_diff(clean_len) <= 1
        && char_levenshtein(clean, t_clean) <= 1
    {
        return true;
    }
    false
}

/// 4x4x3 RGB signature of a sidebar row's badge-free avatar sub-region (bottom-left 28x28).
pub const AVATAR_SIG_LEN: usize = 48;

/// Extracts a 48-byte RGB signature from the bottom-left 28x28 region of a sidebar row's avatar,
/// physically isolated from the top-right unread red badge corner (`y0+2..y0+28`, `x>=list_left+34`).
pub fn extract_sidebar_avatar_signature(
    img: &DynamicImage,
    geom: &UiGeometryConfig,
    row_index: usize,
) -> Option<[u8; AVATAR_SIG_LEN]> {
    let (w, h) = img.dimensions();
    let list_left = geom.nav_rail_width_px.min(w.saturating_sub(1));
    let list_top = 81u32;
    let row_h = geom.session_row_height_px.clamp(64, 66);
    let y0 = list_top + (row_index as u32) * row_h;
    // Avatar occupies roughly x = list_left + 12..56, y = y0 + 10..54.
    // Bottom-left 28x28 (x = list_left + 12..40, y = y0 + 24..52) never touches the top-right badge.
    let ax = list_left + 12;
    let ay = y0 + 24;
    let aw = 28u32;
    let ah = 28u32;
    if ax + aw > w || ay + ah > h {
        return None;
    }
    let crop = img.crop_imm(ax, ay, aw, ah).to_rgb8();
    let small = image::imageops::resize(&crop, 4, 4, image::imageops::FilterType::Triangle);
    let mut sig = [0u8; AVATAR_SIG_LEN];
    sig.copy_from_slice(small.as_raw());
    Some(sig)
}

/// Mean absolute per-channel RGB distance (`0.0..=255.0`) between two avatar signatures.
pub fn avatar_signature_distance(a: &[u8; AVATAR_SIG_LEN], b: &[u8; AVATAR_SIG_LEN]) -> f32 {
    let sum: u32 = a
        .iter()
        .zip(b.iter())
        .map(|(&x, &y)| x.abs_diff(y) as u32)
        .sum();
    sum as f32 / (AVATAR_SIG_LEN as f32)
}

/// Detects the row index (`0..10`) of the currently highlighted WeChat active green sidebar row.
pub fn detect_active_sidebar_row(img: &DynamicImage, geom: &UiGeometryConfig) -> Option<usize> {
    let (w, h) = img.dimensions();
    let list_left = geom.nav_rail_width_px.min(w.saturating_sub(1));
    let list_right = geom.sidebar_right_px.min((w as f32 * 0.46) as u32).min(w);
    let list_top = 81u32;
    let row_h = geom.session_row_height_px.clamp(64, 66);
    if list_right <= list_left + 90 || h <= list_top + row_h {
        return None;
    }
    let rgb = img.to_rgb8();
    let x_start = list_right.saturating_sub(42).max(list_left + 60);
    let x_end = list_right.saturating_sub(6);
    let max_rows = ((h - list_top) / row_h).min(10) as usize;
    let mut best: Option<(usize, u32)> = None;
    for row in 0..max_rows {
        let y0 = list_top + (row as u32) * row_h;
        let mut green_px = 0u32;
        let mut total_px = 0u32;
        for y in (y0 + 12..(y0 + row_h - 12).min(h)).step_by(4) {
            for x in (x_start..x_end).step_by(4) {
                let p = rgb.get_pixel(x, y);
                let (r, g, b) = (p[0] as i32, p[1] as i32, p[2] as i32);
                total_px += 1;
                if g >= 135 && (g - r) >= 55 && (g - b) >= 20 {
                    green_px += 1;
                }
            }
        }
        if total_px > 0 && green_px * 100 >= total_px * 45 {
            if best.map_or(true, |(_, bh)| green_px > bh) {
                best = Some((row, green_px));
            }
        }
    }
    best.map(|(row, _)| row)
}

/// A detected non-text media object (sticker, animated meme, or photo) masked before OCR.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MaskedMediaBox {
    /// Bounding box in `msg_img` pixels: `(x, y, width, height)`.
    pub rect: (u32, u32, u32, u32),
    /// Horizontal placement inside `msg_img`: `"left"` | `"right"` | `"center"`.
    pub side: String,
    /// Perceptual 64-bit difference hash (dHash) for animation-tolerant deduplication.
    pub dhash: u64,
}

/// A detected valid text bubble kept during pre-OCR segmentation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DetectedTextBubble {
    /// Bounding box in `msg_img` pixels: `(x, y, width, height)`.
    pub rect: (u32, u32, u32, u32),
    /// Horizontal placement inside `msg_img`: `"left"` | `"right"`.
    pub side: String,
}

/// Summary of pre-OCR message-pane segmentation.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BubbleMaskStats {
    pub is_dark_mode: bool,
    pub kept_text_bubbles: usize,
    pub masked_non_text_objects: usize,
    pub media_objects: Vec<MaskedMediaBox>,
    pub text_bubbles: Vec<DetectedTextBubble>,
}

/// Computes a 64-bit perceptual difference hash (9x8 grayscale horizontal gradient).
pub fn compute_dhash(img: &DynamicImage) -> u64 {
    let small = img.thumbnail_exact(9, 8).to_luma8();
    let mut hash = 0u64;
    let mut bit = 0u32;
    for y in 0..8 {
        for x in 0..8 {
            let left = small.get_pixel(x, y)[0];
            let right = small.get_pixel(x + 1, y)[0];
            if right > left {
                hash |= 1u64 << bit;
            }
            bit += 1;
        }
    }
    hash
}

#[inline]
pub fn dhash_hamming(a: u64, b: u64) -> u32 {
    (a ^ b).count_ones()
}

/// Crops the subtitle preview line (e.g. `[动画表情] 我不怕` or `[图片]`) of the currently
/// selected green-highlighted row in WeChat's left session sidebar.
pub fn crop_active_sidebar_preview(img: &DynamicImage, geom: &UiGeometryConfig) -> Option<DynamicImage> {
    let (w, h) = img.dimensions();
    let list_left = geom.nav_rail_width_px.min(w.saturating_sub(1));
    let list_right = geom.sidebar_right_px.min((w as f32 * 0.46) as u32).min(w);
    let list_top = 80u32.min(h.saturating_sub(1));
    let row_h = geom.session_row_height_px.max(66);
    if list_right <= list_left + 90 || h <= list_top + row_h {
        return None;
    }

    let rgb = img.to_rgb8();
    let max_rows = ((h - list_top) / row_h).min(10) as usize;
    let mut best_row: Option<usize> = None;
    let mut best_green = 0u32;

    for row in 0..max_rows {
        let y0 = list_top + (row as u32) * row_h;
        let y1 = (y0 + row_h).min(h);
        let mut green_px = 0u32;
        for y in (y0 + 6..y1.saturating_sub(6)).step_by(4) {
            for x in (list_left + 8..list_right.saturating_sub(8)).step_by(6) {
                let p = rgb.get_pixel(x, y);
                if is_wechat_green_px(p[0], p[1], p[2]) {
                    green_px += 1;
                }
            }
        }
        if green_px > best_green {
            best_green = green_px;
            best_row = Some(row);
        }
    }

    let row = best_row.filter(|_| best_green >= 35)?;
    let y0 = list_top + (row as u32) * row_h;
    let preview_x = (list_left + 53).min(list_right.saturating_sub(1));
    let preview_w = list_right.saturating_sub(preview_x + 10).max(40);
    let preview_y = (y0 + 34).min(h.saturating_sub(1));
    let preview_h = 28u32.min(h.saturating_sub(preview_y)).max(12);
    Some(img.crop_imm(preview_x, preview_y, preview_w, preview_h))
}

#[inline]
fn rgb_luma(r: u8, g: u8, b: u8) -> i32 {
    ((r as i32 * 299) + (g as i32 * 587) + (b as i32 * 114)) / 1000
}

#[inline]
fn rgb_chroma(r: u8, g: u8, b: u8) -> i32 {
    let max_c = r.max(g).max(b) as i32;
    let min_c = r.min(g).min(b) as i32;
    max_c - min_c
}

#[inline]
fn is_wechat_green_px(r: u8, g: u8, b: u8) -> bool {
    let (ri, gi, bi) = (r as i32, g as i32, b as i32);
    gi >= 135 && (gi - ri) >= 24 && (gi - bi) >= 24
}

/// Estimates the dominant chat canvas RGB (WeChat Dark Mode ≈ [28,28,28], Light Mode ≈ [237,237,237])
/// using a quantized 3D histogram over the message pane.
fn estimate_canvas_rgb(rgb: &RgbImage) -> Rgb<u8> {
    let (w, h) = rgb.dimensions();
    let mut buckets: [u32; 64] = [0; 64]; // 64 neutral gray buckets (0..255 in steps of 4)
    let mut sum_r: [u64; 64] = [0; 64];
    let mut sum_g: [u64; 64] = [0; 64];
    let mut sum_b: [u64; 64] = [0; 64];

    for y in (0..h).step_by(3) {
        for x in (0..w).step_by(3) {
            let p = rgb.get_pixel(x, y);
            if rgb_chroma(p[0], p[1], p[2]) <= 12 {
                let luma = rgb_luma(p[0], p[1], p[2]).clamp(0, 255) as usize;
                let idx = (luma / 4).min(63);
                buckets[idx] += 1;
                sum_r[idx] += p[0] as u64;
                sum_g[idx] += p[1] as u64;
                sum_b[idx] += p[2] as u64;
            }
        }
    }

    let mut best_idx = 7usize; // default ~28 (dark mode)
    let mut best_cnt = 0u32;
    for (idx, &cnt) in buckets.iter().enumerate() {
        if cnt > best_cnt {
            best_cnt = cnt;
            best_idx = idx;
        }
    }
    if best_cnt == 0 {
        return Rgb([28, 28, 28]);
    }
    let c = best_cnt as u64;
    Rgb([
        (sum_r[best_idx] / c) as u8,
        (sum_g[best_idx] / c) as u8,
        (sum_b[best_idx] / c) as u8,
    ])
}

/// Fundamental pre-OCR segmentation for WeChat message panes:
/// Finds all connected non-canvas visual objects and masks out every non-text object
/// (stickers, memes, photos, red packets, standalone timestamps) by painting them over with
/// the exact canvas background color BEFORE Tesseract runs.
///
/// Only genuine WeChat left text bubbles (uniform neutral bubble fill) and right outgoing
/// green text bubbles survive into the OCR input image — making sticker OCR hallucinations
/// (like reading dog sticker eyes/nose as "yl / 38 / 二") structurally impossible.
pub fn mask_non_text_bubbles(img: &DynamicImage) -> (DynamicImage, BubbleMaskStats) {
    let rgb = img.to_rgb8();
    let (w, h) = rgb.dimensions();
    if w < 16 || h < 16 {
        return (img.clone(), BubbleMaskStats::default());
    }

    let canvas = estimate_canvas_rgb(&rgb);
    let canvas_luma = rgb_luma(canvas[0], canvas[1], canvas[2]);
    let is_dark = canvas_luma < 115;

    // Downsample 2x2 into a cell grid for fast (<0.3ms), gap-tolerant 4-connected BFS.
    let gw = ((w + 1) / 2) as usize;
    let gh = ((h + 1) / 2) as usize;
    let total = gw * gh;

    // Cell bitflags:
    // bit 0: non-canvas foreground
    // bit 1: left text bubble background
    // bit 2: right WeChat green bubble background
    // bit 3: colorful (non-green) pixel (chroma >= 32)
    // bit 4: bright fill (dark mode luma >= 200)
    let mut flags = vec![0u8; total];

    for gy in 0..gh {
        let py = (gy as u32 * 2).min(h - 1);
        for gx in 0..gw {
            let px = (gx as u32 * 2).min(w - 1);
            let p = rgb.get_pixel(px, py);
            let (r, g, b) = (p[0], p[1], p[2]);
            let luma = rgb_luma(r, g, b);
            let chroma = rgb_chroma(r, g, b);

            let is_canvas_px = chroma <= 10 && (luma - canvas_luma).abs() <= 6;
            if is_canvas_px {
                continue;
            }

            let mut f = 1u8; // foreground
            let is_green = is_wechat_green_px(r, g, b);
            if is_green {
                f |= 4;
            } else {
                let is_left_bg = if is_dark {
                    // Linux WeChat 4.1 dark left bubble is uniform neutral gray (~44..54 on ~28 canvas)
                    chroma <= 12 && luma >= (canvas_luma + 10) && luma <= (canvas_luma + 42)
                } else {
                    // Light mode left bubble is uniform pure white (#FFFFFF on #EDEDED canvas)
                    chroma <= 10 && luma >= 247
                };
                if is_left_bg {
                    f |= 2;
                }
                if chroma >= 32 {
                    f |= 8;
                }
                if is_dark && luma >= 200 {
                    f |= 16;
                }
            }
            flags[gy * gw + gx] = f;
        }
    }

    let mut visited = vec![false; total];
    let mut mask_cell = vec![false; total];
    let mut queue = VecDeque::with_capacity(512);
    let mut stats = BubbleMaskStats {
        is_dark_mode: is_dark,
        kept_text_bubbles: 0,
        masked_non_text_objects: 0,
        media_objects: Vec::new(),
        text_bubbles: Vec::new(),
    };

    for start in 0..total {
        if visited[start] || (flags[start] & 1) == 0 {
            continue;
        }
        visited[start] = true;
        queue.clear();
        queue.push_back(start);
        let mut cells = Vec::with_capacity(128);
        let mut left_bg_cnt = 0usize;
        let mut right_bg_cnt = 0usize;
        let mut colorful_cnt = 0usize;
        let mut bright_cnt = 0usize;
        let mut min_x = gw;
        let mut max_x = 0usize;
        let mut min_y = gh;
        let mut max_y = 0usize;

        while let Some(idx) = queue.pop_front() {
            cells.push(idx);
            let f = flags[idx];
            if (f & 2) != 0 {
                left_bg_cnt += 1;
            }
            if (f & 4) != 0 {
                right_bg_cnt += 1;
            }
            if (f & 8) != 0 {
                colorful_cnt += 1;
            }
            if (f & 16) != 0 {
                bright_cnt += 1;
            }
            let x = idx % gw;
            let y = idx / gw;
            min_x = min_x.min(x);
            max_x = max_x.max(x);
            min_y = min_y.min(y);
            max_y = max_y.max(y);

            if x > 0 {
                let n = idx - 1;
                if !visited[n] && (flags[n] & 1) != 0 {
                    visited[n] = true;
                    queue.push_back(n);
                }
            }
            if x + 1 < gw {
                let n = idx + 1;
                if !visited[n] && (flags[n] & 1) != 0 {
                    visited[n] = true;
                    queue.push_back(n);
                }
            }
            if y > 0 {
                let n = idx - gw;
                if !visited[n] && (flags[n] & 1) != 0 {
                    visited[n] = true;
                    queue.push_back(n);
                }
            }
            if y + 1 < gh {
                let n = idx + gw;
                if !visited[n] && (flags[n] & 1) != 0 {
                    visited[n] = true;
                    queue.push_back(n);
                }
            }
        }

        let area = cells.len();
        let bw = max_x - min_x + 1;
        let bh = max_y - min_y + 1;
        let left_ratio = left_bg_cnt as f32 / area as f32;
        let right_ratio = right_bg_cnt as f32 / area as f32;
        let colorful_ratio = colorful_cnt as f32 / area as f32;
        let bright_ratio = bright_cnt as f32 / area as f32;

        let px_x = ((min_x as u32) * 2).min(w.saturating_sub(1));
        let px_y = ((min_y as u32) * 2).min(h.saturating_sub(1));
        let px_w = ((bw as u32) * 2).min(w.saturating_sub(px_x));
        let px_h = ((bh as u32) * 2).min(h.saturating_sub(px_y));

        let is_left_edge = px_x <= 48 && (px_x as f32 / w.max(1) as f32) <= 0.22;
        let is_valid_bubble = bw >= 10
            && bh >= 6
            && (right_ratio >= 0.35
                || (is_left_edge
                    && left_ratio >= 0.35
                    && colorful_ratio <= 0.18
                    && (!is_dark || bright_ratio <= 0.38)));

        if is_valid_bubble {
            stats.kept_text_bubbles += 1;
            let side = if right_ratio >= 0.35 { "right" } else { "left" };
            stats.text_bubbles.push(DetectedTextBubble {
                rect: (px_x, px_y, px_w, px_h),
                side: side.into(),
            });
        } else {
            if area >= 64 {
                // Count substantial masked objects (stickers, images, media cards)
                stats.masked_non_text_objects += 1;
                if px_w >= 52 && px_h >= 52 {
                    let left_ratio = px_x as f32 / w.max(1) as f32;
                    let right_ratio = (px_x + px_w) as f32 / w.max(1) as f32;
                    let side = if right_ratio > 0.72 && left_ratio > 0.25 {
                        "right"
                    } else if left_ratio < 0.38 {
                        "left"
                    } else {
                        "center"
                    };
                    let crop = img.crop_imm(px_x, px_y, px_w, px_h);
                    stats.media_objects.push(MaskedMediaBox {
                        rect: (px_x, px_y, px_w, px_h),
                        side: side.into(),
                        dhash: compute_dhash(&crop),
                    });
                }
            }
            for idx in cells {
                let cx = idx % gw;
                let cy = idx / gw;
                // Dilate mask by 1 cell (2px) to cleanly erase anti-aliased sticker borders
                let y0 = cy.saturating_sub(1);
                let y1 = (cy + 1).min(gh - 1);
                let x0 = cx.saturating_sub(1);
                let x1 = (cx + 1).min(gw - 1);
                for my in y0..=y1 {
                    for mx in x0..=x1 {
                        mask_cell[my * gw + mx] = true;
                    }
                }
            }
        }
    }

    let mut out = rgb;
    for y in 0..h {
        let gy = (y / 2) as usize;
        for x in 0..w {
            let gx = (x / 2) as usize;
            if mask_cell[gy * gw + gx] {
                out.put_pixel(x, y, canvas);
            }
        }
    }

    stats.media_objects.sort_by_key(|m| m.rect.1);
    stats.text_bubbles.sort_by_key(|b| b.rect.1);
    (DynamicImage::ImageRgb8(out), stats)
}

/// Visual voice bubble detected directly from WeChat message-pane pixels (independent of full-page OCR).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DetectedVoiceBubble {
    pub side: &'static str,
    pub rect: (u32, u32, u32, u32),
    pub has_unread_red_dot: bool,
    /// Center `(x, y)` in `msg_img` of Linux WeChat 4.1's inline `转文字` pill button (if visible).
    pub transcribe_pill_center: Option<(u32, u32)>,
}

/// Pixel-exact detector for Linux WeChat 4.1 voice bubbles in `msg_img`:
/// 1) Right-side green voice bubbles (`30..=52px` tall) so our own voice replies advance `turn_anchor`.
/// 2) Left-side inbound voice bubbles (`30..=50px` tall) anchored by WeChat's unmistakable unread red dot
///    and/or inline `转文字` pill button — catches short 1"–5" voice bubbles even when full-page Tesseract skips them!
pub fn detect_voice_bubbles_in_msg_pane(msg_img: &DynamicImage) -> Vec<DetectedVoiceBubble> {
    let rgb = msg_img.to_rgb8();
    let (w, h) = rgb.dimensions();
    if w < 180 || h < 60 {
        return Vec::new();
    }
    let canvas = estimate_canvas_rgb(&rgb);
    let canvas_luma = rgb_luma(canvas[0], canvas[1], canvas[2]);

    let mut out: Vec<DetectedVoiceBubble> = Vec::new();

    // 1. Detect right-side WeChat green single-row voice bubbles (height 30..=52px, width >= 60px)
    let right_x0 = w / 2;
    let mut y = 0u32;
    while y < h {
        let mut row_min_x = u32::MAX;
        let mut row_max_x = 0u32;
        let mut gcnt = 0u32;
        for x in (right_x0..w).step_by(2) {
            let p = rgb.get_pixel(x, y);
            if is_wechat_green_px(p[0], p[1], p[2]) {
                gcnt += 2;
                row_min_x = row_min_x.min(x);
                row_max_x = row_max_x.max(x);
            }
        }
        if gcnt >= 56 && row_max_x >= w.saturating_sub(36) {
            let by0 = y;
            let mut bx0 = row_min_x;
            let mut bx1 = row_max_x;
            while y + 1 < h {
                y += 1;
                let mut cnt = 0u32;
                let mut rmin = u32::MAX;
                let mut rmax = 0u32;
                for x in (right_x0..w).step_by(2) {
                    let p = rgb.get_pixel(x, y);
                    if is_wechat_green_px(p[0], p[1], p[2]) {
                        cnt += 2;
                        rmin = rmin.min(x);
                        rmax = rmax.max(x);
                    }
                }
                if cnt >= 40 {
                    bx0 = bx0.min(rmin);
                    bx1 = bx1.max(rmax);
                } else {
                    break;
                }
            }
            let bh = y.saturating_sub(by0);
            let bw = bx1.saturating_sub(bx0) + 1;
            if (30..=52).contains(&bh) && bw >= 60 {
                out.push(DetectedVoiceBubble {
                    side: "right",
                    rect: (bx0, by0, bw, bh),
                    has_unread_red_dot: false,
                    transcribe_pill_center: None,
                });
            }
        }
        y += 1;
    }

    // 2. Detect left-side inbound voice bubbles anchored by unread red dot and/or inline `转文字` pill
    let is_left_bubble_px = |x: u32, yy: u32| -> bool {
        let p = rgb.get_pixel(x, yy);
        let luma = rgb_luma(p[0], p[1], p[2]);
        let chroma = rgb_chroma(p[0], p[1], p[2]);
        chroma <= 18 && (luma - canvas_luma).abs() >= 9
    };

    let left_scan_max = (w * 48 / 100).min(270);
    let mut ly = 0u32;
    while ly < h {
        let mut span_start: Option<u32> = None;
        let mut span_end = 0u32;
        let mut gap = 0u32;
        for x in 2..left_scan_max {
            if is_left_bubble_px(x, ly) {
                if span_start.is_none() {
                    if x > 24 {
                        break;
                    }
                    span_start = Some(x);
                }
                span_end = x;
                gap = 0;
            } else if span_start.is_some() {
                gap += 1;
                if gap >= 5 {
                    break;
                }
            }
        }
        let Some(mut bx0) = span_start else {
            ly += 1;
            continue;
        };
        let mut bx1 = span_end;
        if bx1.saturating_sub(bx0) < 52 {
            ly += 1;
            continue;
        }
        let by0 = ly;
        while ly + 1 < h {
            ly += 1;
            let mut s0: Option<u32> = None;
            let mut s1 = 0u32;
            let mut g2 = 0u32;
            for x in 2..left_scan_max {
                if is_left_bubble_px(x, ly) {
                    if s0.is_none() {
                        if x > 24 {
                            break;
                        }
                        s0 = Some(x);
                    }
                    s1 = x;
                    g2 = 0;
                } else if s0.is_some() {
                    g2 += 1;
                    if g2 >= 5 {
                        break;
                    }
                }
            }
            if let Some(a) = s0 {
                if s1.saturating_sub(a) >= 44 {
                    bx0 = bx0.min(a);
                    bx1 = bx1.max(s1);
                    continue;
                }
            }
            break;
        }
        let bh = ly.saturating_sub(by0);
        let bw = bx1.saturating_sub(bx0) + 1;
        if (30..=50).contains(&bh) && (56..=260).contains(&bw) {
            let rx0 = bx1.saturating_sub(2);
            let rx1 = (bx1 + 22).min(w);
            let ry0 = (by0 + 6).min(h);
            let ry1 = (by0 + bh).saturating_sub(6).min(h);
            let mut red_px = 0u32;
            for ry in ry0..ry1 {
                for rx in rx0..rx1 {
                    let p = rgb.get_pixel(rx, ry);
                    let (r, g, b) = (p[0] as i32, p[1] as i32, p[2] as i32);
                    if r >= 165 && g <= 95 && b <= 95 && (r - g) >= 80 {
                        red_px += 1;
                    }
                }
            }
            let has_unread_red_dot = (3..=50).contains(&red_px);

            let px0 = (bx1 + 8).min(w);
            let px1 = (bx1 + 98).min(w);
            let py0 = (by0 + 4).min(h);
            let py1 = (by0 + bh).saturating_sub(4).min(h);
            let mut pill_min_x = u32::MAX;
            let mut pill_max_x = 0u32;
            let mut pill_min_y = u32::MAX;
            let mut pill_max_y = 0u32;
            let mut pill_px = 0u32;
            for py in py0..py1 {
                for px in px0..px1 {
                    let p = rgb.get_pixel(px, py);
                    let luma = rgb_luma(p[0], p[1], p[2]);
                    let chroma = rgb_chroma(p[0], p[1], p[2]);
                    if chroma <= 18 && (luma - canvas_luma).abs() >= 8 {
                        pill_min_x = pill_min_x.min(px);
                        pill_max_x = pill_max_x.max(px);
                        pill_min_y = pill_min_y.min(py);
                        pill_max_y = pill_max_y.max(py);
                        pill_px += 1;
                    }
                }
            }
            let transcribe_pill_center = if pill_px >= 280 && pill_max_x > pill_min_x && pill_max_y > pill_min_y {
                let pw = pill_max_x - pill_min_x + 1;
                let ph = pill_max_y - pill_min_y + 1;
                if (36..=88).contains(&pw) && (16..=32).contains(&ph) {
                    Some(((pill_min_x + pill_max_x) / 2, (pill_min_y + pill_max_y) / 2))
                } else {
                    None
                }
            } else {
                None
            };

            if has_unread_red_dot || transcribe_pill_center.is_some() {
                out.push(DetectedVoiceBubble {
                    side: "left",
                    rect: (bx0, by0, bw, bh),
                    has_unread_red_dot,
                    transcribe_pill_center,
                });
            }
        }
        ly += 1;
    }

    out.sort_by_key(|v| v.rect.1);
    out
}

/// Fast (<0.2ms) pixel detector for Linux WeChat 4.1 centered timestamp dividers
/// (e.g. `14:26`, `昨天 23:31`, `星期一 23:31`, `12月28日 23:31`) inside the UNMASKED `msg_img`.
pub fn detect_timestamp_bands_in_msg_pane(msg_img: &DynamicImage) -> Vec<(u32, u32, u32, u32)> {
    let rgb = msg_img.to_rgb8();
    let (w, h) = rgb.dimensions();
    if w < 180 || h < 60 {
        return Vec::new();
    }
    let canvas = estimate_canvas_rgb(&rgb);
    let canvas_luma = rgb_luma(canvas[0], canvas[1], canvas[2]);

    let left_end = (w * 20 / 100).max(24);
    let right_start = (w * 80 / 100).min(w.saturating_sub(24));
    let center_start = (w * 24 / 100).max(left_end);
    let center_end = (w * 76 / 100).min(right_start);
    if center_end <= center_start + 24 {
        return Vec::new();
    }

    let is_fg = |x: u32, y: u32| -> bool {
        let p = rgb.get_pixel(x, y);
        let luma = rgb_luma(p[0], p[1], p[2]);
        let chroma = rgb_chroma(p[0], p[1], p[2]);
        chroma > 14 || (luma - canvas_luma).abs() >= 10
    };

    let mut row_spans: Vec<Option<(u32, u32)>> = vec![None; h as usize];
    for y in 2..h.saturating_sub(2) {
        let mut margin_fg = 0u32;
        for x in (4..left_end).step_by(3) {
            if is_fg(x, y) {
                margin_fg += 1;
                if margin_fg > 1 {
                    break;
                }
            }
        }
        if margin_fg > 1 {
            continue;
        }
        for x in (right_start..w.saturating_sub(4)).step_by(3) {
            if is_fg(x, y) {
                margin_fg += 1;
                if margin_fg > 1 {
                    break;
                }
            }
        }
        if margin_fg > 1 {
            continue;
        }

        let mut min_x = u32::MAX;
        let mut max_x = 0u32;
        let mut center_fg = 0u32;
        let mut colorful = 0u32;
        for x in center_start..center_end {
            let p = rgb.get_pixel(x, y);
            let luma = rgb_luma(p[0], p[1], p[2]);
            let chroma = rgb_chroma(p[0], p[1], p[2]);
            if (luma - canvas_luma).abs() >= 10 {
                if chroma > 24 {
                    colorful += 1;
                } else {
                    center_fg += 1;
                    min_x = min_x.min(x);
                    max_x = max_x.max(x);
                }
            }
        }
        if center_fg >= 4 && colorful <= 2 && max_x > min_x {
            row_spans[y as usize] = Some((min_x, max_x));
        }
    }

    let mut bands = Vec::new();
    let mut y = 0usize;
    while y < row_spans.len() {
        let Some((mut bx0, mut bx1)) = row_spans[y] else {
            y += 1;
            continue;
        };
        let by0 = y;
        let mut by1 = y;
        let mut gap = 0usize;
        y += 1;
        while y < row_spans.len() {
            if let Some((lx, rx)) = row_spans[y] {
                bx0 = bx0.min(lx);
                bx1 = bx1.max(rx);
                by1 = y;
                gap = 0;
            } else {
                gap += 1;
                if gap > 2 {
                    break;
                }
            }
            y += 1;
        }
        let bh = (by1 - by0 + 1) as u32;
        let bw = bx1.saturating_sub(bx0) + 1;
        if (7..=28).contains(&bh) && bw >= 18 && bw <= (w * 56 / 100) {
            let pad_x = 12u32;
            let pad_y = 6u32;
            let cx = bx0.saturating_sub(pad_x);
            let cy = (by0 as u32).saturating_sub(pad_y);
            let cw = (bw + pad_x * 2).min(w.saturating_sub(cx));
            let ch = (bh + pad_y * 2).min(h.saturating_sub(cy));
            bands.push((cx, cy, cw, ch));
        }
    }
    bands
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{Rgb, RgbImage};

    #[test]
    fn header_match_allows_group_count_but_blocks_prefix_collisions() {
        assert!(header_matches_target("文件传输助手", "文件传输助手"));
        assert!(header_matches_target("研发交流群 (6)", "研发交流群"));
        assert!(header_matches_target("研发交流群（12）", "研发交流群"));
        assert!(!header_matches_target("张三丰", "张三"));
        assert!(!header_matches_target("", "文件传输助手"));
    }

    #[test]
    fn sidebar_row_matcher_rejects_non_whitelist_service_accounts() {
        assert!(sidebar_row_matches_target("文件传输助手 11:05", "文件传输助手"));
        assert!(sidebar_row_matches_target("研发交流群", "研发交流群"));
        assert!(!sidebar_row_matches_target("深圳社保 17:25", "文件传输助手"));
        assert!(!sidebar_row_matches_target("雀巢专业在线", "研发交流群"));
        assert!(!sidebar_row_matches_target("爱婴岛官方", "研发交流群"));
    }

    #[test]
    fn detects_top_right_unread_dot_and_ignores_center_red_avatar() {
        let mut rgb = RgbImage::from_pixel(900, 640, Rgb([30, 30, 30]));
        let geom = UiGeometryConfig::default();

        // Row 0: a red avatar centered at [list_left+12..list_left+32, y0+30..y0+54] -> NOT an unread badge
        let row0_y = 80u32;
        for y in row0_y + 30..row0_y + 54 {
            for x in geom.nav_rail_width_px + 12..geom.nav_rail_width_px + 32 {
                rgb.put_pixel(x, y, Rgb([235, 45, 45]));
            }
        }

        // Row 1: genuine WeChat unread red badge at top-right corner of avatar
        let row1_y = 80u32 + 66u32;
        let badge_x = geom.nav_rail_width_px + 38;
        for y in row1_y + 6..row1_y + 18 {
            for x in badge_x..badge_x + 12 {
                rgb.put_pixel(x, y, Rgb([250, 81, 81]));
            }
        }

        let img = DynamicImage::ImageRgb8(rgb.clone());
        let badges = detect_unread_badges(&img, &geom);
        assert_eq!(badges.len(), 1);
        assert_eq!(badges[0].row_index, 1);

        let mut differ = FrameDiffer::default();
        assert!(differ.has_changed(&img, 1.2));
        assert!(!differ.has_changed(&img, 1.2));

        // Simulate a small 2-char dark-mode bubble appearing in message pane (localized change < 1.2 global mean)
        let mut rgb_bubble = rgb;
        for y in 360..405 {
            for x in 360..465 {
                rgb_bubble.put_pixel(x, y, Rgb([90, 90, 90]));
            }
        }
        let img_bubble = DynamicImage::ImageRgb8(rgb_bubble);
        assert!(differ.has_changed(&img_bubble, 1.2));
        assert!(!differ.has_changed(&img_bubble, 1.2));
    }

    #[test]
    fn masks_colorful_and_bw_stickers_while_preserving_dark_text_bubbles() {
        // Dark mode canvas (28,28,28)
        let mut rgb = RgbImage::from_pixel(420, 380, Rgb([28, 28, 28]));

        // 1. Left incoming text bubble ("相信你"): neutral gray (48,48,48) + white text strokes
        for y in 20..58 {
            for x in 14..100 {
                rgb.put_pixel(x, y, Rgb([48, 48, 48]));
            }
        }
        for y in 32..46 {
            for x in 26..86 {
                if (x + y) % 4 == 0 {
                    rgb.put_pixel(x, y, Rgb([225, 225, 225]));
                }
            }
        }

        // 2. Colorful Shiba Inu sticker (fur + cream + dark eyes/nose lines)
        for y in 80..190 {
            for x in 20..140 {
                let c = if y < 120 {
                    Rgb([255, 232, 173]) // golden fur
                } else if y < 165 {
                    Rgb([255, 247, 211]) // cream snout
                } else {
                    Rgb([245, 245, 245]) // white outline
                };
                rgb.put_pixel(x, y, c);
            }
        }

        // 3. Monochrome white-background panda sticker (熊猫头)
        for y in 205..285 {
            for x in 20..110 {
                let c = if (x + y) % 9 == 0 {
                    Rgb([20, 20, 20])
                } else {
                    Rgb([245, 245, 245])
                };
                rgb.put_pixel(x, y, c);
            }
        }

        // 4. Right outgoing WeChat green text bubble
        for y in 300..350 {
            for x in 170..405 {
                rgb.put_pixel(x, y, Rgb([52, 208, 140]));
            }
        }
        for y in 316..334 {
            for x in 190..385 {
                if (x + y) % 5 == 0 {
                    rgb.put_pixel(x, y, Rgb([15, 25, 20]));
                }
            }
        }

        let (masked, stats) = mask_non_text_bubbles(&DynamicImage::ImageRgb8(rgb));
        assert!(stats.is_dark_mode);
        assert_eq!(stats.kept_text_bubbles, 2); // left gray bubble + right green bubble
        assert_eq!(stats.masked_non_text_objects, 2); // shiba sticker + bw panda sticker
        assert_eq!(stats.media_objects.len(), 2);
        assert_eq!(stats.media_objects[0].side, "left");
        assert_eq!(stats.media_objects[1].side, "left");

        let out = masked.to_rgb8();
        // Left text bubble background & white text strokes both preserved
        assert_eq!(*out.get_pixel(50, 38), Rgb([225, 225, 225]));
        assert_eq!(*out.get_pixel(51, 38), Rgb([48, 48, 48]));
        // Right green bubble background & dark text strokes both preserved
        assert_eq!(*out.get_pixel(250, 320), Rgb([15, 25, 20]));
        assert_eq!(*out.get_pixel(251, 320), Rgb([52, 208, 140]));
        // Shiba sticker & B&W panda sticker completely painted over with dark canvas (28,28,28)
        assert_eq!(*out.get_pixel(70, 120), Rgb([28, 28, 28]));
        assert_eq!(*out.get_pixel(60, 240), Rgb([28, 28, 28]));
    }

    #[test]
    fn calibrates_narrow_dragged_sidebar_right_edge_from_active_green_row() {
        let mut rgb = RgbImage::from_pixel(887, 640, Rgb([25, 25, 25]));
        // Draw active WeChat green sidebar row spanning x=64..258, y=81..146
        for y in 81..146 {
            for x in 64..258 {
                rgb.put_pixel(x, y, Rgb([7, 193, 96]));
            }
        }
        let base = UiGeometryConfig::default();
        assert_eq!(base.sidebar_right_px, 312);
        let eff = calibrate_geometry_from_frame(&DynamicImage::ImageRgb8(rgb), &base);
        assert_eq!(eff.sidebar_right_px, 258);
        assert_eq!(eff.nav_rail_width_px, 64);
    }

    #[test]
    fn calibrates_vertical_and_horizontal_dividers_without_green_row() {
        let mut rgb = RgbImage::from_pixel(960, 820, Rgb([25, 25, 25]));
        // Sidebar slightly lighter dark gray (#202020 = 32) up to x=275, divider line at x=275 (#383838 = 56)
        for y in 0..820 {
            for x in 64..275 {
                rgb.put_pixel(x, y, Rgb([32, 32, 32]));
            }
            rgb.put_pixel(275, y, Rgb([56, 56, 56]));
        }
        // Chat header horizontal divider at y=86 and input divider at y=640 (input_h = 180)
        for x in 276..960 {
            rgb.put_pixel(x, 86, Rgb([48, 48, 48]));
            rgb.put_pixel(x, 640, Rgb([48, 48, 48]));
        }
        let eff = calibrate_geometry_from_frame(&DynamicImage::ImageRgb8(rgb), &UiGeometryConfig::default());
        assert_eq!(eff.sidebar_right_px, 276);
        assert_eq!(eff.header_bottom_px, 87);
        assert_eq!(eff.input_height_px, 180);
    }

    #[test]
    fn green_outgoing_chat_bubble_never_corrupts_sidebar_right_edge() {
        let mut rgb = RgbImage::from_pixel(962, 860, Rgb([30, 30, 30]));
        // Active sidebar row spanning x=61..259, y=81..146
        for y in 81..146 {
            for x in 61..259 {
                rgb.put_pixel(x, y, Rgb([7, 193, 96]));
            }
        }
        // Long green outgoing message bubble inside the chat pane spanning x=395..780 (crossing 0.45*w=432!)
        for y in 200..440 {
            for x in 395..780 {
                rgb.put_pixel(x, y, Rgb([40, 181, 97]));
            }
        }
        let eff = calibrate_geometry_from_frame(&DynamicImage::ImageRgb8(rgb), &UiGeometryConfig::default());
        assert_eq!(eff.nav_rail_width_px, 61);
        assert_eq!(eff.sidebar_right_px, 259);
    }

    #[test]
    fn detects_left_voice_bubble_with_red_dot_and_pill_plus_right_green_voice_bubble() {
        let mut rgb = RgbImage::from_pixel(575, 638, Rgb([30, 30, 31]));
        for y in 100..137 {
            for x in 8..180 {
                rgb.put_pixel(x, y, Rgb([44, 44, 45]));
            }
        }
        for y in 490..527 {
            for x in 410..574 {
                rgb.put_pixel(x, y, Rgb([40, 181, 97]));
            }
        }
        for y in 588..625 {
            for x in 6..105 {
                rgb.put_pixel(x, y, Rgb([44, 44, 45]));
            }
        }
        for y in 604..609 {
            for x in 106..111 {
                rgb.put_pixel(x, y, Rgb([235, 70, 70]));
            }
        }
        for y in 596..618 {
            for x in 118..170 {
                rgb.put_pixel(x, y, Rgb([41, 41, 42]));
            }
        }

        let found = detect_voice_bubbles_in_msg_pane(&DynamicImage::ImageRgb8(rgb));
        assert_eq!(found.len(), 2);
        assert_eq!(found[0].side, "right");
        assert_eq!(found[0].rect.1, 490);
        assert_eq!(found[1].side, "left");
        assert_eq!(found[1].rect.1, 588);
        assert!(found[1].has_unread_red_dot);
        assert_eq!(found[1].transcribe_pill_center, Some((143, 606)));
    }

    #[test]
    fn records_short_left_text_bubbles_in_mask_stats_for_targeted_ocr_rescue() {
        let mut rgb = RgbImage::from_pixel(310, 640, Rgb([30, 30, 31]));
        for y in 490..526 {
            for x in 148..308 {
                rgb.put_pixel(x, y, Rgb([40, 181, 97]));
            }
        }
        for y in 589..625 {
            for x in 8..78 {
                rgb.put_pixel(x, y, Rgb([44, 44, 45]));
            }
        }
        let (_, stats) = mask_non_text_bubbles(&DynamicImage::ImageRgb8(rgb));
        assert_eq!(stats.text_bubbles.len(), 2);
        assert_eq!(stats.text_bubbles[0].side, "right");
        assert_eq!(stats.text_bubbles[1].side, "left");
        assert!(stats.text_bubbles[1].rect.1 >= 588 && stats.text_bubbles[1].rect.1 <= 592);
    }

    #[test]
    fn right_side_gray_meme_caption_pill_is_never_classified_as_left_text_bubble() {
        let mut rgb = RgbImage::from_pixel(560, 400, Rgb([30, 30, 31]));
        for y in 220..250 {
            for x in 420..490 {
                rgb.put_pixel(x, y, Rgb([48, 48, 49]));
            }
        }
        for y in 300..336 {
            for x in 10..80 {
                rgb.put_pixel(x, y, Rgb([44, 44, 45]));
            }
        }
        let (_, stats) = mask_non_text_bubbles(&DynamicImage::ImageRgb8(rgb));
        assert_eq!(stats.text_bubbles.len(), 1);
        assert_eq!(stats.text_bubbles[0].side, "left");
        assert!(stats.text_bubbles[0].rect.0 <= 12);
    }

    #[test]
    fn detects_centered_timestamp_bands_and_ignores_side_bubbles() {
        let mut rgb = RgbImage::from_pixel(320, 400, Rgb([30, 30, 31]));
        for y in 60..96 {
            for x in 10..130 {
                rgb.put_pixel(x, y, Rgb([44, 44, 45]));
            }
        }
        for y in 150..162 {
            for x in (125..195).step_by(3) {
                rgb.put_pixel(x, y, Rgb([130, 130, 130]));
            }
        }
        for y in 280..292 {
            for x in (142..178).step_by(3) {
                rgb.put_pixel(x, y, Rgb([130, 130, 130]));
            }
        }
        let bands = detect_timestamp_bands_in_msg_pane(&DynamicImage::ImageRgb8(rgb));
        assert_eq!(bands.len(), 2);
        assert!(bands[0].1 <= 150 && bands[0].1 + bands[0].3 >= 162);
        assert!(bands[1].1 <= 280 && bands[1].1 + bands[1].3 >= 292);
    }

    #[test]
    fn numeric_unread_badge_title_crop_clears_badge_right_edge() {
        let mut rgb = RgbImage::from_pixel(938, 860, Rgb([30, 30, 30]));
        let mut geom = UiGeometryConfig::default();
        geom.nav_rail_width_px = 61;
        geom.sidebar_right_px = 259;
        geom.session_row_height_px = 65;
        // Draw numeric red badge "9" on row 1 (y=152..166, x=101..115)
        for y in 152..=166 {
            for x in 101..=115 {
                rgb.put_pixel(x, y, Rgb([250, 81, 81]));
            }
        }
        let badges = detect_unread_badges(&DynamicImage::ImageRgb8(rgb), &geom);
        assert_eq!(badges.len(), 1);
        assert_eq!(badges[0].row_index, 1);
        // title_x must clear x=115 by at least +2px (>= 117) so red arc never bleeds into OCR
        assert!(
            badges[0].title_crop.0 >= 118,
            "expected title_x >= 118 to clear numeric badge ending at 115, got {}",
            badges[0].title_crop.0
        );
    }

    #[test]
    fn sidebar_row_matcher_handles_edge_quotes_case_and_bounded_long_name_typos() {
        // Real production bug: leading apostrophe from badge edge + missing space
        assert!(sidebar_row_matches_target("'Mochi用户", "Mochi 用户"));
        assert!(sidebar_row_matches_target("‘mochi用户’", "Mochi 用户"));
        assert!(sidebar_row_matches_target("Mochi 用户 15:31", "Mochi 用户"));
        // 1-char OCR typo on >= 4-char name allowed
        assert!(sidebar_row_matches_target("项目开发群廷", "项目开发群体"));
        assert!(sidebar_row_matches_target("文件传输助于", "文件传输助手"));
        // Short names (<= 3 chars) stay strictly exact (NEVER cross-match strangers!)
        assert!(sidebar_row_matches_target("小美", "小美"));
        assert!(!sidebar_row_matches_target("张四", "张三"));
        assert!(!sidebar_row_matches_target("张三丰", "张三"));
        assert!(!sidebar_row_matches_target("公众号", "小美"));
    }

    #[test]
    fn sidebar_avatar_signature_is_invariant_to_top_right_red_badge_and_detects_active_row() {
        let mut geom = UiGeometryConfig::default();
        geom.nav_rail_width_px = 61;
        geom.sidebar_right_px = 259;
        geom.session_row_height_px = 65;

        let mut clean = RgbImage::from_pixel(938, 860, Rgb([30, 30, 30]));
        // Draw distinctive colorful avatar on row 1 (x=73..117, y=156..200)
        for y in 156..200 {
            for x in 73..117 {
                clean.put_pixel(x, y, Rgb([210, 140, 60]));
            }
        }
        // Highlight row 1 as active green on the right side of the sidebar
        for y in 146..211 {
            for x in 120..258 {
                clean.put_pixel(x, y, Rgb([7, 193, 96]));
            }
        }
        let clean_img = DynamicImage::ImageRgb8(clean.clone());
        assert_eq!(detect_active_sidebar_row(&clean_img, &geom), Some(1));
        let sig_clean = extract_sidebar_avatar_signature(&clean_img, &geom, 1).unwrap();

        // Now draw a big red numeric badge in the top-right corner of row 1's avatar
        let mut badged = clean.clone();
        for y in 150..168 {
            for x in 101..118 {
                badged.put_pixel(x, y, Rgb([250, 81, 81]));
            }
        }
        let badged_img = DynamicImage::ImageRgb8(badged);
        let sig_badged = extract_sidebar_avatar_signature(&badged_img, &geom, 1).unwrap();
        assert_eq!(avatar_signature_distance(&sig_clean, &sig_badged), 0.0);

        // Distinct row 2 dark avatar must have large distance
        let sig_other = extract_sidebar_avatar_signature(&clean_img, &geom, 2).unwrap();
        assert!(avatar_signature_distance(&sig_clean, &sig_other) > 30.0);
    }

    #[test]
    fn red_background_avatar_photo_does_not_trigger_false_unread_badge() {
        let mut rgb = RgbImage::from_pixel(938, 860, Rgb([30, 30, 30]));
        let mut geom = UiGeometryConfig::default();
        geom.nav_rail_width_px = 61;
        geom.sidebar_right_px = 259;
        geom.session_row_height_px = 65;
        // Row 0: red background inside the avatar photo extending continuously down y=90..130, x=95..114
        for y in 90..130 {
            for x in 95..114 {
                rgb.put_pixel(x, y, Rgb([235, 55, 55]));
            }
        }
        // Row 1: genuine compact top-right unread badge (y=152..166, x=101..115) with neutral gray avatar below
        for y in 152..=166 {
            for x in 101..=115 {
                rgb.put_pixel(x, y, Rgb([250, 81, 81]));
            }
        }
        let badges = detect_unread_badges(&DynamicImage::ImageRgb8(rgb), &geom);
        assert_eq!(badges.len(), 1);
        assert_eq!(badges[0].row_index, 1);
    }
}
