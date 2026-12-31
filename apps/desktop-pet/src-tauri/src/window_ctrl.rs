use serde::Deserialize;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tauri::{AppHandle, Manager, PhysicalPosition};

#[derive(Debug, Clone, Deserialize)]
pub struct InteractiveRect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

#[derive(Default)]
pub struct ClickThroughState {
    pub rects: Vec<InteractiveRect>,
    pub locked: bool,
    pub currently_ignoring: bool,
}

pub type SharedClickThrough = Arc<Mutex<ClickThroughState>>;

pub fn position_window_bottom_right(app: &AppHandle) {
    let Some(win) = app.get_webview_window("main") else {
        return;
    };
    let Ok(Some(monitor)) = win.current_monitor() else {
        return;
    };
    let Ok(win_size) = win.outer_size() else {
        return;
    };
    let work = monitor.work_area();
    let margin = 16i32;
    let target_x = work.position.x + (work.size.width as i32) - (win_size.width as i32) - margin;
    let target_y = work.position.y + (work.size.height as i32) - (win_size.height as i32) - margin;
    let _ = win.set_position(PhysicalPosition::new(target_x.max(0), target_y.max(0)));
}

#[cfg(windows)]
fn get_screen_cursor_pos() -> Option<(i32, i32)> {
    use windows_sys::Win32::Foundation::POINT;
    use windows_sys::Win32::UI::WindowsAndMessaging::GetCursorPos;
    let mut pt = POINT { x: 0, y: 0 };
    let ok = unsafe { GetCursorPos(&mut pt) };
    if ok != 0 {
        Some((pt.x, pt.y))
    } else {
        None
    }
}

#[cfg(not(windows))]
fn get_screen_cursor_pos() -> Option<(i32, i32)> {
    None
}

/// Polls global cursor position every 55ms on Windows and toggles `set_ignore_cursor_events`
/// so transparent window background passes clicks straight through to underlying desktop apps,
/// while hovering over the Live2D pet, status card, or toolbar immediately restores interaction.
pub fn spawn_click_through_poller(app: AppHandle, state: SharedClickThrough) {
    std::thread::spawn(move || loop {
        std::thread::sleep(Duration::from_millis(55));
        let Some(win) = app.get_webview_window("main") else {
            continue;
        };
        if !win.is_visible().unwrap_or(false) {
            continue;
        }
        let Ok(win_pos) = win.outer_position() else {
            continue;
        };
        let scale = win.scale_factor().unwrap_or(1.0);
        let Some((cx, cy)) = get_screen_cursor_pos() else {
            continue;
        };

        let local_x = (cx - win_pos.x) as f64 / scale;
        let local_y = (cy - win_pos.y) as f64 / scale;

        let should_ignore = {
            let guard = state.lock().expect("click_through lock");
            if guard.locked {
                true
            } else if guard.rects.is_empty() {
                false
            } else {
                !guard.rects.iter().any(|r| {
                    local_x >= r.x - 4.0
                        && local_x <= r.x + r.width + 4.0
                        && local_y >= r.y - 4.0
                        && local_y <= r.y + r.height + 4.0
                })
            }
        };

        let mut guard = state.lock().expect("click_through lock");
        if guard.currently_ignoring != should_ignore {
            if win.set_ignore_cursor_events(should_ignore).is_ok() {
                guard.currently_ignoring = should_ignore;
            }
        }
    });
}
