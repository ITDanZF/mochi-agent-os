import React, { useState } from "react";

interface PetToolbarProps {
  agentUrl: string;
  modelName: string;
  locked: boolean;
  onImportModel: () => void;
  onResetBuiltinModel: () => void;
  onToggleLock: () => void;
  onOpenConsole: () => void;
  onSaveAgentUrl: (url: string) => void;
  toolbarRef: React.RefObject<HTMLDivElement>;
}

export const PetToolbar: React.FC<PetToolbarProps> = ({
  agentUrl,
  modelName,
  locked,
  onImportModel,
  onResetBuiltinModel,
  onToggleLock,
  onOpenConsole,
  onSaveAgentUrl,
  toolbarRef,
}) => {
  const [editingUrl, setEditingUrl] = useState(false);
  const [draftUrl, setDraftUrl] = useState(agentUrl);

  const handleSubmit = (e: React.FormEvent) => {
    e.preventDefault();
    const cleaned = draftUrl.trim();
    if (!cleaned) {
      return;
    }
    onSaveAgentUrl(cleaned);
    setEditingUrl(false);
  };

  return (
    <div ref={toolbarRef} className="pet-toolbar">
      <button
        type="button"
        className="tool-btn drag-handle"
        data-tauri-drag-region
        title="按住拖动桌宠位置"
      >
        ✥
      </button>
      <button
        type="button"
        className="tool-btn"
        onClick={onImportModel}
        title={`导入本地 .model3.json 模型（当前：${modelName}）`}
      >
        📂
      </button>
      <button
        type="button"
        className="tool-btn"
        onClick={onResetBuiltinModel}
        title="切回内置官方示例模型 (Hiyori)"
      >
        ↺
      </button>
      <button
        type="button"
        className={`tool-btn ${locked ? "active" : ""}`}
        onClick={onToggleLock}
        title={locked ? "已锁定鼠标穿透（右键系统托盘可解锁）" : "锁定为全穿透模式"}
      >
        {locked ? "🔒" : "🔓"}
      </button>
      <button
        type="button"
        className="tool-btn"
        onClick={onOpenConsole}
        title="打开 Agent Web 控制台"
      >
        🌐
      </button>
      <button
        type="button"
        className={`tool-btn ${editingUrl ? "active" : ""}`}
        onClick={() => {
          setDraftUrl(agentUrl);
          setEditingUrl((v) => !v);
        }}
        title="配置 Agent 控制面地址"
      >
        ⚙
      </button>

      {editingUrl ? (
        <form className="url-popover" onSubmit={handleSubmit}>
          <label className="url-label">Agent 地址</label>
          <input
            className="url-input"
            value={draftUrl}
            onChange={(e) => setDraftUrl(e.target.value)}
            placeholder="http://127.0.0.1:18765"
          />
          <div className="url-actions">
            <button type="submit" className="url-save-btn">
              保存
            </button>
            <button
              type="button"
              className="url-cancel-btn"
              onClick={() => setEditingUrl(false)}
            >
              取消
            </button>
          </div>
        </form>
      ) : null}
    </div>
  );
};
