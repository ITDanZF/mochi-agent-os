import React from "react";
import type { PetActivitySnapshot, PetPhase } from "../types/pet";

interface StatusPanelProps {
  snapshot: PetActivitySnapshot;
  expanded: boolean;
  onToggleExpanded: () => void;
  petChatter: string | null;
  panelRef: React.RefObject<HTMLDivElement>;
}

const PHASE_BADGE: Record<PetPhase, { text: string; tone: string }> = {
  offline: { text: "未连接", tone: "danger" },
  contract_error: { text: "契约异常", tone: "danger" },
  starting: { text: "启动中", tone: "info" },
  login_required: { text: "待扫码", tone: "warn" },
  idle: { text: "值守中", tone: "ok" },
  detecting: { text: "发现消息", tone: "active" },
  reading_media: { text: "看图/听音", tone: "active" },
  thinking: { text: "思考中", tone: "thinking" },
  reviewing: { text: "质检通过", tone: "ok" },
  synthesizing_voice: { text: "合成语音", tone: "voice" },
  sent: { text: "已回复", tone: "ok" },
  mcp_busy: { text: "MCP 接管", tone: "voice" },
  alert: { text: "告警", tone: "warn" },
};

export const StatusPanel: React.FC<StatusPanelProps> = ({
  snapshot,
  expanded,
  onToggleExpanded,
  petChatter,
  panelRef,
}) => {
  const badge = PHASE_BADGE[snapshot.phase];

  return (
    <section
      ref={panelRef}
      className={`status-panel tone-${badge.tone}`}
      aria-label="AI 实时信息栏"
    >
      <header className="status-header" data-tauri-drag-region>
        <div className="status-header-left" data-tauri-drag-region>
          <span className={`status-dot dot-${badge.tone}`} />
          <span className="status-badge">{badge.text}</span>
          {snapshot.activeThread ? (
            <span className="thread-pill" title={`当前微信窗口：${snapshot.activeThread}`}>
              {snapshot.activeThread}
            </span>
          ) : null}
        </div>
        <div className="status-header-right">
          {snapshot.activeProvider ? (
            <span className="provider-tag">{snapshot.activeProvider}</span>
          ) : null}
          <button
            type="button"
            className="icon-btn"
            onClick={onToggleExpanded}
            title={expanded ? "收起详情" : "展开全链路步骤"}
          >
            {expanded ? "▾" : "▴"}
          </button>
        </div>
      </header>

      <div className="status-body">
        <div className="status-headline">{petChatter ?? snapshot.headline}</div>
        <div className="status-subline">{snapshot.subline}</div>

        {snapshot.errorMessage ? (
          <div className="status-error-box" role="alert">
            {snapshot.errorMessage}
          </div>
        ) : null}

        {expanded && snapshot.recentSteps.length > 0 ? (
          <div className="trace-timeline">
            <div className="trace-title">
              <span>微信全链路实况</span>
              {snapshot.latestTraceId ? (
                <span className="trace-id">#{snapshot.latestTraceId}</span>
              ) : null}
            </div>
            <ul className="trace-list">
              {snapshot.recentSteps.map((step) => (
                <li key={step.id} className={`trace-item lvl-${step.level}`}>
                  <span className="trace-time">{step.createdAt}</span>
                  <span className="trace-cat">{step.label}</span>
                  <span className="trace-detail" title={step.detail}>
                    {step.detail}
                  </span>
                </li>
              ))}
            </ul>
          </div>
        ) : null}

        {expanded && snapshot.lastReplyPreview ? (
          <div className="reply-preview">
            <span className="reply-preview-label">最近回复</span>
            <span className="reply-preview-text">{snapshot.lastReplyPreview}</span>
          </div>
        ) : null}
      </div>
    </section>
  );
};
