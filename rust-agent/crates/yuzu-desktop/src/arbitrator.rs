//! Desktop arbitration state machine shared between `WeChatDriver` and `yuzu-mcp`:
//! - `DesktopLease`: automatically yields WeChat background polling while external MCP operates GUI.
//! - Human takeover detection: pauses MCP if human moves the Selkies cursor >24px.
//! - Emergency stop: hard kill-switch blocking all MCP writes until cleared in Web Console.
//! - Deterministic coordinate scaling (`image_px` and `normalized_1000` -> real X11 pixels).

use anyhow::{bail, Result};
use serde::{Deserialize, Serialize};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Coordinate system accepted by MCP mouse tools.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CoordMode {
    ImagePx,
    Normalized1000,
}

impl CoordMode {
    pub fn from_opt_str(raw: Option<&str>) -> Result<Self> {
        match raw.map(|s| s.trim().to_lowercase()).as_deref() {
            None | Some("") | Some("image_px") => Ok(Self::ImagePx),
            Some("normalized_1000") => Ok(Self::Normalized1000),
            Some(other) => bail!("不支持的 coord_mode `{other}`（仅支持 `image_px` 或 `normalized_1000`）"),
        }
    }
}

/// Cached viewport geometry from the most recent `desktop_screenshot` call so model coordinates
/// map back to exact real X11 pixels with ±1px accuracy (eliminating grounding drift).
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct LastViewport {
    pub offset_x: i32,
    pub offset_y: i32,
    pub real_width: u32,
    pub real_height: u32,
    pub image_width: u32,
    pub image_height: u32,
}

impl LastViewport {
    pub fn full_screen(real_w: u32, real_h: u32, img_w: u32, img_h: u32) -> Self {
        Self {
            offset_x: 0,
            offset_y: 0,
            real_width: real_w.max(1),
            real_height: real_h.max(1),
            image_width: img_w.max(1),
            image_height: img_h.max(1),
        }
    }

    pub fn resolve(&self, x: f32, y: f32, mode: CoordMode) -> (i32, i32) {
        match mode {
            CoordMode::ImagePx => {
                let rx = (x.clamp(0.0, self.image_width as f32)
                    * (self.real_width as f32 / self.image_width.max(1) as f32))
                    .round() as i32;
                let ry = (y.clamp(0.0, self.image_height as f32)
                    * (self.real_height as f32 / self.image_height.max(1) as f32))
                    .round() as i32;
                (
                    self.offset_x + rx.clamp(0, self.real_width.saturating_sub(1) as i32),
                    self.offset_y + ry.clamp(0, self.real_height.saturating_sub(1) as i32),
                )
            }
            CoordMode::Normalized1000 => {
                let rx = ((x.clamp(0.0, 1000.0) / 1000.0) * (self.real_width as f32)).round() as i32;
                let ry = ((y.clamp(0.0, 1000.0) / 1000.0) * (self.real_height as f32)).round() as i32;
                (
                    self.offset_x + rx.clamp(0, self.real_width.saturating_sub(1) as i32),
                    self.offset_y + ry.clamp(0, self.real_height.saturating_sub(1) as i32),
                )
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LeaseAcquireOutcome {
    Granted,
    BlockedEmergencyStop,
    PausedByHumanTakeover {
        expected: (i32, i32),
        actual: (i32, i32),
    },
}

#[derive(Debug, Clone, Serialize)]
pub struct DesktopStatusSnapshot {
    pub state: String,
    pub lease_holder: Option<String>,
    pub lease_remaining_secs: u64,
    pub human_paused: bool,
    pub human_pause_remaining_secs: u64,
    pub emergency_stopped: bool,
    pub last_viewport: Option<LastViewport>,
}

#[derive(Default)]
struct ArbitratorInner {
    lease_holder: Option<String>,
    lease_expires_at: Option<Instant>,
    last_mcp_cursor: Option<(i32, i32)>,
    human_paused_until: Option<Instant>,
    emergency_stopped: bool,
    last_viewport: Option<LastViewport>,
}

/// Shared concurrency arbitrator coordinating `yuzu-mcp` and `WeChatDriver`.
#[derive(Default)]
pub struct DesktopArbitrator {
    inner: Mutex<ArbitratorInner>,
}

impl DesktopArbitrator {
    const HUMAN_CURSOR_THRESHOLD_PX: i32 = 24;
    const HUMAN_PAUSE_COOLDOWN: Duration = Duration::from_secs(15);

    pub fn new() -> Self {
        Self::default()
    }

    /// Acquires or renews the desktop lease for an MCP GUI action.
    /// Automatically detects if a human moved the cursor >24px in Selkies desktop and yields.
    pub fn acquire_lease(
        &self,
        holder: &str,
        ttl_secs: u64,
        detect_human_takeover: bool,
        current_cursor: Option<(i32, i32)>,
    ) -> LeaseAcquireOutcome {
        let mut g = self.inner.lock().expect("arbitrator lock");
        let now = Instant::now();

        if g.emergency_stopped {
            return LeaseAcquireOutcome::BlockedEmergencyStop;
        }

        if let Some(until) = g.human_paused_until {
            if now < until {
                let expected = g.last_mcp_cursor.unwrap_or((0, 0));
                let actual = current_cursor.unwrap_or(expected);
                return LeaseAcquireOutcome::PausedByHumanTakeover { expected, actual };
            }
            // Human cooldown elapsed -> auto-clear pause and reset cursor baseline
            g.human_paused_until = None;
            g.last_mcp_cursor = current_cursor;
        }

        let lease_currently_active = g.lease_expires_at.is_some_and(|exp| now < exp);
        if detect_human_takeover && lease_currently_active {
            if let (Some((lx, ly)), Some((cx, cy))) = (g.last_mcp_cursor, current_cursor) {
                let dist = (cx - lx).abs() + (cy - ly).abs();
                if dist > Self::HUMAN_CURSOR_THRESHOLD_PX {
                    g.human_paused_until = Some(now + Self::HUMAN_PAUSE_COOLDOWN);
                    g.last_mcp_cursor = Some((cx, cy));
                    return LeaseAcquireOutcome::PausedByHumanTakeover {
                        expected: (lx, ly),
                        actual: (cx, cy),
                    };
                }
            }
        }

        g.lease_holder = Some(holder.to_string());
        g.lease_expires_at = Some(now + Duration::from_secs(ttl_secs.clamp(5, 600)));
        if let Some(cur) = current_cursor {
            g.last_mcp_cursor = Some(cur);
        }
        LeaseAcquireOutcome::Granted
    }

    /// Updates the recorded cursor coordinates immediately after an MCP mouse action.
    pub fn record_mcp_cursor(&self, x: i32, y: i32) {
        let mut g = self.inner.lock().expect("arbitrator lock");
        g.last_mcp_cursor = Some((x, y));
    }

    /// Updates the cached screenshot viewport geometry for accurate coordinate back-projection.
    pub fn record_viewport(&self, vp: LastViewport) {
        let mut g = self.inner.lock().expect("arbitrator lock");
        g.last_viewport = Some(vp);
    }

    pub fn last_viewport(&self) -> Option<LastViewport> {
        self.inner.lock().expect("arbitrator lock").last_viewport
    }

    /// Returns `true` when external MCP currently owns the desktop lease so `WeChatDriver` should yield.
    pub fn is_mcp_holding_desktop(&self) -> bool {
        let mut g = self.inner.lock().expect("arbitrator lock");
        let now = Instant::now();
        if let Some(exp) = g.lease_expires_at {
            if now < exp {
                return true;
            }
            g.lease_expires_at = None;
            g.lease_holder = None;
            g.last_mcp_cursor = None;
        }
        false
    }

    pub fn is_emergency_stopped(&self) -> bool {
        self.inner.lock().expect("arbitrator lock").emergency_stopped
    }

    pub fn release_lease(&self) {
        let mut g = self.inner.lock().expect("arbitrator lock");
        g.lease_holder = None;
        g.lease_expires_at = None;
        g.last_mcp_cursor = None;
        g.human_paused_until = None;
    }

    pub fn trigger_emergency_stop(&self) {
        let mut g = self.inner.lock().expect("arbitrator lock");
        g.emergency_stopped = true;
        g.lease_holder = None;
        g.lease_expires_at = None;
        g.last_mcp_cursor = None;
        g.human_paused_until = None;
    }

    pub fn clear_emergency_stop(&self) {
        let mut g = self.inner.lock().expect("arbitrator lock");
        g.emergency_stopped = false;
        g.human_paused_until = None;
    }

    pub fn resume_from_human_pause(&self) {
        let mut g = self.inner.lock().expect("arbitrator lock");
        g.human_paused_until = None;
        g.last_mcp_cursor = None;
    }

    pub fn status_snapshot(&self) -> DesktopStatusSnapshot {
        let mut g = self.inner.lock().expect("arbitrator lock");
        let now = Instant::now();

        let lease_remaining = match g.lease_expires_at {
            Some(exp) if now < exp => (exp - now).as_secs().max(1),
            Some(_) => {
                g.lease_expires_at = None;
                g.lease_holder = None;
                g.last_mcp_cursor = None;
                0
            }
            None => 0,
        };
        let human_remaining = match g.human_paused_until {
            Some(until) if now < until => (until - now).as_secs().max(1),
            Some(_) => {
                g.human_paused_until = None;
                0
            }
            None => 0,
        };

        let state = if g.emergency_stopped {
            "emergency_stopped"
        } else if human_remaining > 0 {
            "human_paused"
        } else if lease_remaining > 0 {
            "mcp_active"
        } else {
            "wechat_idle"
        };

        DesktopStatusSnapshot {
            state: state.into(),
            lease_holder: if lease_remaining > 0 { g.lease_holder.clone() } else { None },
            lease_remaining_secs: lease_remaining,
            human_paused: human_remaining > 0,
            human_pause_remaining_secs: human_remaining,
            emergency_stopped: g.emergency_stopped,
            last_viewport: g.last_viewport,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_image_px_and_normalized_1000_coordinates_accurately() {
        let vp = LastViewport {
            offset_x: 100,
            offset_y: 50,
            real_width: 1920,
            real_height: 1080,
            image_width: 1280,
            image_height: 720,
        };
        // Center in image_px (640, 360) -> (100 + 960, 50 + 540)
        assert_eq!(vp.resolve(640.0, 360.0, CoordMode::ImagePx), (1060, 590));
        // Center in normalized_1000 (500, 500) -> (100 + 960, 50 + 540)
        assert_eq!(vp.resolve(500.0, 500.0, CoordMode::Normalized1000), (1060, 590));
        // Top-left corner (0, 0) -> (100, 50)
        assert_eq!(vp.resolve(0.0, 0.0, CoordMode::ImagePx), (100, 50));
    }

    #[test]
    fn detects_human_cursor_takeover_and_honors_emergency_stop() {
        let arb = DesktopArbitrator::new();
        assert!(!arb.is_mcp_holding_desktop());

        // First acquire grants lease and records cursor
        assert_eq!(
            arb.acquire_lease("mcp", 60, true, Some((200, 200))),
            LeaseAcquireOutcome::Granted
        );
        assert!(arb.is_mcp_holding_desktop());

        // Small jitter (<=24px) keeps lease active
        assert_eq!(
            arb.acquire_lease("mcp", 60, true, Some((210, 205))),
            LeaseAcquireOutcome::Granted
        );

        // Human moves cursor 150px away -> automatic human pause!
        assert!(matches!(
            arb.acquire_lease("mcp", 60, true, Some((360, 205))),
            LeaseAcquireOutcome::PausedByHumanTakeover { .. }
        ));
        assert!(arb.status_snapshot().human_paused);

        // Manual resume clears pause
        arb.resume_from_human_pause();
        assert_eq!(
            arb.acquire_lease("mcp", 60, true, Some((360, 205))),
            LeaseAcquireOutcome::Granted
        );

        // Emergency stop blocks all subsequent acquires until manually cleared
        arb.trigger_emergency_stop();
        assert!(!arb.is_mcp_holding_desktop());
        assert_eq!(
            arb.acquire_lease("mcp", 60, true, Some((360, 205))),
            LeaseAcquireOutcome::BlockedEmergencyStop
        );
        arb.clear_emergency_stop();
        assert_eq!(
            arb.acquire_lease("mcp", 60, true, Some((360, 205))),
            LeaseAcquireOutcome::Granted
        );
    }
}
