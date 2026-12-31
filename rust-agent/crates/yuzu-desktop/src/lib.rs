//! Shared container desktop primitives for Mochi OS MCP & channel drivers:
//! - `DesktopArbitrator`: Single-Writer `DesktopLease`, human cursor takeover detection, emergency stop, and coordinate scaling.
//! - `x11_ops`: `x11rb` full-screen/window capture, window listing/management, `PrivacyMasker` pixel occlusion & click guard,
//!   UTF-8 safe keyboard paste, mouse click/drag/scroll, and coordinate grid/guide overlays.
//! - `ocr_map`: Sparse-text Tesseract OCR element coordinate map for vision-assist and text-only models.

pub mod arbitrator;
pub mod ocr_map;
pub mod x11_ops;

pub use arbitrator::{
    CoordMode, DesktopArbitrator, DesktopStatusSnapshot, LastViewport, LeaseAcquireOutcome,
};
pub use ocr_map::{extract_ocr_map, OcrElement};
pub use x11_ops::{
    app_launch, capture_screen_or_window, check_point_privacy_blocked, clipboard_get,
    clipboard_set, draw_coordinate_grid, draw_guide_marker, encode_screenshot, keyboard_press,
    keyboard_type, list_windows, mouse_click, mouse_drag, mouse_move, mouse_scroll, query_pointer,
    query_screen_size, release_all_modifiers, window_manage, CaptureResult, DesktopWindow,
    ScreenSize,
};
