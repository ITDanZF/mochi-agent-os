import React, { useCallback, useEffect, useRef, useState } from "react";
import { convertFileSrc, invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { open } from "@tauri-apps/plugin-dialog";
import { openUrl } from "@tauri-apps/plugin-opener";
import { PetToolbar } from "./components/PetToolbar";
import { StatusPanel } from "./components/StatusPanel";
import { buildErrorSnapshot, derivePetActivity } from "./domain/stateMapper";
import { Live2dStage } from "./live2d/Live2dStage";
import {
  AgentControlPlaneClient,
  AgentNetworkError,
  ContractValidationError,
} from "./services/agentClient";
import type {
  AgentLogEvent,
  InteractiveRect,
  Live2dModelSource,
  PetActivitySnapshot,
} from "./types/pet";

const DEFAULT_AGENT_URL = "http://127.0.0.1:18765";
const STORAGE_KEY_URL = "mochi_pet_agent_url";
const STORAGE_KEY_MODEL = "mochi_pet_custom_model";

const BUILTIN_MODEL: Live2dModelSource = {
  id: "builtin-hiyori",
  name: "Hiyori (内置示例)",
  modelUrl: "/live2d-assets/models/Hiyori/Hiyori.model3.json",
  localPath: null,
  isBuiltin: true,
};

function isTauriRuntime(): boolean {
  return typeof window !== "undefined" && "__TAURI_INTERNALS__" in window;
}

interface ValidatedModelPayload {
  name: string;
  model_path: string;
}

export const App: React.FC = () => {
  const [agentUrl, setAgentUrl] = useState<string>(() => {
    return localStorage.getItem(STORAGE_KEY_URL) || DEFAULT_AGENT_URL;
  });
  const [expanded, setExpanded] = useState<boolean>(true);
  const [locked, setLocked] = useState<boolean>(false);
  const [modelSource, setModelSource] = useState<Live2dModelSource>(BUILTIN_MODEL);
  const [modelError, setModelError] = useState<string | null>(null);
  const [petChatter, setPetChatter] = useState<string | null>(null);
  const [snapshot, setSnapshot] = useState<PetActivitySnapshot>(() =>
    buildErrorSnapshot("offline", "正在连接本地 Agent…", Date.now()),
  );

  const stageHostRef = useRef<HTMLDivElement>(null);
  const stageRef = useRef<Live2dStage | null>(null);
  const panelRef = useRef<HTMLDivElement>(null);
  const toolbarRef = useRef<HTMLDivElement>(null);
  const petBoxRef = useRef<HTMLDivElement>(null);
  const clientRef = useRef<AgentControlPlaneClient>(new AgentControlPlaneClient(agentUrl));
  const eventsBufRef = useRef<AgentLogEvent[]>([]);
  const latestIdRef = useRef<number>(0);
  const chatterTimerRef = useRef<number | null>(null);

  const showChatter = useCallback((text: string, durationMs = 2600) => {
    setPetChatter(text);
    if (chatterTimerRef.current !== null) {
      window.clearTimeout(chatterTimerRef.current);
    }
    chatterTimerRef.current = window.setTimeout(() => {
      setPetChatter(null);
      chatterTimerRef.current = null;
    }, durationMs);
  }, []);

  // Load saved custom model path on startup (if inside Tauri runtime).
  useEffect(() => {
    const savedRaw = localStorage.getItem(STORAGE_KEY_MODEL);
    if (!savedRaw || !isTauriRuntime()) {
      return;
    }
    void (async () => {
      try {
        const res = await invoke<ValidatedModelPayload>("validate_and_register_model", {
          modelPath: savedRaw,
        });
        setModelSource({
          id: `custom-${res.model_path}`,
          name: res.name,
          modelUrl: convertFileSrc(res.model_path),
          localPath: res.model_path,
          isBuiltin: false,
        });
      } catch (err) {
        const msg = err instanceof Error ? err.message : String(err);
        setModelError(`上次保存的模型失效（已保留内置模型）：${msg}`);
      }
    })();
  }, []);

  // Initialize PixiJS + Live2D Cubism 4 stage.
  useEffect(() => {
    const host = stageHostRef.current;
    if (!host) {
      return;
    }
    const stage = new Live2dStage(host, {
      onModelLoaded: (name) => {
        setModelError(null);
        showChatter(`Live2D 模型「${name}」已就绪`, 2200);
      },
      onModelError: (msg) => {
        setModelError(msg);
      },
      onPetTap: () => {
        const lines = [
          "我正在盯着微信消息动态呢～",
          "有新消息我会第一时间在上面播报！",
          "戳我干嘛，干活中别捣乱哈哈",
        ];
        showChatter(lines[Math.floor(Math.random() * lines.length)], 2400);
      },
    });
    stageRef.current = stage;
    stage.init();

    const onPointerMove = (ev: PointerEvent) => {
      stage.focusPoint(ev.clientX, ev.clientY);
    };
    window.addEventListener("pointermove", onPointerMove);

    return () => {
      window.removeEventListener("pointermove", onPointerMove);
      stage.destroy();
      stageRef.current = null;
    };
  }, [showChatter]);

  // Reload model whenever modelSource changes.
  useEffect(() => {
    const stage = stageRef.current;
    if (!stage) {
      return;
    }
    void stage.loadModel(modelSource.modelUrl, modelSource.name);
  }, [modelSource]);

  // Drive Live2D motions from Agent activity cues.
  useEffect(() => {
    stageRef.current?.applyCue(snapshot.cue);
  }, [snapshot.cue]);

  // Poll /api/health + incremental /api/logs?since_id=... every 1s.
  useEffect(() => {
    clientRef.current.setBaseUrl(agentUrl);
    eventsBufRef.current = [];
    latestIdRef.current = 0;

    let cancelled = false;
    let consecutiveFailures = 0;

    const tick = async () => {
      if (cancelled) {
        return;
      }
      try {
        const [health, logs] = await Promise.all([
          clientRef.current.fetchHealth(),
          clientRef.current.fetchLogs(latestIdRef.current, latestIdRef.current === 0 ? 25 : 40),
        ]);
        if (cancelled) {
          return;
        }
        consecutiveFailures = 0;
        if (logs.events.length > 0) {
          const merged = [...eventsBufRef.current, ...logs.events];
          eventsBufRef.current = merged.slice(-60);
          latestIdRef.current = Math.max(latestIdRef.current, logs.latest_id);
        }
        setSnapshot(derivePetActivity(health, eventsBufRef.current, Date.now()));
      } catch (err) {
        if (cancelled) {
          return;
        }
        consecutiveFailures += 1;
        const msg = err instanceof Error ? err.message : String(err);
        if (err instanceof ContractValidationError) {
          setSnapshot(buildErrorSnapshot("contract_error", msg, Date.now()));
        } else if (err instanceof AgentNetworkError) {
          const retrySec = Math.min(5, Math.max(1, consecutiveFailures));
          setSnapshot(buildErrorSnapshot("offline", msg, Date.now(), retrySec));
        } else {
          setSnapshot(buildErrorSnapshot("offline", msg, Date.now(), 2));
        }
      }
    };

    void tick();
    const timer = window.setInterval(() => {
      void tick();
    }, 1000);

    return () => {
      cancelled = true;
      window.clearInterval(timer);
    };
  }, [agentUrl]);

  // Sync interactive DOM bounding rects to Rust for pixel-accurate click-through.
  const syncInteractiveRects = useCallback(() => {
    if (!isTauriRuntime()) {
      return;
    }
    const rects: InteractiveRect[] = [];
    for (const ref of [panelRef, toolbarRef, petBoxRef]) {
      const el = ref.current;
      if (!el) {
        continue;
      }
      const r = el.getBoundingClientRect();
      if (r.width > 0 && r.height > 0) {
        rects.push({
          x: Math.floor(r.left),
          y: Math.floor(r.top),
          width: Math.ceil(r.width),
          height: Math.ceil(r.height),
        });
      }
    }
    void invoke("update_interactive_rects", { rects }).catch(() => {
      // Non-fatal if window is closing.
    });
  }, []);

  useEffect(() => {
    syncInteractiveRects();
    const ro = new ResizeObserver(() => syncInteractiveRects());
    if (panelRef.current) ro.observe(panelRef.current);
    if (toolbarRef.current) ro.observe(toolbarRef.current);
    if (petBoxRef.current) ro.observe(petBoxRef.current);
    const id = window.setInterval(syncInteractiveRects, 800);
    return () => {
      ro.disconnect();
      window.clearInterval(id);
    };
  }, [expanded, modelError, snapshot.errorMessage, syncInteractiveRects]);

  const handleImportModel = useCallback(async () => {
    if (!isTauriRuntime()) {
      setModelError("仅在 Windows 桌面端支持导入本地 .model3.json 文件。");
      return;
    }
    try {
      const selected = await open({
        multiple: false,
        title: "选择 Live2D Cubism 4 模型配置文件 (.model3.json)",
        filters: [{ name: "Live2D Model3", extensions: ["json"] }],
      });
      if (!selected || typeof selected !== "string") {
        return;
      }
      const res = await invoke<ValidatedModelPayload>("validate_and_register_model", {
        modelPath: selected,
      });
      localStorage.setItem(STORAGE_KEY_MODEL, res.model_path);
      setModelError(null);
      setModelSource({
        id: `custom-${res.model_path}-${Date.now()}`,
        name: res.name,
        modelUrl: convertFileSrc(res.model_path),
        localPath: res.model_path,
        isBuiltin: false,
      });
    } catch (err) {
      const msg = err instanceof Error ? err.message : String(err);
      setModelError(`导入模型失败（已保留当前模型）：${msg}`);
    }
  }, []);

  const handleResetBuiltinModel = useCallback(() => {
    localStorage.removeItem(STORAGE_KEY_MODEL);
    setModelError(null);
    setModelSource({ ...BUILTIN_MODEL, id: `builtin-${Date.now()}` });
  }, []);

  const handleToggleLock = useCallback(async () => {
    const next = !locked;
    setLocked(next);
    if (isTauriRuntime()) {
      await invoke("set_click_through_lock", { locked: next }).catch(() => {});
    }
  }, [locked]);

  const handleOpenConsole = useCallback(async () => {
    if (isTauriRuntime()) {
      await openUrl(agentUrl).catch(() => {});
    } else {
      window.open(agentUrl, "_blank", "noopener,noreferrer");
    }
  }, [agentUrl]);

  const handleSaveAgentUrl = useCallback((url: string) => {
    localStorage.setItem(STORAGE_KEY_URL, url);
    setAgentUrl(url);
  }, []);

  // Listen to tray menu events emitted by Rust host.
  useEffect(() => {
    if (!isTauriRuntime()) {
      return;
    }
    const unlisteners: Array<() => void> = [];
    void (async () => {
      unlisteners.push(
        await listen("tray-import-model", () => {
          void handleImportModel();
        }),
      );
      unlisteners.push(
        await listen<boolean>("tray-lock-changed", (ev) => {
          setLocked(Boolean(ev.payload));
        }),
      );
      unlisteners.push(
        await listen("tray-open-console", () => {
          void handleOpenConsole();
        }),
      );
    })();
    return () => {
      for (const un of unlisteners) {
        un();
      }
    };
  }, [handleImportModel, handleOpenConsole]);

  return (
    <main className="pet-shell">
      <StatusPanel
        snapshot={snapshot}
        expanded={expanded}
        onToggleExpanded={() => setExpanded((v) => !v)}
        petChatter={petChatter}
        panelRef={panelRef}
      />

      {modelError ? (
        <div className="model-error-banner" role="alert">
          <div className="model-error-text">{modelError}</div>
          <button
            type="button"
            className="model-error-retry"
            onClick={() => setModelSource({ ...modelSource, id: `retry-${Date.now()}` })}
          >
            重试加载
          </button>
        </div>
      ) : null}

      <div className="pet-stage-row">
        <PetToolbar
          agentUrl={agentUrl}
          modelName={modelSource.name}
          locked={locked}
          onImportModel={() => void handleImportModel()}
          onResetBuiltinModel={handleResetBuiltinModel}
          onToggleLock={() => void handleToggleLock()}
          onOpenConsole={() => void handleOpenConsole()}
          onSaveAgentUrl={handleSaveAgentUrl}
          toolbarRef={toolbarRef}
        />

        <div ref={petBoxRef} className="pet-canvas-box">
          <div ref={stageHostRef} className="live2d-host" />
        </div>
      </div>
    </main>
  );
};
