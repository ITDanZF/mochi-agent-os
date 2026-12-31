import * as PIXI from "pixi.js";
import { Live2DModel } from "pixi-live2d-display/cubism4";
import type { Live2dCue } from "../types/pet";

// Expose PIXI globally as required by pixi-live2d-display internal ticker wiring.
(window as unknown as { PIXI: typeof PIXI }).PIXI = PIXI;

declare global {
  interface Window {
    Live2DCubismCore?: unknown;
  }
}

export interface Live2dStageCallbacks {
  onModelLoaded: (modelName: string) => void;
  onModelError: (message: string) => void;
  onPetTap: () => void;
}

const CUE_MOTION_PREFS: Record<Live2dCue, string[]> = {
  idle: ["Idle"],
  notice: ["Tap", "TapBody", "Flick", "Idle"],
  thinking: ["FlickDown", "Tap", "Idle"],
  happy: ["FlickUp", "TapBody", "Tap", "Idle"],
  speaking: ["Tap", "TapBody", "Idle"],
  alert: ["Flick", "FlickDown", "Tap", "Idle"],
  sleepy: ["Idle"],
};

export class Live2dStage {
  private readonly host: HTMLElement;
  private readonly callbacks: Live2dStageCallbacks;
  private app: PIXI.Application | null = null;
  private model: Live2DModel | null = null;
  private disposed = false;
  private lastCue: Live2dCue = "idle";
  private lastMotionAt = 0;

  constructor(host: HTMLElement, callbacks: Live2dStageCallbacks) {
    this.host = host;
    this.callbacks = callbacks;
  }

  init(): boolean {
    if (this.disposed) {
      return false;
    }
    if (!window.Live2DCubismCore) {
      this.callbacks.onModelError(
        "未检测到 Live2D Cubism 4 Core 运行时（public/live2d-assets/core/live2dcubismcore.min.js）。请先运行 scripts/fetch-live2d-assets.ps1。",
      );
      return false;
    }

    const width = Math.max(220, this.host.clientWidth || 280);
    const height = Math.max(240, this.host.clientHeight || 300);

    try {
      this.app = new PIXI.Application({
        width,
        height,
        backgroundAlpha: 0,
        antialias: true,
        autoDensity: true,
        resolution: Math.min(window.devicePixelRatio || 1, 2),
      });
    } catch (err) {
      const msg = err instanceof Error ? err.message : String(err);
      this.callbacks.onModelError(`WebGL 初始化失败：${msg}`);
      return false;
    }

    this.host.innerHTML = "";
    const view = this.app.view as HTMLCanvasElement;
    view.className = "live2d-canvas";
    view.addEventListener("webglcontextlost", (ev) => {
      ev.preventDefault();
      this.callbacks.onModelError("WebGL 图形上下文已丢失，请点击重载模型。");
    });
    this.host.appendChild(view);
    return true;
  }

  async loadModel(modelUrl: string, displayName: string): Promise<void> {
    if (this.disposed) {
      return;
    }
    if (!this.app && !this.init()) {
      return;
    }
    if (!this.app) {
      return;
    }

    // Dispose previous model cleanly to avoid GPU texture leaks.
    if (this.model) {
      this.app.stage.removeChild(this.model as unknown as PIXI.DisplayObject);
      this.model.destroy({ children: true, texture: true, baseTexture: true });
      this.model = null;
    }

    try {
      const loaded = await Live2DModel.from(modelUrl, {
        autoInteract: false,
      });
      if (this.disposed || !this.app) {
        loaded.destroy({ children: true, texture: true, baseTexture: true });
        return;
      }

      this.model = loaded;
      this.fitModelToStage();
      this.app.stage.addChild(loaded as unknown as PIXI.DisplayObject);

      loaded.interactive = true;
      loaded.on("pointertap", () => {
        this.triggerMotionForCue("happy", true);
        this.callbacks.onPetTap();
      });

      this.callbacks.onModelLoaded(displayName);
    } catch (err) {
      const msg = err instanceof Error ? err.message : String(err);
      this.callbacks.onModelError(
        `加载 Live2D 模型失败（${displayName}）：${msg}`,
      );
    }
  }

  fitModelToStage(): void {
    if (!this.app || !this.model) {
      return;
    }
    const stageW = this.app.renderer.width / this.app.renderer.resolution;
    const stageH = this.app.renderer.height / this.app.renderer.resolution;
    const rawW = this.model.internalModel.width || 1000;
    const rawH = this.model.internalModel.height || 1000;
    const scale = Math.min((stageW * 0.94) / rawW, (stageH * 0.96) / rawH);
    this.model.scale.set(scale);
    this.model.anchor.set(0.5, 1.0);
    this.model.x = stageW * 0.5;
    this.model.y = stageH * 1.02;
  }

  focusPoint(clientX: number, clientY: number): void {
    if (!this.model || !this.app) {
      return;
    }
    const rect = (this.app.view as HTMLCanvasElement).getBoundingClientRect();
    const localX = clientX - rect.left;
    const localY = clientY - rect.top;
    this.model.focus(localX, localY);
  }

  applyCue(cue: Live2dCue): void {
    if (cue === this.lastCue) {
      return;
    }
    this.lastCue = cue;
    this.triggerMotionForCue(cue, false);
  }

  private triggerMotionForCue(cue: Live2dCue, force: boolean): void {
    if (!this.model) {
      return;
    }
    const now = Date.now();
    if (!force && now - this.lastMotionAt < 1800) {
      return;
    }
    const groups = Object.keys(this.model.internalModel.motionManager.definitions || {});
    if (groups.length === 0) {
      return;
    }
    const prefs = CUE_MOTION_PREFS[cue];
    const picked =
      prefs.find((name) => groups.includes(name)) ??
      groups.find((g) => g.toLowerCase().includes("tap")) ??
      groups[0];
    if (picked) {
      this.lastMotionAt = now;
      void this.model.motion(picked).catch(() => {
        // Motion interruption when another higher-priority motion starts is benign.
      });
    }
  }

  destroy(): void {
    this.disposed = true;
    if (this.model && this.app) {
      this.app.stage.removeChild(this.model as unknown as PIXI.DisplayObject);
      this.model.destroy({ children: true, texture: true, baseTexture: true });
      this.model = null;
    }
    if (this.app) {
      this.app.destroy(true, { children: true, texture: true, baseTexture: true });
      this.app = null;
    }
  }
}
