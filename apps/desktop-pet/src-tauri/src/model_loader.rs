use serde::Serialize;
use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};
use tauri::{AppHandle, Manager};

#[derive(Debug, Serialize)]
pub struct ValidatedModelPayload {
    pub name: String,
    pub model_path: String,
}

/// Strictly validates a Cubism 4 `.model3.json` file and registers its parent folder
/// into Tauri's runtime `asset_protocol_scope` so WebView2 can load `.moc3`, textures, and motions.
/// Fails explicitly with a clear Chinese error message if any required asset is missing.
pub fn validate_and_register_model_inner(
    app: &AppHandle,
    model_path: &str,
) -> Result<ValidatedModelPayload, String> {
    let path = PathBuf::from(model_path);
    if !path.is_file() {
        return Err(format!("模型配置文件不存在：{}", path.display()));
    }
    let file_name = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("");
    if !file_name.to_lowercase().ends_with(".model3.json") {
        return Err(format!(
            "请选择标准的 Cubism 4 配置文件（*.model3.json），当前文件为：{}",
            file_name
        ));
    }

    let raw = fs::read_to_string(&path)
        .map_err(|e| format!("无法读取模型配置文件：{}", e))?;
    let parsed: Value = serde_json::from_str(&raw)
        .map_err(|e| format!("model3.json 不是合法 JSON：{}", e))?;

    let refs = parsed
        .get("FileReferences")
        .and_then(Value::as_object)
        .ok_or_else(|| "model3.json 缺少 FileReferences 字段".to_string())?;

    let base_dir = path
        .parent()
        .ok_or_else(|| "无法解析模型所在目录".to_string())?;

    let moc_rel = refs
        .get("Moc")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "FileReferences.Moc 缺失或为空".to_string())?;
    let moc_full = resolve_safe_subpath(base_dir, moc_rel)?;
    if !moc_full.is_file() {
        return Err(format!("缺少核心模型文件 Moc：{}", moc_rel));
    }

    let textures = refs
        .get("Textures")
        .and_then(Value::as_array)
        .filter(|arr| !arr.is_empty())
        .ok_or_else(|| "FileReferences.Textures 缺失或为空".to_string())?;
    for tex in textures {
        let tex_rel = tex
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "FileReferences.Textures 中存在无效贴图项".to_string())?;
        let tex_full = resolve_safe_subpath(base_dir, tex_rel)?;
        if !tex_full.is_file() {
            return Err(format!("缺少贴图文件：{}", tex_rel));
        }
    }

    let canonical_dir = fs::canonicalize(base_dir)
        .map_err(|e| format!("无法规范化模型目录：{}", e))?;
    let canonical_model = fs::canonicalize(&path)
        .map_err(|e| format!("无法规范化模型文件路径：{}", e))?;

    app.asset_protocol_scope()
        .allow_directory(&canonical_dir, true)
        .map_err(|e| format!("授权本地资产访问失败：{}", e))?;

    let display_name = file_name
        .trim_end_matches(".model3.json")
        .trim_end_matches(".MODEL3.JSON")
        .to_string();

    Ok(ValidatedModelPayload {
        name: if display_name.is_empty() {
            "Custom Live2D".to_string()
        } else {
            display_name
        },
        model_path: canonical_model.to_string_lossy().to_string(),
    })
}

fn resolve_safe_subpath(base_dir: &Path, rel: &str) -> Result<PathBuf, String> {
    if rel.contains("..") {
        return Err(format!("拒绝越界相对路径：{}", rel));
    }
    Ok(base_dir.join(rel))
}
