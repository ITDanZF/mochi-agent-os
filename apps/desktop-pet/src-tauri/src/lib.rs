mod model_loader;
mod window_ctrl;

use model_loader::{validate_and_register_model_inner, ValidatedModelPayload};
use std::sync::{Arc, Mutex};
use tauri::{
    menu::{Menu, MenuItem},
    tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent},
    AppHandle, Emitter, Manager, State,
};
use window_ctrl::{
    position_window_bottom_right, spawn_click_through_poller, ClickThroughState, InteractiveRect,
    SharedClickThrough,
};

#[tauri::command]
fn update_interactive_rects(
    state: State<'_, SharedClickThrough>,
    rects: Vec<InteractiveRect>,
) {
    if let Ok(mut guard) = state.lock() {
        guard.rects = rects;
    }
}

#[tauri::command]
fn set_click_through_lock(
    app: AppHandle,
    state: State<'_, SharedClickThrough>,
    locked: bool,
) -> Result<(), String> {
    if let Ok(mut guard) = state.lock() {
        guard.locked = locked;
        if let Some(win) = app.get_webview_window("main") {
            let _ = win.set_ignore_cursor_events(locked);
            guard.currently_ignoring = locked;
        }
    }
    let _ = app.emit("tray-lock-changed", locked);
    Ok(())
}

#[tauri::command]
fn validate_and_register_model(
    app: AppHandle,
    model_path: String,
) -> Result<ValidatedModelPayload, String> {
    validate_and_register_model_inner(&app, &model_path)
}

fn setup_tray(app: &AppHandle, click_state: SharedClickThrough) -> tauri::Result<()> {
    let toggle_show = MenuItem::with_id(app, "toggle_show", "显示 / 隐藏桌宠", true, None::<&str>)?;
    let toggle_lock = MenuItem::with_id(app, "toggle_lock", "切换穿透锁定 / 解锁", true, None::<&str>)?;
    let reset_pos = MenuItem::with_id(app, "reset_pos", "回到右下角默认位置", true, None::<&str>)?;
    let import_model = MenuItem::with_id(app, "import_model", "导入本地 Live2D 模型 (.model3.json)", true, None::<&str>)?;
    let open_console = MenuItem::with_id(app, "open_console", "打开 Agent 控制台", true, None::<&str>)?;
    let quit = MenuItem::with_id(app, "quit", "退出桌宠", true, None::<&str>)?;

    let menu = Menu::with_items(
        app,
        &[
            &toggle_show,
            &toggle_lock,
            &reset_pos,
            &import_model,
            &open_console,
            &quit,
        ],
    )?;

    let icon = app
        .default_window_icon()
        .cloned()
        .expect("default window icon configured in tauri.conf.json");

    TrayIconBuilder::with_id("mochi-pet-tray")
        .icon(icon)
        .tooltip("Mochi Live2D 桌宠")
        .menu(&menu)
        .show_menu_on_left_click(false)
        .on_tray_icon_event(|tray, event| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                let app = tray.app_handle();
                if let Some(win) = app.get_webview_window("main") {
                    if win.is_visible().unwrap_or(false) {
                        let _ = win.hide();
                    } else {
                        let _ = win.show();
                        let _ = win.set_focus();
                    }
                }
            }
        })
        .on_menu_event(move |app, event| match event.id.as_ref() {
            "toggle_show" => {
                if let Some(win) = app.get_webview_window("main") {
                    if win.is_visible().unwrap_or(false) {
                        let _ = win.hide();
                    } else {
                        let _ = win.show();
                    }
                }
            }
            "toggle_lock" => {
                let next_locked = {
                    let mut guard = click_state.lock().expect("click_state lock");
                    guard.locked = !guard.locked;
                    if let Some(win) = app.get_webview_window("main") {
                        let _ = win.set_ignore_cursor_events(guard.locked);
                        guard.currently_ignoring = guard.locked;
                    }
                    guard.locked
                };
                let _ = app.emit("tray-lock-changed", next_locked);
            }
            "reset_pos" => {
                position_window_bottom_right(app);
            }
            "import_model" => {
                let _ = app.emit("tray-import-model", ());
            }
            "open_console" => {
                let _ = app.emit("tray-open-console", ());
            }
            "quit" => {
                app.exit(0);
            }
            _ => {}
        })
        .build(app)?;

    Ok(())
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let click_state: SharedClickThrough = Arc::new(Mutex::new(ClickThroughState::default()));
    let tray_click_state = click_state.clone();
    let poller_click_state = click_state.clone();

    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_opener::init())
        .manage(click_state)
        .invoke_handler(tauri::generate_handler![
            update_interactive_rects,
            set_click_through_lock,
            validate_and_register_model
        ])
        .setup(move |app| {
            let handle = app.handle().clone();
            position_window_bottom_right(&handle);
            setup_tray(&handle, tray_click_state)?;
            spawn_click_through_poller(handle, poller_click_state);
            Ok(())
        })
        .run(tauri::generate_context!())
        .expect("failed running Mochi Live2D desktop pet");
}
