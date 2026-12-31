export interface DriverHealthPayload {
  channel_id: string;
  status: string;
  active_thread: string;
  detail: string;
  checked_at: string;
}

export interface AgentHealthPayload {
  ok: boolean;
  runtime: string;
  agent_state: string;
  wechat_state: string;
  active_provider: string;
  default_reply_skill: string;
  poll_count: number;
  heartbeat_count: number;
  drivers: Record<string, DriverHealthPayload>;
}

export interface AgentLogEvent {
  id: number;
  trace_id: string;
  created_at: string;
  level: string;
  category: string;
  channel_id: string;
  target: string;
  message: string;
  meta_json?: string | null;
}

export interface AgentLogsPayload {
  ok: boolean;
  latest_id: number;
  events: AgentLogEvent[];
  active_provider: string;
}

export type PetPhase =
  | "offline"
  | "contract_error"
  | "starting"
  | "login_required"
  | "idle"
  | "detecting"
  | "reading_media"
  | "thinking"
  | "reviewing"
  | "synthesizing_voice"
  | "sent"
  | "mcp_busy"
  | "alert";

export type Live2dCue =
  | "idle"
  | "notice"
  | "thinking"
  | "happy"
  | "speaking"
  | "alert"
  | "sleepy";

export interface TraceStepItem {
  id: number;
  category: string;
  label: string;
  detail: string;
  level: string;
  createdAt: string;
}

export interface PetActivitySnapshot {
  phase: PetPhase;
  cue: Live2dCue;
  headline: string;
  subline: string;
  activeThread: string;
  activeProvider: string;
  agentState: string;
  wechatDetail: string;
  lastEventTarget: string;
  lastEventSummary: string;
  lastReplyPreview: string;
  latestTraceId: string;
  recentSteps: TraceStepItem[];
  errorMessage: string | null;
  updatedAtMs: number;
}

export interface Live2dModelSource {
  id: string;
  name: string;
  modelUrl: string;
  localPath: string | null;
  isBuiltin: boolean;
}

export interface InteractiveRect {
  x: number;
  y: number;
  width: number;
  height: number;
}
