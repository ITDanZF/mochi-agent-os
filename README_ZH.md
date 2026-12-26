# Mochi Agent OS

<p align="center">
  <a href="README.md">English</a> | <strong>简体中文</strong>
</p>

> **纯 Rust 个人智能体操作系统（Personal Agent OS）与 Linux 隔离微信沙箱** —— 100% 物理零干扰宿主机、零 Python 运行时、编译期 CaMeL 信任域隔离、无锁多模型热切换、跨家族混合路由、主人跨会话第三视角调度，以及原生多模态表情包/图片视觉理解。

[![Rust](https://img.shields.io/badge/Rust-1.80+-orange.svg)](https://www.rust-lang.org/)
[![Docker](https://img.shields.io/badge/Docker-Multi--Stage-blue.svg)](https://www.docker.com/)
[![License: MIT](https://img.shields.io/badge/License-MIT-green.svg)](LICENSE)

---

## 核心特性

- **单二进制纯 Rust 五层微内核（`yuzu-agent`，8 个 Cargo Crate）**
  - 原生 `tokio` 异步运行时 + `axum` 内嵌 Web 控制台（`rust-embed`）+ `x11rb` X11 截屏 + 原生 `tesseract` C++ 中文 OCR + `<40ms` `ab_glyph` 中文梗图卡片合成器。
  - 与 Linux 微信 4.1 共同运行在单一隔离 Docker 容器（`lscr.io/linuxserver/weixin`）内，**完全不抢占宿主机鼠标键盘**，并且支持**零微信重启热升级**（通过 `s6-svc -r` 仅重启 Agent 进程，微信绝不掉登录态）。
- **应用无关的 Personal Agent OS 架构**
  - 外部应用一律通过统一的 `ChannelDriver` Trait（`CanonicalEvent` + `ActionIntent`）接入内核。微信是 1 号驱动，后续扩展飞书、Telegram、邮件或浏览器驱动可直接复用同一套记忆、技能、安全隔离与模型路由内核。
- **编译期 CaMeL 信任域隔离 + Linux Landlock 沙箱**
  - 利用 Rust Typestate（`TrustContext<OwnerZone>` vs `TrustContext<UntrustedZone>`）在编译期锁死安全边界：普通外部联系人与群聊在物理上**无法接触** `SandboxExecutor`、`USER.md`、`MEMORY.md`、全局跨会话视图或宿主机凭据。
  - 主人特权指令（如 `/exec`）强制执行 `Command::env_clear()` 并启用 Linux **Landlock** 文件系统白名单与超时熔断。
- **主人专属·跨会话第三视角与多目标调度（`OwnerZone`）**
  - 主人通道（如 `文件传输助手` 或主人的微信私聊）自动注入实时全局视图：微信左侧可见会话列表与最新预览、当前白名单配置、跨会话近期动态（普通外部会话绝对不可见）。
  - 支持结构化 `cross_actions` 调度：你在私聊里说“*我拉你进了某个群，去向大家自我介绍一下*”，Agent 会自动对照左侧真实群名校准名称、放行目标群 `@我` 白名单、直点切进目标群发出自我介绍与配图，再切回你的私聊窗口汇报结果。
- **跨家族混合模型路由 + 无锁原子热切换（`ArcSwap` + `SecretString`）**
  - 6 个独立模型槽位（无头 `agy` CLI、`deepseek`、`gemini`、`openai`、`anthropic`、`rule`）支持零停机无锁热切，API Key 经 `SecretString` 保护且对外全程脱敏。
  - 4 档难度分级路由（**T1 Low → T2 Medium → T3 Smart → T4 Flagship**），支持按会话配置成本策略（`balanced` / `economy` / `flagship`）以及**轻量模型自省升档**（`"escalate": true`）。
- **原生多模态表情包/图片看图 + 2× 深色反相 OCR（告别乱码幻觉）**
  - OCR 前采用 4 连通 BFS 气泡分割（`mask_non_text_bubbles`）将深色文字气泡与彩色/黑白表情包彻底分离，彻底杜绝把表情包误识别成乱码。
  - 文字区域送入 Tesseract 前自动进行 **2× `CatmullRom` 锐利放大 + 深色反相白底黑字增强**，大幅提升中文小字识别准确率。
  - 入站表情包/图片自动裁剪保存至独立隔离目录 `data/inbound_media/`，通过 64-bit 感知哈希 `dHash`（汉明距离 `≤ 10` 免疫动图帧抖动）去重，并直接交由多模态模型真实看图回复。
- **全链路实时监控与严格白名单防串群**
  - 内置 Web 控制台（`http://127.0.0.1:18765/`），提供：
    - 全链路实时追踪日志（`detect → route → skill → llm → gate → cross_send → send`）
    - 严格白名单管理（按会话独立配置 `auto` / `draft` / `observe`、`@我` 触发、冷却时间与发送前顶部标题严格核验）
    - 实时技能试聊沙箱（不触碰微信客户端即可测试人设、回复头部、混合路由与梗图生成）

---

## 系统架构

```mermaid
flowchart LR
  subgraph Drivers["可插拔通道驱动（Channel Drivers）"]
    WX["WeChatDriver（x11rb + 2x反相OCR + BFS气泡屏蔽 + dHash + 侧边栏全景）"]
    FUTURE["未来扩展驱动（飞书 / Telegram / 邮件 / 浏览器）"]
  end

  subgraph Kernel["Mochi Personal Agent OS（纯 Rust 单二进制内核）"]
    LANE["每会话独立异步 Lane 队列 + 幂等去重"]
    CAMEL["CaMeL 信任域分流（OwnerZone vs UntrustedZone）"]
    ROUTER["4 档跨家族混合路由 + 自省升档"]
    SKILLS["渐进式披露技能（SKILL.md）+ Persona SSOT"]
    MEM["透明文件化记忆（Markdown SSOT + SQLite WAL/FTS5）"]
    GATE["确定性人设与防泄露质检"]
    SAND["Landlock 受限执行器（仅 OwnerZone）"]
  end

  subgraph Models["无锁热切换模型层（ArcSwap + SecretString）"]
    AGY["无头 agy CLI（Helium + Neon + 原生看图）"]
    API["DeepSeek / Gemini / OpenAI / Anthropic HTTP 适配器"]
  end

  WX --> LANE
  FUTURE -.-> LANE
  LANE --> CAMEL
  CAMEL -->|OwnerZone| SAND
  CAMEL --> ROUTER
  ROUTER --> SKILLS
  ROUTER --> MEM
  SKILLS --> Models
  Models --> GATE
  GATE --> WX
```

完整架构设计说明请参阅 [docs/architecture.md](docs/architecture.md)。

---

## 混合模型分级路由策略

兼顾「日常聊天丝滑省额度」与「硬核问题旗舰级推理」，避免把旗舰模型浪费在“哈哈”或斗图上：

| 难度档位 | 典型触发场景 | `agy` 均衡模式默认模型 | DeepSeek / 通用 API |
| :--- | :--- | :--- | :--- |
| **T1 · Low** | 短句日常闲聊、问候、简单确认（`≤ 45` 字） | `gemini-helium-low` | `fast_model` |
| **T2 · Medium** | 普通中句对话、群内互动、**日常表情包/图片看图**、跨会话调度 | `gemini-helium-medium` | `fast_model` |
| **T3 · Smart** | 代码排错、技术问答、长文本解释、轻量模型自省升档 | `gemini-4-neon-medium` | `smart_model` |
| **T4 · High / XHigh** | 紧急故障、深度架构对比、多约束复杂工程分析 | `gemini-4-neon-high` | `smart_model` |

每个白名单会话均可在 Web 控制台单独覆盖模型策略（`balanced` 均衡 / `economy` 省钱 / `flagship` 旗舰）。

---

## 快速开始（Docker Compose）

### 1. 克隆仓库并配置环境变量

```bash
git clone https://github.com/ITDanZF/mochi-agent-os.git
cd mochi-agent-os
cp .env.example .env
# 编辑 .env：国内直连推荐 LLM_PROVIDER=deepseek + DEEPSEEK_API_KEY；或使用 LLM_PROVIDER=agy
```

### 2. 一键编译并启动隔离沙箱

```bash
docker compose up -d --build
```

> **重要提示**：日常重启容器切勿在 `docker compose down` 后附加 `-v`，否则会清空微信登录态数据卷（`mochi_weixin_config`）与 CLI 凭据卷（`mochi_agy_auth`）。

### 3. 打开控制台与隔离微信桌面

- **Web 控制面板与实时监控日志**：`http://127.0.0.1:18765/`
- **Linux 隔离微信桌面（扫码登录 / 实时看屏）**：`http://127.0.0.1:18767/`

### 4. 自定义你的专属人设、技能与表情包

本开源仓库默认采用**完全中立的通用配置**，你可以自由打造自己的专属 Agent：
1. **人设 SSOT**：修改 [persona/persona.yaml](persona/persona.yaml) 与 [persona/adapters/wechat-auto.md](persona/adapters/wechat-auto.md)。
2. **实时回复技能**：编辑 `data/brain/skills/wechat-auto-reply/SKILL.md`（首次启动会自动从 [examples/brain/skills/wechat-auto-reply/SKILL.md](examples/brain/skills/wechat-auto-reply/SKILL.md) 播种生成）。
3. **可选自定义角色表情包**：将你自己的 `expr-01-happy.jpg` .. `expr-06-cta.jpg` 放入 `assets/expressions/`（详见 [assets/expressions/README.md](assets/expressions/README.md)）；不放素材时会自动渲染极简奶油风状态卡片。

### 5. 零微信重启热升级（开发者日常迭代）

修改 Rust 代码或 `static/index.html` 后，可仅重新编译并原子替换容器内 `/usr/local/bin/yuzu-agent`，**全程不重启 Docker 容器、不踢掉微信登录**：

```powershell
# Windows (PowerShell)
.\scripts\hot_upgrade_rust.ps1
```

```bash
# macOS / Linux
chmod +x scripts/hot_upgrade_rust.sh
./scripts/hot_upgrade_rust.sh
```

---

## 目录结构

```text
mochi-agent-os/
├── docker/
│   ├── Dockerfile              # 多阶段构建：rust:1-bookworm + linuxserver/weixin + tesseract + s6-overlay
│   ├── init-mochi-sandbox      # s6-overlay 一次性初始化与默认 Skill 播种脚本
│   └── s6-mochi-run            # s6-overlay 长驻服务（守护 /usr/local/bin/yuzu-agent）
├── docker-compose.yml          # 自包含单容器编排（18765 控制台 + 18767 微信桌面）
├── persona/                    # 通用 Persona SSOT（persona.yaml / adapters/wechat-auto.md / boundaries.md）
├── examples/                   # 默认 Skill 模板（wechat-auto-reply/SKILL.md）与 GitHub CI 模板
├── assets/expressions/         # 可选自定义角色表情包投放目录
├── scripts/
│   ├── hot_upgrade_rust.ps1    # Windows 零微信重启热升级脚本
│   └── hot_upgrade_rust.sh     # macOS / Linux 零微信重启热升级脚本
├── docs/
│   └── architecture.md         # 五层 Personal Agent OS 架构说明
└── rust-agent/                 # 纯 Rust Cargo Workspace（8 个 Crate）
    ├── Cargo.toml
    ├── static/index.html       # 内嵌 Web 控制台（白名单、模型热切、实时日志、技能试聊）
    └── crates/
        ├── yuzu-core/          # 配置、CaMeL Typestate 信任域、ChannelDriver、ContextCompiler、分级路由
        ├── yuzu-models/        # ArcSwap 无锁热切、SecretString、agy PTY 与原生看图、HTTP 适配器
        ├── yuzu-memory/        # Markdown SSOT（data/brain/）+ SQLite WAL/FTS5 + 实时链路日志
        ├── yuzu-skills/        # SKILL.md 三段渐进式披露加载器
        ├── yuzu-sandbox/       # env_clear + Linux Landlock 隔离命令执行器
        ├── yuzu-channel-wechat/# x11rb 截屏、2x反相OCR、BFS气泡屏蔽、dHash动图去重、侧边栏全景、梗图引擎
        ├── yuzu-control-plane/ # Axum 18765 控制面 HTTP API 与试聊沙箱
        └── yuzu-daemon/        # 主入口（yuzu-agent）：Gateway、每会话 Lane 队列、跨会话调度、心跳巡检
```

---

## 常见问题排查（FAQ）

### Windows + Docker Desktop + Clash TUN 下，微信发文字正常但发图片出现红色感叹号 `!`

- **根因**：Docker Desktop 的 `vpnKitTransparentProxy` 会将容器发往 80 端口的腾讯图片上传请求（`POST /mmtls/...`）转发到 Windows 系统代理（如 `127.0.0.1:7897`），在同时开启 Clash TUN 模式时易触发 `502 Bad Gateway`。
- **解决方法**：
  1. 保持 Clash **TUN 模式开启**，关闭多余的 Windows **系统代理（System Proxy）**开关（或在代理规则中放行直连 `+.tc.qq.com`、`+.qq.com`）。
  2. 如果容器内的 `agy` / Gemini API 需要走代理，只需在 `.env` 或控制台模型卡片中配置 `LLM_PROXY_URL=http://host.docker.internal:7897`——该代理**仅作用于 LLM 请求**，完全不影响容器内微信直连。

### 本地运行单元测试

```bash
cd rust-agent
cargo test --workspace
```

---

## 免责声明

本项目仅供个人学习、本地隔离沙箱自动化与 Personal Agent OS 架构研究使用。接入任何第三方通讯平台时请遵守其服务条款、尊重他人隐私，并保持严格白名单与 AI 身份标识开启。

## 开源协议

本项目基于 [MIT License](LICENSE) 开源。
