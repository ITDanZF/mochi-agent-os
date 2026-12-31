# Mochi Live2D Desktop Pet (`apps/desktop-pet`)

Windows 常驻透明置顶 Live2D 桌宠与 AI 实时信息栏，基于 **Tauri v2 (Rust + WebView2)** + **PixiJS** + **pixi-live2d-display (Cubism 4)**。

## 功能特性

- **Windows 原生透明置顶常驻**：停靠桌面右下角、系统托盘驻留、像素级透明鼠标穿透（透明区点击直通底层窗口，悬停桌宠/信息栏自动恢复交互）。
- **标准 Live2D Cubism 4 渲染**：内置官方免费示例模型（`Hiyori`），支持呼吸待机、自动眨眼、鼠标眼神跟随、点击互动与 AI 状态动作联动。
- **一键热替换任意 `.model3.json` 模型**：内置严格完整性校验（验证 `.moc3` 与贴图存在性，残缺模型显式报错并保留当前有效模型）。
- **微信 Agent 全链路实况栏**：直连本地 `http://127.0.0.1:18765` 的 `/api/health` 与 `/api/logs`，实时呈现活跃微信会话、检测新消息 / 看图听音 / 模型思考 / 人设质检 / 语音合成 / 核验发送各阶段与最新回复摘要。

## 快速启动

```powershell
cd apps/desktop-pet
pnpm install
.\scripts\fetch-live2d-assets.ps1
pnpm tauri:dev
```

或构建独立 Windows 可执行文件：

```powershell
pnpm build
cargo build --release --features custom-protocol --manifest-path src-tauri/Cargo.toml
# 启动: .\src-tauri\target\release\mochi-desktop-pet.exe
```

## 常用测试

```powershell
pnpm test
pnpm typecheck
```
