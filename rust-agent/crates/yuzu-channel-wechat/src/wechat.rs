//! Pure Rust WeChat 4.1 `ChannelDriver` implementation:
//! - Single-Writer `UiActor` serializes all X11 reads & writes
//! - Downsampled FrameDiff avoids idle OCR CPU burn
//! - Left-sidebar unread red-dot scanning switches into whitelisted chats automatically
//! - Strict pre-send header OCR verification aborts on mismatch (ZERO cross-chat misrouting)
//! - Multi-message batch extraction per chat (never drops burst messages)

use crate::actor::{UiActorHandle, UiJob};
use crate::inbox::{
    avatar_signature_distance, calibrate_geometry_from_frame, clean_sidebar_row_title,
    crop_active_sidebar_preview, detect_active_sidebar_row, detect_timestamp_bands_in_msg_pane,
    detect_unread_badges, detect_voice_bubbles_in_msg_pane, dhash_hamming, enumerate_sidebar_rows,
    extract_sidebar_avatar_signature, header_matches_target, mask_non_text_bubbles,
    preview_looks_like_self_reply, sidebar_row_matches_target, FrameDiffer, UnreadBadge,
    AVATAR_SIG_LEN,
};
use crate::ocr::{OcrEngine, OcrLine, TesseractOcrEngine};
use crate::x11::{
    capture_root_region_bg, capture_wechat_image_viewer_hd, capture_wechat_voice_playback_wav,
    capture_window_bg, click_abs_screen, click_window_rel, find_wechat_window,
    fit_wechat_window_to_screen, get_display_geometry, paste_image_and_send, paste_text_and_send,
    press_escape_key, read_clipboard_text, record_and_send_voice_wav, right_click_window_rel,
    search_and_open_chat, window_needs_auto_fit, WindowRect,
};
use anyhow::{bail, Result};
use async_trait::async_trait;
use chrono::Local;
use image::GenericImageView;
use serde::Serialize;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};
use tracing::{info, warn};
use yuzu_core::{
    ActionIntent, ActionReceipt, CanonicalEvent, ChannelCapabilities, ChannelDriver, ContentBlock,
    DriverHealth, DriverStatus, ThreadKind, UiGeometryConfig, VisibleThreadSummary,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WeChatState {
    Ready,
    LoginRequired,
    NotRunning,
}

impl From<WeChatState> for DriverStatus {
    fn from(s: WeChatState) -> Self {
        match s {
            WeChatState::Ready => DriverStatus::Ready,
            WeChatState::LoginRequired => DriverStatus::LoginRequired,
            WeChatState::NotRunning => DriverStatus::NotRunning,
        }
    }
}

fn is_false(v: &bool) -> bool {
    !*v
}

#[derive(Debug, Clone, Serialize)]
pub struct ChatMessage {
    pub side: String, // "left" | "center" | "right"
    pub text: String,
    pub score: f32,
    pub top: f32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub image_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub media_dhash: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file_ext: Option<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub is_voice_transcript: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub link_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub link_title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sent_time_label: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct WeChatSnapshot {
    pub state: WeChatState,
    pub active_chat_title: String,
    pub messages: Vec<ChatMessage>,
    pub unread_badges: Vec<(i32, i32)>,
    pub skipped_idle_ocr: bool,
}

struct DriverRuntimeInner {
    ocr: Arc<dyn OcrEngine>,
    geom: UiGeometryConfig,
    inbound_media_dir: PathBuf,
    inbound_files_dir: PathBuf,
    whitelist: RwLock<HashSet<String>>,
    owner_channels: RwLock<HashSet<String>>,
    visible_sidebar: RwLock<Vec<(VisibleThreadSummary, i32, i32)>>,
    last_sidebar_previews: Mutex<HashMap<String, String>>,
    learned_avatars: Mutex<HashMap<String, [u8; AVATAR_SIG_LEN]>>,
    known_wechat_files: Mutex<HashSet<PathBuf>>,
    clicked_undownloaded_cards: Mutex<HashSet<String>>,
    transcribed_voice_keys: Mutex<HashSet<String>>,
    copied_card_keys: Mutex<HashSet<String>>,
    differ: Mutex<FrameDiffer>,
    last_full_ocr: Mutex<Option<Instant>>,
    last_auto_fit: Mutex<Option<Instant>>,
    last_health: RwLock<DriverHealth>,
}

impl DriverRuntimeInner {
    const LOGIN_MARKERS: &'static [&'static str] = &[
        "扫码登录",
        "进入微信",
        "切换账号",
        "手机确认登录",
        "登录微信",
        "登录",
    ];

    fn now_str() -> String {
        Local::now().format("%Y-%m-%d %H:%M:%S").to_string()
    }

    fn assert_whitelisted(&self, target: &str) -> Result<()> {
        let guard = self.whitelist.read().expect("whitelist lock poisoned");
        if !guard.iter().any(|w| header_matches_target(target, w)) {
            bail!("安全拦截：目标会话 `{target}` 不在白名单中，已拒绝操作");
        }
        Ok(())
    }

    fn match_whitelist_canonical(&self, header_title: &str) -> Option<String> {
        let guard = self.whitelist.read().expect("whitelist lock poisoned");
        guard
            .iter()
            .find(|w| header_matches_target(header_title, w))
            .cloned()
    }

    fn crop_header_region(
        &self,
        img: &image::DynamicImage,
        geom: &UiGeometryConfig,
    ) -> (image::DynamicImage, u32, u32) {
        let (w, h) = img.dimensions();
        let header_left = geom.sidebar_right_px.min((w as f32 * 0.45) as u32);
        // Linux WeChat 4.1 top window controls (pin/min/max/close) occupy y=0..36;
        // chat title text sits cleanly inside y=38..86, excluding the 3 right-side header icons (💬⌄ 📞 ⋯, ~168px).
        let header_top = geom.header_top_px.max(38).min(h.saturating_sub(24));
        let header_bottom = geom
            .header_bottom_px
            .min((h as f32 * 0.14) as u32)
            .max(header_top + 36)
            .min(h);
        let crop_x = (header_left + 4).min(w.saturating_sub(16));
        let crop_w = w.saturating_sub(crop_x + 168).max(40);
        let crop_h = header_bottom.saturating_sub(header_top).max(20);
        let crop = img.crop_imm(crop_x, header_top, crop_w, crop_h);
        (crop, header_left, header_bottom)
    }

    fn extract_header_title(lines: &[OcrLine], crop_width: u32) -> String {
        let max_left = (crop_width as f32) * 0.55;
        lines
            .iter()
            .filter(|l| l.left <= max_left)
            .map(|l| l.text.trim())
            .find(|t| !t.is_empty() && !t.contains("搜一搜") && t.chars().count() >= 2)
            .or_else(|| {
                lines
                    .iter()
                    .map(|l| l.text.trim())
                    .find(|t| !t.is_empty() && !t.contains("搜一搜"))
            })
            .unwrap_or("")
            .to_string()
    }

    async fn read_header_only(&self, win: u32, rect: WindowRect) -> Result<(WeChatState, String)> {
        let img = capture_window_bg(win, rect)?;
        let (w, _h) = img.dimensions();
        if w < 520 {
            return Ok((WeChatState::LoginRequired, String::new()));
        }
        let eff_geom = calibrate_geometry_from_frame(&img, &self.geom);
        let (header_img, _, _) = self.crop_header_region(&img, &eff_geom);
        let hw = header_img.width();
        let header_lines = self.ocr.recognize(&header_img).await.unwrap_or_default();
        if Self::looks_like_login(&header_lines) && header_lines.len() <= 2 {
            return Ok((WeChatState::LoginRequired, String::new()));
        }
        let title = Self::extract_header_title(&header_lines, hw);
        Ok((WeChatState::Ready, title))
    }

    async fn capture_snapshot(&self, force_ocr: bool) -> Result<WeChatSnapshot> {
        let Some((win, mut rect)) = find_wechat_window()? else {
            self.update_health(DriverStatus::NotRunning, "", "未检测到运行中的微信窗口");
            return Ok(WeChatSnapshot {
                state: WeChatState::NotRunning,
                active_chat_title: String::new(),
                messages: Vec::new(),
                unread_badges: Vec::new(),
                skipped_idle_ocr: false,
            });
        };

        // Gentle active window self-healing (60s cooldown so it never fights manual dragging):
        // only triggers when an already-logged-in window is abnormally tiny, oversized, or clipped off-screen.
        if rect.width >= 520 {
            let cooldown_ok = self
                .last_auto_fit
                .lock()
                .expect("auto_fit lock")
                .map_or(true, |t| t.elapsed() >= Duration::from_secs(60));
            if cooldown_ok {
                if let Ok((sw, sh)) = get_display_geometry().await {
                    if window_needs_auto_fit(rect, sw, sh) {
                        *self.last_auto_fit.lock().expect("auto_fit lock") = Some(Instant::now());
                        if let Ok(new_rect) = fit_wechat_window_to_screen(win).await {
                            info!(
                                old = %format!("{}x{}@({},{})", rect.width, rect.height, rect.x, rect.y),
                                new = %format!("{}x{}@({},{})", new_rect.width, new_rect.height, new_rect.x, new_rect.y),
                                screen = %format!("{sw}x{sh}"),
                                "auto-fitted abnormal/off-screen WeChat window for optimal OCR"
                            );
                            self.differ.lock().expect("differ lock").reset();
                            if let Ok(Some((_, refreshed))) = find_wechat_window() {
                                rect = refreshed;
                            } else {
                                rect = new_rect;
                            }
                        }
                    }
                }
            }
        }

        let img = capture_window_bg(win, rect)?;
        let (w, h) = img.dimensions();
        if w < 520 {
            self.update_health(DriverStatus::LoginRequired, "", "检测到微信登录窗口，请扫码登录");
            return Ok(WeChatSnapshot {
                state: WeChatState::LoginRequired,
                active_chat_title: String::new(),
                messages: Vec::new(),
                unread_badges: Vec::new(),
                skipped_idle_ocr: false,
            });
        }

        // Skip redundant OCR when screen is visually unchanged (saves CPU on idle screens)
        let frame_changed = self.differ.lock().expect("differ lock").has_changed(&img, 1.2);
        let stale = self
            .last_full_ocr
            .lock()
            .expect("ocr ts lock")
            .map_or(true, |t| t.elapsed() >= Duration::from_secs(15));
        if !force_ocr && !frame_changed && !stale {
            let active = self.last_health.read().expect("health lock").active_thread.clone();
            self.update_health(DriverStatus::Ready, &active, "画面静止跳过 OCR");
            return Ok(WeChatSnapshot {
                state: WeChatState::Ready,
                active_chat_title: active,
                messages: Vec::new(),
                unread_badges: Vec::new(),
                skipped_idle_ocr: true,
            });
        }

        let eff_geom = calibrate_geometry_from_frame(&img, &self.geom);
        let active_sidebar_row = detect_active_sidebar_row(&img, &eff_geom);
        let badges: Vec<UnreadBadge> = detect_unread_badges(&img, &eff_geom);
        // STRICT WHITELIST PRE-CHECK BEFORE CLICKING:
        // Only record unread badge click coordinates whose row title OCR matches an enabled whitelist entry
        // AND skip the already-active green row (prevents red-avatar false clicks / row-shift misclicks!).
        let mut whitelisted_unread_coords: Vec<(i32, i32)> = Vec::new();
        if !badges.is_empty() {
            let wl_snapshot: Vec<String> = self
                .whitelist
                .read()
                .expect("whitelist lock")
                .iter()
                .cloned()
                .collect();
            let avatar_snapshot: HashMap<String, [u8; AVATAR_SIG_LEN]> = self
                .learned_avatars
                .lock()
                .expect("learned_avatars lock")
                .clone();
            for b in &badges {
                if active_sidebar_row == Some(b.row_index) {
                    continue;
                }
                let (cx, cy, cw, ch) = b.title_crop;
                let row_img = img.crop_imm(cx, cy, cw, ch);
                let row_title = self
                    .ocr
                    .recognize_sidebar_title(&row_img)
                    .await
                    .unwrap_or_default();
                let title_matched = wl_snapshot
                    .iter()
                    .any(|w| sidebar_row_matches_target(&row_title, w));
                let mut avatar_match_target: Option<(String, f32)> = None;
                if !title_matched && !avatar_snapshot.is_empty() {
                    if let Some(row_sig) =
                        extract_sidebar_avatar_signature(&img, &eff_geom, b.row_index)
                    {
                        for w in &wl_snapshot {
                            if let Some(known_sig) = avatar_snapshot.get(w) {
                                let dist = avatar_signature_distance(&row_sig, known_sig);
                                if dist <= 8.0
                                    && avatar_match_target
                                        .as_ref()
                                        .map_or(true, |(_, best_d)| dist < *best_d)
                                {
                                    avatar_match_target = Some((w.clone(), dist));
                                }
                            }
                        }
                    }
                }
                let matched = title_matched || avatar_match_target.is_some();
                let match_via = if title_matched {
                    "title"
                } else if avatar_match_target.is_some() {
                    "avatar"
                } else {
                    "none"
                };
                info!(
                    row = b.row_index,
                    row_title = %row_title,
                    matched = matched,
                    match_via = match_via,
                    avatar_target = ?avatar_match_target,
                    "inspected sidebar unread badge"
                );
                if matched {
                    whitelisted_unread_coords.push((b.click_x, b.click_y));
                }
            }
        }
        let mut unread_coords = whitelisted_unread_coords;

        let (header_img, header_left, header_bottom) = self.crop_header_region(&img, &eff_geom);
        let hw = header_img.width();
        let header_lines = self.ocr.recognize(&header_img).await.unwrap_or_default();
        if Self::looks_like_login(&header_lines) && header_lines.len() <= 2 {
            self.update_health(DriverStatus::LoginRequired, "", "等待扫码登录");
            return Ok(WeChatSnapshot {
                state: WeChatState::LoginRequired,
                active_chat_title: String::new(),
                messages: Vec::new(),
                unread_badges: Vec::new(),
                skipped_idle_ocr: false,
            });
        }

        let title = Self::extract_header_title(&header_lines, hw);

        // Learn badge-free sidebar avatar signature whenever the big right-pane header confirms
        // we are inside a whitelisted chat (zero-OCR secondary identification for future unreads).
        if let Some(active_canon) = self.match_whitelist_canonical(&title) {
            if let Some(active_row) = detect_active_sidebar_row(&img, &eff_geom) {
                if let Some(sig) = extract_sidebar_avatar_signature(&img, &eff_geom, active_row) {
                    let mut map = self.learned_avatars.lock().expect("learned_avatars lock");
                    let is_new = map
                        .get(&active_canon)
                        .map_or(true, |old| avatar_signature_distance(old, &sig) > 3.0);
                    map.insert(active_canon.clone(), sig);
                    if is_new {
                        info!(
                            target = %active_canon,
                            row = active_row,
                            "learned badge-free sidebar avatar fingerprint for whitelisted chat"
                        );
                    }
                }
            }
        }

        // Refresh calibrated per-row 3rd-person global sidebar snapshot + Preview-Diff Auto-Switch
        // (catches whitelisted chats whose preview changed even WITHOUT a red dot, e.g. phone-read sync!)
        self.refresh_visible_sidebar(&img, &badges, &eff_geom).await;
        {
            let active_canon = self.match_whitelist_canonical(&title);
            let wl_list: Vec<String> = self
                .whitelist
                .read()
                .expect("whitelist lock")
                .iter()
                .cloned()
                .collect();
            let sb = self.visible_sidebar.read().expect("sidebar lock").clone();
            let mut prev_map = self.last_sidebar_previews.lock().expect("preview lock");
            for (row, cx, cy) in sb {
                let Some(canon) = wl_list
                    .iter()
                    .find(|w| sidebar_row_matches_target(&row.title, w))
                    .cloned()
                else {
                    continue;
                };
                if is_self_chat_target(&canon) {
                    continue;
                }
                let p = row.preview.trim().to_string();
                let is_active = active_canon.as_deref() == Some(canon.as_str());
                if is_active {
                    if !p.is_empty() {
                        prev_map.insert(canon, p);
                    }
                    continue;
                }
                if !p.is_empty() && !preview_looks_like_self_reply(&p) {
                    let changed = prev_map.get(&canon).map(|old| old != &p).unwrap_or(true);
                    if changed {
                        info!(
                            target = %canon,
                            preview = %p,
                            "sidebar preview changed without red dot; scheduling inspection click"
                        );
                        prev_map.insert(canon, p);
                        if !unread_coords.iter().any(|&(_, ey)| (ey - cy).abs() < 20) {
                            unread_coords.push((cx, cy));
                        }
                    }
                } else if !p.is_empty() {
                    prev_map.insert(canon, p);
                }
            }
        }

        let msg_top = header_bottom;
        let msg_left = (header_left + 60).min(w.saturating_sub(120));
        let msg_w = w.saturating_sub(msg_left + 68).max(160);
        let input_h = eff_geom.input_height_px.clamp(110, 260);
        let msg_h = h.saturating_sub(msg_top + input_h).max(120);
        let msg_img = img.crop_imm(msg_left, msg_top, msg_w, msg_h);

        // Fundamental pre-OCR bubble segmentation: mask out stickers, memes, photos, and
        // standalone timestamps so Tesseract ONLY sees genuine WeChat text bubbles.
        let (masked_msg_img, mask_stats) = mask_non_text_bubbles(&msg_img);
        if mask_stats.masked_non_text_objects > 0 {
            info!(
                kept_bubbles = mask_stats.kept_text_bubbles,
                masked_media = mask_stats.masked_non_text_objects,
                dark_mode = mask_stats.is_dark_mode,
                "masked non-text stickers/media before message-pane OCR"
            );
        }
        let msg_lines = self.ocr.recognize(&masked_msg_img).await.unwrap_or_default();
        let rgb = masked_msg_img.to_rgb8();

        let pane_w = msg_w.max(1) as f32;
        let mut messages = Vec::with_capacity(msg_lines.len());
        for line in msg_lines {
            // Defense-in-depth post-OCR sanity filter against residual non-text noise
            let line_h = (line.bottom - line.top).max(0.0);
            if line_h < 7.0 || line_h > 46.0 {
                continue;
            }
            // Drop any residual OCR fragment whose box overlaps a detected media/photo object
            // (prevents screenshot internals like "3.0M / &HSB" from leaking into text OCR!)
            let overlaps_media = mask_stats.media_objects.iter().any(|m| {
                let (mx, my, mw, mh) = m.rect;
                let mx0 = (mx as f32) - 6.0;
                let my0 = (my as f32) - 6.0;
                let mx1 = (mx + mw) as f32 + 6.0;
                let my1 = (my + mh) as f32 + 6.0;
                line.right >= mx0 && line.left <= mx1 && line.bottom >= my0 && line.top <= my1
            });
            if overlaps_media {
                continue;
            }
            let has_cjk = line
                .text
                .chars()
                .any(|c| ('\u{4e00}'..='\u{9fff}').contains(&c));
            if !has_cjk && line.text.chars().count() <= 3 && line.score < 0.62 {
                continue;
            }

            let left_ratio = line.left / pane_w;
            let right_ratio = line.right / pane_w;
            let cx_ratio = line.cx() / pane_w;
            let is_green_bubble = Self::has_wechat_green_bg(&rgb, &line);
            let side = if is_green_bubble || (right_ratio > 0.78 && left_ratio > 0.30) {
                "right"
            } else if cx_ratio > 0.42 && cx_ratio < 0.58 && (right_ratio - left_ratio) < 0.25 {
                "center"
            } else {
                "left"
            };
            messages.push(ChatMessage {
                side: side.into(),
                text: line.text,
                score: line.score,
                top: line.top,
                image_path: None,
                media_dhash: None,
                file_path: None,
                file_name: None,
                file_ext: None,
                is_voice_transcript: false,
                link_url: None,
                link_title: None,
                sent_time_label: None,
            });
        }

        let is_whitelisted_chat = self.match_whitelist_canonical(&title).is_some();
        let mut active_sidebar_preview = self
            .visible_sidebar
            .read()
            .expect("sidebar lock")
            .iter()
            .find(|(s, _, _)| sidebar_row_matches_target(&s.title, &title))
            .map(|(s, _, _)| s.preview.trim().to_string())
            .unwrap_or_default();
        if active_sidebar_preview.is_empty() && is_whitelisted_chat {
            if let Some(preview_crop) = crop_active_sidebar_preview(&img, &eff_geom) {
                if let Ok(preview_lines) = self.ocr.recognize(&preview_crop).await {
                    active_sidebar_preview = preview_lines
                        .iter()
                        .map(|l| l.text.trim())
                        .filter(|s| !s.is_empty())
                        .collect::<Vec<_>>()
                        .join(" ");
                }
            }
        }
        let sidebar_media_hint = if active_sidebar_preview.contains("动画表情")
            || active_sidebar_preview.contains("表情")
            || active_sidebar_preview.contains("图片")
        {
            active_sidebar_preview.clone()
        } else {
            String::new()
        };

        let last_right_top_before_media = messages
            .iter()
            .filter(|m| m.side == "right" && !m.text.trim().is_empty())
            .map(|m| m.top)
            .fold(-1.0_f32, f32::max);
        let mut extracted_link_in_snapshot = false;

        // Integrate masked non-text media objects (stickers, animated memes, photos, link cards, mini-programs)
        // into the unified top-to-bottom timeline.
        if !mask_stats.media_objects.is_empty() {
            let _ = std::fs::create_dir_all(&self.inbound_media_dir);
            let last_left_media_idx = mask_stats
                .media_objects
                .iter()
                .rposition(|m| m.side == "left");
            let last_right_media_top = mask_stats
                .media_objects
                .iter()
                .filter(|m| m.side == "right")
                .map(|m| m.rect.1 as f32)
                .fold(last_right_top_before_media, f32::max);

            for (idx, media) in mask_stats.media_objects.iter().enumerate() {
                if media.side == "right" {
                    messages.push(ChatMessage {
                        side: "right".into(),
                        text: format!("[己方图片:{:016x}]", media.dhash),
                        score: 1.0,
                        top: media.rect.1 as f32,
                        image_path: None,
                        media_dhash: Some(media.dhash),
                        file_path: None,
                        file_name: None,
                        file_ext: None,
                        is_voice_transcript: false,
                        link_url: None,
                        link_title: None,
                sent_time_label: None,
                    });
                } else if media.side == "left" {
                    let (mx, my, mw, mh) = media.rect;
                    // Pure geometric guard: a media bubble clipped at the top edge (`my <= 4`) is an
                    // older image partially scrolled off-screen; never emit it as a brand-new message.
                    if my <= 4 && mh < 220 {
                        continue;
                    }
                    let is_latest_left_media = Some(idx) == last_left_media_idx;
                    let is_after_last_reply = (my as f32) > last_right_media_top;
                    let kind = classify_left_media_card(
                        &active_sidebar_preview,
                        mw,
                        mh,
                        is_latest_left_media && is_after_last_reply,
                    );

                    // Stage 3A: Honest Mini-Program notice (never click/open Mini-Program runtime)
                    if kind == LeftMediaKind::MiniProgram && is_whitelisted_chat {
                        let card_title = clean_card_title_from_preview(&active_sidebar_preview);
                        let notice = if card_title.is_empty() {
                            "[小程序卡片] 对方转发了一个微信小程序（当前桌面端暂不支持自动打开小程序内部页面，可请对方截图或复制关键文字发我）".to_string()
                        } else {
                            format!("[小程序卡片] 对方转发了微信小程序「{card_title}」（当前桌面端暂不支持自动打开小程序内部页面，可请对方截图或复制关键文字发我）")
                        };
                        messages.push(ChatMessage {
                            side: "left".into(),
                            text: notice,
                            score: 1.0,
                            top: my as f32,
                            image_path: None,
                            media_dhash: Some(media.dhash),
                            file_path: None,
                            file_name: None,
                            file_ext: None,
                            is_voice_transcript: false,
                            link_url: None,
                            link_title: None,
                sent_time_label: None,
                        });
                        continue;
                    }

                    // Stage 3B: Official Account / Third-Party Share Card -> OCR-anchored right-click `复制链接`
                    if kind == LeftMediaKind::LinkCard && is_whitelisted_chat {
                        let card_key = format!("{}::card::{:016x}", title, media.dhash);
                        let should_try_copy = self
                            .copied_card_keys
                            .lock()
                            .expect("copied_card_keys lock")
                            .insert(card_key);
                        if should_try_copy {
                            let click_x = (msg_left + mx + mw / 2) as i32;
                            let click_y = (msg_top + my + mh / 2) as i32;
                            match self
                                .right_click_and_select_menu(
                                    win,
                                    rect,
                                    click_x,
                                    click_y,
                                    &["复制链接", "复制网址", "Copy Link"],
                                )
                                .await
                            {
                                Ok(true) => {
                                    tokio::time::sleep(Duration::from_millis(180)).await;
                                    let clip = read_clipboard_text().await.unwrap_or_default();
                                    if let Some(url) =
                                        yuzu_core::ingest::extract_urls_from_text(&clip).into_iter().next()
                                    {
                                        let mut card_title =
                                            clean_card_title_from_preview(&active_sidebar_preview);
                                        if card_title.is_empty() {
                                            let crop = msg_img.crop_imm(mx, my, mw, mh);
                                            if let Ok(clines) = self.ocr.recognize(&crop).await {
                                                card_title = clines
                                                    .iter()
                                                    .map(|l| l.text.trim())
                                                    .filter(|s| !s.is_empty())
                                                    .take(2)
                                                    .collect::<Vec<_>>()
                                                    .join(" ");
                                            }
                                        }
                                        if card_title.is_empty() {
                                            card_title = "公众号/分享文章".to_string();
                                        }
                                        info!(
                                            target = %title,
                                            title = %card_title,
                                            url = %url,
                                            "extracted share-card URL via WeChat right-click copy-link"
                                        );
                                        extracted_link_in_snapshot = true;
                                        messages.push(ChatMessage {
                                            side: "left".into(),
                                            text: card_title.clone(),
                                            score: 1.0,
                                            top: my as f32,
                                            image_path: None,
                                            media_dhash: Some(media.dhash),
                                            file_path: None,
                                            file_name: None,
                                            file_ext: None,
                                            is_voice_transcript: false,
                                            link_url: Some(url),
                                            link_title: Some(card_title),
                                sent_time_label: None,
                                        });
                                        continue;
                                    }
                                }
                                Ok(false) => {
                                    info!(target = %title, "card context menu had no 复制链接; falling back to image crop");
                                }
                                Err(e) => {
                                    warn!(target = %title, error = %e, "right-click copy-link failed; falling back to image crop");
                                }
                            }
                        }
                    }

                    let crop = msg_img.crop_imm(mx, my, mw, mh);
                    let fname = format!("wx_media_{:016x}.png", media.dhash);
                    let fpath = self.inbound_media_dir.join(&fname);
                    if !fpath.exists() {
                        // For NEW incoming photos/screenshots in whitelisted chats, click once to open
                        // WeChat's official Image Viewer and capture crisp full-res pixels (solving blurry
                        // 114x237 thumbnail OCR on phone screenshots), then close cleanly with Escape!
                        let is_sticker_preview = sidebar_media_hint.contains("动画表情")
                            || sidebar_media_hint.contains("[表情]");
                        let looks_like_photo = kind == LeftMediaKind::PhotoOrSticker
                            && !is_sticker_preview
                            && (sidebar_media_hint.contains("图片")
                                || mh >= 150
                                || mw >= 165
                                || mh * 100 >= mw * 138
                                || mw * 100 >= mh * 138);
                        let mut final_img = crop;
                        if is_whitelisted_chat && is_latest_left_media && looks_like_photo {
                            let click_x = (msg_left + mx + mw / 2) as i32;
                            let click_y = (msg_top + my + mh / 2) as i32;
                            match capture_wechat_image_viewer_hd(win, rect, click_x, click_y).await {
                                Ok(Some(hd)) if hd.width() * hd.height() > mw * mh => {
                                    info!(
                                        thumb = %format!("{mw}x{mh}"),
                                        hd = %format!("{}x{}", hd.width(), hd.height()),
                                        target = %title,
                                        "upgraded inbound photo via WeChat HD image viewer"
                                    );
                                    final_img = hd;
                                }
                                Ok(_) => {}
                                Err(e) => {
                                    warn!(error = %e, "HD image viewer capture skipped; using bubble crop");
                                }
                            }
                        }
                        let _ = final_img.to_rgb8().save_with_format(&fpath, image::ImageFormat::Png);
                        #[cfg(unix)]
                        {
                            use std::os::unix::fs::PermissionsExt;
                            let _ = std::fs::set_permissions(&fpath, std::fs::Permissions::from_mode(0o644));
                        }
                    }
                    let label = if kind == LeftMediaKind::LinkCard {
                        "[公众号/链接卡片 · 未能直接复制到网址，已附上卡片截图]".to_string()
                    } else if is_latest_left_media && !sidebar_media_hint.is_empty() {
                        format!("[对方发来表情包/图片 · 微信预览：{}]", sidebar_media_hint)
                    } else {
                        "[对方发来一张表情包/图片]".to_string()
                    };
                    messages.push(ChatMessage {
                        side: "left".into(),
                        text: label,
                        score: 1.0,
                        top: my as f32,
                        image_path: Some(fpath.display().to_string()),
                        media_dhash: Some(media.dhash),
                        file_path: None,
                        file_name: None,
                        file_ext: None,
                        is_voice_transcript: false,
                        link_url: None,
                        link_title: None,
                sent_time_label: None,
                    });
                }
            }
            messages.sort_by(|a, b| a.top.partial_cmp(&b.top).unwrap_or(std::cmp::Ordering::Equal));
        }

        // Stage 3C: Dark-mode Share Card fallback when WeChat renders the link card with text-like bg
        // (kept as OCR text lines instead of masked media) while sidebar clearly shows `[链接]`.
        if is_whitelisted_chat
            && !extracted_link_in_snapshot
            && (active_sidebar_preview.contains("[链接]") || active_sidebar_preview.contains("链接]"))
        {
            let last_right_top = messages
                .iter()
                .filter(|m| m.side == "right" && !m.text.trim().is_empty())
                .map(|m| m.top)
                .fold(-1.0_f32, f32::max);
            if let Some(card_msg) = messages
                .iter()
                .rev()
                .find(|m| {
                    m.side == "left"
                        && m.top > last_right_top
                        && m.image_path.is_none()
                        && m.file_path.is_none()
                        && m.link_url.is_none()
                })
                .cloned()
            {
                let card_key = format!("{}::textcard::{:.0}", title, card_msg.top / 24.0);
                let should_try = self
                    .copied_card_keys
                    .lock()
                    .expect("copied_card_keys lock")
                    .insert(card_key);
                if should_try {
                    let click_x = (msg_left + 115).min(w.saturating_sub(20)) as i32;
                    let click_y = (msg_top + (card_msg.top.max(6.0) as u32) + 10)
                        .min(h.saturating_sub(20)) as i32;
                    if let Ok(true) = self
                        .right_click_and_select_menu(
                            win,
                            rect,
                            click_x,
                            click_y,
                            &["复制链接", "复制网址", "Copy Link"],
                        )
                        .await
                    {
                        tokio::time::sleep(Duration::from_millis(180)).await;
                        let clip = read_clipboard_text().await.unwrap_or_default();
                        if let Some(url) =
                            yuzu_core::ingest::extract_urls_from_text(&clip).into_iter().next()
                        {
                            let mut card_title =
                                clean_card_title_from_preview(&active_sidebar_preview);
                            if card_title.is_empty() {
                                card_title = card_msg.text.trim().to_string();
                            }
                            info!(
                                target = %title,
                                title = %card_title,
                                url = %url,
                                "extracted text-rendered share-card URL via WeChat copy-link"
                            );
                            messages.push(ChatMessage {
                                side: "left".into(),
                                text: card_title.clone(),
                                score: 1.0,
                                top: card_msg.top + 2.0,
                                image_path: None,
                                media_dhash: None,
                                file_path: None,
                                file_name: None,
                                file_ext: None,
                                is_voice_transcript: false,
                                link_url: Some(url),
                                link_title: Some(card_title),
                                sent_time_label: None,
                            });
                            messages.sort_by(|a, b| {
                                a.top
                                    .partial_cmp(&b.top)
                                    .unwrap_or(std::cmp::Ordering::Equal)
                            });
                        }
                    }
                }
            }
        }

        // Stage 2: Voice Message Auto-Detection & Auto-Transcription (Pixel-Exact + OCR Defense-in-Depth)
        let visual_voices = detect_voice_bubbles_in_msg_pane(&msg_img);
        for vb in visual_voices.iter().filter(|v| v.side == "right") {
            let vy = vb.rect.1 as f32;
            let vh = vb.rect.3 as f32;
            let already_has_right = messages
                .iter()
                .any(|m| m.side == "right" && m.top >= vy - 12.0 && m.top <= vy + vh + 12.0);
            if !already_has_right {
                messages.push(ChatMessage {
                    side: "right".into(),
                    text: format!("[己方语音:y{}]", vb.rect.1 / 24),
                    score: 1.0,
                    top: vy,
                    image_path: None,
                    media_dhash: None,
                    file_path: None,
                    file_name: None,
                    file_ext: None,
                    is_voice_transcript: false,
                    link_url: None,
                    link_title: None,
                sent_time_label: None,
                });
            }
        }
        messages.sort_by(|a, b| a.top.partial_cmp(&b.top).unwrap_or(std::cmp::Ordering::Equal));

        if is_whitelisted_chat {
            let last_right_top = messages
                .iter()
                .filter(|m| m.side == "right" && !m.text.trim().is_empty())
                .map(|m| m.top)
                .fold(-1.0_f32, f32::max);
            let mut drop_voice_label_indices: Vec<usize> = Vec::new();
            let mut voice_candidate: Option<(Option<usize>, f32, i32, i32, Option<(i32, i32)>, u32)> = None;
            {
                let transcribed_guard = self
                    .transcribed_voice_keys
                    .lock()
                    .expect("transcribed_voice_keys lock");

                for vb in visual_voices.iter().rev().filter(|v| v.side == "left") {
                    let v_top = vb.rect.1 as f32;
                    if v_top <= last_right_top {
                        continue;
                    }
                    let v_key = format!("{}::voice_px::{:.0}", title, v_top / 24.0);
                    let already_has_transcript = messages.iter().any(|other| {
                        other.side == "left"
                            && other.top > v_top + 28.0
                            && other.top <= v_top + 150.0
                            && other.image_path.is_none()
                            && parse_voice_bubble_seconds(&other.text).is_none()
                    });
                    if already_has_transcript || transcribed_guard.contains(&v_key) {
                        continue;
                    }
                    let existing_idx = messages.iter().position(|m| {
                        m.side == "left"
                            && (m.top - v_top).abs() <= 24.0
                            && parse_voice_bubble_seconds(&m.text).is_some()
                    });
                    let secs_est = existing_idx
                        .and_then(|i| parse_voice_bubble_seconds(&messages[i].text))
                        .or_else(|| parse_voice_bubble_seconds(&active_sidebar_preview))
                        .unwrap_or(5);
                    let bx_center = (msg_left + vb.rect.0 + vb.rect.2 / 2).min(w.saturating_sub(20)) as i32;
                    let by_center = (msg_top + vb.rect.1 + vb.rect.3 / 2).min(h.saturating_sub(20)) as i32;
                    let pill_abs = vb.transcribe_pill_center.map(|(px, py)| {
                        (
                            (msg_left + px).min(w.saturating_sub(20)) as i32,
                            (msg_top + py).min(h.saturating_sub(20)) as i32,
                        )
                    });
                    voice_candidate = Some((existing_idx, v_top, bx_center, by_center, pill_abs, secs_est));
                    break;
                }

                for (idx, m) in messages.iter().enumerate().rev() {
                    if m.side != "left"
                        || m.top <= last_right_top
                        || m.image_path.is_some()
                        || m.file_path.is_some()
                        || m.link_url.is_some()
                        || m.is_voice_transcript
                    {
                        continue;
                    }
                    let Some(secs) = parse_voice_bubble_seconds(&m.text) else {
                        continue;
                    };
                    let v_key = format!("{}::voice::{secs}::{:.0}", title, m.top / 24.0);
                    let v_px_key = format!("{}::voice_px::{:.0}", title, m.top / 24.0);
                    let already_has_transcript = messages.iter().any(|other| {
                        other.side == "left"
                            && other.top > m.top + 12.0
                            && other.top <= m.top + 135.0
                            && other.image_path.is_none()
                            && parse_voice_bubble_seconds(&other.text).is_none()
                    });
                    if already_has_transcript
                        || transcribed_guard.contains(&v_key)
                        || transcribed_guard.contains(&v_px_key)
                    {
                        drop_voice_label_indices.push(idx);
                        continue;
                    }
                    if voice_candidate.is_none() {
                        let click_x = (msg_left + 48).min(w.saturating_sub(20)) as i32;
                        let click_y =
                            (msg_top + (m.top.max(6.0) as u32) + 12).min(h.saturating_sub(20)) as i32;
                        voice_candidate = Some((Some(idx), m.top, click_x, click_y, None, secs));
                    }
                }
            }

            if let Some((opt_v_idx, v_top, click_x, click_y, pill_xy, secs)) = voice_candidate {
                let v_key = format!("{}::voice::{secs}::{:.0}", title, v_top / 24.0);
                let v_px_key = format!("{}::voice_px::{:.0}", title, v_top / 24.0);
                let should_transcribe = {
                    let mut guard = self
                        .transcribed_voice_keys
                        .lock()
                        .expect("transcribed_voice_keys lock");
                    let ins1 = guard.insert(v_key);
                    let ins2 = guard.insert(v_px_key);
                    ins1 && ins2
                };
                if should_transcribe {
                    let _ = std::fs::create_dir_all(&self.inbound_media_dir);
                    let wav_name = format!("wx_voice_{}.wav", Local::now().timestamp_millis());
                    let wav_path = self.inbound_media_dir.join(&wav_name);
                    info!(
                        target = %title,
                        secs = secs,
                        x = click_x,
                        y = click_y,
                        "detected inbound voice bubble; capturing real playback WAV via PulseAudio output.monitor"
                    );
                    let captured_wav = capture_wechat_voice_playback_wav(
                        win, rect, click_x, click_y, secs, &wav_path,
                    )
                    .await
                    .unwrap_or(false);

                    if captured_wav && wav_path.exists() {
                        info!(
                            target = %title,
                            secs = secs,
                            wav = %wav_path.display(),
                            "captured audible inbound voice WAV cleanly for direct multimodal hearing"
                        );
                        let note = format!(
                            "（收到 {secs} 秒微信语音原声 WAV，请直接调用读文件工具听音理解对方内容、方言与语气并自然回应）"
                        );
                        if let Some(v_idx) = opt_v_idx {
                            messages[v_idx].text = note;
                            messages[v_idx].file_path = Some(wav_path.display().to_string());
                            messages[v_idx].file_name = Some(wav_name);
                            messages[v_idx].file_ext = Some("wav".into());
                            messages[v_idx].is_voice_transcript = true;
                        } else {
                            messages.push(ChatMessage {
                                side: "left".into(),
                                text: note,
                                score: 1.0,
                                top: v_top + 8.0,
                                image_path: None,
                                media_dhash: None,
                                file_path: Some(wav_path.display().to_string()),
                                file_name: Some(wav_name),
                                file_ext: Some("wav".into()),
                                is_voice_transcript: true,
                                link_url: None,
                                link_title: None,
                sent_time_label: None,
                            });
                            messages.sort_by(|a, b| a.top.partial_cmp(&b.top).unwrap_or(std::cmp::Ordering::Equal));
                        }
                    } else {
                        let triggered = if let Some((px, py)) = pill_xy {
                            info!(
                                target = %title,
                                secs = secs,
                                pill_x = px,
                                pill_y = py,
                                "audio capture silent; falling back to inline 转文字 pill click"
                            );
                            click_window_rel(win, rect, px, py).await.is_ok()
                        } else {
                            info!(
                                target = %title,
                                secs = secs,
                                x = click_x,
                                y = click_y,
                                "audio capture silent; falling back to right-click 转文字"
                            );
                            self.right_click_and_select_menu(
                                win,
                                rect,
                                click_x,
                                click_y,
                                &["转文字", "转为文字", "Convert to Text"],
                            )
                            .await
                            .unwrap_or(false)
                        };

                        if triggered {
                            let existing_texts: HashSet<String> = messages
                                .iter()
                                .map(|m| m.text.trim().to_string())
                                .collect();
                            let mut transcript = String::new();
                            for wait_ms in [1400u64, 1600, 2000, 2200] {
                                tokio::time::sleep(Duration::from_millis(wait_ms)).await;
                                let Ok(img2) = capture_window_bg(win, rect) else {
                                    continue;
                                };
                                let msg_img2 = img2.crop_imm(msg_left, msg_top, msg_w, msg_h);
                                let v_top_after = detect_voice_bubbles_in_msg_pane(&msg_img2)
                                    .into_iter()
                                    .rev()
                                    .find(|v| v.side == "left")
                                    .map(|v| (v.rect.1 + v.rect.3) as f32)
                                    .unwrap_or_else(|| (v_top - 80.0).max(0.0));
                                let crop_y = (v_top_after as u32).min(msg_h.saturating_sub(24));
                                let crop_h = msg_h.saturating_sub(crop_y).max(24);
                                let crop_w = ((msg_w as f32) * 0.78) as u32;
                                let sub_crop = msg_img2.crop_imm(0, crop_y, crop_w.max(120).min(msg_w), crop_h);
                                let (masked_sub, _) = mask_non_text_bubbles(&sub_crop);
                                if let Ok(sub_lines) = self.ocr.recognize(&masked_sub).await {
                                    let mut still_converting = false;
                                    let mut parts = Vec::new();
                                    for l in sub_lines {
                                        let t = l.text.trim();
                                        if t.is_empty()
                                            || (l.left / (crop_w.max(1) as f32)) >= 0.45
                                            || parse_voice_bubble_seconds(t).is_some()
                                        {
                                            continue;
                                        }
                                        if t.contains("转换中") || t.to_lowercase().contains("converting") {
                                            still_converting = true;
                                            continue;
                                        }
                                        if t.contains("未能转换")
                                            || t.contains("无法转换")
                                            || t.contains("未能识别")
                                            || t.to_lowercase().contains("unable to convert")
                                        {
                                            still_converting = false;
                                            parts.clear();
                                            break;
                                        }
                                        let has_cjk = t.chars().any(|c| ('\u{4e00}'..='\u{9fff}').contains(&c));
                                        if !has_cjk && t.chars().count() <= 3 {
                                            still_converting = true;
                                            continue;
                                        }
                                        if matches!(t, "转文字" | "转为文字" | "收起" | "已转文字")
                                            || existing_texts.contains(t)
                                        {
                                            continue;
                                        }
                                        parts.push(t.to_string());
                                    }
                                    let joined = parts.join(" ").trim().to_string();
                                    if !joined.is_empty() && !still_converting {
                                        transcript = joined;
                                        break;
                                    }
                                }
                            }

                            let final_text = if !transcript.is_empty() {
                                info!(target = %title, secs = secs, transcript = %transcript, "voice bubble transcribed cleanly");
                                transcript
                            } else {
                                warn!(target = %title, secs = secs, "WeChat voice-to-text produced empty transcript");
                                format!("（{secs}秒语音，微信未能识别出文字，可请对方重说或直接打字说明）")
                            };

                            if let Some(v_idx) = opt_v_idx {
                                messages[v_idx].text = final_text;
                                messages[v_idx].is_voice_transcript = true;
                            } else {
                                messages.push(ChatMessage {
                                    side: "left".into(),
                                    text: final_text,
                                    score: 1.0,
                                    top: v_top + 8.0,
                                    image_path: None,
                                    media_dhash: None,
                                    file_path: None,
                                    file_name: None,
                                    file_ext: None,
                                    is_voice_transcript: true,
                                    link_url: None,
                                    link_title: None,
                sent_time_label: None,
                                });
                                messages.sort_by(|a, b| a.top.partial_cmp(&b.top).unwrap_or(std::cmp::Ordering::Equal));
                            }
                        } else {
                            info!(target = %title, secs = secs, "voice bubble transcription trigger did not open; suppressing raw duration label");
                            if let Some(v_idx) = opt_v_idx {
                                drop_voice_label_indices.push(v_idx);
                            }
                        }
                    }
                }
            }
            if !drop_voice_label_indices.is_empty() {
                drop_voice_label_indices.sort_unstable_by(|a, b| b.cmp(a));
                for idx in drop_voice_label_indices {
                    if idx < messages.len() {
                        messages.remove(idx);
                    }
                }
            }

            // Stage 2b: Targeted Per-Bubble OCR Rescue for Missed Short Left Bubbles
            let last_right_top_rescue = messages
                .iter()
                .filter(|m| m.side == "right" && !m.text.trim().is_empty())
                .map(|m| m.top)
                .fold(-1.0_f32, f32::max);
            let mut rescued_any = false;
            for tb in mask_stats
                .text_bubbles
                .iter()
                .filter(|b| b.side == "left" && (b.rect.1 as f32) > last_right_top_rescue)
            {
                let (bx, by, bw, bh) = tb.rect;
                if bw < 24 || bh < 16 || bx > 48 {
                    continue;
                }
                let overlaps_media_obj = mask_stats.media_objects.iter().any(|m| {
                    let (mx, my, mw, mh) = m.rect;
                    bx + bw + 8 >= mx && bx <= mx + mw + 8 && by + bh + 8 >= my && by <= my + mh + 8
                });
                if overlaps_media_obj {
                    continue;
                }
                let is_visual_voice = visual_voices.iter().any(|v| {
                    v.side == "left"
                        && (v.rect.1 as i32 - by as i32).abs() <= 18
                        && (v.rect.0 as i32 - bx as i32).abs() <= 24
                });
                if is_visual_voice {
                    continue;
                }
                let already_covered = messages.iter().any(|m| {
                    m.side == "left"
                        && !m.text.trim().is_empty()
                        && m.top >= (by as f32) - 10.0
                        && m.top <= (by + bh) as f32 + 10.0
                });
                if already_covered {
                    continue;
                }
                let cx = bx.saturating_sub(4);
                let cy = by.saturating_sub(4);
                let cw = (bw + 8).min(msg_w.saturating_sub(cx)).max(16);
                let ch = (bh + 8).min(msg_h.saturating_sub(cy)).max(16);
                let bubble_crop = msg_img.crop_imm(cx, cy, cw, ch);
                if let Ok(sub_lines) = self.ocr.recognize(&bubble_crop).await {
                    let mut parts = Vec::new();
                    let mut best_score = 0.0_f32;
                    for sl in sub_lines {
                        let t = sl.text.trim();
                        if t.is_empty() || parse_voice_bubble_seconds(t).is_some() {
                            continue;
                        }
                        if t.contains("语音未能转换") || t.contains("未能转换") {
                            continue;
                        }
                        best_score = best_score.max(sl.score);
                        parts.push(t.to_string());
                    }
                    let joined = parts.join(" ").trim().to_string();
                    if !joined.is_empty() {
                        info!(
                            target = %title,
                            rect = %format!("{bx},{by},{bw}x{bh}"),
                            text = %joined,
                            score = best_score,
                            "rescued missed short left bubble via targeted per-bubble OCR"
                        );
                        messages.push(ChatMessage {
                            side: "left".into(),
                            text: joined,
                            score: best_score,
                            top: by as f32 + 8.0,
                            image_path: None,
                            media_dhash: None,
                            file_path: None,
                            file_name: None,
                            file_ext: None,
                            is_voice_transcript: false,
                            link_url: None,
                            link_title: None,
                sent_time_label: None,
                        });
                        rescued_any = true;
                    }
                }
            }
            if rescued_any {
                messages.sort_by(|a, b| a.top.partial_cmp(&b.top).unwrap_or(std::cmp::Ordering::Equal));
            }

            // Stage 2c: Centered WeChat Timestamp Extraction & Message-to-Time Binding
            let has_trailing_left = messages
                .iter()
                .any(|m| m.side == "left" && m.top > last_right_top_rescue && !m.text.trim().is_empty());
            if has_trailing_left {
                let ts_bands = detect_timestamp_bands_in_msg_pane(&msg_img);
                let mut ts_anchors: Vec<(f32, String)> = Vec::new();
                for (tx, ty, tw, th) in ts_bands {
                    if (ty + th) as f32 + 24.0 < last_right_top_rescue {
                        continue;
                    }
                    let crop = msg_img.crop_imm(tx, ty, tw, th);
                    if let Ok(lines) = self.ocr.recognize(&crop).await {
                        let raw = lines
                            .iter()
                            .map(|l| l.text.trim())
                            .filter(|s| !s.is_empty())
                            .collect::<Vec<_>>()
                            .join(" ");
                        if let Some(parsed) = parse_wechat_timestamp_label(&raw) {
                            ts_anchors.push((ty as f32 + (th as f32) * 0.5, parsed));
                        }
                    }
                }
                if !ts_anchors.is_empty() {
                    bind_timestamps_to_messages(&mut messages, &ts_anchors);
                }
            }
        }

        // Stage 1 Document Ingestion: detect newly downloaded WeChat files in `/config/xwechat_files/*/msg/file/`
        // (or trigger a single safe click when a whitelisted chat displays an undownloaded allowed document card).
        if self.match_whitelist_canonical(&title).is_some() {
            let mut new_files = self.collect_new_wechat_files();
            if new_files.is_empty() {
                if let Some((click_top, card_key)) = find_undownloaded_file_card(&messages) {
                    let should_click = self
                        .clicked_undownloaded_cards
                        .lock()
                        .expect("clicked_cards lock")
                        .insert(card_key);
                    if should_click {
                        let click_x = (msg_left + 120).min(w.saturating_sub(20)) as i32;
                        let click_y = (msg_top + click_top.max(8.0) as u32).min(h.saturating_sub(20)) as i32;
                        info!(target = %title, x = click_x, y = click_y, "clicking undownloaded WeChat file card to trigger download");
                        let _ = click_window_rel(win, rect, click_x, click_y).await;
                        for _ in 0..7 {
                            tokio::time::sleep(Duration::from_millis(500)).await;
                            new_files = self.collect_new_wechat_files();
                            if !new_files.is_empty() {
                                break;
                            }
                        }
                    }
                }
            }
            let base_top = messages.last().map(|m| m.top + 40.0).unwrap_or(100.0);
            for (idx, src_file) in new_files.into_iter().take(2).enumerate() {
                match yuzu_core::ingest::quarantine_and_extract_file(&src_file, &self.inbound_files_dir).await {
                    Ok(ingested) => {
                        info!(
                            target = %title,
                            file = %ingested.file_name,
                            ext = %ingested.ext,
                            bytes = ingested.size_bytes,
                            "quarantined and extracted inbound WeChat file"
                        );
                        messages.push(ChatMessage {
                            side: "left".into(),
                            text: ingested.excerpt,
                            score: 1.0,
                            top: base_top + (idx as f32) * 10.0,
                            image_path: None,
                            media_dhash: None,
                            file_path: Some(ingested.readable_path.display().to_string()),
                            file_name: Some(ingested.file_name),
                            file_ext: Some(ingested.ext),
                            is_voice_transcript: false,
                            link_url: None,
                            link_title: None,
                sent_time_label: None,
                        });
                    }
                    Err(e) => {
                        let fname = src_file
                            .file_name()
                            .and_then(|s| s.to_str())
                            .unwrap_or("未知文件");
                        warn!(target = %title, file = %fname, error = %e, "blocked or failed ingesting WeChat file");
                        messages.push(ChatMessage {
                            side: "left".into(),
                            text: format!("[受限文件提示] 对方发来文件「{fname}」：{e}"),
                            score: 1.0,
                            top: base_top + (idx as f32) * 10.0,
                            image_path: None,
                            media_dhash: None,
                            file_path: None,
                            file_name: None,
                            file_ext: None,
                            is_voice_transcript: false,
                            link_url: None,
                            link_title: None,
                sent_time_label: None,
                        });
                    }
                }
            }
        }

        *self.last_full_ocr.lock().expect("ocr ts lock") = Some(Instant::now());
        self.update_health(
            DriverStatus::Ready,
            &title,
            &format!("活跃会话：{}（未读红点 {} 个）", title, unread_coords.len()),
        );

        Ok(WeChatSnapshot {
            state: WeChatState::Ready,
            active_chat_title: title,
            messages,
            unread_badges: unread_coords,
            skipped_idle_ocr: false,
        })
    }

    /// 5-step atomic send executed exclusively inside the Single-Writer UiActor:
    /// 1) Whitelist assert -> 2) Switch if not active -> 3) Strict OCR header verification
    /// -> 4) Humanized bubble paste + attachments -> 5) Reset FrameDiffer for next poll.
    async fn atomic_send_inner(
        &self,
        target: &str,
        bubbles: &[String],
        attachments: &[PathBuf],
        voice_wav_path: Option<&Path>,
        voice_duration_secs: Option<f32>,
    ) -> Result<ActionReceipt> {
        self.assert_whitelisted(target)?;
        let Some((win, rect)) = find_wechat_window()? else {
            bail!("未检测到运行中的微信窗口，无法发送消息");
        };

        let (st, mut active_title) = self.read_header_only(win, rect).await?;
        if st != WeChatState::Ready {
            bail!("微信当前未处于就绪状态（{st:?}），中止发送");
        }

        if !header_matches_target(&active_title, target) {
            info!(from = %active_title, to = %target, "switching WeChat conversation before atomic send");
            // Prefer direct sidebar row click when target is already visible on screen (faster & avoids Ctrl+F popup quirks)
            let direct_click = self
                .visible_sidebar
                .read()
                .expect("sidebar lock")
                .iter()
                .find(|(item, _, _)| sidebar_row_matches_target(&item.title, target))
                .map(|(_, cx, cy)| (*cx, *cy));
            if let Some((cx, cy)) = direct_click {
                info!(to = %target, x = cx, y = cy, "clicking visible sidebar row directly");
                let _ = click_window_rel(win, rect, cx, cy).await;
                let (_, verified) = self.read_header_only(win, rect).await?;
                active_title = verified;
            }
            if !header_matches_target(&active_title, target) {
                search_and_open_chat(win, rect, target).await?;
                let (_, verified) = self.read_header_only(win, rect).await?;
                active_title = verified;
            }
        }

        // STRICT anti-misroute guard: NEVER send if header does not exactly match target!
        if !header_matches_target(&active_title, target) {
            bail!(
                "防串群硬拦截：目标会话为 `{target}`，但当前激活窗口标题为 `{active_title}`，已中止发送！"
            );
        }

        let mut sent_count = 0usize;
        if let Some(vp) = voice_wav_path {
            if vp.exists() {
                let dur = voice_duration_secs.unwrap_or(5.0);
                let res = record_and_send_voice_wav(win, rect, vp, dur).await;
                let _ = std::fs::remove_file(vp);
                res?;
                sent_count += 1;
                if !bubbles.is_empty() || !attachments.is_empty() {
                    tokio::time::sleep(Duration::from_millis(550)).await;
                }
            }
        }
        let default_humanize = yuzu_core::HumanizeConfig::default();
        for (idx, bubble) in bubbles.iter().enumerate() {
            paste_text_and_send(win, rect, bubble).await?;
            sent_count += 1;
            if idx + 1 < bubbles.len() {
                let next_bubble = &bubbles[idx + 1];
                let seed = (std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .subsec_nanos() as u64)
                    ^ (idx as u64);
                let gap_ms = yuzu_core::compute_bubble_gap_ms(&default_humanize, next_bubble, seed);
                tokio::time::sleep(Duration::from_millis(gap_ms)).await;
            }
        }
        for att in attachments {
            if att.exists() {
                tokio::time::sleep(Duration::from_millis(350)).await;
                paste_image_and_send(win, rect, att).await?;
                sent_count += 1;
            }
        }
        self.differ.lock().expect("differ lock").reset();

        Ok(ActionReceipt {
            ok: true,
            channel_id: "wechat".into(),
            thread_id: target.into(),
            sent_count,
            detail: format!("已核验标题 `{active_title}` 并发送 {sent_count} 条内容"),
        })
    }

    /// Actively navigates WeChat to `target` (direct sidebar row click if visible, else Ctrl+F search)
    /// and returns a fresh full snapshot so OwnerZone can inspect ANY chat even without a red dot.
    async fn fit_window_inner(&self) -> Result<String> {
        let Some((win, rect)) = find_wechat_window()? else {
            bail!("未检测到运行中的微信窗口，无法校准");
        };
        if rect.width < 520 {
            bail!("当前为微信登录窗口（{}x{}），请先登录后再校准", rect.width, rect.height);
        }
        let (sw, sh) = get_display_geometry().await?;
        let new_rect = fit_wechat_window_to_screen(win).await?;
        *self.last_auto_fit.lock().expect("auto_fit lock") = Some(Instant::now());
        self.differ.lock().expect("differ lock").reset();
        Ok(format!(
            "已按当前桌面（{sw}x{sh}）自适应校准微信窗口：{}x{} → {}x{}（位置 {},{}）",
            rect.width, rect.height, new_rect.width, new_rect.height, new_rect.x, new_rect.y
        ))
    }

    async fn inspect_target_inner(&self, target: &str) -> Result<WeChatSnapshot> {
        let Some((win, rect)) = find_wechat_window()? else {
            bail!("未检测到运行中的微信窗口，无法巡检会话");
        };
        let (st, mut active_title) = self.read_header_only(win, rect).await?;
        if st != WeChatState::Ready {
            bail!("微信当前未就绪（{st:?}），无法巡检会话");
        }
        if !header_matches_target(&active_title, target) {
            let direct_click = self
                .visible_sidebar
                .read()
                .expect("sidebar lock")
                .iter()
                .find(|(item, _, _)| sidebar_row_matches_target(&item.title, target))
                .map(|(_, cx, cy)| (*cx, *cy));
            if let Some((cx, cy)) = direct_click {
                let _ = click_window_rel(win, rect, cx, cy).await;
                let (_, verified) = self.read_header_only(win, rect).await?;
                active_title = verified;
            }
            if !header_matches_target(&active_title, target) {
                search_and_open_chat(win, rect, target).await?;
                let (_, verified) = self.read_header_only(win, rect).await?;
                active_title = verified;
            }
        }
        if !header_matches_target(&active_title, target) {
            bail!("未能切换到目标会话 `{target}`（当前激活标题为 `{active_title}`）");
        }
        self.differ.lock().expect("differ lock").reset();
        self.capture_snapshot(true).await
    }

    async fn refresh_visible_sidebar(
        &self,
        img: &image::DynamicImage,
        badges: &[UnreadBadge],
        geom: &UiGeometryConfig,
    ) {
        let rows = enumerate_sidebar_rows(img, geom);
        if rows.is_empty() {
            return;
        }
        let unread_rows: HashSet<usize> = badges.iter().map(|b| b.row_index).collect();
        // Run cleanly in bounded batches (single combined crop per row with OMP_THREAD_LIMIT=1 -> ~0.4s total, zero timeout!)
        let mut parsed = Vec::with_capacity(rows.len());
        for row in rows {
            let (tx, ty, tw, _th) = row.title_crop;
            let (_px, py, pw, ph) = row.preview_crop;
            let combined_h = (py + ph).saturating_sub(ty).max(40);
            let combined_w = tw.max(pw);
            let crop = img.crop_imm(tx, ty, combined_w, combined_h);
            let lines = self.ocr.recognize(&crop).await.unwrap_or_default();
            let split_y = (py.saturating_sub(ty)) as f32 - 2.0;
            let mut title_parts = Vec::new();
            let mut prev_parts = Vec::new();
            for l in lines {
                let s = l.text.trim();
                if s.is_empty() {
                    continue;
                }
                let cy = (l.top + l.bottom) * 0.5;
                if cy < split_y {
                    // Exclude clock digits starting near the right edge of title_crop
                    if l.left < (tw as f32 - 6.0) {
                        title_parts.push(s.to_string());
                    }
                } else {
                    prev_parts.push(s.to_string());
                }
            }
            let title = clean_sidebar_row_title(&title_parts.join(" "));
            if title.is_empty() {
                continue;
            }
            let preview = prev_parts.join(" ").trim().to_string();
            parsed.push((
                VisibleThreadSummary {
                    title,
                    preview,
                    has_unread: unread_rows.contains(&row.row_index),
                },
                row.click_x,
                row.click_y,
            ));
        }
        if !parsed.is_empty() {
            info!(
                rows = parsed.len(),
                summary = %parsed
                    .iter()
                    .take(5)
                    .map(|(s, _, _)| format!("{}:{}", s.title, s.preview.chars().take(12).collect::<String>()))
                    .collect::<Vec<_>>()
                    .join(" | "),
                "refreshed 3rd-person sidebar snapshot"
            );
            *self.visible_sidebar.write().expect("sidebar lock") = parsed;
        }
    }

    fn update_health(&self, status: DriverStatus, active_thread: &str, detail: &str) {
        let mut h = self.last_health.write().expect("health lock");
        h.status = status;
        h.active_thread = active_thread.to_string();
        h.detail = detail.to_string();
        h.checked_at = Self::now_str();
    }

    fn looks_like_login(lines: &[OcrLine]) -> bool {
        lines
            .iter()
            .any(|l| Self::LOGIN_MARKERS.iter().any(|m| l.text.contains(m)))
    }

    fn has_wechat_green_bg(rgb: &image::RgbImage, line: &OcrLine) -> bool {
        let (w, h) = rgb.dimensions();
        let x1 = (line.left as u32).saturating_sub(4).min(w.saturating_sub(1));
        let x2 = (line.right as u32 + 4).min(w);
        let y1 = (line.top as u32).saturating_sub(2).min(h.saturating_sub(1));
        let y2 = (line.bottom as u32 + 2).min(h);
        let mut green_px = 0u32;
        let mut total_px = 0u32;
        for y in (y1..y2).step_by(2) {
            for x in (x1..x2).step_by(2) {
                let p = rgb.get_pixel(x, y);
                let (r, g, b) = (p[0] as i32, p[1] as i32, p[2] as i32);
                total_px += 1;
                if g >= 135 && (g - r) >= 24 && (g - b) >= 24 {
                    green_px += 1;
                }
            }
        }
        total_px > 0 && (green_px as f32 / total_px as f32) >= 0.08
    }
}

/// Platform-agnostic `ChannelDriver` implementation for Linux WeChat 4.1.
pub struct WeChatDriver {
    inner: Arc<DriverRuntimeInner>,
    actor: UiActorHandle<WeChatSnapshot, ActionReceipt>,
    /// Tracks `(turn_anchor, seen_text_counts_in_turn)` per chat: counts visible occurrences per
    /// normalized text so repeating the exact same sentence in the same turn (e.g. re-testing)
    /// ALWAYS triggers the new occurrence, while resetting cleanly once our bot replies!
    seeded_baselines: Mutex<HashMap<String, (String, HashMap<String, usize>)>>,
    /// Perceptual dHash history per chat so animated stickers don't re-trigger on frame changes.
    seen_media_dhashes: Mutex<HashMap<String, Vec<u64>>>,
}

impl WeChatDriver {
    pub fn new(
        ocr: Arc<dyn OcrEngine>,
        geom: UiGeometryConfig,
        owner_channels: Vec<String>,
        inbound_media_dir: PathBuf,
    ) -> Self {
        let mut wl = HashSet::new();
        for ch in &owner_channels {
            wl.insert(ch.clone());
        }
        let owners: HashSet<String> = owner_channels.into_iter().collect();

        let mut known_files = HashSet::new();
        for dir in discover_wechat_file_dirs() {
            if let Ok(entries) = std::fs::read_dir(dir) {
                for entry in entries.flatten() {
                    let p = entry.path();
                    if p.is_file() {
                        known_files.insert(p);
                    }
                }
            }
        }
        let inbound_files_dir = inbound_media_dir
            .parent()
            .map(|p| p.join("inbound_files"))
            .unwrap_or_else(|| PathBuf::from("/app/projects/wechat-auto/data/inbound_files"));

        let inner = Arc::new(DriverRuntimeInner {
            ocr,
            geom,
            inbound_media_dir,
            inbound_files_dir,
            whitelist: RwLock::new(wl),
            owner_channels: RwLock::new(owners),
            visible_sidebar: RwLock::new(Vec::new()),
            last_sidebar_previews: Mutex::new(HashMap::new()),
            learned_avatars: Mutex::new(HashMap::new()),
            known_wechat_files: Mutex::new(known_files),
            clicked_undownloaded_cards: Mutex::new(HashSet::new()),
            transcribed_voice_keys: Mutex::new(HashSet::new()),
            copied_card_keys: Mutex::new(HashSet::new()),
            differ: Mutex::new(FrameDiffer::default()),
            last_full_ocr: Mutex::new(None),
            last_auto_fit: Mutex::new(None),
            last_health: RwLock::new(DriverHealth {
                channel_id: "wechat".into(),
                status: DriverStatus::NotRunning,
                active_thread: String::new(),
                detail: "初始化中".into(),
                checked_at: DriverRuntimeInner::now_str(),
            }),
        });

        let exec_inner = inner.clone();
        let actor = UiActorHandle::spawn(move |job| {
            let inner = exec_inner.clone();
            async move {
                match job {
                    UiJob::Scan { reply } => {
                        let _ = reply.send(inner.capture_snapshot(false).await);
                    }
                    UiJob::ClickAndScan { rel_x, rel_y, reply } => {
                        let res = async {
                            let Some((win, rect)) = find_wechat_window()? else {
                                bail!("未检测到运行中的微信窗口");
                            };
                            click_window_rel(win, rect, rel_x, rel_y).await?;
                            inner.capture_snapshot(true).await
                        }
                        .await;
                        let _ = reply.send(res);
                    }
                    UiJob::InspectTarget { target, reply } => {
                        let _ = reply.send(inner.inspect_target_inner(&target).await);
                    }
                    UiJob::FitWindow { reply } => {
                        let _ = reply.send(inner.fit_window_inner().await);
                    }
                    UiJob::AtomicSend {
                        target,
                        bubbles,
                        attachments,
                        voice_wav_path,
                        voice_duration_secs,
                        reply,
                    } => {
                        let _ = reply.send(
                            inner
                                .atomic_send_inner(
                                    &target,
                                    &bubbles,
                                    &attachments,
                                    voice_wav_path.as_deref(),
                                    voice_duration_secs,
                                )
                                .await,
                        );
                    }
                }
            }
        });

        Self {
            inner,
            actor,
            seeded_baselines: Mutex::new(HashMap::new()),
            seen_media_dhashes: Mutex::new(HashMap::new()),
        }
    }

    pub fn with_defaults(geom: UiGeometryConfig, owner_channels: Vec<String>) -> Self {
        let media_dir = std::env::var("YUZU_DATA_DIR")
            .map(|d| PathBuf::from(d).join("inbound_media"))
            .unwrap_or_else(|_| PathBuf::from("/app/projects/wechat-auto/data/inbound_media"));
        Self::new(Arc::new(TesseractOcrEngine::default()), geom, owner_channels, media_dir)
    }

    pub fn with_media_dir(
        geom: UiGeometryConfig,
        owner_channels: Vec<String>,
        inbound_media_dir: PathBuf,
    ) -> Self {
        Self::new(
            Arc::new(TesseractOcrEngine::default()),
            geom,
            owner_channels,
            inbound_media_dir,
        )
    }

    pub fn set_owner_channels<I, S>(&self, owners: I)
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let mut guard = self.inner.owner_channels.write().expect("owner lock");
        guard.clear();
        for o in owners {
            guard.insert(o.into());
        }
    }

    fn extract_events_from_snapshot(
        &self,
        snap: &WeChatSnapshot,
        from_unread_badge: bool,
    ) -> Vec<CanonicalEvent> {
        if snap.state != WeChatState::Ready || snap.skipped_idle_ocr || snap.active_chat_title.is_empty() {
            return Vec::new();
        }
        let Some(canonical_target) = self.inner.match_whitelist_canonical(&snap.active_chat_title) else {
            return Vec::new();
        };

        // Only self-chat (`文件传输助手`) shows owner's own input on the right side.
        // Owner 1:1 DMs still show the owner's incoming messages on the left side!
        let is_self_chat = is_self_chat_target(&canonical_target);
        let turn_anchor = if is_self_chat {
            String::new()
        } else {
            compute_turn_anchor(&snap.messages)
        };

        let mut baselines = self.seeded_baselines.lock().expect("baseline lock");
        let mut media_seen = self.seen_media_dhashes.lock().expect("media dhash lock");
        if !baselines.contains_key(&canonical_target) {
            let mut counts: HashMap<String, usize> = HashMap::new();
            let mut dhashes = Vec::new();
            let seed_start = if !is_self_chat {
                snap.messages
                    .iter()
                    .rposition(|m| m.side == "right" && !m.text.trim().is_empty())
                    .map(|i| i + 1)
                    .unwrap_or(0)
            } else {
                0
            };
            for m in snap.messages.iter().skip(seed_start) {
                let t = m.text.trim();
                let eligible = if is_self_chat { true } else { m.side == "left" };
                if eligible && !t.is_empty() && m.image_path.is_none() {
                    let key = find_ocr_jitter_key(t, &counts).unwrap_or_else(|| t.to_string());
                    *counts.entry(key).or_insert(0) += 1;
                }
                if let Some(dh) = m.media_dhash {
                    dhashes.push(dh);
                }
            }

            // Recover pending unreplied incoming message(s) (text AND/OR stickers/images) on first scan:
            // - Entered via unread badge / preview change / inspect: recover trailing left-side items.
            // - Opened on startup/hot-upgrade: recover ONLY if strictly AFTER our last right-side reply.
            let pending_items = if !is_self_chat {
                collect_trailing_unreplied_left(&snap.messages, !from_unread_badge)
            } else {
                Vec::new()
            };

            if !pending_items.is_empty() {
                info!(
                    target = %canonical_target,
                    seeded = counts.len(),
                    emitted_pending = pending_items.len(),
                    from_unread_badge = from_unread_badge,
                    turn_anchor = %turn_anchor,
                    "recovered pending incoming message(s) on initial scan"
                );
                baselines.insert(canonical_target.clone(), (turn_anchor.clone(), counts));
                media_seen.insert(canonical_target.clone(), dhashes);
                let latest_ts = pending_items
                    .iter()
                    .rev()
                    .find_map(|m| m.sent_time_label.clone());
                let mut blocks = Vec::new();
                for item in pending_items {
                    push_chat_message_block(&mut blocks, &item);
                }
                let occurred_at = match latest_ts {
                    Some(ts) => format!("{} (微信时间: {ts})", DriverRuntimeInner::now_str()),
                    None => DriverRuntimeInner::now_str(),
                };
                return vec![CanonicalEvent {
                    event_id: format!("wx-{}", Local::now().timestamp_millis()),
                    channel_id: "wechat".into(),
                    account_id: "default".into(),
                    thread_id: canonical_target.clone(),
                    thread_title: canonical_target.clone(),
                    thread_kind: ThreadKind::Direct,
                    sender_handle: canonical_target.clone(),
                    sender_name: canonical_target,
                    is_self: false,
                    blocks,
                    turn_anchor,
                    occurred_at,
                }];
            }

            info!(target = %canonical_target, count = counts.len(), "seeded WeChat driver baseline");
            baselines.insert(canonical_target.clone(), (turn_anchor, counts));
            media_seen.insert(canonical_target, dhashes);
            return Vec::new();
        }

        let (prev_anchor, seen_counts) = baselines.get_mut(&canonical_target).unwrap();
        let seen_dh = media_seen.entry(canonical_target.clone()).or_default();
        // Turn-Anchored Dedup: once our bot sends a NEW right-side reply, the turn anchor advances!
        // Clear per-turn seen text so repeated user phrases ("在吗" / re-test sentences) ALWAYS trigger cleanly.
        if !is_self_chat && !turn_anchor.is_empty() && *prev_anchor != turn_anchor {
            *prev_anchor = turn_anchor.clone();
            seen_counts.clear();
            seen_dh.clear();
        }
        // Bottom-of-thread invariant: in non-self chats, a genuinely new incoming message
        // (text OR sticker/image) ALWAYS appears strictly below our own last right-side reply.
        let start_idx = if !is_self_chat {
            snap.messages
                .iter()
                .rposition(|m| m.side == "right" && !m.text.trim().is_empty())
                .map(|i| i + 1)
                .unwrap_or(0)
        } else {
            0
        };
        let mut new_items: Vec<&ChatMessage> = Vec::new();
        let mut frame_counts: HashMap<String, usize> = HashMap::new();
        for m in snap.messages.iter().skip(start_idx) {
            let t = m.text.trim();
            if t.is_empty() || m.side == "center" {
                continue;
            }
            let eligible = if is_self_chat { true } else { m.side == "left" };
            if !eligible {
                continue;
            }
            if let Some(dh) = m.media_dhash {
                // Animation-tolerant perceptual dedup (Hamming <= 10 bits catches animated GIF frames)
                if seen_dh.iter().any(|&old| dhash_hamming(old, dh) <= 10) {
                    continue;
                }
                seen_dh.push(dh);
                if seen_dh.len() > 64 {
                    seen_dh.drain(0..32);
                }
                new_items.push(m);
            } else {
                let key = find_ocr_jitter_key(t, seen_counts)
                    .or_else(|| find_ocr_jitter_key(t, &frame_counts))
                    .unwrap_or_else(|| t.to_string());
                let occ = {
                    let c = frame_counts.entry(key.clone()).or_insert(0);
                    *c += 1;
                    *c
                };
                let prev = seen_counts.get(&key).copied().unwrap_or(0);
                if occ > prev {
                    seen_counts.insert(key, occ);
                    new_items.push(m);
                }
            }
        }

        // Prevent unbounded baseline growth
        if seen_counts.len() > 256 {
            *seen_counts = frame_counts;
        }

        if new_items.is_empty() {
            return Vec::new();
        }

        let owned_new: Vec<ChatMessage> = new_items.into_iter().cloned().collect();
        let scoped_items = if is_self_chat {
            owned_new
        } else {
            isolate_latest_time_block(owned_new, false)
        };
        if scoped_items.is_empty() {
            return Vec::new();
        }

        let is_self_batch = scoped_items.iter().all(|m| m.side == "right");
        let latest_ts = scoped_items
            .iter()
            .rev()
            .find_map(|m| m.sent_time_label.clone());
        let mut blocks = Vec::new();
        for m in &scoped_items {
            push_chat_message_block(&mut blocks, m);
        }
        let occurred_at = match latest_ts {
            Some(ts) => format!("{} (微信时间: {ts})", DriverRuntimeInner::now_str()),
            None => DriverRuntimeInner::now_str(),
        };

        vec![CanonicalEvent {
            event_id: format!("wx-{}", Local::now().timestamp_millis()),
            channel_id: "wechat".into(),
            account_id: "default".into(),
            thread_id: canonical_target.clone(),
            thread_title: canonical_target.clone(),
            thread_kind: ThreadKind::Direct,
            sender_handle: canonical_target.clone(),
            sender_name: canonical_target,
            is_self: is_self_batch && is_self_chat,
            blocks,
            turn_anchor,
            occurred_at,
        }]
    }

    pub fn window_probe() -> Result<Option<WindowRect>> {
        Ok(find_wechat_window()?.map(|(_, r)| r))
    }
}

#[async_trait]
impl ChannelDriver for WeChatDriver {
    fn channel_id(&self) -> &str {
        "wechat"
    }

    fn capabilities(&self) -> ChannelCapabilities {
        ChannelCapabilities {
            supports_multi_bubble: true,
            supports_mentions: true,
            supports_images: true,
            supports_voice_transcribe: true,
            supports_voice_send: true,
            supports_moments_or_feed: false,
            supports_friend_requests: false,
            max_single_message_chars: 100,
            requires_human_pacing: true,
        }
    }

    async fn health(&self) -> DriverHealth {
        self.inner.last_health.read().expect("health lock").clone()
    }

    fn sync_whitelist(&self, allowed_threads: Vec<String>) {
        let mut guard = self.inner.whitelist.write().expect("whitelist lock");
        guard.clear();
        for t in allowed_threads {
            let trimmed = t.trim().to_string();
            if !trimmed.is_empty() {
                guard.insert(trimmed);
            }
        }
    }

    async fn visible_threads(&self) -> Vec<VisibleThreadSummary> {
        self.inner
            .visible_sidebar
            .read()
            .expect("sidebar lock")
            .iter()
            .map(|(s, _, _)| s.clone())
            .collect()
    }

    async fn inspect_thread(&self, target: &str) -> Result<Vec<CanonicalEvent>> {
        let snap = self.actor.inspect_target(target.to_string()).await?;
        let mut events = self.extract_events_from_snapshot(&snap, true);
        // Even if already baselined in this turn, return any trailing unreplied left messages
        // strictly below our last right-side reply so explicit Owner inspection sees them!
        if events.is_empty() && snap.state == WeChatState::Ready && !is_self_chat_target(target) {
            let pending = collect_trailing_unreplied_left(&snap.messages, false);
            if !pending.is_empty() {
                let turn_anchor = compute_turn_anchor(&snap.messages);
                let canon = self
                    .inner
                    .match_whitelist_canonical(&snap.active_chat_title)
                    .unwrap_or_else(|| target.to_string());
                let mut blocks = Vec::new();
                for item in pending {
                    push_chat_message_block(&mut blocks, &item);
                }
                if !blocks.is_empty() {
                    events.push(CanonicalEvent {
                        event_id: format!("wx-insp-{}", Local::now().timestamp_millis()),
                        channel_id: "wechat".into(),
                        account_id: "default".into(),
                        thread_id: canon.clone(),
                        thread_title: canon.clone(),
                        thread_kind: ThreadKind::Direct,
                        sender_handle: canon.clone(),
                        sender_name: canon,
                        is_self: false,
                        blocks,
                        turn_anchor,
                        occurred_at: DriverRuntimeInner::now_str(),
                    });
                }
            }
        }
        Ok(events)
    }

    async fn fit_window(&self) -> Result<String> {
        self.actor.fit_window().await
    }

    async fn poll_events(&self) -> Result<Vec<CanonicalEvent>> {
        let snap = self.actor.scan().await?;
        let mut events = self.extract_events_from_snapshot(&snap, false);

        // If left sidebar shows whitelisted unread red dots, click in and extract unread messages
        if snap.state == WeChatState::Ready && !snap.unread_badges.is_empty() {
            for &(cx, cy) in snap.unread_badges.iter().take(2) {
                match self.actor.click_and_scan(cx, cy).await {
                    Ok(sub_snap) => {
                        let mut sub_events = self.extract_events_from_snapshot(&sub_snap, true);
                        events.append(&mut sub_events);
                    }
                    Err(e) => {
                        warn!(error = %e, x = cx, y = cy, "failed inspecting unread WeChat badge");
                    }
                }
            }
        }

        Ok(events)
    }

    async fn execute(&self, intent: ActionIntent) -> Result<ActionReceipt> {
        match intent {
            ActionIntent::SendReply {
                thread_title,
                segments,
                attachments,
                voice_wav_path,
                voice_duration_secs,
                ..
            } => {
                self.actor
                    .atomic_send(
                        thread_title,
                        segments,
                        attachments,
                        voice_wav_path,
                        voice_duration_secs,
                    )
                    .await
            }
            ActionIntent::SendAlert { title, body, attachment, .. } => {
                // Route alert to first owner channel if whitelisted
                let owner = self
                    .inner
                    .owner_channels
                    .read()
                    .expect("owner lock")
                    .iter()
                    .next()
                    .cloned()
                    .ok_or_else(|| anyhow::anyhow!("未配置主人通道，无法通过微信发送告警"))?;
                let mut atts = Vec::new();
                if let Some(p) = attachment {
                    atts.push(p);
                }
                self.actor
                    .atomic_send(owner, vec![format!("[告警] {title}\n{body}")], atts, None, None)
                    .await
            }
        }
    }
}

/// Legacy compatibility helper alias if external callers reference `WeChatChannel`.
pub type WeChatChannel = WeChatDriver;

pub async fn send_meme_helper(path: &Path) -> bool {
    path.exists()
}

/// Identifies WeChat's own self-chat (`文件传输助手`) where owner input appears on the right side.
fn is_self_chat_target(target: &str) -> bool {
    let t = target.trim();
    t.contains("文件传输助手") || t.eq_ignore_ascii_case("file transfer")
}

/// Computes a compact deterministic FNV-1a anchor from the last `right`-side message (text or media dHash)
/// so deduplication is scoped to the current reply turn instead of permanently blocking repeated user phrases.
fn compute_turn_anchor(messages: &[ChatMessage]) -> String {
    let Some(last_right) = messages
        .iter()
        .rev()
        .find(|m| m.side == "right" && (!m.text.trim().is_empty() || m.media_dhash.is_some()))
    else {
        return "t_init".into();
    };
    let mut h: u64 = 0xcbf29ce484222325;
    let feed = if let Some(dh) = last_right.media_dhash {
        format!("img:{:016x}", dh)
    } else {
        // Normalize whitespace/punctuation so tiny OCR jitter in our own bubble doesn't churn the anchor
        last_right
            .text
            .chars()
            .filter(|c| !c.is_whitespace())
            .take(24)
            .collect()
    };
    for b in feed.as_bytes() {
        h ^= *b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    format!("t_{:012x}", h & 0xffff_ffff_ffff)
}

/// Extracts the trailing contiguous run of non-empty `left`-side messages/media after the last
/// `right`-side reply bubble/meme. When `require_prior_reply` is `true`, returns empty unless a
/// `right`-side message exists before the trailing incoming items.
fn collect_trailing_unreplied_left(
    messages: &[ChatMessage],
    require_prior_reply: bool,
) -> Vec<ChatMessage> {
    let last_right = messages
        .iter()
        .rposition(|m| m.side == "right" && !m.text.trim().is_empty());
    if require_prior_reply && last_right.is_none() {
        return Vec::new();
    }
    let start_idx = last_right.map(|i| i + 1).unwrap_or(0);
    let mut out = Vec::new();
    for m in messages.iter().skip(start_idx) {
        let t = m.text.trim();
        if t.is_empty() || m.side == "center" {
            continue;
        }
        if m.side == "left" {
            out.push(m.clone());
        }
    }
    let isolated = isolate_latest_time_block(out, require_prior_reply);
    if isolated.len() > 4 {
        isolated[isolated.len() - 4..].to_vec()
    } else {
        isolated
    }
}

pub(crate) fn parse_wechat_timestamp_label(raw: &str) -> Option<String> {
    let cleaned = raw.trim().replace('：', ":").replace("  ", " ");
    let cleaned = cleaned.trim();
    if cleaned.is_empty() || cleaned.chars().count() > 24 {
        return None;
    }
    let has_clock = cleaned.as_bytes().windows(5).any(|w| {
        w[0].is_ascii_digit()
            && w[1].is_ascii_digit()
            && w[2] == b':'
            && w[3].is_ascii_digit()
            && w[4].is_ascii_digit()
    }) || cleaned.as_bytes().windows(4).any(|w| {
        w[0].is_ascii_digit() && w[1] == b':' && w[2].is_ascii_digit() && w[3].is_ascii_digit()
    });
    let has_date_word = ["昨天", "前天", "星期", "周", "月", "日", "年", "上午", "下午", "晚上", "凌晨"]
        .iter()
        .any(|k| cleaned.contains(k));
    if has_clock || (has_date_word && cleaned.chars().any(|c| c.is_ascii_digit())) {
        Some(cleaned.to_string())
    } else {
        None
    }
}

pub(crate) fn is_historical_timestamp_label(label: &str) -> bool {
    const PAST_DAY_MARKERS: &[&str] = &[
        "昨天", "前天", "星期", "周一", "周二", "周三", "周四", "周五", "周六", "周日", "周天",
        "月", "年", "/",
    ];
    PAST_DAY_MARKERS.iter().any(|m| label.contains(m))
}

pub(crate) fn bind_timestamps_to_messages(messages: &mut [ChatMessage], anchors: &[(f32, String)]) {
    if anchors.is_empty() {
        return;
    }
    let mut sorted = anchors.to_vec();
    sorted.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
    for m in messages.iter_mut() {
        if m.side == "center" {
            continue;
        }
        let mut bound: Option<String> = None;
        for (ay, label) in &sorted {
            if *ay < m.top {
                bound = Some(label.clone());
            } else {
                break;
            }
        }
        if bound.is_some() {
            m.sent_time_label = bound;
        }
    }
}

pub(crate) fn isolate_latest_time_block(
    items: Vec<ChatMessage>,
    skip_historical_only: bool,
) -> Vec<ChatMessage> {
    let Some(last) = items.last() else {
        return items;
    };
    let latest_label = last.sent_time_label.clone();
    if skip_historical_only {
        if let Some(ref lbl) = latest_label {
            if is_historical_timestamp_label(lbl) {
                return Vec::new();
            }
        }
    }
    let Some(latest_lbl) = latest_label else {
        return items;
    };
    let mut keep_rev = Vec::with_capacity(items.len());
    for item in items.into_iter().rev() {
        match item.sent_time_label.as_deref() {
            Some(lbl) if lbl == latest_lbl.as_str() => keep_rev.push(item),
            Some(_) => break,
            None => break,
        }
    }
    keep_rev.reverse();
    keep_rev
}

/// Detects 1-2 character OCR jitter (e.g. dropping a single character when a bubble scrolls)
/// against previously seen lines of length >= 5, without conflating short distinct replies.
fn find_ocr_jitter_key(candidate: &str, seen: &HashMap<String, usize>) -> Option<String> {
    if seen.contains_key(candidate) {
        return Some(candidate.to_string());
    }
    let a: Vec<char> = candidate.chars().collect();
    if a.len() < 5 {
        return None;
    }
    for prev in seen.keys() {
        let b: Vec<char> = prev.chars().collect();
        if b.len() < 5 {
            continue;
        }
        let max_len = a.len().max(b.len());
        let min_len = a.len().min(b.len());
        let max_edits = (min_len / 6).max(1).min(3);
        if max_len - min_len > max_edits {
            continue;
        }
        if levenshtein_chars(&a, &b) <= max_edits {
            return Some(prev.clone());
        }
    }
    None
}

fn levenshtein_chars(a: &[char], b: &[char]) -> usize {
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    let mut curr = vec![0usize; b.len() + 1];
    for (i, &ca) in a.iter().enumerate() {
        curr[0] = i + 1;
        for (j, &cb) in b.iter().enumerate() {
            let cost = usize::from(ca != cb);
            curr[j + 1] = (prev[j + 1] + 1)
                .min(curr[j] + 1)
                .min(prev[j] + cost);
        }
        std::mem::swap(&mut prev, &mut curr);
    }
    prev[b.len()]
}

fn push_chat_message_block(blocks: &mut Vec<ContentBlock>, item: &ChatMessage) {
    let t = item.text.trim();
    if item.is_voice_transcript {
        if !t.is_empty() {
            blocks.push(ContentBlock::AudioTranscript { text: t.to_string() });
        }
        if let Some(ref fp) = item.file_path {
            blocks.push(ContentBlock::File {
                local_path: PathBuf::from(fp),
                file_name: item.file_name.clone().unwrap_or_else(|| "wx_voice.wav".into()),
                ext: item.file_ext.clone().unwrap_or_else(|| "wav".into()),
                excerpt: String::new(),
            });
        }
    } else if let Some(ref fp) = item.file_path {
        blocks.push(ContentBlock::File {
            local_path: PathBuf::from(fp),
            file_name: item.file_name.clone().unwrap_or_else(|| "document".into()),
            ext: item.file_ext.clone().unwrap_or_default(),
            excerpt: t.to_string(),
        });
    } else if let Some(ref url) = item.link_url {
        blocks.push(ContentBlock::Link {
            title: item
                .link_title
                .clone()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| if t.is_empty() { "分享链接".into() } else { t.to_string() }),
            url: url.clone(),
        });
    } else if item.is_voice_transcript && !t.is_empty() {
        blocks.push(ContentBlock::AudioTranscript { text: t.to_string() });
    } else if let Some(ref p) = item.image_path {
        blocks.push(ContentBlock::Image {
            local_path: PathBuf::from(p),
            caption: (!t.is_empty()).then(|| t.to_string()),
        });
    } else if !t.is_empty() {
        blocks.push(ContentBlock::Text { text: t.to_string() });
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LeftMediaKind {
    MiniProgram,
    LinkCard,
    PhotoOrSticker,
}

fn classify_left_media_card(
    sidebar_preview: &str,
    mw: u32,
    mh: u32,
    is_latest_after_reply: bool,
) -> LeftMediaKind {
    if !is_latest_after_reply {
        return LeftMediaKind::PhotoOrSticker;
    }
    if sidebar_preview.contains("[小程序]")
        || sidebar_preview.contains("小程序]")
        || sidebar_preview.contains("[Mini Program]")
    {
        return LeftMediaKind::MiniProgram;
    }
    if sidebar_preview.contains("[链接]")
        || sidebar_preview.contains("链接]")
        || sidebar_preview.contains("[Link]")
    {
        return LeftMediaKind::LinkCard;
    }
    if !sidebar_preview.contains("图片")
        && !sidebar_preview.contains("表情")
        && !sidebar_preview.contains("[Photo]")
        && !sidebar_preview.contains("[Sticker]")
        && mw >= 210
        && (78..=155).contains(&mh)
        && mw * 10 >= mh * 16
    {
        return LeftMediaKind::LinkCard;
    }
    LeftMediaKind::PhotoOrSticker
}

fn clean_card_title_from_preview(preview: &str) -> String {
    let mut s = preview.trim();
    for prefix in ["[链接]", "[小程序]", "链接]", "小程序]", "[Link]", "[Mini Program]"] {
        if let Some(rest) = s.strip_prefix(prefix) {
            s = rest.trim();
        }
    }
    s.trim().to_string()
}

/// Parses a WeChat voice bubble duration label such as `5"`, `12”`, `))) 8"`, `3'`, `15″`, `6秒`,
/// as well as real Linux WeChat 4.1 inline-pill OCR lines like `9) 2" 。 BRE`, `)) 5" 转文字`, `[语音] 2"`.
/// Strictly rejects normal prose, CJK sentences, or out-of-range numbers (>60s).
fn parse_voice_bubble_seconds(text: &str) -> Option<u32> {
    let trimmed = text.trim();
    if trimmed.is_empty() || trimmed.chars().count() > 28 {
        return None;
    }
    let cleaned = trimmed
        .replace("[语音]", "")
        .replace("[Audio]", "")
        .replace("转为文字", "")
        .replace("转文字", "")
        .replace("Convert to Text", "");
    let cleaned = cleaned.trim();
    if cleaned
        .chars()
        .any(|c| ('\u{4e00}'..='\u{9fff}').contains(&c) && c != '秒')
    {
        return None;
    }
    let alpha_tokens: Vec<&str> = cleaned
        .split_whitespace()
        .filter(|tok| tok.chars().any(|c| c.is_ascii_alphabetic()))
        .collect();
    if alpha_tokens.len() > 1 || alpha_tokens.iter().any(|tok| tok.len() > 5) {
        return None;
    }
    let chars: Vec<char> = cleaned.chars().collect();
    for i in 0..chars.len() {
        if matches!(chars[i], '"' | '”' | '“' | '″' | '\'' | '’' | '′' | '秒') && i > 0 {
            let mut j = i;
            while j > 0 && chars[j - 1].is_ascii_digit() {
                j -= 1;
            }
            if j < i && (i - j) <= 2 {
                if j > 0 && (chars[j - 1].is_ascii_digit() || chars[j - 1].is_ascii_alphabetic()) {
                    continue;
                }
                let digits: String = chars[j..i].iter().collect();
                if let Ok(secs) = digits.parse::<u32>() {
                    if (1..=60).contains(&secs) {
                        return Some(secs);
                    }
                }
            }
        }
    }
    None
}

/// Safe OCR-anchored context-menu matcher (Chinese + English WeChat UI):
/// Matches ONLY explicit safe target labels (`转文字`, `复制链接`, `Convert to Text`, `Copy Link`, etc.)
/// on short menu-sized lines, and strictly rejects any line containing destructive actions.
fn find_safe_menu_item_coords(lines: &[OcrLine], target_labels: &[&str]) -> Option<(f32, f32)> {
    const DANGEROUS_MENU_WORDS: &[&str] = &[
        "删除", "撤回", "清空", "举报", "投诉", "多选", "转发", "引用", "收藏", "退出",
        "delete", "recall", "forward", "report", "multi-select", "favorite", "quote",
    ];
    for line in lines {
        let compact: String = line.text.chars().filter(|c| !c.is_whitespace()).collect();
        if compact.is_empty() || compact.chars().count() > 18 {
            continue;
        }
        let compact_low = compact.to_lowercase();
        if DANGEROUS_MENU_WORDS.iter().any(|bad| compact_low.contains(bad)) {
            continue;
        }
        if target_labels.iter().any(|lbl| {
            let lbl_compact: String = lbl.chars().filter(|c| !c.is_whitespace()).collect();
            compact_low.contains(&lbl_compact.to_lowercase())
        }) {
            return Some((line.cx(), (line.top + line.bottom) * 0.5));
        }
    }
    None
}

impl DriverRuntimeInner {
    /// Opens WeChat's native right-click context menu, OCRs the bounded root-window popup region,
    /// clicks ONLY an explicitly matched safe item, and immediately presses Escape on any miss.
    async fn right_click_and_select_menu(
        &self,
        win: u32,
        rect: WindowRect,
        rel_x: i32,
        rel_y: i32,
        target_labels: &[&str],
    ) -> Result<bool> {
        let (abs_x, abs_y) = right_click_window_rel(win, rect, rel_x, rel_y).await?;
        let (menu_img, origin_x, origin_y) =
            capture_root_region_bg(abs_x - 36, abs_y - 230, 300, 460)?;
        let lines = self.ocr.recognize(&menu_img).await.unwrap_or_default();
        if let Some((mx, my)) = find_safe_menu_item_coords(&lines, target_labels) {
            let click_x = origin_x + mx.round() as i32;
            let click_y = origin_y + my.round() as i32;
            click_abs_screen(click_x, click_y).await?;
            Ok(true)
        } else {
            press_escape_key().await;
            Ok(false)
        }
    }
}

fn discover_wechat_file_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Ok(custom) = std::env::var("YUZU_WECHAT_FILE_DIR") {
        let p = PathBuf::from(custom.trim());
        if p.is_dir() {
            dirs.push(p);
        }
    }
    let ym = Local::now().format("%Y-%m").to_string();
    let root = Path::new("/config/xwechat_files");
    if let Ok(accounts) = std::fs::read_dir(root) {
        for acc in accounts.flatten() {
            let file_root = acc.path().join("msg").join("file");
            if !file_root.is_dir() {
                continue;
            }
            let cur_month = file_root.join(&ym);
            if cur_month.is_dir() {
                dirs.push(cur_month);
            }
            dirs.push(file_root);
        }
    }
    dirs
}

impl DriverRuntimeInner {
    fn collect_new_wechat_files(&self) -> Vec<PathBuf> {
        let mut known = self.known_wechat_files.lock().expect("known_files lock");
        let now = std::time::SystemTime::now();
        let mut found = Vec::new();
        for dir in discover_wechat_file_dirs() {
            let Ok(entries) = std::fs::read_dir(dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let p = entry.path();
                if !p.is_file() || known.contains(&p) {
                    continue;
                }
                let name = p.file_name().and_then(|s| s.to_str()).unwrap_or("");
                if name.starts_with('.') || name.ends_with(".tmp") || name.ends_with(".crdownload") || name.ends_with(".downloading") {
                    continue;
                }
                let Ok(meta) = entry.metadata() else { continue };
                if meta.len() == 0 {
                    continue;
                }
                if let Ok(mtime) = meta.modified() {
                    let age = now.duration_since(mtime).unwrap_or_default();
                    if age <= Duration::from_secs(120) {
                        known.insert(p.clone());
                        found.push(p);
                    } else {
                        // Old file discovered later -> seed without triggering
                        known.insert(p);
                    }
                }
            }
        }
        found
    }
}

/// Detects a left-side undownloaded document card in OCR lines (e.g. `台账.xlsx` + `未下载`).
fn find_undownloaded_file_card(messages: &[ChatMessage]) -> Option<(f32, String)> {
    const EXTS: &[&str] = &[".pdf", ".xlsx", ".docx", ".pptx", ".csv", ".txt", ".md"];
    let last_right_idx = messages
        .iter()
        .rposition(|m| m.side == "right" && !m.text.trim().is_empty())
        .map(|i| i + 1)
        .unwrap_or(0);
    let tail = &messages[last_right_idx..];
    for (idx, m) in tail.iter().enumerate() {
        if m.side != "left" {
            continue;
        }
        let low = m.text.to_lowercase();
        if EXTS.iter().any(|e| low.contains(e)) {
            let nearby_undownloaded = tail
                .iter()
                .skip(idx)
                .take(3)
                .any(|n| n.text.contains("未下载") || n.text.contains("MB") || n.text.contains("KB"));
            if nearby_undownloaded {
                return Some((m.top, format!("{}::{:.0}", m.text.trim(), m.top / 20.0)));
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn msg(side: &str, text: &str) -> ChatMessage {
        ChatMessage {
            side: side.into(),
            text: text.into(),
            score: 0.95,
            top: 0.0,
            image_path: None,
            media_dhash: None,
            file_path: None,
            file_name: None,
            file_ext: None,
            is_voice_transcript: false,
            link_url: None,
            link_title: None,
                sent_time_label: None,
        }
    }

    #[test]
    fn parses_voice_bubble_seconds_and_rejects_normal_text() {
        assert_eq!(parse_voice_bubble_seconds("5\""), Some(5));
        assert_eq!(parse_voice_bubble_seconds("))) 12”"), Some(12));
        assert_eq!(parse_voice_bubble_seconds("8'"), Some(8));
        assert_eq!(parse_voice_bubble_seconds("60″"), Some(60));
        assert_eq!(parse_voice_bubble_seconds("6秒"), Some(6));
        assert_eq!(parse_voice_bubble_seconds("9) 2\" 。 BRE"), Some(2));
        assert_eq!(parse_voice_bubble_seconds(")) 5\" 转文字"), Some(5));
        assert_eq!(parse_voice_bubble_seconds("[语音] 2”"), Some(2));
        // Reject out-of-range, normal sentences, and quoted prose
        assert_eq!(parse_voice_bubble_seconds("0\""), None);
        assert_eq!(parse_voice_bubble_seconds("75\""), None);
        assert_eq!(parse_voice_bubble_seconds("5\" 苹果手机"), None);
        assert_eq!(parse_voice_bubble_seconds("他说\"12点见\""), None);
        assert_eq!(parse_voice_bubble_seconds("12:30"), None);
    }

    #[test]
    fn safe_menu_matcher_selects_target_and_blocks_destructive_items() {
        let lines = vec![
            OcrLine { text: "转发".into(), score: 0.99, left: 10.0, top: 10.0, right: 60.0, bottom: 30.0 },
            OcrLine { text: "删除转文字".into(), score: 0.99, left: 10.0, top: 40.0, right: 90.0, bottom: 60.0 },
            OcrLine { text: "撤回".into(), score: 0.99, left: 10.0, top: 70.0, right: 60.0, bottom: 90.0 },
            OcrLine { text: "转文字".into(), score: 0.98, left: 12.0, top: 100.0, right: 72.0, bottom: 120.0 },
            OcrLine { text: "复制链接".into(), score: 0.98, left: 12.0, top: 130.0, right: 84.0, bottom: 150.0 },
        ];
        // Must skip "删除转文字" and hit genuine "转文字"
        let (vx, vy) = find_safe_menu_item_coords(&lines, &["转文字", "转为文字"]).unwrap();
        assert!((vx - 42.0).abs() < 0.1 && (vy - 110.0).abs() < 0.1);

        let (lx, ly) = find_safe_menu_item_coords(&lines, &["复制链接", "复制网址"]).unwrap();
        assert!((lx - 48.0).abs() < 0.1 && (ly - 140.0).abs() < 0.1);

        // Destructive-only menu returns None (triggering immediate Escape)
        let danger_only = vec![
            OcrLine { text: "删除".into(), score: 0.99, left: 10.0, top: 10.0, right: 50.0, bottom: 30.0 },
            OcrLine { text: "撤回".into(), score: 0.99, left: 10.0, top: 40.0, right: 50.0, bottom: 60.0 },
        ];
        assert!(find_safe_menu_item_coords(&danger_only, &["转文字"]).is_none());
    }

    #[test]
    fn classifies_mini_program_and_link_cards_without_touching_stickers() {
        assert_eq!(
            classify_left_media_card("[小程序] 粤省事", 220, 200, true),
            LeftMediaKind::MiniProgram
        );
        assert_eq!(
            classify_left_media_card("[链接] 2026年医保最新缴费标准", 240, 110, true),
            LeftMediaKind::LinkCard
        );
        assert_eq!(
            classify_left_media_card("[动画表情] 我不怕", 140, 140, true),
            LeftMediaKind::PhotoOrSticker
        );
        assert_eq!(
            classify_left_media_card("[图片]", 240, 110, true),
            LeftMediaKind::PhotoOrSticker
        );
    }

    #[test]
    fn push_chat_message_block_routes_voice_link_file_and_image_blocks() {
        let mut voice = msg("left", "帮我查一下明天的天气");
        voice.is_voice_transcript = true;

        let mut link = msg("left", "政策全文");
        link.link_url = Some("https://mp.weixin.qq.com/s/test123".into());
        link.link_title = Some("政策全文".into());

        let mut file = msg("left", "姓名,学历\n张三,本科");
        file.file_path = Some("/tmp/roster.csv".into());
        file.file_name = Some("roster.csv".into());
        file.file_ext = Some("csv".into());

        let mut blocks = Vec::new();
        push_chat_message_block(&mut blocks, &voice);
        push_chat_message_block(&mut blocks, &link);
        push_chat_message_block(&mut blocks, &file);

        let ev = CanonicalEvent {
            event_id: "test-1".into(),
            channel_id: "wechat".into(),
            account_id: "default".into(),
            thread_id: "tester".into(),
            thread_title: "tester".into(),
            thread_kind: ThreadKind::Direct,
            sender_handle: "tester".into(),
            sender_name: "tester".into(),
            is_self: false,
            blocks,
            turn_anchor: "t_1".into(),
            occurred_at: "2026-12-28 16:50:00".into(),
        };
        let combined = ev.combined_text();
        assert!(combined.contains("[语音转文字] 帮我查一下明天的天气"));
        assert!(combined.contains("[链接] 政策全文 (https://mp.weixin.qq.com/s/test123)"));
        assert!(combined.contains("[文件: roster.csv (.csv)]"));
        assert_eq!(ev.file_paths(), vec!["/tmp/roster.csv".to_string()]);
        assert_eq!(
            yuzu_core::ingest::extract_urls_from_text(&combined),
            vec!["https://mp.weixin.qq.com/s/test123".to_string()]
        );
    }

    #[test]
    fn finds_undownloaded_file_card_only_after_last_reply_and_cleans_preview_titles() {
        assert_eq!(clean_card_title_from_preview("[链接] 医保缴费指南"), "医保缴费指南");
        assert_eq!(clean_card_title_from_preview("[小程序] 粤省事"), "粤省事");

        let mut old_card = msg("left", "旧表格.xlsx");
        old_card.top = 20.0;
        let mut old_status = msg("left", "未下载");
        old_status.top = 40.0;
        let mut reply = msg("right", "已收到");
        reply.top = 80.0;
        let mut new_card = msg("left", "新通知.pdf");
        new_card.top = 140.0;
        let mut new_status = msg("left", "1.2MB 未下载");
        new_status.top = 160.0;

        // Ignores old card before reply; detects new allowed PDF card after reply
        let found = find_undownloaded_file_card(&[old_card.clone(), old_status.clone(), reply.clone(), new_card, new_status]);
        assert!(found.is_some());
        assert!((found.unwrap().0 - 140.0).abs() < 0.1);

        // Rejects disallowed executable card
        let mut bad_card = msg("left", "payload.exe");
        bad_card.top = 140.0;
        let mut bad_status = msg("left", "未下载");
        bad_status.top = 160.0;
        assert!(find_undownloaded_file_card(&[reply, bad_card, bad_status]).is_none());
    }

    #[test]
    fn ocr_jitter_dedup_catches_single_char_drop_and_supports_multiset_repeats() {
        let mut seen: HashMap<String, usize> = HashMap::new();
        seen.insert("前面出bug了，你先别急，我先帮你修复".to_string(), 1);
        seen.insert("好的".to_string(), 1);

        assert_eq!(
            find_ocr_jitter_key("前面出bug了，你先急，我先帮你修复", &seen).as_deref(),
            Some("前面出bug了，你先别急，我先帮你修复")
        );
        assert!(find_ocr_jitter_key("好的，那我等你修好", &seen).is_none());
        assert!(find_ocr_jitter_key("行吧", &seen).is_none());
    }

    #[test]
    fn recovers_trailing_unreplied_left_after_restart_without_replaying_replied_or_untouched() {
        // Active chat interrupted right after peer replied -> MUST recover trailing left line
        let interrupted = vec![
            msg("left", "你好"),
            msg("right", "哈喽呀"),
            msg("left", "我这是向你打招呼，你看不懂吗"),
        ];
        let rec_interrupted: Vec<String> = collect_trailing_unreplied_left(&interrupted, true)
            .into_iter()
            .map(|m| m.text)
            .collect();
        assert_eq!(rec_interrupted, vec!["我这是向你打招呼，你看不懂吗"]);

        // Already replied (green bubble is last) -> MUST return empty
        let replied = vec![
            msg("left", "你好"),
            msg("right", "【AI - Mochi】\n哈喽呀"),
        ];
        assert!(collect_trailing_unreplied_left(&replied, true).is_empty());

        // Untouched chat with no prior right-side reply -> skipped on startup, recovered on unread badge
        let untouched = vec![msg("left", "三天前的消息")];
        assert!(collect_trailing_unreplied_left(&untouched, true).is_empty());
        let rec_untouched: Vec<String> = collect_trailing_unreplied_left(&untouched, false)
            .into_iter()
            .map(|m| m.text)
            .collect();
        assert_eq!(rec_untouched, vec!["三天前的消息"]);
    }

    #[test]
    fn binds_timestamps_and_isolates_latest_time_block_across_days() {
        assert_eq!(parse_wechat_timestamp_label("星期一 23:31").as_deref(), Some("星期一 23:31"));
        assert_eq!(parse_wechat_timestamp_label("14:26").as_deref(), Some("14:26"));
        assert!(parse_wechat_timestamp_label("你好呀").is_none());
        assert!(is_historical_timestamp_label("星期一 23:31"));
        assert!(!is_historical_timestamp_label("14:26"));

        let mut right_reply = msg("right", "[己方语音:y10]");
        right_reply.top = 120.0;
        let mut old_hi = msg("left", "你好呀");
        old_hi.top = 240.0;
        let mut new_hi = msg("left", "你好呀");
        new_hi.top = 360.0;
        let mut msgs = vec![right_reply, old_hi, new_hi];

        bind_timestamps_to_messages(
            &mut msgs,
            &[(200.0, "星期一 23:31".into()), (320.0, "14:26".into())],
        );
        let isolated = collect_trailing_unreplied_left(&msgs, false);
        assert_eq!(isolated.len(), 1);
        assert_eq!(isolated[0].sent_time_label.as_deref(), Some("14:26"));

        let only_old = vec![msgs[0].clone(), msgs[1].clone()];
        assert!(collect_trailing_unreplied_left(&only_old, true).is_empty());
    }
}
