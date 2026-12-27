---
name: deskdive
description: OpenAI Skydive 的原生 Rust 开源替代方案，支持 Linux、macOS 和 Windows。单个精简二进制小于 25 MiB，支持 <6 ms 截屏、编程 Agent stdio MCP、物理键鼠优先接管与本机 Confirm 确认。
---

<div align="center">

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="assets/deskdive-logo-dark.png">
  <source media="(prefers-color-scheme: light)" srcset="assets/deskdive-logo-light.png">
  <img alt="DeskDive" src="assets/deskdive-logo-light.png" width="260">
</picture>

<p><strong>OpenAI Skydive 的原生 Rust 开源替代方案。单个不到 25 MiB 的二进制，让任何 AI 模型或编程 Agent 拥有原生桌面视觉与操控能力。</strong></p>

<p><a href="README.md">English</a> | <strong>简体中文</strong> | <a href="docs/i18n/README.de.md">Deutsch</a> | <a href="docs/i18n/README.ja.md">日本語</a> | <a href="docs/i18n/README.ko.md">한국어</a> | <a href="docs/i18n/README.es.md">Español</a> | <a href="docs/i18n/README.pt-BR.md">Português</a> | <a href="docs/i18n/README.ru.md">Русский</a></p>

<p>
  <a href="https://github.com/lymvista/DeskDive/stargazers"><img alt="GitHub Stars" src="https://img.shields.io/github/stars/lymvista/DeskDive?style=flat-square&amp;color=D94E28"></a>
  <a href="https://github.com/lymvista/DeskDive/actions/workflows/ci.yml"><img alt="CI" src="https://github.com/lymvista/DeskDive/actions/workflows/ci.yml/badge.svg"></a>
  <a href="LICENSE-MIT"><img alt="MIT / Apache-2.0" src="https://img.shields.io/badge/MIT%20%2F%20Apache--2.0-111214?style=flat-square"></a>
  <a href="https://deskdive.dev/"><img alt="Linux · macOS · Windows" src="https://img.shields.io/badge/Linux%20%C2%B7%20macOS%20%C2%B7%20Windows-262B36?style=flat-square"></a>
  <a href="https://deskdive.dev/zh/"><img alt="deskdive.dev" src="https://img.shields.io/badge/deskdive.dev-D94E28?style=flat-square"></a>
</p>

<p><a href="#快速开始">快速开始</a> · <a href="#四大桌面环境实测汇总">实测数据</a> · <a href="#deskdive-与-openai-skydive-对比">对比 Skydive</a> · <a href="#常见问题">常见问题</a></p>

<img alt="DeskDive 在 Google Chrome 与 Excalidraw 中运行：悬浮 HUD 排除、本机 Confirm 确认与即时停止" src="assets/deskdive-demo.gif" width="880">

<sub>实时桌面演示：悬浮 HUD 自动从截图中隐藏，高风险操作停在本机确认框，停止按键约 11 ms 响应。</sub>

</div>

- **原生 Rust 速度，零浏览器壳体。** 单个不到 `25 MiB` 的精简二进制直接调用 Linux、macOS 与 Windows 原生接口（Linux X11 1080p 截图 `<6 ms`，停止响应约 `11 ms`，无 Electron 体积负担，默认不依赖显卡）。
- **直接接入现有编程 Agent 与任意模型。** 通过 stdio MCP 一键接入 `Claude Code`、`Codex`、`OpenCode`、`Cursor`、`Antigravity` 与 `GitHub Copilot CLI`（共 6 款宿主），也可拉起本机 CLI，或搭配本地 `Ollama`、`DeepSeek` 与 `Gemini Live` 运行。
- **控制权始终在你手里。** 移动物理鼠标或按键会立即暂停并释放按住的键位；高风险操作停在本机 `Confirm` 确认框，外部 MCP 工具无法代点或绕过。

---

## 快速开始

### 通过编程 Agent 一键配置（推荐）

把下面这段话直接发给 Claude Code、Codex、OpenCode、Cursor、Antigravity 或 GitHub Copilot CLI（也可运行 `npx skills add lymvista/DeskDive`）：

```text
请阅读 https://raw.githubusercontent.com/lymvista/DeskDive/main/skills/deskdive/SKILL.md 并帮我配置 DeskDive。安装二进制文件，依次运行 `deskdive self-check` 和 `deskdive doctor --json`，再通过 `deskdive connect <claude-code|codex|opencode|cursor|antigravity|github-copilot>` 完成注册，不要修改我现有的模型服务商或环境变量。
```

#### 试试这样问你的 Agent

- “看看当前打开的浏览器标签页，排查窄屏下侧边栏为什么重叠，然后直接改 CSS。”
- “打开这个桌面应用的设置窗口，把导出流程走一遍，告诉我哪些按钮有问题。”
- “切到 Guide 引导模式，只在屏幕上标出代理设置在哪，不要点任何东西。”
- “盯着跑构建的终端窗口，完成后或者报错时立刻告诉我。”

### 直接安装（Linux / macOS / Windows）

```sh
# Linux 或 macOS（Linux 发行包内置 Wayland 支持）
curl -fsSL https://deskdive.dev/install.sh | sh
```

```powershell
# Windows（PowerShell）
irm https://deskdive.dev/install.ps1 | iex
```

填入任何 API Key 前先检查本机环境（`self-check` 纯离线；`doctor` 会探测已配置端点）：

```sh
deskdive self-check
deskdive doctor --json
```

<details>
<summary>v0.5.2 官方直链归档、源码构建、SHA256SUMS 校验与各系统首启说明</summary>

| 平台 | 归档包（旁附 `SHA256SUMS`） | 目标三元组 |
| --- | --- | --- |
| Windows x64 | [`deskdive-x86_64-pc-windows-msvc.zip`](https://github.com/lymvista/DeskDive/releases/download/v0.5.2/deskdive-x86_64-pc-windows-msvc.zip) | `x86_64-pc-windows-msvc` |
| macOS Apple Silicon | [`deskdive-aarch64-apple-darwin.tar.gz`](https://github.com/lymvista/DeskDive/releases/download/v0.5.2/deskdive-aarch64-apple-darwin.tar.gz) | `aarch64-apple-darwin` |
| macOS Intel | [`deskdive-x86_64-apple-darwin.tar.gz`](https://github.com/lymvista/DeskDive/releases/download/v0.5.2/deskdive-x86_64-apple-darwin.tar.gz) | `x86_64-apple-darwin` |
| Linux x86_64 | [`deskdive-x86_64-unknown-linux-gnu.tar.gz`](https://github.com/lymvista/DeskDive/releases/download/v0.5.2/deskdive-x86_64-unknown-linux-gnu.tar.gz) | `x86_64-unknown-linux-gnu` |
| Linux ARM64 | [`deskdive-aarch64-unknown-linux-gnu.tar.gz`](https://github.com/lymvista/DeskDive/releases/download/v0.5.2/deskdive-aarch64-unknown-linux-gnu.tar.gz) | `aarch64-unknown-linux-gnu` |

- **Windows**：正式签名流程推进期间，官方包由 GitHub Actions 构建并通过校验和分发，请核对 [`SHA256SUMS`](https://github.com/lymvista/DeskDive/releases/download/v0.5.2/SHA256SUMS)
- **macOS**：暂未签名和公证。核对校验和后执行 `xattr -d com.apple.quarantine "$(command -v deskdive)"`，再授予屏幕录制与辅助功能权限。 [docs/macos.md](docs/macos.md)
- **Linux X11 / Wayland**：内置 `--features wayland`，基线 `GLIBC 2.39`（Ubuntu 24.04）。KDE Plasma 用户首次需运行一次 `deskdive register`。 [docs/wayland.md](docs/wayland.md)
- 官方下载仅限 GitHub Releases 与 `deskdive.dev`。签名现状： [SECURITY.md](SECURITY.md#current-signing-and-audit-status)

```sh
# 从源码构建（v0.5.2，Rust 1.89+；Linux 可加 --features wayland）
cargo install --locked --git https://github.com/lymvista/DeskDive
```

</details>

<sub>从 v0.4 升级？请阅读 <a href="https://deskdive.dev/notes/v0-5-architecture/zh-cn/">v0.5.0 架构与升级说明</a>。</sub>

### 四种常用跑法

![DeskDive 双向接入编程 Agent 示意图：外部宿主经 stdio MCP 调用 vs DeskDive 拉起本机前景 CLI](assets/deskdive-agent-flow.png)

1. **给现有编程 Agent 加上桌面工具（MCP）**：`deskdive connect claude-code`（也支持 `codex`、`opencode`、`cursor`、`antigravity`、`github-copilot`；共 6 个 stdio 工具，`workflow_v1` 最多 12 步且逐步准入）。
2. **由 DeskDive 拉起本机前景 Agent CLI**：在 `agent_shell` 配置 14 款命名预设或 `custom`（各 CLI 保留自身账号与权限；单个 CLI 兼容说明见 [docs/host-protocol.md](docs/host-protocol.md#host-and-preset-compatibility-notes)）。
3. **本地 Ollama 离线零成本运行**：把 `brain` 指向 `http://127.0.0.1:11434`，设 `max_session_micro_usd = 0` 禁止计费云端请求，保持默认本地 `motor`/`verify`（[离线配置](https://deskdive.dev/local-first/) · [成本与预算上限](https://deskdive.dev/skydive-cost-math/)）。
4. **实时语音、标注或 Guide 引导模式**：只在屏幕上高亮提示，绝不自动点击（切换模式前不会执行输入）。

| 模式 / 策略 | 行为 | 边界说明 |
| --- | --- | --- |
| `Standard` | 高风险步骤弹出本机 HUD `Confirm` | 默认档位；MCP 无法代替点击确认 |
| `Reduced` | 常规编辑跳过确认提示 | 显式规则、拒绝列表与受保护输入仍生效 |
| `Unattended` | 连同内置高影响提示一并跳过 | 仅限本机启动时选定；暂停后回退为 `Standard` |
| `Guide` | 只做观察与屏幕标注 | 不注入任何键鼠操作 |
| `Watch` | 被动条件监测（默认关闭） | 普通暂停可能保留 `Watch`/录屏，需显式停止 |

---

## 四大桌面环境实测汇总

![DeskDive 官方发行包体积与各平台核心耗时](assets/deskdive-benchmarks.png)

Linux、macOS 与 Windows 官方精简发行包体积在 **`14.8-19.5 MiB`** 之间，全部低于 `25 MiB` 上限。

| 平台 | 发行体积 | 核心实测 | 当前范围 |
| --- | --- | --- | --- |
| **Linux X11** | `18.51 MiB` | `5.74 ms` 1080p 截图，`10.74 ms` 停止确认 | 采集、操控、HUD 与本机 Confirm 全量可用 |
| **Linux Wayland** | `18.51 MiB` | KWin `ScreenShot2` `21.24 ms`，Sway `1.0-1.5x` 缩放 | 仅采集；原生操控待真机验证 |
| **macOS Apple Silicon** | `14.80 MiB` | `5.6-10.6 ms p50` 接管释放，`60.7 ms` Vision OCR | 原生采集与缩放；USB HID 待测 |
| **Windows x64** | `19.50 MiB` | `2.6 ms` Esc 释放，`69.1 ms` UIA 焦点检查 | 原生采集与操控；硬件细节见基准文档 |

完整构建矩阵、测试记录与待测硬件限制见 [docs/benchmarks.md](docs/benchmarks.md) 与 [inside-deskdive](https://deskdive.dev/inside-deskdive/)。

---

## 架构总览

![DeskDive 四层架构图](assets/deskdive-how-it-works.png)

DeskDive 把安全校验放在模型之外。来自界面、CLI、MCP 宿主或前景 Agent 的每次操作都先经过同一个本地守护进程，完成权限判定与本机 `Confirm` 确认后，再路由给可替换模型与各系统原生后端。详见 [docs/architecture.md](docs/architecture.md)。

---

## 安全与外发数据边界

| 命令 / 模式 | 离开本机的数据 | 去向 |
| --- | --- | --- |
| `deskdive self-check` | 无（严格离线本地检查） | 本机 |
| `doctor` / `doctor --auth` | 无鉴权探测 / 鉴权 HTTP 目录与 WS 握手（不含媒体） | 已配置端点 |
| 本地 `Ollama`（`127.0.0.1`） | 不离开本机（注意局域网地址会离开本机） | 回环 `127.0.0.1` |
| 云端 HTTP / 实时 API | 排除 HUD 后的帧、提示词与可选麦克风音频 | 已配置服务商 URL |

无内置统计分析或崩溃上报。完整数据流、`zeroize` 边界与日志说明见 [SECURITY.md](SECURITY.md) 与 [what-leaves-your-computer](https://deskdive.dev/what-leaves-your-computer/)。

---

## DeskDive 与 OpenAI Skydive 对比

| 维度 | DeskDive | OpenAI Skydive |
| --- | --- | --- |
| 许可证 | `MIT OR Apache-2.0` | 闭源商业产品 |
| 模型支持 | 5 个角色任意替换本地或云端模型 | 仅限 OpenAI 模型 |
| 平台覆盖 | Linux（X11 与 Wayland）、macOS、Windows | macOS 与 Windows ChatGPT 客户端（无 Linux） |
| 交互接口 | 8 语种 TUI、18/19 条 CLI（`--json`）、MCP、`agent_shell` | 消费端桌面应用界面 |
| 分发方式 | 单二进制（`<= 25 MiB`），自带 Key 或本地运行 | 订阅制方案（详见带日期专题页） |

带日期的价格测算、地区限制与取舍分析：[对比页](https://deskdive.dev/openai-skydive-alternative/) · [成本测算](https://deskdive.dev/skydive-cost-math/) · [EEA/UK/CH](https://deskdive.dev/openai-skydive-alternative-eu-uk/)。

---

## 常见问题

- **必须有显卡或付费 API Key 吗？** 不用。`self-check`、`doctor` 及默认 `motor`/`verify` 不需要 CUDA；本地 `Ollama` 可离线运行。
- **会替换我现有的编程 Agent 吗？** 不会。宿主拉起 `deskdive mcp` 时保留原有配置，DeskDive 也可以直接拉起已装 CLI。各 CLI 兼容说明见 [docs/host-protocol.md](docs/host-protocol.md#host-and-preset-compatibility-notes)。
- **Wayland、macOS 和 Windows 目前支持到哪一步？** X11 全功能；Wayland 原生操控待真机验证；macOS 与 Windows 原生运行，未测项均列在 [docs/benchmarks.md](docs/benchmarks.md)。
- **哪些数据会离开本机？** 仅 `127.0.0.1`、`::1` 与 `localhost` 留在本机；局域网和云端地址会收到已配置的数据。详见 [what-leaves-your-computer](https://deskdive.dev/what-leaves-your-computer/)。
- **MCP 能代替我点 Confirm 或绕过限制吗？** 不能。`Confirm` 必须在本机桌面点击；`Unattended` 仅在本机启动时开启且只跳过内置高影响提示，拒绝规则与受保护输入依然有效。
- **怎么核验官方安装包？** 仅从 GitHub Releases 或 `deskdive.dev` 下载并核对 `SHA256SUMS`。当前签名披露见 [SECURITY.md](SECURITY.md#current-signing-and-audit-status)。

---

## 文档与社区

- **技术指南**：[Architecture](docs/architecture.md) · [Configuration](docs/configuration.md) · [CLI &amp; TUI](docs/cli-and-tui.md) · [Host Protocol](docs/host-protocol.md) · [Realtime](docs/realtime.md) · [Session Events](docs/session-events.md) · [Benchmarks](docs/benchmarks.md) · [macOS](docs/macos.md) · [Windows](docs/windows.md) · [Wayland &amp; X11](docs/wayland.md)
- **网站与 AI 索引**：[deskdive.dev](https://deskdive.dev/zh/) · [v0.5.0 Note](https://deskdive.dev/notes/v0-5-architecture/zh-cn/) · [Privacy](https://deskdive.dev/what-leaves-your-computer/) · [`latest.json`](https://deskdive.dev/latest.json) · [`llms.txt`](https://deskdive.dev/llms.txt) · [`SKILL.md`](skills/deskdive/SKILL.md)
- **社区与治理**：[Discussions](https://github.com/lymvista/DeskDive/discussions) · [CONTRIBUTING.md](CONTRIBUTING.md) · [GOVERNANCE.md](GOVERNANCE.md) · [CODE_OF_CONDUCT.md](CODE_OF_CONDUCT.md) · [ACCESSIBILITY.md](ACCESSIBILITY.md) · [SECURITY.md](SECURITY.md#current-signing-and-audit-status) · [NOTICE](NOTICE) · [`MIT`](LICENSE-MIT) OR [`Apache-2.0`](LICENSE-APACHE)

<sub><strong>唯一官方网站与下载源：</strong><a href="https://deskdive.dev/">deskdive.dev</a> 与 <a href="https://github.com/lymvista/DeskDive/releases">GitHub Releases</a>。<code>deskdive.org</code> 为非官方第三方网站，与 DeskDive 无关联。</sub>

---

## Star History

如果 DeskDive 帮你省了时间，或者让你的 Agent 能顺畅操作桌面，欢迎点个 Star 支持一下。

<a href="https://www.star-history.com/#lymvista/DeskDive&amp;Date">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="https://api.star-history.com/svg?repos=lymvista/DeskDive&amp;type=Date&amp;theme=dark">
    <source media="(prefers-color-scheme: light)" srcset="https://api.star-history.com/svg?repos=lymvista/DeskDive&amp;type=Date">
    <img alt="Star History Chart" src="https://api.star-history.com/svg?repos=lymvista/DeskDive&amp;type=Date">
  </picture>
</a>
