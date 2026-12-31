import { describe, expect, it } from "vitest";
import {
  ContractValidationError,
  parseHealthPayload,
  parseLogsPayload,
} from "../services/agentClient";
import {
  buildErrorSnapshot,
  derivePetActivity,
  parseLocalTimestampMs,
} from "./stateMapper";
import type { AgentHealthPayload, AgentLogEvent } from "../types/pet";

function makeHealth(overrides: Partial<AgentHealthPayload> = {}): AgentHealthPayload {
  return {
    ok: true,
    runtime: "rust-agent-os",
    agent_state: "RUNNING",
    wechat_state: "ready",
    active_provider: "agy",
    default_reply_skill: "wechat-auto-reply",
    poll_count: 100,
    heartbeat_count: 2,
    drivers: {
      wechat: {
        channel_id: "wechat",
        status: "ready",
        active_thread: "测试好友",
        detail: "画面静止跳过 OCR",
        checked_at: "2026-12-31 15:30:00",
      },
    },
    ...overrides,
  };
}

function makeEvent(overrides: Partial<AgentLogEvent>): AgentLogEvent {
  return {
    id: 1,
    trace_id: "tr001",
    created_at: "2026-12-31 15:30:00",
    level: "info",
    category: "detect",
    channel_id: "wechat",
    target: "测试好友",
    message: "检测到新消息：你好呀",
    meta_json: null,
    ...overrides,
  };
}

describe("stateMapper", () => {
  const now = parseLocalTimestampMs("2026-12-31 15:30:05")!;

  it("maps media detect events to reading_media with notice cue", () => {
    const snap = derivePetActivity(
      makeHealth(),
      [
        makeEvent({
          category: "detect",
          message: "检测到多模态新消息（含 1 张图片/表情包）",
        }),
      ],
      now,
    );
    expect(snap.phase).toBe("reading_media");
    expect(snap.cue).toBe("notice");
    expect(snap.headline).toContain("测试好友");
  });

  it("maps skill/route events to thinking with elapsed seconds", () => {
    const snap = derivePetActivity(
      makeHealth(),
      [
        makeEvent({
          id: 2,
          category: "skill",
          created_at: "2026-12-31 15:29:53",
          message: "已激活技能 `wechat-auto-reply`，定级 T2-medium，调用 agy",
        }),
      ],
      now,
    );
    expect(snap.phase).toBe("thinking");
    expect(snap.cue).toBe("thinking");
    expect(snap.subline).toContain("(12s)");
  });

  it("maps tts_synth to synthesizing_voice with speaking cue", () => {
    const snap = derivePetActivity(
      makeHealth(),
      [
        makeEvent({
          id: 3,
          category: "tts_synth",
          message: "Edge-TTS 合成语音完成（4.2s）",
        }),
      ],
      now,
    );
    expect(snap.phase).toBe("synthesizing_voice");
    expect(snap.cue).toBe("speaking");
  });

  it("maps gate + send events to reviewing and then sent, returning to idle after TTL", () => {
    const gateEv = makeEvent({
      id: 4,
      category: "gate",
      message: "质检通过（1 条气泡）：收到啦，马上帮你安排～",
    });
    const reviewing = derivePetActivity(makeHealth(), [gateEv], now);
    expect(reviewing.phase).toBe("reviewing");
    expect(reviewing.lastReplyPreview).toContain("收到啦");

    const sendEv = makeEvent({
      id: 5,
      category: "send",
      created_at: "2026-12-31 15:30:02",
      message: "发送成功：已核验标题并发送 1 条内容",
    });
    const sent = derivePetActivity(makeHealth(), [gateEv, sendEv], now);
    expect(sent.phase).toBe("sent");
    expect(sent.cue).toBe("happy");
    expect(sent.recentSteps).toHaveLength(2);

    const afterTtl = parseLocalTimestampMs("2026-12-31 15:30:20")!;
    const idle = derivePetActivity(makeHealth(), [gateEv, sendEv], afterTtl);
    expect(idle.phase).toBe("idle");
    expect(idle.headline).toContain("测试好友");
  });

  it("surfaces warn/error events and PAUSED_BY_MCP explicitly", () => {
    const alertSnap = derivePetActivity(
      makeHealth(),
      [
        makeEvent({
          id: 6,
          level: "error",
          category: "llm",
          message: "模型调用超时",
        }),
      ],
      now,
    );
    expect(alertSnap.phase).toBe("alert");
    expect(alertSnap.cue).toBe("alert");

    const mcpSnap = derivePetActivity(
      makeHealth({ agent_state: "PAUSED_BY_MCP" }),
      [],
      now,
    );
    expect(mcpSnap.phase).toBe("mcp_busy");
  });

  it("builds explicit offline & contract_error snapshots without faking idle", () => {
    const off = buildErrorSnapshot("offline", "连接被拒绝", now, 3);
    expect(off.phase).toBe("offline");
    expect(off.errorMessage).toBe("连接被拒绝");
    expect(off.subline).toContain("3s");
  });
});

describe("agentClient strict contract validation", () => {
  it("rejects malformed /api/health without silent fallback", () => {
    expect(() => parseHealthPayload({ ok: true })).toThrow(ContractValidationError);
  });

  it("rejects malformed /api/logs without silent fallback", () => {
    expect(() => parseLogsPayload({ ok: true, latest_id: 1, events: "bad" })).toThrow(
      ContractValidationError,
    );
  });
});
