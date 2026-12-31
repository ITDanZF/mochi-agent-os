import type {
  AgentHealthPayload,
  AgentLogEvent,
  Live2dCue,
  PetActivitySnapshot,
  PetPhase,
  TraceStepItem,
} from "../types/pet";

const ACTIVE_EVENT_TTL_MS = 18_000;
const SENT_HOLD_MS = 9_000;
const THINKING_HOLD_MS = 90_000;

const CATEGORY_LABELS: Record<string, string> = {
  detect: "检测消息",
  route: "会话路由",
  skill: "思考定级",
  llm: "模型返回",
  gate: "人设质检",
  voice_trigger: "语音判定",
  tts_synth: "合成语音",
  send: "核验发送",
  window_fit: "窗口校准",
  mcp_tool: "桌面 MCP",
  whitelist: "白名单",
  peer_ai_guard: "防AI护栏",
  debounce: "聚合连发",
  l3_guard: "安全拦截",
};

/**
 * Parses `YYYY-MM-DD HH:MM:SS` in local time into epoch ms.
 * Returns `null` on malformed timestamps (no silent fallback to Date.now()).
 */
export function parseLocalTimestampMs(ts: string): number | null {
  const m = /^(\d{4})-(\d{2})-(\d{2})[ T](\d{2}):(\d{2}):(\d{2})$/.exec(ts.trim());
  if (!m) {
    return null;
  }
  const d = new Date(
    Number(m[1]),
    Number(m[2]) - 1,
    Number(m[3]),
    Number(m[4]),
    Number(m[5]),
    Number(m[6]),
  );
  const ms = d.getTime();
  return Number.isFinite(ms) ? ms : null;
}

function clipText(raw: string, maxChars: number): string {
  const compact = raw.replace(/\s+/g, " ").trim();
  if (compact.length <= maxChars) {
    return compact;
  }
  return `${compact.slice(0, maxChars - 1)}…`;
}

function formatCategoryLabel(category: string): string {
  return CATEGORY_LABELS[category] ?? category;
}

function extractReplyPreview(events: AgentLogEvent[]): string {
  for (let i = events.length - 1; i >= 0; i -= 1) {
    const ev = events[i];
    if (ev.category === "gate") {
      const idx = ev.message.indexOf("：");
      const body = idx >= 0 ? ev.message.slice(idx + 1).trim() : ev.message.trim();
      if (body.length > 0) {
        return clipText(body, 68);
      }
    }
  }
  return "";
}

function buildRecentSteps(events: AgentLogEvent[]): { traceId: string; steps: TraceStepItem[] } {
  if (events.length === 0) {
    return { traceId: "", steps: [] };
  }
  const latest = events[events.length - 1];
  const traceId = latest.trace_id;
  const scoped =
    traceId.length > 0
      ? events.filter((e) => e.trace_id === traceId).slice(-6)
      : events.slice(-5);
  return {
    traceId,
    steps: scoped.map((ev) => ({
      id: ev.id,
      category: ev.category,
      label: formatCategoryLabel(ev.category),
      detail: clipText(ev.message, 56),
      level: ev.level,
      createdAt: ev.created_at.slice(11, 19),
    })),
  };
}

function isMediaDetectMessage(msg: string): boolean {
  return (
    msg.includes("图片") ||
    msg.includes("表情包") ||
    msg.includes("语音") ||
    msg.includes("多模态")
  );
}

export function buildErrorSnapshot(
  phase: "offline" | "contract_error",
  errorMessage: string,
  nowMs: number,
  retryCountdownSec?: number,
): PetActivitySnapshot {
  const isOffline = phase === "offline";
  return {
    phase,
    cue: isOffline ? "sleepy" : "alert",
    headline: isOffline ? "未连接到 Agent" : "接口契约校验失败",
    subline:
      isOffline && retryCountdownSec !== undefined
        ? `${retryCountdownSec}s 后自动重试连接`
        : "请检查控制面服务状态",
    activeThread: "",
    activeProvider: "",
    agentState: isOffline ? "DISCONNECTED" : "CONTRACT_ERROR",
    wechatDetail: "",
    lastEventTarget: "",
    lastEventSummary: "",
    lastReplyPreview: "",
    latestTraceId: "",
    recentSteps: [],
    errorMessage,
    updatedAtMs: nowMs,
  };
}

export function derivePetActivity(
  health: AgentHealthPayload,
  events: AgentLogEvent[],
  nowMs: number,
): PetActivitySnapshot {
  const wechat = health.drivers.wechat;
  const activeThread = wechat ? wechat.active_thread : "";
  const wechatDetail = wechat ? wechat.detail : "";
  const { traceId, steps } = buildRecentSteps(events);
  const lastReplyPreview = extractReplyPreview(events);
  const latest = events.length > 0 ? events[events.length - 1] : null;
  const latestAgeMs = latest
    ? (() => {
        const parsed = parseLocalTimestampMs(latest.created_at);
        return parsed === null ? null : Math.max(0, nowMs - parsed);
      })()
    : null;

  const base = {
    activeThread,
    activeProvider: health.active_provider,
    agentState: health.agent_state,
    wechatDetail,
    lastEventTarget: latest ? latest.target : "",
    lastEventSummary: latest ? clipText(latest.message, 72) : "",
    lastReplyPreview,
    latestTraceId: traceId,
    recentSteps: steps,
    errorMessage: null as string | null,
    updatedAtMs: nowMs,
  };

  if (health.agent_state === "STARTING") {
    return {
      ...base,
      phase: "starting",
      cue: "idle",
      headline: "正在启动 Agent",
      subline: wechatDetail || "初始化微信监听与技能中…",
    };
  }

  if (health.wechat_state === "login_required") {
    return {
      ...base,
      phase: "login_required",
      cue: "alert",
      headline: "微信等待扫码登录",
      subline: wechatDetail || "请在桌面端完成微信登录",
    };
  }

  if (health.agent_state === "PAUSED_BY_MCP") {
    return {
      ...base,
      phase: "mcp_busy",
      cue: "notice",
      headline: "通用 OS MCP 接管中",
      subline: "外部模型正在操作容器桌面，微信监听已自动让位",
    };
  }

  if (latest && latestAgeMs !== null) {
    const levelLower = latest.level.toLowerCase();
    if ((levelLower === "error" || levelLower === "warn") && latestAgeMs <= ACTIVE_EVENT_TTL_MS) {
      return {
        ...base,
        phase: "alert",
        cue: "alert",
        headline: levelLower === "error" ? "执行出现异常" : "检测到运行告警",
        subline: clipText(latest.message, 58),
      };
    }

    if (latest.category === "mcp_tool" && latestAgeMs <= ACTIVE_EVENT_TTL_MS) {
      return {
        ...base,
        phase: "mcp_busy",
        cue: "notice",
        headline: "正在执行桌面 MCP 工具",
        subline: clipText(latest.message, 58),
      };
    }

    if ((latest.category === "skill" || latest.category === "route") && latestAgeMs <= THINKING_HOLD_MS) {
      const targetLabel = latest.target || activeThread || "当前会话";
      const elapsedSec = Math.floor(latestAgeMs / 1000);
      return {
        ...base,
        phase: "thinking",
        cue: "thinking",
        headline: `正在思考回复「${targetLabel}」`,
        subline: `${clipText(latest.message, 46)} (${elapsedSec}s)`,
      };
    }

    if (
      (latest.category === "voice_trigger" || latest.category === "tts_synth") &&
      latestAgeMs <= ACTIVE_EVENT_TTL_MS
    ) {
      return {
        ...base,
        phase: "synthesizing_voice",
        cue: "speaking",
        headline: `正在准备语音回复「${latest.target || activeThread}」`,
        subline: clipText(latest.message, 54),
      };
    }

    if ((latest.category === "llm" || latest.category === "gate") && latestAgeMs <= ACTIVE_EVENT_TTL_MS) {
      return {
        ...base,
        phase: "reviewing",
        cue: "happy",
        headline: `回复已生成 · 准备发送给「${latest.target || activeThread}」`,
        subline: lastReplyPreview || clipText(latest.message, 54),
      };
    }

    if (latest.category === "detect" && latestAgeMs <= ACTIVE_EVENT_TTL_MS) {
      const media = isMediaDetectMessage(latest.message);
      const targetLabel = latest.target || activeThread || "白名单会话";
      const phase: PetPhase = media ? "reading_media" : "detecting";
      const cue: Live2dCue = "notice";
      return {
        ...base,
        phase,
        cue,
        headline: media
          ? `收到「${targetLabel}」图片/语音 · 识别中`
          : `检测到「${targetLabel}」新消息`,
        subline: clipText(latest.message, 56),
      };
    }

    if (latest.category === "send" && latestAgeMs <= SENT_HOLD_MS) {
      return {
        ...base,
        phase: "sent",
        cue: "happy",
        headline: `已回复「${latest.target || activeThread}」`,
        subline: lastReplyPreview || clipText(latest.message, 56),
      };
    }
  }

  return {
    ...base,
    phase: "idle",
    cue: "idle",
    headline: activeThread ? `值守中 · ${activeThread}` : "值守中 · 等待新消息",
    subline: wechatDetail || `模型通道 ${health.active_provider} 在线`,
  };
}
