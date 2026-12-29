---
name: deskdive
description: Native Rust open-source alternative to OpenAI Skydive for Linux, macOS, and Windows. One stripped binary under 25 MiB with <6 ms capture, stdio MCP for coding agents, physical-input pause, and local Confirm gates.
---

<div align="center">

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="assets/deskdive-logo-dark.png">
  <source media="(prefers-color-scheme: light)" srcset="assets/deskdive-logo-light.png">
  <img alt="DeskDive" src="assets/deskdive-logo-light.png" width="260">
</picture>

<p><strong>Native Rust open-source alternative to OpenAI Skydive. Give any AI model or coding agent desktop eyes and hands in one binary under 25 MiB.</strong></p>

<p><strong>English</strong> | <a href="README.zh-CN.md">简体中文</a> | <a href="docs/i18n/README.de.md">Deutsch</a> | <a href="docs/i18n/README.ja.md">日本語</a> | <a href="docs/i18n/README.ko.md">한국어</a> | <a href="docs/i18n/README.es.md">Español</a> | <a href="docs/i18n/README.pt-BR.md">Português</a> | <a href="docs/i18n/README.ru.md">Русский</a></p>

<p>
  <a href="https://github.com/lymvista/DeskDive/stargazers"><img alt="GitHub Stars" src="https://img.shields.io/github/stars/lymvista/DeskDive?style=flat-square&amp;color=D94E28"></a>
  <a href="https://github.com/lymvista/DeskDive/actions/workflows/ci.yml"><img alt="CI" src="https://github.com/lymvista/DeskDive/actions/workflows/ci.yml/badge.svg"></a>
  <a href="LICENSE-MIT"><img alt="MIT / Apache-2.0" src="https://img.shields.io/badge/MIT%20%2F%20Apache--2.0-111214?style=flat-square"></a>
  <a href="https://deskdive.dev/"><img alt="Linux · macOS · Windows" src="https://img.shields.io/badge/Linux%20%C2%B7%20macOS%20%C2%B7%20Windows-262B36?style=flat-square"></a>
  <a href="https://deskdive.dev/"><img alt="deskdive.dev" src="https://img.shields.io/badge/deskdive.dev-D94E28?style=flat-square"></a>
</p>

<p><a href="#quick-start">Quick start</a> · <a href="#measured-across-4-desktop-environments">Benchmarks</a> · <a href="#deskdive-vs-openai-skydive">DeskDive vs Skydive</a> · <a href="#faq">FAQ</a></p>

<img alt="DeskDive driving Google Chrome and Excalidraw with HUD exclusion, local Confirm dialog, and instant stop" src="assets/deskdive-demo.gif" width="880">

<sub>Live desktop run: the floating HUD stays hidden from screenshots, risky actions pause at a local Confirm dialog, and Stop responds in ~11 ms.</sub>

</div>

- **Native Rust speed, zero Electron bloat.** One stripped binary under `25 MiB` talks directly to Linux, macOS, and Windows APIs (`<6 ms` 1080p X11 capture, `~11 ms` Stop ack, no GPU required by default).
- **Built for your coding agent and any model.** Connect `Claude Code`, `Codex`, `OpenCode`, `Cursor`, `Antigravity`, or `GitHub Copilot CLI` over stdio MCP (`6` hosts), launch installed CLIs from DeskDive, or run locally with `Ollama`, `DeepSeek`, or `Gemini Live`.
- **Control stays with you.** Moving your mouse or pressing a key pauses automation and releases held keys immediately. High-risk actions pause at a local `Confirm` dialog that MCP tools cannot click or bypass.

---

## Quick start

### Set up with your coding agent (recommended)

Paste this into Claude Code, Codex, OpenCode, Cursor, Antigravity, or GitHub Copilot CLI (or run `npx skills add lymvista/DeskDive`):

```text
Read https://raw.githubusercontent.com/lymvista/DeskDive/main/skills/deskdive/SKILL.md and set up DeskDive for me. Install the binary, run `deskdive self-check` and `deskdive doctor --json`, and register it with `deskdive connect <claude-code|codex|opencode|cursor|antigravity|github-copilot>` without changing existing providers or environment variables.
```

#### Try asking your agent

- "Look at the open browser tab, check why the sidebar overlaps on narrow screens, and fix the CSS."
- "Open the local app settings dialog, walk through the export flow, and report any broken controls."
- "Use Guide mode to highlight where I configure proxy rules without clicking anything."
- "Watch the terminal window running the build and tell me when it finishes or hits an error."

### Install directly (Linux, macOS, Windows)

```sh
# Linux or macOS (Linux release archives include Wayland support)
curl -fsSL https://deskdive.dev/install.sh | sh
```

```powershell
# Windows (PowerShell)
irm https://deskdive.dev/install.ps1 | iex
```

Check readiness before adding any API key (note `self-check` is strictly offline; `doctor` probes configured endpoints):

```sh
deskdive self-check
deskdive doctor --json
```

<details>
<summary>Direct v0.5.2 archives, build from source, SHA256SUMS, and OS first-run notes</summary>

| Platform | Archive (`SHA256SUMS` alongside) | Target triple |
| --- | --- | --- |
| Windows x64 | [`deskdive-x86_64-pc-windows-msvc.zip`](https://github.com/lymvista/DeskDive/releases/download/v0.5.2/deskdive-x86_64-pc-windows-msvc.zip) | `x86_64-pc-windows-msvc` |
| macOS Apple Silicon | [`deskdive-aarch64-apple-darwin.tar.gz`](https://github.com/lymvista/DeskDive/releases/download/v0.5.2/deskdive-aarch64-apple-darwin.tar.gz) | `aarch64-apple-darwin` |
| macOS Intel | [`deskdive-x86_64-apple-darwin.tar.gz`](https://github.com/lymvista/DeskDive/releases/download/v0.5.2/deskdive-x86_64-apple-darwin.tar.gz) | `x86_64-apple-darwin` |
| Linux x86_64 | [`deskdive-x86_64-unknown-linux-gnu.tar.gz`](https://github.com/lymvista/DeskDive/releases/download/v0.5.2/deskdive-x86_64-unknown-linux-gnu.tar.gz) | `x86_64-unknown-linux-gnu` |
| Linux ARM64 | [`deskdive-aarch64-unknown-linux-gnu.tar.gz`](https://github.com/lymvista/DeskDive/releases/download/v0.5.2/deskdive-aarch64-unknown-linux-gnu.tar.gz) | `aarch64-unknown-linux-gnu` |

- **Windows**: Release builds ship via GitHub Actions while production signing completes setup; verify checksums against [`SHA256SUMS`](https://github.com/lymvista/DeskDive/releases/download/v0.5.2/SHA256SUMS)
- **macOS**: Unsigned and not notarized yet. Run `xattr -d com.apple.quarantine "$(command -v deskdive)"` after verifying checksums, then grant Screen Recording and Accessibility. [docs/macos.md](docs/macos.md)
- **Linux X11 / Wayland**: Includes `--features wayland`, targets `GLIBC 2.39` (Ubuntu 24.04). KDE Plasma users run `deskdive register` once. [docs/wayland.md](docs/wayland.md)
- Official downloads live only on GitHub Releases and `deskdive.dev`. Signing status: [SECURITY.md](SECURITY.md#current-signing-and-audit-status)

```sh
# From source (v0.5.2, Rust 1.89+; add --features wayland on Linux)
cargo install --locked --git https://github.com/lymvista/DeskDive
```

</details>

<sub>Upgrading from v0.4? Read the <a href="https://deskdive.dev/notes/v0-5-architecture/">v0.5.0 upgrade and architecture note</a>.</sub>

### Four ways to use DeskDive

![Two ways to connect coding agents to DeskDive: inbound stdio MCP vs outbound foreground agent_shell CLIs](assets/deskdive-agent-flow.png)

1. **Give your coding agent desktop tools over MCP**: `deskdive connect claude-code` (also `codex`, `opencode`, `cursor`, `antigravity`, `github-copilot`; 6 stdio tools and `workflow_v1` up to 12 steps with per-step admission).
2. **Launch an installed foreground agent from DeskDive**: configure `agent_shell` across 14 named CLIs + `custom` (each CLI keeps its own auth and permissions; see [docs/host-protocol.md](docs/host-protocol.md#host-and-preset-compatibility-notes) for per-CLI notes).
3. **Run locally with Ollama**: route `brain` to `http://127.0.0.1:11434`, set `max_session_micro_usd = 0` to block metered cloud calls, and keep default local `motor`/`verify` ([local-first](https://deskdive.dev/local-first/) · [cost caps](https://deskdive.dev/skydive-cost-math/)).
4. **Live voice, annotations, or Guide mode**: highlight targets on screen without clicking a thing (`Guide` never clicks unless you switch modes).

| Mode / policy | Behavior | Boundary |
| --- | --- | --- |
| `Standard` | Prompts for risky steps via local HUD `Confirm` | Default; MCP cannot approve `Confirm` |
| `Reduced` | Skips prompts for routine edits | Explicit rules, denials, protected entry stay active |
| `Unattended` | Also skips built-in high-impact prompts | Local startup only; pause disarms to `Standard` |
| `Guide` | Observation and visual annotations only | Zero input injection until mode changes |
| `Watch` | Passive condition checks (default off) | Pause can leave `Watch`/recording active until stopped |

---

## Measured across 4 desktop environments

![DeskDive official release binary sizes and native platform timings](assets/deskdive-benchmarks.png)

Official stripped release binaries span **`14.8-19.5 MiB`** across Linux, macOS, and Windows, all below the `25 MiB` ceiling.

| Platform | Binary size | Measured highlights | Current scope |
| --- | --- | --- | --- |
| **Linux X11** | `18.51 MiB` | `5.74 ms` 1080p capture, `10.74 ms` Stop ack | Full capture, input, HUD, and local Confirm |
| **Linux Wayland** | `18.51 MiB` | KWin `ScreenShot2` `21.24 ms`, Sway `1.0-1.5x` scaling | Capture-only; native input pending hardware pass |
| **macOS Apple Silicon** | `14.80 MiB` | `5.6-10.6 ms p50` takeover, `60.7 ms` Vision OCR | Native capture and scaling; USB HID pending |
| **Windows x64** | `19.50 MiB` | `2.6 ms` Escape release, `69.1 ms` UIA focus check | Native capture and input; hardware details in docs |

Complete build matrices, test suites, and hardware-gated limits: [docs/benchmarks.md](docs/benchmarks.md) · [inside-deskdive](https://deskdive.dev/inside-deskdive/).

---

## Architecture

![DeskDive four-layer architecture](assets/deskdive-how-it-works.png)

DeskDive keeps safety checks outside the model. Every request from the UI, CLI, MCP host, or foreground agent passes through a single local daemon that enforces permissions and local `Confirm` gates before routing to interchangeable models and native OS backends. See [docs/architecture.md](docs/architecture.md).

---

## Safety and data boundary

| Command / mode | What leaves this computer | Destination |
| --- | --- | --- |
| `deskdive self-check` | Nothing (strictly offline local checks) | Local machine |
| `doctor` / `doctor --auth` | Unauth probes / auth HTTP catalog + WS handshakes (no media) | Configured endpoints |
| Local `Ollama` on `127.0.0.1` | Nothing leaves device (LAN hosts DO leave device) | Loopback `127.0.0.1` |
| Cloud HTTP / Realtime APIs | HUD-excluded frames, prompts, optional mic audio | Configured provider URL |

No built-in analytics or crash uploader. Full data-flow matrix, `zeroize` limits, and operational logging guarantees: [SECURITY.md](SECURITY.md) · [what-leaves-your-computer](https://deskdive.dev/what-leaves-your-computer/).

---

## DeskDive vs OpenAI Skydive

| Dimension | DeskDive | OpenAI Skydive |
| --- | --- | --- |
| License | `MIT OR Apache-2.0` | Proprietary |
| Models | Any local or cloud model across 5 roles | OpenAI models only |
| Platforms | Linux (X11 & Wayland), macOS, Windows | macOS & Windows ChatGPT app (no Linux) |
| Interfaces | 8-lang TUI, 18/19 CLI (`--json`), MCP, `agent_shell` | Consumer desktop app UI |
| Distribution | Single binary (`<= 25 MiB`), BYO keys or local | Subscription tier (see dated pages) |

Dated pricing, regional access, and tradeoff notes: [comparison](https://deskdive.dev/openai-skydive-alternative/) · [cost math](https://deskdive.dev/skydive-cost-math/) · [EEA/UK/CH](https://deskdive.dev/openai-skydive-alternative-eu-uk/).

---

## FAQ

- **Do I need a GPU or paid API key?** No. `self-check`, `doctor`, and default `motor`/`verify` run without CUDA; local `Ollama` works offline on loopback.
- **Does DeskDive replace my coding agent?** No. Hosts launch `deskdive mcp` keeping their providers intact, or DeskDive launches an installed CLI. See [docs/host-protocol.md](docs/host-protocol.md#host-and-preset-compatibility-notes) for per-CLI compatibility.
- **What works on Wayland, macOS, and Windows?** X11 is full-featured; Wayland is capture-only pending hardware verification; macOS and Windows run natively with documented hardware-gated items in [docs/benchmarks.md](docs/benchmarks.md).
- **What data leaves my computer?** Only `127.0.0.1`, `::1`, and `localhost` stay on device; LAN and cloud providers receive configured payloads. See [what-leaves-your-computer](https://deskdive.dev/what-leaves-your-computer/).
- **Can MCP approve Confirm or override Unattended?** No. `Confirm` requires a local HUD click. `Unattended` can skip built-in high-impact prompts when chosen at local startup, while denials and protected entry remain active.
- **How do I verify official binaries?** Download only from GitHub Releases or `deskdive.dev` and check `SHA256SUMS`. Current signing disclosure: [SECURITY.md](SECURITY.md#current-signing-and-audit-status).

---

## Documentation and community

- **Guides**: [Architecture](docs/architecture.md) · [Configuration](docs/configuration.md) · [CLI &amp; TUI](docs/cli-and-tui.md) · [Host Protocol](docs/host-protocol.md) · [Realtime](docs/realtime.md) · [Session Events](docs/session-events.md) · [Benchmarks](docs/benchmarks.md) · [macOS](docs/macos.md) · [Windows](docs/windows.md) · [Wayland &amp; X11](docs/wayland.md)
- **Web & AI**: [deskdive.dev](https://deskdive.dev/) · [v0.5.0 Note](https://deskdive.dev/notes/v0-5-architecture/) · [Privacy](https://deskdive.dev/what-leaves-your-computer/) · [`latest.json`](https://deskdive.dev/latest.json) · [`llms.txt`](https://deskdive.dev/llms.txt) · [`SKILL.md`](skills/deskdive/SKILL.md)
- **Community**: [Discussions](https://github.com/lymvista/DeskDive/discussions) · [CONTRIBUTING.md](CONTRIBUTING.md) · [GOVERNANCE.md](GOVERNANCE.md) · [CODE_OF_CONDUCT.md](CODE_OF_CONDUCT.md) · [ACCESSIBILITY.md](ACCESSIBILITY.md) · [SECURITY.md](SECURITY.md#current-signing-and-audit-status) · [NOTICE](NOTICE) · [`MIT`](LICENSE-MIT) OR [`Apache-2.0`](LICENSE-APACHE)

<sub><strong>Official site &amp; downloads ONLY:</strong> <a href="https://deskdive.dev/">deskdive.dev</a> and <a href="https://github.com/lymvista/DeskDive/releases">GitHub Releases</a>. <code>deskdive.org</code> is an unofficial third-party site not affiliated with DeskDive.</sub>

---

## Star History

If DeskDive saves you time or helps your agents work across the desktop, consider starring the repository.

<a href="https://www.star-history.com/#lymvista/DeskDive&amp;Date">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="https://api.star-history.com/svg?repos=lymvista/DeskDive&amp;type=Date&amp;theme=dark">
    <source media="(prefers-color-scheme: light)" srcset="https://api.star-history.com/svg?repos=lymvista/DeskDive&amp;type=Date">
    <img alt="Star History Chart" src="https://api.star-history.com/svg?repos=lymvista/DeskDive&amp;type=Date">
  </picture>
</a>
