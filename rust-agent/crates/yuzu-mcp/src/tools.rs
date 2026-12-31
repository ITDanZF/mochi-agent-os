//! Phase 1 MCP Tool Registry & Execution Engine (19 layered OS tools: Eyes + Hands + Tools + Lease).

use crate::safety::{assert_path_allowed, run_sandboxed_shell};
use crate::McpRuntime;
use anyhow::{bail, Result};
use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use serde_json::{json, Value};
use std::time::Duration;
use yuzu_desktop::{
    app_launch, capture_screen_or_window, check_point_privacy_blocked, clipboard_get,
    clipboard_set, draw_coordinate_grid, draw_guide_marker, encode_screenshot, extract_ocr_map,
    keyboard_press, keyboard_type, list_windows, mouse_click, mouse_drag, mouse_move, mouse_scroll,
    query_pointer, query_screen_size, window_manage, CoordMode, LastViewport, LeaseAcquireOutcome,
};

/// Returns the complete MCP `tools/list` catalog matching RFC v2.0 Phase 1 schemas.
pub fn tool_definitions() -> Value {
    json!([
        {
            "name": "desktop_screenshot",
            "description": "截取隔离 Linux 容器桌面或指定窗口的当前画面，返回标准 ImageContent 与坐标系元数据（隐私窗口会自动涂黑遮罩）。支持 max_edge 缩放防坐标漂移与 with_grid 坐标标尺网格。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "target_window": { "type": "string", "description": "可选：窗口 ID 或标题关键字，留空截全屏" },
                    "max_edge": { "type": "integer", "description": "可选：长边最大像素（默认 1280，0 表示原图）" },
                    "format": { "type": "string", "enum": ["jpeg", "png"], "description": "可选：jpeg（默认，省 Token）或 png" },
                    "with_grid": { "type": "boolean", "description": "可选：是否叠加 100px 半透明坐标标尺网格（默认 false）" }
                }
            }
        },
        {
            "name": "desktop_ocr_map",
            "description": "使用容器内置 Tesseract (chi_sim+eng) 识别桌面或局部区域的所有文字元素，返回对齐截图坐标系的可点击坐标列表（适合纯文本模型盲操或精定位小字）。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "target_window": { "type": "string", "description": "可选：目标窗口 ID 或标题" },
                    "region": {
                        "type": "object",
                        "description": "可选：局部放大识别区域（当前截图坐标系）",
                        "properties": {
                            "x": { "type": "integer" },
                            "y": { "type": "integer" },
                            "w": { "type": "integer" },
                            "h": { "type": "integer" }
                        },
                        "required": ["x", "y", "w", "h"]
                    }
                }
            }
        },
        {
            "name": "desktop_window_list",
            "description": "列出容器桌面当前所有可见窗口（win_id、标题、wm_class、位置尺寸、是否激活、是否处于隐私遮罩保护）。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "include_hidden": { "type": "boolean", "description": "预留参数，默认 false" }
                }
            }
        },
        {
            "name": "mouse_click",
            "description": "在指定坐标执行鼠标左键/右键/中键单击或双击。服务端自动将截图坐标或 0..1000 归一化坐标反算为真实 X11 像素，默认操作后自动等待重绘并附带最新截图。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "x": { "type": "number", "description": "横坐标（默认基于上次 desktop_screenshot 图像坐标系）" },
                    "y": { "type": "number", "description": "纵坐标" },
                    "coord_mode": { "type": "string", "enum": ["image_px", "normalized_1000"] },
                    "button": { "type": "string", "enum": ["left", "right", "middle"] },
                    "clicks": { "type": "integer", "minimum": 1, "maximum": 3 },
                    "return_screenshot": { "type": "boolean", "description": "默认 true：操作后自动返回最新画面" },
                    "settle_ms": { "type": "integer", "description": "操作后等待重绘毫秒数（默认 220）" }
                },
                "required": ["x", "y"]
            }
        },
        {
            "name": "mouse_move",
            "description": "移动鼠标光标到指定坐标（可用于悬停触发 Tooltip 或下拉菜单）。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "x": { "type": "number" },
                    "y": { "type": "number" },
                    "coord_mode": { "type": "string", "enum": ["image_px", "normalized_1000"] },
                    "return_screenshot": { "type": "boolean" }
                },
                "required": ["x", "y"]
            }
        },
        {
            "name": "mouse_drag",
            "description": "按住左键从起点平滑插值拖拽到终点（适合滑块、框选、拖动窗口）。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "from_x": { "type": "number" },
                    "from_y": { "type": "number" },
                    "to_x": { "type": "number" },
                    "to_y": { "type": "number" },
                    "duration_ms": { "type": "integer", "description": "拖拽耗时毫秒（默认 300）" },
                    "coord_mode": { "type": "string", "enum": ["image_px", "normalized_1000"] },
                    "return_screenshot": { "type": "boolean" }
                },
                "required": ["from_x", "from_y", "to_x", "to_y"]
            }
        },
        {
            "name": "mouse_scroll",
            "description": "先将光标移至指定区域再发送上下左右滚轮事件。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "x": { "type": "number" },
                    "y": { "type": "number" },
                    "direction": { "type": "string", "enum": ["up", "down", "left", "right"] },
                    "steps": { "type": "integer", "minimum": 1, "maximum": 20 },
                    "coord_mode": { "type": "string", "enum": ["image_px", "normalized_1000"] },
                    "return_screenshot": { "type": "boolean" }
                },
                "required": ["x", "y", "direction"]
            }
        },
        {
            "name": "keyboard_type",
            "description": "向当前焦点输入任意文本（中文/Emoji 自动走无损剪贴板备份粘贴，彻底杜绝乱码），支持先清空或输完自动回车。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "text": { "type": "string", "description": "待输入文本（上限 4000 字）" },
                    "clear_first": { "type": "boolean", "description": "默认 false：是否先 Ctrl+A + BackSpace" },
                    "submit": { "type": "boolean", "description": "默认 false：输完后是否敲 Return" },
                    "return_screenshot": { "type": "boolean", "description": "默认 true" }
                },
                "required": ["text"]
            }
        },
        {
            "name": "keyboard_press",
            "description": "发送按键或组合热键（如 Return、Escape、ctrl+l、Alt+Tab），自动清理修饰键防止卡键。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "keys": { "type": "string" },
                    "repeat": { "type": "integer", "minimum": 1, "maximum": 10 },
                    "return_screenshot": { "type": "boolean" }
                },
                "required": ["keys"]
            }
        },
        {
            "name": "window_manage",
            "description": "聚焦、最大化、最小化、调整位置尺寸或关闭指定非隐私窗口。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "target": { "type": "string", "description": "窗口 win_id 或标题/类名关键字" },
                    "action": { "type": "string", "enum": ["focus", "maximize", "minimize", "move_resize", "close"] },
                    "x": { "type": "integer" },
                    "y": { "type": "integer" },
                    "w": { "type": "integer" },
                    "h": { "type": "integer" }
                },
                "required": ["target", "action"]
            }
        },
        {
            "name": "app_launch",
            "description": "启动容器内白名单桌面应用（chromium / terminal / files / wechat）。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "app": { "type": "string", "enum": ["chromium", "terminal", "files", "wechat"] },
                    "url_or_path": { "type": "string", "description": "可选：chromium 网址或 terminal/files 目录" }
                },
                "required": ["app"]
            }
        },
        {
            "name": "clipboard_get",
            "description": "读取容器 X11 剪贴板文本（若命中密钥/凭据格式将自动脱敏拦截）。",
            "inputSchema": { "type": "object", "properties": {} }
        },
        {
            "name": "clipboard_set",
            "description": "写入文本到容器 X11 剪贴板。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "text": { "type": "string" }
                },
                "required": ["text"]
            }
        },
        {
            "name": "fs_list",
            "description": "列出工作区或非禁区目录下的文件与子目录。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "相对工作区路径或容器内非禁区绝对路径，留空列工作区根目录" }
                }
            }
        },
        {
            "name": "fs_read",
            "description": "读取工作区或非禁区文件内容（支持按行号分页切片，硬拦截凭据与微信私有目录）。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": { "type": "string" },
                    "start_line": { "type": "integer", "minimum": 1 },
                    "end_line": { "type": "integer", "minimum": 1 }
                },
                "required": ["path"]
            }
        },
        {
            "name": "fs_write",
            "description": "写入或追加文件（仅限工作区或 /tmp 目录）。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": { "type": "string" },
                    "content": { "type": "string" },
                    "append": { "type": "boolean" }
                },
                "required": ["path", "content"]
            }
        },
        {
            "name": "shell_exec",
            "description": "在受控沙箱内执行命令（强制 env_clear 屏蔽凭据，默认 strict_landlock 白名单，控制台可切换 container_bash 档位）。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "command": { "type": "string" },
                    "cwd": { "type": "string" },
                    "timeout_secs": { "type": "integer", "minimum": 2, "maximum": 60 }
                },
                "required": ["command"]
            }
        },
        {
            "name": "desktop_session_status",
            "description": "查询当前容器 OS MCP 运行模式、执行自治级别、桌面租约剩余时间、是否被人类接管暂停或急停。",
            "inputSchema": { "type": "object", "properties": {} }
        },
        {
            "name": "desktop_release",
            "description": "主动归还 DesktopLease 桌面租约，让 hybrid 模式下的微信后台值守立即恢复。",
            "inputSchema": { "type": "object", "properties": {} }
        }
    ])
}

fn text_result(val: Value, is_error: bool) -> Value {
    let text = match val {
        Value::String(s) => s,
        other => serde_json::to_string_pretty(&other).unwrap_or_default(),
    };
    json!({
        "content": [{ "type": "text", "text": text }],
        "isError": is_error,
    })
}

fn text_and_image_result(meta: Value, img_bytes: &[u8], mime_type: &str) -> Value {
    let meta_text = serde_json::to_string_pretty(&meta).unwrap_or_default();
    json!({
        "content": [
            { "type": "text", "text": meta_text },
            { "type": "image", "data": B64.encode(img_bytes), "mimeType": mime_type }
        ],
        "isError": false,
    })
}

/// Captures a screenshot using active MCP config, updates `last_viewport`, and encodes for MCP response.
fn capture_and_encode(
    rt: &McpRuntime,
    target_window: Option<&str>,
    max_edge_opt: Option<u32>,
    format_opt: Option<&str>,
    with_grid: bool,
    guide_marker_abs: Option<(i32, i32)>,
) -> Result<(Value, Vec<u8>, String)> {
    let cfg = rt.config_store.get().mcp;
    let cap = capture_screen_or_window(
        target_window,
        &cfg.privacy_masked_apps,
        cfg.privacy_mask_enabled,
    )?;
    let max_edge = max_edge_opt.unwrap_or(cfg.default_max_edge);
    let fmt = format_opt
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(&cfg.default_image_format);

    let (bytes_pre, _mime_pre, iw, ih) = encode_screenshot(&cap.image, max_edge, fmt)?;
    let mut final_bytes = bytes_pre;
    let mut final_mime = if fmt.eq_ignore_ascii_case("png") {
        "image/png".to_string()
    } else {
        "image/jpeg".to_string()
    };

    if with_grid || guide_marker_abs.is_some() {
        let mut scaled = image::load_from_memory(&final_bytes)?;
        if with_grid {
            draw_coordinate_grid(&mut scaled, 100);
        }
        if let Some((ax, ay)) = guide_marker_abs {
            let rx = ((ax - cap.viewport.offset_x).max(0) as f32
                * (iw as f32 / cap.viewport.real_width.max(1) as f32))
                .round() as u32;
            let ry = ((ay - cap.viewport.offset_y).max(0) as f32
                * (ih as f32 / cap.viewport.real_height.max(1) as f32))
                .round() as u32;
            draw_guide_marker(&mut scaled, rx, ry);
        }
        let (b2, m2, _, _) = encode_screenshot(&scaled, 0, fmt)?;
        final_bytes = b2;
        final_mime = m2;
    }

    let vp = LastViewport {
        offset_x: cap.viewport.offset_x,
        offset_y: cap.viewport.offset_y,
        real_width: cap.viewport.real_width,
        real_height: cap.viewport.real_height,
        image_width: iw,
        image_height: ih,
    };
    rt.arbitrator.record_viewport(vp);

    let cursor = query_pointer().unwrap_or((0, 0));
    let meta = json!({
        "coord_space": "image_px",
        "image_width": iw,
        "image_height": ih,
        "real_width": vp.real_width,
        "real_height": vp.real_height,
        "offset_x": vp.offset_x,
        "offset_y": vp.offset_y,
        "screen": cap.screen,
        "cursor": { "x": cursor.0, "y": cursor.1 },
        "active_window": cap.active_window,
        "privacy_mask_enabled": cfg.privacy_mask_enabled,
        "masked_windows": cap.masked_windows,
        "execution_mode": cfg.execution_mode,
    });
    Ok((meta, final_bytes, final_mime))
}

fn resolve_input_xy(rt: &McpRuntime, x: f32, y: f32, coord_mode_raw: Option<&str>) -> Result<(i32, i32)> {
    let mode = CoordMode::from_opt_str(coord_mode_raw)?;
    let vp = if let Some(cached) = rt.arbitrator.last_viewport() {
        cached
    } else {
        let sc = query_screen_size()?;
        LastViewport::full_screen(sc.width, sc.height, sc.width, sc.height)
    };
    Ok(vp.resolve(x, y, mode))
}

fn acquire_gui_lease(rt: &McpRuntime, session_id: &str) -> Result<()> {
    let cfg = rt.config_store.get().mcp;
    let cur = query_pointer().ok();
    match rt.arbitrator.acquire_lease(
        session_id,
        cfg.lease_ttl_secs,
        cfg.human_takeover_pause,
        cur,
    ) {
        LeaseAcquireOutcome::Granted => Ok(()),
        LeaseAcquireOutcome::BlockedEmergencyStop => {
            bail!("EMERGENCY_STOPPED: 控制台已触发急停，当前禁止一切外部 MCP 写入操作，需人工解除急停")
        }
        LeaseAcquireOutcome::PausedByHumanTakeover { expected, actual } => {
            bail!(
                "HUMAN_INTERVENED: 检测到人类刚在桌面亲自移动鼠标（预期 {:?} -> 实际 {:?}），MCP 已自动让权暂停 15 秒",
                expected,
                actual
            )
        }
    }
}

/// Dispatches a single MCP `tools/call` invocation with audit tracing and safety enforcement.
pub async fn dispatch_tool_call(
    rt: &McpRuntime,
    session_id: &str,
    tool_name: &str,
    args: &Value,
) -> Value {
    let trace_id = uuid::Uuid::new_v4().to_string()[..8].to_string();
    let res = execute_tool_inner(rt, session_id, tool_name, args).await;
    match res {
        Ok(val) => {
            let is_err = val.get("isError").and_then(|v| v.as_bool()).unwrap_or(false);
            rt.memory.add_trace_event(
                "mcp",
                &trace_id,
                if is_err { "warn" } else { "info" },
                "mcp_tool",
                tool_name,
                &format!("MCP 工具调用 `{tool_name}` {}", if is_err { "被拦截/返回错误" } else { "执行成功" }),
                &json!({ "session_id": session_id, "args": args, "is_error": is_err }).to_string(),
            );
            val
        }
        Err(e) => {
            let msg = e.to_string();
            rt.memory.add_trace_event(
                "mcp",
                &trace_id,
                "warn",
                "mcp_tool",
                tool_name,
                &format!("MCP 工具 `{tool_name}` 执行失败/拦截：{msg}"),
                &json!({ "session_id": session_id, "args": args, "error": msg }).to_string(),
            );
            text_result(json!({ "ok": false, "error": msg }), true)
        }
    }
}

async fn execute_tool_inner(
    rt: &McpRuntime,
    session_id: &str,
    tool_name: &str,
    args: &Value,
) -> Result<Value> {
    let cfg = rt.config_store.get().mcp;
    let exec_mode = cfg.execution_mode.trim().to_lowercase();

    match tool_name {
        "desktop_session_status" => {
            let st = rt.arbitrator.status_snapshot();
            let screen = query_screen_size().ok();
            Ok(text_result(
                json!({
                    "ok": true,
                    "mode": cfg.effective_mode(),
                    "execution_mode": cfg.execution_mode,
                    "privacy_mask_enabled": cfg.privacy_mask_enabled,
                    "privacy_masked_apps": cfg.privacy_masked_apps,
                    "shell_policy": cfg.shell_policy,
                    "human_takeover_pause": cfg.human_takeover_pause,
                    "screen": screen,
                    "arbitrator": st,
                }),
                false,
            ))
        }

        "desktop_release" => {
            rt.arbitrator.release_lease();
            Ok(text_result(
                json!({
                    "ok": true,
                    "message": "已归还桌面租约，hybrid 模式下微信后台值守已立即恢复"
                }),
                false,
            ))
        }

        "desktop_window_list" => {
            let screen = query_screen_size()?;
            let windows = list_windows(&cfg.privacy_masked_apps, cfg.privacy_mask_enabled)?;
            let active_win_id = windows.iter().find(|w| w.active).map(|w| w.win_id);
            let sanitized: Vec<Value> = windows
                .iter()
                .map(|w| {
                    json!({
                        "win_id": w.win_id,
                        "title": if w.privacy_masked { "[PRIVACY MASKED]".into() } else { w.title.clone() },
                        "wm_class": w.wm_class,
                        "x": w.x,
                        "y": w.y,
                        "width": w.width,
                        "height": w.height,
                        "active": w.active,
                        "privacy_masked": w.privacy_masked,
                    })
                })
                .collect();
            Ok(text_result(
                json!({
                    "ok": true,
                    "screen": screen,
                    "active_win_id": active_win_id,
                    "windows": sanitized,
                }),
                false,
            ))
        }

        "desktop_screenshot" => {
            let target_win = args["target_window"].as_str();
            let max_edge = args["max_edge"].as_u64().map(|v| v as u32);
            let format = args["format"].as_str();
            let with_grid = args["with_grid"].as_bool().unwrap_or(false);
            let (meta, bytes, mime) =
                capture_and_encode(rt, target_win, max_edge, format, with_grid, None)?;
            Ok(text_and_image_result(meta, &bytes, &mime))
        }

        "desktop_ocr_map" => {
            let target_win = args["target_window"].as_str();
            let cap = capture_screen_or_window(
                target_win,
                &cfg.privacy_masked_apps,
                cfg.privacy_mask_enabled,
            )?;
            let vp = rt.arbitrator.last_viewport().unwrap_or_else(|| {
                let (_, _, iw, ih) =
                    encode_screenshot(&cap.image, cfg.default_max_edge, "jpeg").unwrap_or((
                        Vec::new(),
                        String::new(),
                        cap.viewport.real_width,
                        cap.viewport.real_height,
                    ));
                LastViewport {
                    offset_x: cap.viewport.offset_x,
                    offset_y: cap.viewport.offset_y,
                    real_width: cap.viewport.real_width,
                    real_height: cap.viewport.real_height,
                    image_width: iw,
                    image_height: ih,
                }
            });
            rt.arbitrator.record_viewport(vp);
            let region = args.get("region").and_then(|r| {
                Some((
                    r["x"].as_u64()? as u32,
                    r["y"].as_u64()? as u32,
                    r["w"].as_u64()? as u32,
                    r["h"].as_u64()? as u32,
                ))
            });
            let elements = extract_ocr_map(&cap.image, vp, region).await?;
            Ok(text_result(
                json!({
                    "ok": true,
                    "coord_space": "image_px",
                    "image_width": vp.image_width,
                    "image_height": vp.image_height,
                    "count": elements.len(),
                    "elements": elements,
                }),
                false,
            ))
        }

        "mouse_click" => {
            let x = args["x"].as_f64().ok_or_else(|| anyhow::anyhow!("缺少数值参数 x"))? as f32;
            let y = args["y"].as_f64().ok_or_else(|| anyhow::anyhow!("缺少数值参数 y"))? as f32;
            let button = args["button"].as_str().unwrap_or("left");
            let clicks = args["clicks"].as_u64().unwrap_or(1) as u32;
            let return_ss = args["return_screenshot"].as_bool().unwrap_or(true);
            let settle_ms = args["settle_ms"].as_u64().unwrap_or(220).clamp(50, 3000);
            let (ax, ay) = resolve_input_xy(rt, x, y, args["coord_mode"].as_str())?;

            if cfg.privacy_mask_enabled {
                let windows = list_windows(&cfg.privacy_masked_apps, true)?;
                check_point_privacy_blocked(ax, ay, &windows)?;
            }

            if exec_mode == "dry_run" {
                return Ok(text_result(
                    json!({
                        "ok": true,
                        "dry_run": true,
                        "would_execute": "mouse_click",
                        "resolved_abs_xy": [ax, ay],
                        "button": button,
                        "clicks": clicks,
                    }),
                    false,
                ));
            }
            if exec_mode == "guide" {
                let (mut meta, bytes, mime) =
                    capture_and_encode(rt, None, None, None, false, Some((ax, ay)))?;
                meta["guide_only"] = json!(true);
                meta["suggested_click_abs_xy"] = json!([ax, ay]);
                return Ok(text_and_image_result(meta, &bytes, &mime));
            }

            acquire_gui_lease(rt, session_id)?;
            mouse_click(ax, ay, button, clicks).await?;
            rt.arbitrator.record_mcp_cursor(ax, ay);
            if return_ss {
                tokio::time::sleep(Duration::from_millis(settle_ms)).await;
                let (mut meta, bytes, mime) =
                    capture_and_encode(rt, None, None, None, false, None)?;
                meta["clicked_abs_xy"] = json!([ax, ay]);
                meta["button"] = json!(button);
                Ok(text_and_image_result(meta, &bytes, &mime))
            } else {
                Ok(text_result(
                    json!({ "ok": true, "clicked_abs_xy": [ax, ay], "button": button, "clicks": clicks }),
                    false,
                ))
            }
        }

        "mouse_move" => {
            let x = args["x"].as_f64().ok_or_else(|| anyhow::anyhow!("缺少数值参数 x"))? as f32;
            let y = args["y"].as_f64().ok_or_else(|| anyhow::anyhow!("缺少数值参数 y"))? as f32;
            let return_ss = args["return_screenshot"].as_bool().unwrap_or(false);
            let (ax, ay) = resolve_input_xy(rt, x, y, args["coord_mode"].as_str())?;
            if exec_mode == "dry_run" {
                return Ok(text_result(
                    json!({ "ok": true, "dry_run": true, "would_execute": "mouse_move", "resolved_abs_xy": [ax, ay] }),
                    false,
                ));
            }
            if exec_mode == "guide" {
                let (mut meta, bytes, mime) =
                    capture_and_encode(rt, None, None, None, false, Some((ax, ay)))?;
                meta["guide_only"] = json!(true);
                return Ok(text_and_image_result(meta, &bytes, &mime));
            }
            acquire_gui_lease(rt, session_id)?;
            mouse_move(ax, ay).await?;
            rt.arbitrator.record_mcp_cursor(ax, ay);
            if return_ss {
                tokio::time::sleep(Duration::from_millis(160)).await;
                let (mut meta, bytes, mime) =
                    capture_and_encode(rt, None, None, None, false, None)?;
                meta["moved_abs_xy"] = json!([ax, ay]);
                Ok(text_and_image_result(meta, &bytes, &mime))
            } else {
                Ok(text_result(json!({ "ok": true, "moved_abs_xy": [ax, ay] }), false))
            }
        }

        "mouse_drag" => {
            let fx = args["from_x"].as_f64().ok_or_else(|| anyhow::anyhow!("缺少 from_x"))? as f32;
            let fy = args["from_y"].as_f64().ok_or_else(|| anyhow::anyhow!("缺少 from_y"))? as f32;
            let tx = args["to_x"].as_f64().ok_or_else(|| anyhow::anyhow!("缺少 to_x"))? as f32;
            let ty = args["to_y"].as_f64().ok_or_else(|| anyhow::anyhow!("缺少 to_y"))? as f32;
            let dur = args["duration_ms"].as_u64().unwrap_or(300);
            let return_ss = args["return_screenshot"].as_bool().unwrap_or(true);
            let cm = args["coord_mode"].as_str();
            let (afx, afy) = resolve_input_xy(rt, fx, fy, cm)?;
            let (atx, aty) = resolve_input_xy(rt, tx, ty, cm)?;
            if cfg.privacy_mask_enabled {
                let windows = list_windows(&cfg.privacy_masked_apps, true)?;
                check_point_privacy_blocked(afx, afy, &windows)?;
                check_point_privacy_blocked(atx, aty, &windows)?;
            }
            if exec_mode == "dry_run" || exec_mode == "guide" {
                return Ok(text_result(
                    json!({ "ok": true, "mode": exec_mode, "from_abs": [afx, afy], "to_abs": [atx, aty] }),
                    false,
                ));
            }
            acquire_gui_lease(rt, session_id)?;
            mouse_drag(afx, afy, atx, aty, dur).await?;
            rt.arbitrator.record_mcp_cursor(atx, aty);
            if return_ss {
                tokio::time::sleep(Duration::from_millis(220)).await;
                let (mut meta, bytes, mime) =
                    capture_and_encode(rt, None, None, None, false, None)?;
                meta["dragged"] = json!({ "from": [afx, afy], "to": [atx, aty] });
                Ok(text_and_image_result(meta, &bytes, &mime))
            } else {
                Ok(text_result(
                    json!({ "ok": true, "from_abs": [afx, afy], "to_abs": [atx, aty] }),
                    false,
                ))
            }
        }

        "mouse_scroll" => {
            let x = args["x"].as_f64().ok_or_else(|| anyhow::anyhow!("缺少 x"))? as f32;
            let y = args["y"].as_f64().ok_or_else(|| anyhow::anyhow!("缺少 y"))? as f32;
            let direction = args["direction"]
                .as_str()
                .ok_or_else(|| anyhow::anyhow!("缺少 direction"))?;
            let steps = args["steps"].as_u64().unwrap_or(3) as u32;
            let return_ss = args["return_screenshot"].as_bool().unwrap_or(true);
            let (ax, ay) = resolve_input_xy(rt, x, y, args["coord_mode"].as_str())?;
            if cfg.privacy_mask_enabled {
                let windows = list_windows(&cfg.privacy_masked_apps, true)?;
                check_point_privacy_blocked(ax, ay, &windows)?;
            }
            if exec_mode == "dry_run" || exec_mode == "guide" {
                return Ok(text_result(
                    json!({ "ok": true, "mode": exec_mode, "scroll_abs": [ax, ay], "direction": direction, "steps": steps }),
                    false,
                ));
            }
            acquire_gui_lease(rt, session_id)?;
            mouse_scroll(ax, ay, direction, steps).await?;
            rt.arbitrator.record_mcp_cursor(ax, ay);
            if return_ss {
                tokio::time::sleep(Duration::from_millis(200)).await;
                let (mut meta, bytes, mime) =
                    capture_and_encode(rt, None, None, None, false, None)?;
                meta["scrolled"] = json!({ "at": [ax, ay], "direction": direction, "steps": steps });
                Ok(text_and_image_result(meta, &bytes, &mime))
            } else {
                Ok(text_result(json!({ "ok": true, "direction": direction, "steps": steps }), false))
            }
        }

        "keyboard_type" => {
            let text = args["text"]
                .as_str()
                .ok_or_else(|| anyhow::anyhow!("缺少 text 参数"))?;
            let clear_first = args["clear_first"].as_bool().unwrap_or(false);
            let submit = args["submit"].as_bool().unwrap_or(false);
            let return_ss = args["return_screenshot"].as_bool().unwrap_or(true);

            // Prevent blind typing into a privacy-masked active window!
            if cfg.privacy_mask_enabled {
                let windows = list_windows(&cfg.privacy_masked_apps, true)?;
                if windows.iter().any(|w| w.active && w.privacy_masked) {
                    bail!("PRIVACY_BLOCKED: 当前焦点窗口属于隐私保护窗口，拒绝 keyboard_type 输入");
                }
            }
            if exec_mode == "dry_run" || exec_mode == "guide" {
                return Ok(text_result(
                    json!({ "ok": true, "mode": exec_mode, "would_type_chars": text.chars().count(), "submit": submit }),
                    false,
                ));
            }
            acquire_gui_lease(rt, session_id)?;
            keyboard_type(text, clear_first, submit).await?;
            if return_ss {
                tokio::time::sleep(Duration::from_millis(220)).await;
                let (mut meta, bytes, mime) =
                    capture_and_encode(rt, None, None, None, false, None)?;
                meta["typed_chars"] = json!(text.chars().count());
                Ok(text_and_image_result(meta, &bytes, &mime))
            } else {
                Ok(text_result(
                    json!({ "ok": true, "typed_chars": text.chars().count(), "submit": submit }),
                    false,
                ))
            }
        }

        "keyboard_press" => {
            let keys = args["keys"]
                .as_str()
                .ok_or_else(|| anyhow::anyhow!("缺少 keys 参数"))?;
            let repeat = args["repeat"].as_u64().unwrap_or(1) as u32;
            let return_ss = args["return_screenshot"].as_bool().unwrap_or(true);
            if cfg.privacy_mask_enabled {
                let windows = list_windows(&cfg.privacy_masked_apps, true)?;
                if windows.iter().any(|w| w.active && w.privacy_masked) {
                    bail!("PRIVACY_BLOCKED: 当前焦点窗口属于隐私保护窗口，拒绝 keyboard_press 操作");
                }
            }
            if exec_mode == "dry_run" || exec_mode == "guide" {
                return Ok(text_result(
                    json!({ "ok": true, "mode": exec_mode, "would_press": keys, "repeat": repeat }),
                    false,
                ));
            }
            acquire_gui_lease(rt, session_id)?;
            keyboard_press(keys, repeat).await?;
            if return_ss {
                tokio::time::sleep(Duration::from_millis(220)).await;
                let (mut meta, bytes, mime) =
                    capture_and_encode(rt, None, None, None, false, None)?;
                meta["pressed"] = json!(keys);
                Ok(text_and_image_result(meta, &bytes, &mime))
            } else {
                Ok(text_result(json!({ "ok": true, "pressed": keys, "repeat": repeat }), false))
            }
        }

        "window_manage" => {
            let target = args["target"]
                .as_str()
                .ok_or_else(|| anyhow::anyhow!("缺少 target 参数"))?;
            let action = args["action"]
                .as_str()
                .ok_or_else(|| anyhow::anyhow!("缺少 action 参数"))?;
            let geom = match (
                args["x"].as_i64(),
                args["y"].as_i64(),
                args["w"].as_u64(),
                args["h"].as_u64(),
            ) {
                (Some(x), Some(y), Some(w), Some(h)) => Some((x as i32, y as i32, w as u32, h as u32)),
                _ => None,
            };
            if exec_mode == "dry_run" || exec_mode == "guide" {
                return Ok(text_result(
                    json!({ "ok": true, "mode": exec_mode, "target": target, "action": action }),
                    false,
                ));
            }
            acquire_gui_lease(rt, session_id)?;
            let win = window_manage(
                target,
                action,
                geom,
                &cfg.privacy_masked_apps,
                cfg.privacy_mask_enabled,
            )
            .await?;
            Ok(text_result(json!({ "ok": true, "action": action, "window": win }), false))
        }

        "app_launch" => {
            let app = args["app"]
                .as_str()
                .ok_or_else(|| anyhow::anyhow!("缺少 app 参数"))?;
            let url_or_path = args["url_or_path"].as_str();
            if exec_mode == "dry_run" || exec_mode == "guide" {
                return Ok(text_result(
                    json!({ "ok": true, "mode": exec_mode, "would_launch": app, "url_or_path": url_or_path }),
                    false,
                ));
            }
            acquire_gui_lease(rt, session_id)?;
            let detail = app_launch(app, url_or_path).await?;
            Ok(text_result(json!({ "ok": true, "detail": detail }), false))
        }

        "clipboard_get" => {
            let (content, redacted) = clipboard_get().await?;
            Ok(text_result(
                json!({ "ok": true, "content": content, "redacted": redacted }),
                false,
            ))
        }

        "clipboard_set" => {
            if rt.arbitrator.is_emergency_stopped() {
                bail!("EMERGENCY_STOPPED: 已急停，禁止写入剪贴板");
            }
            let text = args["text"]
                .as_str()
                .ok_or_else(|| anyhow::anyhow!("缺少 text 参数"))?;
            if exec_mode == "dry_run" || exec_mode == "guide" {
                return Ok(text_result(
                    json!({ "ok": true, "mode": exec_mode, "would_set_chars": text.chars().count() }),
                    false,
                ));
            }
            clipboard_set(text).await?;
            Ok(text_result(json!({ "ok": true, "chars": text.chars().count() }), false))
        }

        "fs_list" => {
            let raw = args["path"].as_str().unwrap_or(".");
            let target = assert_path_allowed(&rt.workspace_dir, raw, false)?;
            std::fs::create_dir_all(&rt.workspace_dir)?;
            let mut entries = Vec::new();
            for entry in std::fs::read_dir(&target)? {
                let entry = entry?;
                let meta = entry.metadata()?;
                entries.push(json!({
                    "name": entry.file_name().to_string_lossy(),
                    "is_dir": meta.is_dir(),
                    "size_bytes": meta.len(),
                }));
            }
            Ok(text_result(
                json!({ "ok": true, "path": target.display().to_string(), "entries": entries }),
                false,
            ))
        }

        "fs_read" => {
            let raw = args["path"]
                .as_str()
                .ok_or_else(|| anyhow::anyhow!("缺少 path 参数"))?;
            let target = assert_path_allowed(&rt.workspace_dir, raw, false)?;
            let content = std::fs::read_to_string(&target)?;
            let lines: Vec<&str> = content.lines().collect();
            let total_lines = lines.len();
            let start = args["start_line"].as_u64().unwrap_or(1).max(1) as usize;
            let end = args["end_line"]
                .as_u64()
                .map(|v| v as usize)
                .unwrap_or(total_lines.min(start + 299))
                .min(total_lines);
            let slice = if start <= end && total_lines > 0 {
                lines[start - 1..end].join("\n")
            } else {
                String::new()
            };
            Ok(text_result(
                json!({
                    "ok": true,
                    "path": target.display().to_string(),
                    "total_lines": total_lines,
                    "start_line": start,
                    "end_line": end,
                    "content": slice,
                }),
                false,
            ))
        }

        "fs_write" => {
            if rt.arbitrator.is_emergency_stopped() {
                bail!("EMERGENCY_STOPPED: 已急停，禁止写入文件");
            }
            let raw = args["path"]
                .as_str()
                .ok_or_else(|| anyhow::anyhow!("缺少 path 参数"))?;
            let content = args["content"]
                .as_str()
                .ok_or_else(|| anyhow::anyhow!("缺少 content 参数"))?;
            let append = args["append"].as_bool().unwrap_or(false);
            let target = assert_path_allowed(&rt.workspace_dir, raw, true)?;
            if exec_mode == "dry_run" || exec_mode == "guide" {
                return Ok(text_result(
                    json!({ "ok": true, "mode": exec_mode, "would_write": target.display().to_string(), "bytes": content.len() }),
                    false,
                ));
            }
            if let Some(parent) = target.parent() {
                std::fs::create_dir_all(parent)?;
            }
            if append {
                use std::io::Write;
                let mut f = std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(&target)?;
                f.write_all(content.as_bytes())?;
            } else {
                std::fs::write(&target, content)?;
            }
            Ok(text_result(
                json!({ "ok": true, "path": target.display().to_string(), "bytes": content.len(), "append": append }),
                false,
            ))
        }

        "shell_exec" => {
            if rt.arbitrator.is_emergency_stopped() {
                bail!("EMERGENCY_STOPPED: 已急停，禁止执行 Shell 命令");
            }
            let command = args["command"]
                .as_str()
                .ok_or_else(|| anyhow::anyhow!("缺少 command 参数"))?;
            let cwd = args["cwd"].as_str();
            let timeout_secs = args["timeout_secs"].as_u64().unwrap_or(20);
            if exec_mode == "dry_run" || exec_mode == "guide" {
                crate::safety::validate_shell_command(command)?;
                return Ok(text_result(
                    json!({ "ok": true, "mode": exec_mode, "would_exec": command, "policy": cfg.shell_policy }),
                    false,
                ));
            }
            let out = run_sandboxed_shell(
                &rt.workspace_dir,
                &cfg.shell_policy,
                command,
                cwd,
                timeout_secs,
            )
            .await?;
            Ok(text_result(
                json!({
                    "ok": out.exit_code == 0,
                    "exit_code": out.exit_code,
                    "policy": out.policy_used,
                    "stdout": out.stdout,
                    "stderr": out.stderr,
                }),
                out.exit_code != 0,
            ))
        }

        other => bail!("未知的 MCP 工具 `{other}`"),
    }
}
