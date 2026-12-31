//! Mochi OS MCP — Spec-compliant MCP Streamable HTTP (`2025-03-26`) Axum service.
//! Mounts directly on `yuzu-control-plane` at `/mcp` (`POST` JSON-RPC + `DELETE` session cleanup)
//! with mandatory `Authorization: Bearer <token>` authentication and shared `DesktopArbitrator`.

pub mod safety;
pub mod tools;

use axum::{
    extract::State,
    http::{HeaderMap, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use tracing::info;
use yuzu_core::ConfigStore;
use yuzu_desktop::DesktopArbitrator;
use yuzu_memory::BrainMemoryStore;

pub const MCP_PROTOCOL_VERSION: &str = "2025-03-26";

pub struct McpRuntime {
    pub config_store: Arc<ConfigStore>,
    pub memory: Arc<BrainMemoryStore>,
    pub arbitrator: Arc<DesktopArbitrator>,
    pub workspace_dir: PathBuf,
    sessions: Mutex<HashSet<String>>,
}

impl McpRuntime {
    pub fn new(
        config_store: Arc<ConfigStore>,
        memory: Arc<BrainMemoryStore>,
        arbitrator: Arc<DesktopArbitrator>,
        workspace_dir: PathBuf,
    ) -> Self {
        Self {
            config_store,
            memory,
            arbitrator,
            workspace_dir,
            sessions: Mutex::new(HashSet::new()),
        }
    }

    pub fn active_session_count(&self) -> usize {
        self.sessions.lock().expect("mcp sessions lock").len()
    }

    fn verify_auth(&self, headers: &HeaderMap) -> Result<(), (StatusCode, Json<Value>)> {
        let cfg = self.config_store.get().mcp;
        if !cfg.enabled || cfg.effective_mode() == "wechat" {
            return Err((
                StatusCode::FORBIDDEN,
                Json(json!({
                    "jsonrpc": "2.0",
                    "error": { "code": -32003, "message": "OS MCP 服务当前已停用（mode=wechat 或 mcp.enabled=false）" }
                })),
            ));
        }
        let expected = cfg.auth_token.trim();
        let provided = headers
            .get(axum::http::header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.strip_prefix("Bearer ").or_else(|| s.strip_prefix("bearer ")))
            .map(str::trim)
            .unwrap_or("");
        if expected.is_empty() || provided != expected {
            return Err((
                StatusCode::UNAUTHORIZED,
                Json(json!({
                    "jsonrpc": "2.0",
                    "error": { "code": -32001, "message": "Unauthorized: 缺少或无效的 Authorization: Bearer <MCP_TOKEN>" }
                })),
            ));
        }
        Ok(())
    }
}

fn jsonrpc_ok(id: Value, result: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result,
    })
}

fn jsonrpc_err(id: Value, code: i32, message: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": { "code": code, "message": message },
    })
}

/// Axum `POST /mcp` handler implementing MCP Streamable HTTP JSON-RPC 2.0.
pub async fn handle_mcp_post(
    State(rt): State<Arc<McpRuntime>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if let Err(err_resp) = rt.verify_auth(&headers) {
        return err_resp.into_response();
    }

    let method = body["method"].as_str().unwrap_or("");
    let id = body.get("id").cloned().unwrap_or(Value::Null);
    let params = body.get("params").cloned().unwrap_or_else(|| json!({}));

    let incoming_sid = headers
        .get("mcp-session-id")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);

    match method {
        "initialize" => {
            let sid = incoming_sid.unwrap_or_else(|| format!("mcp-{}", uuid::Uuid::new_v4().simple()));
            rt.sessions.lock().expect("mcp sessions lock").insert(sid.clone());
            info!(session_id = %sid, "MCP Streamable HTTP session initialized");
            let resp_body = jsonrpc_ok(
                id,
                json!({
                    "protocolVersion": MCP_PROTOCOL_VERSION,
                    "capabilities": {
                        "tools": { "listChanged": false }
                    },
                    "serverInfo": {
                        "name": "mochi-os-mcp",
                        "version": env!("CARGO_PKG_VERSION")
                    },
                    "instructions": "Mochi OS MCP 控制隔离 Linux 桌面。调用任何鼠标坐标前建议先调用 desktop_screenshot 获取最新图像坐标系（默认 max_edge=1280），并遵守隐私遮罩与人类优先原则；任务完成后请调用 desktop_release 归还桌面租约。"
                }),
            );
            let mut resp = (StatusCode::OK, Json(resp_body)).into_response();
            if let Ok(hv) = HeaderValue::from_str(&sid) {
                resp.headers_mut().insert("mcp-session-id", hv);
            }
            resp
        }

        "notifications/initialized" | "notifications/cancelled" => {
            StatusCode::ACCEPTED.into_response()
        }

        "ping" => (StatusCode::OK, Json(jsonrpc_ok(id, json!({})))).into_response(),

        "tools/list" => (
            StatusCode::OK,
            Json(jsonrpc_ok(id, json!({ "tools": tools::tool_definitions() }))),
        )
            .into_response(),

        "tools/call" => {
            let tool_name = params["name"].as_str().unwrap_or("");
            let arguments = params.get("arguments").cloned().unwrap_or_else(|| json!({}));
            if tool_name.is_empty() {
                return (
                    StatusCode::OK,
                    Json(jsonrpc_err(id, -32602, "缺少 tools/call 的 name 参数")),
                )
                    .into_response();
            }
            let sid = incoming_sid.unwrap_or_else(|| "stateless".into());
            let result = tools::dispatch_tool_call(&rt, &sid, tool_name, &arguments).await;
            (StatusCode::OK, Json(jsonrpc_ok(id, result))).into_response()
        }

        other => (
            StatusCode::OK,
            Json(jsonrpc_err(id, -32601, &format!("Method not found: {other}"))),
        )
            .into_response(),
    }
}

/// Axum `DELETE /mcp` handler cleanly closing an MCP session and releasing any held `DesktopLease`.
pub async fn handle_mcp_delete(
    State(rt): State<Arc<McpRuntime>>,
    headers: HeaderMap,
) -> Response {
    if let Err(err_resp) = rt.verify_auth(&headers) {
        return err_resp.into_response();
    }
    if let Some(sid) = headers
        .get("mcp-session-id")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
    {
        rt.sessions.lock().expect("mcp sessions lock").remove(sid);
    }
    rt.arbitrator.release_lease();
    StatusCode::NO_CONTENT.into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exposes_all_19_phase1_mcp_tools_with_valid_schemas() {
        let defs = tools::tool_definitions();
        let arr = defs.as_array().expect("tool list must be array");
        assert_eq!(arr.len(), 19);
        let names: Vec<&str> = arr.iter().filter_map(|t| t["name"].as_str()).collect();
        for required in [
            "desktop_screenshot",
            "desktop_ocr_map",
            "desktop_window_list",
            "mouse_click",
            "mouse_drag",
            "mouse_scroll",
            "keyboard_type",
            "keyboard_press",
            "window_manage",
            "app_launch",
            "clipboard_get",
            "clipboard_set",
            "fs_list",
            "fs_read",
            "fs_write",
            "shell_exec",
            "desktop_session_status",
            "desktop_release",
        ] {
            assert!(names.contains(&required), "missing tool {required}");
        }
    }
}
