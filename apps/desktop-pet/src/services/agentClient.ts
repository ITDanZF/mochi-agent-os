import type {
  AgentHealthPayload,
  AgentLogEvent,
  AgentLogsPayload,
  DriverHealthPayload,
} from "../types/pet";

export class ContractValidationError extends Error {
  constructor(message: string) {
    super(message);
    this.name = "ContractValidationError";
  }
}

export class AgentNetworkError extends Error {
  constructor(message: string) {
    super(message);
    this.name = "AgentNetworkError";
  }
}

function isRecord(v: unknown): v is Record<string, unknown> {
  return typeof v === "object" && v !== null && !Array.isArray(v);
}

function requireString(obj: Record<string, unknown>, key: string, ctx: string): string {
  const val = obj[key];
  if (typeof val !== "string") {
    throw new ContractValidationError(`${ctx}.${key} 缺失或不是字符串`);
  }
  return val;
}

function requireNumber(obj: Record<string, unknown>, key: string, ctx: string): number {
  const val = obj[key];
  if (typeof val !== "number" || !Number.isFinite(val)) {
    throw new ContractValidationError(`${ctx}.${key} 缺失或不是有限数字`);
  }
  return val;
}

function requireBoolean(obj: Record<string, unknown>, key: string, ctx: string): boolean {
  const val = obj[key];
  if (typeof val !== "boolean") {
    throw new ContractValidationError(`${ctx}.${key} 缺失或不是布尔值`);
  }
  return val;
}

export function parseHealthPayload(raw: unknown): AgentHealthPayload {
  if (!isRecord(raw)) {
    throw new ContractValidationError("/api/health 响应不是 JSON 对象");
  }
  const driversRaw = raw.drivers;
  if (!isRecord(driversRaw)) {
    throw new ContractValidationError("/api/health.drivers 缺失或不是对象");
  }
  const drivers: Record<string, DriverHealthPayload> = {};
  for (const [k, v] of Object.entries(driversRaw)) {
    if (!isRecord(v)) {
      throw new ContractValidationError(`/api/health.drivers.${k} 不是对象`);
    }
    drivers[k] = {
      channel_id: requireString(v, "channel_id", `drivers.${k}`),
      status: requireString(v, "status", `drivers.${k}`),
      active_thread: requireString(v, "active_thread", `drivers.${k}`),
      detail: requireString(v, "detail", `drivers.${k}`),
      checked_at: requireString(v, "checked_at", `drivers.${k}`),
    };
  }
  return {
    ok: requireBoolean(raw, "ok", "/api/health"),
    runtime: requireString(raw, "runtime", "/api/health"),
    agent_state: requireString(raw, "agent_state", "/api/health"),
    wechat_state: requireString(raw, "wechat_state", "/api/health"),
    active_provider: requireString(raw, "active_provider", "/api/health"),
    default_reply_skill: requireString(raw, "default_reply_skill", "/api/health"),
    poll_count: requireNumber(raw, "poll_count", "/api/health"),
    heartbeat_count: requireNumber(raw, "heartbeat_count", "/api/health"),
    drivers,
  };
}

export function parseLogsPayload(raw: unknown): AgentLogsPayload {
  if (!isRecord(raw)) {
    throw new ContractValidationError("/api/logs 响应不是 JSON 对象");
  }
  const eventsRaw = raw.events;
  if (!Array.isArray(eventsRaw)) {
    throw new ContractValidationError("/api/logs.events 缺失或不是数组");
  }
  const events: AgentLogEvent[] = eventsRaw.map((item, idx) => {
    if (!isRecord(item)) {
      throw new ContractValidationError(`/api/logs.events[${idx}] 不是对象`);
    }
    const meta = item.meta_json;
    if (meta !== undefined && meta !== null && typeof meta !== "string") {
      throw new ContractValidationError(`/api/logs.events[${idx}].meta_json 不是字符串或空值`);
    }
    return {
      id: requireNumber(item, "id", `events[${idx}]`),
      trace_id: requireString(item, "trace_id", `events[${idx}]`),
      created_at: requireString(item, "created_at", `events[${idx}]`),
      level: requireString(item, "level", `events[${idx}]`),
      category: requireString(item, "category", `events[${idx}]`),
      channel_id: requireString(item, "channel_id", `events[${idx}]`),
      target: requireString(item, "target", `events[${idx}]`),
      message: requireString(item, "message", `events[${idx}]`),
      meta_json: meta ?? null,
    };
  });
  return {
    ok: requireBoolean(raw, "ok", "/api/logs"),
    latest_id: requireNumber(raw, "latest_id", "/api/logs"),
    active_provider: requireString(raw, "active_provider", "/api/logs"),
    events,
  };
}

async function fetchJsonWithTimeout(url: string, timeoutMs: number): Promise<unknown> {
  const controller = new AbortController();
  const timer = setTimeout(() => controller.abort(), timeoutMs);
  try {
    const res = await fetch(url, {
      method: "GET",
      signal: controller.signal,
      cache: "no-store",
    });
    if (!res.ok) {
      throw new AgentNetworkError(`HTTP ${res.status} (${url})`);
    }
    return await res.json();
  } catch (err) {
    if (err instanceof AgentNetworkError || err instanceof ContractValidationError) {
      throw err;
    }
    if (err instanceof DOMException && err.name === "AbortError") {
      throw new AgentNetworkError(`请求超时（>${timeoutMs}ms）：${url}`);
    }
    const msg = err instanceof Error ? err.message : String(err);
    throw new AgentNetworkError(`无法连接到 Agent（${url}）：${msg}`);
  } finally {
    clearTimeout(timer);
  }
}

export class AgentControlPlaneClient {
  private baseUrl: string;
  private readonly timeoutMs: number;

  constructor(baseUrl: string, timeoutMs = 2500) {
    this.baseUrl = baseUrl.replace(/\/+$/, "");
    this.timeoutMs = timeoutMs;
  }

  setBaseUrl(next: string): void {
    this.baseUrl = next.replace(/\/+$/, "");
  }

  getBaseUrl(): string {
    return this.baseUrl;
  }

  async fetchHealth(): Promise<AgentHealthPayload> {
    const raw = await fetchJsonWithTimeout(`${this.baseUrl}/api/health`, this.timeoutMs);
    return parseHealthPayload(raw);
  }

  async fetchLogs(sinceId: number, limit = 30): Promise<AgentLogsPayload> {
    const url = `${this.baseUrl}/api/logs?since_id=${encodeURIComponent(sinceId)}&limit=${encodeURIComponent(limit)}`;
    const raw = await fetchJsonWithTimeout(url, this.timeoutMs);
    return parseLogsPayload(raw);
  }
}
