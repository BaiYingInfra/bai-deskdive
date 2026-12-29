---
name: deskdive
description: Native Rust-Open-Source-Alternative zu OpenAI Skydive für Linux, macOS und Windows. Ein Binary unter 25 MiB mit <6 ms Aufnahme, stdio-MCP für Coding-Agents, Pause bei Eingabe und lokalem Confirm.
---

<div align="center">

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="../../assets/deskdive-logo-dark.png">
  <source media="(prefers-color-scheme: light)" srcset="../../assets/deskdive-logo-light.png">
  <img alt="DeskDive" src="../../assets/deskdive-logo-light.png" width="260">
</picture>

<p><strong>Native Rust-Open-Source-Alternative zu OpenAI Skydive. Ein einzelnes Binary unter 25 MiB gibt jedem KI-Modell oder Coding-Agent native Desktop-Steuerung.</strong></p>

<p><a href="../../README.md">English</a> | <a href="../../README.zh-CN.md">简体中文</a> | <strong>Deutsch</strong> | <a href="../../docs/i18n/README.ja.md">日本語</a> | <a href="../../docs/i18n/README.ko.md">한국어</a> | <a href="../../docs/i18n/README.es.md">Español</a> | <a href="../../docs/i18n/README.pt-BR.md">Português</a> | <a href="../../docs/i18n/README.ru.md">Русский</a></p>

<p>
  <a href="https://github.com/lymvista/DeskDive/stargazers"><img alt="GitHub Stars" src="https://img.shields.io/github/stars/lymvista/DeskDive?style=flat-square&amp;color=D94E28"></a>
  <a href="https://github.com/lymvista/DeskDive/actions/workflows/ci.yml"><img alt="CI" src="https://github.com/lymvista/DeskDive/actions/workflows/ci.yml/badge.svg"></a>
  <a href="../../LICENSE-MIT"><img alt="MIT / Apache-2.0" src="https://img.shields.io/badge/MIT%20%2F%20Apache--2.0-111214?style=flat-square"></a>
  <a href="https://deskdive.dev/"><img alt="Linux · macOS · Windows" src="https://img.shields.io/badge/Linux%20%C2%B7%20macOS%20%C2%B7%20Windows-262B36?style=flat-square"></a>
  <a href="https://deskdive.dev/de/"><img alt="deskdive.dev" src="https://img.shields.io/badge/deskdive.dev-D94E28?style=flat-square"></a>
</p>

<p><a href="#schnellstart">Schnellstart</a> · <a href="#über-4-desktop-umgebungen-verifiziert">Messwerte</a> · <a href="#deskdive-vs-openai-skydive">DeskDive vs Skydive</a> · <a href="#faq">FAQ</a></p>

<img alt="DeskDive steuert Google Chrome und Excalidraw mit HUD-Ausschluss, lokalem Confirm-Dialog und Sofortstopp" src="../../assets/deskdive-demo.gif" width="880">

<sub>Live-Lauf: Das schwebende HUD bleibt in Screenshots unsichtbar, riskante Aktionen stoppen bei einem lokalen Confirm-Dialog, Stop reagiert in ~11 ms.</sub>

</div>

- **Natives Rust-Tempo ohne Electron-Ballast.** Ein gestripptes Binary unter `25 MiB` spricht direkt mit Linux, macOS und Windows (`<6 ms` 1080p X11-Aufnahme, `~11 ms` Stop-Antwort, ohne GPU-Pflicht).
- **Für deinen Coding-Agent und jedes Modell.** Verbinde `Claude Code`, `Codex`, `OpenCode`, `Cursor`, `Antigravity` oder `GitHub Copilot CLI` per stdio-MCP (`6` Hosts), starte lokale CLIs oder arbeite mit `Ollama`, `DeepSeek` und `Gemini Live`.
- **Du behältst die Kontrolle.** Maus- oder Tastatureingaben pausieren Läufe sofort und lösen gehaltene Tasten. Riskante Schritte warten auf einen lokalen `Confirm`-Klick außerhalb von MCP.

---

## Schnellstart

### Mit deinem Coding-Agent einrichten (empfohlen)

Füge diesen Prompt in Claude Code, Codex, OpenCode, Cursor, Antigravity oder GitHub Copilot CLI ein (oder `npx skills add lymvista/DeskDive`):

```text
Read https://raw.githubusercontent.com/lymvista/DeskDive/main/skills/deskdive/SKILL.md and set up DeskDive for me. Install the binary, run `deskdive self-check` and `deskdive doctor --json`, and register it with `deskdive connect <claude-code|codex|opencode|cursor|antigravity|github-copilot>` without changing existing providers or environment variables.
```

#### Beispielaufgaben für deinen Agent

- "Prüfe den offenen Browser-Tab, finde heraus, warum sich die Seitenleiste auf schmalen Bildschirmen überlappt, und korrigiere das CSS."
- "Öffne die App-Einstellungen, gehe den Export-Ablauf durch und melde defekte Bedienelemente."
- "Markiere im Guide-Modus die Proxy-Einstellungen auf dem Bildschirm, ohne etwas anzuklicken."
- "Beobachte das Build-Terminal und sage mir Bescheid, sobald es fertig ist oder ein Fehler auftritt."

### Direkt installieren (Linux, macOS, Windows)

```sh
# Linux oder macOS (Linux-Release-Archive enthalten Wayland-Support)
curl -fsSL https://deskdive.dev/install.sh | sh
```

```powershell
# Windows (PowerShell)
irm https://deskdive.dev/install.ps1 | iex
```

Vor dem Hinterlegen von API-Keys prüfen (`self-check` läuft strikt offline; `doctor` fragt konfigurierte Endpunkte ab):

```sh
deskdive self-check
deskdive doctor --json
```

<details>
<summary>Direkte v0.5.2-Archive, Quellcode-Build, SHA256SUMS und Systemhinweise</summary>

| Plattform | Archiv (`SHA256SUMS` daneben) | Target-Triple |
| --- | --- | --- |
| Windows x64 | [`deskdive-x86_64-pc-windows-msvc.zip`](https://github.com/lymvista/DeskDive/releases/download/v0.5.2/deskdive-x86_64-pc-windows-msvc.zip) | `x86_64-pc-windows-msvc` |
| macOS Apple Silicon | [`deskdive-aarch64-apple-darwin.tar.gz`](https://github.com/lymvista/DeskDive/releases/download/v0.5.2/deskdive-aarch64-apple-darwin.tar.gz) | `aarch64-apple-darwin` |
| macOS Intel | [`deskdive-x86_64-apple-darwin.tar.gz`](https://github.com/lymvista/DeskDive/releases/download/v0.5.2/deskdive-x86_64-apple-darwin.tar.gz) | `x86_64-apple-darwin` |
| Linux x86_64 | [`deskdive-x86_64-unknown-linux-gnu.tar.gz`](https://github.com/lymvista/DeskDive/releases/download/v0.5.2/deskdive-x86_64-unknown-linux-gnu.tar.gz) | `x86_64-unknown-linux-gnu` |
| Linux ARM64 | [`deskdive-aarch64-unknown-linux-gnu.tar.gz`](https://github.com/lymvista/DeskDive/releases/download/v0.5.2/deskdive-aarch64-unknown-linux-gnu.tar.gz) | `aarch64-unknown-linux-gnu` |

- **Windows**: Release-Builds stammen aus GitHub Actions, während die Produktionssignierung eingerichtet wird. Prüfsummen vergleichen mit [`SHA256SUMS`](https://github.com/lymvista/DeskDive/releases/download/v0.5.2/SHA256SUMS)
- **macOS**: Noch nicht signiert oder notarisiert. Nach der Prüfsummenkontrolle `xattr -d com.apple.quarantine "$(command -v deskdive)"` ausführen und Bildschirmaufnahme sowie Bedienungshilfen freigeben. [docs/macos.md](../../docs/macos.md)
- **Linux X11 / Wayland**: Enthält `--features wayland`, Basis `GLIBC 2.39` (Ubuntu 24.04). KDE Plasma benötigt einmalig `deskdive register`. [docs/wayland.md](../../docs/wayland.md)
- Offizielle Downloads gibt es nur auf GitHub Releases und `deskdive.dev`. Signaturstatus: [SECURITY.md](../../SECURITY.md#current-signing-and-audit-status)

```sh
# Aus dem Quellcode (v0.5.2, Rust 1.89+; unter Linux --features wayland)
cargo install --locked --git https://github.com/lymvista/DeskDive
```

</details>

<sub>Upgrade von v0.4? Siehe <a href="https://deskdive.dev/notes/v0-5-architecture/de/">v0.5.0 Architektur- und Upgrade-Hinweis</a>.</sub>

### Vier Nutzungswege

![Zwei Wege zur Verbindung von Coding-Agents mit DeskDive: eingehendes stdio-MCP und ausgehende Foreground-CLIs](../../assets/deskdive-agent-flow.png)

1. **Desktop-Tools per MCP für deinen Coding-Agent**: `deskdive connect claude-code` (auch `codex`, `opencode`, `cursor`, `antigravity`, `github-copilot`; 6 stdio-Tools, `workflow_v1` mit bis zu 12 Schritten).
2. **Installierten Foreground-Agent starten**: `agent_shell` bietet 14 benannte CLIs plus `custom` (eigene Auth bleibt erhalten; Details je CLI unter [docs/host-protocol.md](../../docs/host-protocol.md#host-and-preset-compatibility-notes)).
3. **Lokal mit Ollama arbeiten**: `brain` auf `http://127.0.0.1:11434` legen, mit `max_session_micro_usd = 0` kostenpflichtige Cloud-Aufrufe sperren und lokale Defaults nutzen ([Local-First](https://deskdive.dev/local-first/) · [Kostenlimits](https://deskdive.dev/skydive-cost-math/)).
4. **Live-Sprache, Annotationen oder Guide-Modus**: Ziele nur markieren, ohne einen Klick auszulösen (Guide injiziert keine Eingaben).

| Modus / Policy | Verhalten | Grenze |
| --- | --- | --- |
| `Standard` | Fragt bei riskanten Schritten über lokales HUD `Confirm` | Standardwert; MCP kann nicht bestätigen |
| `Reduced` | Überspringt Rückfragen für normale Bearbeitungen | Regeln, Sperren und geschützte Eingaben bleiben aktiv |
| `Unattended` | Überspringt auch eingebaute Hochrisiko-Dialoge | Nur lokaler Start; Pause setzt auf `Standard` zurück |
| `Guide` | Nur Beobachtung und Markierungen | Keine Eingabeinjektion bis zum Moduswechsel |
| `Watch` | Passive Bedingungsprüfung (standardmäßig aus) | Normale Pause stoppt `Watch`/Aufnahme nicht zwingend |

---

## Über 4 Desktop-Umgebungen verifiziert

![Offizielle DeskDive-Binary-Größen und Plattformzeiten](../../assets/deskdive-benchmarks.png)

Die offiziellen gestrippten Release-Binaries liegen bei **`14.8-19.5 MiB`** unter dem Limit von `25 MiB`.

| Plattform | Binary-Größe | Messwerte | Aktueller Umfang |
| --- | --- | --- | --- |
| **Linux X11** | `18.51 MiB` | `5.74 ms` 1080p-Capture, `10.74 ms` Stop-Ack | Capture, Eingabe, HUD und lokales Confirm |
| **Linux Wayland** | `18.51 MiB` | KWin `ScreenShot2` `21.24 ms`, Sway `1.0-1.5x`-Skalierung | Nur Capture; native Eingabe wartet auf Hardware-Test |
| **macOS Apple Silicon** | `14.80 MiB` | `5.6-10.6 ms p50` Übernahme, `60.7 ms` Vision-OCR | Nativer Capture; USB-HID offen |
| **Windows x64** | `19.50 MiB` | `2.6 ms` Escape-Freigabe, `69.1 ms` UIA-Fokusprüfung | Natives Capture & Eingabe; Details in den Docs |

Vollständige Build-Matrizen, Tests und Hardware-Grenzen: [docs/benchmarks.md](../../docs/benchmarks.md) · [inside-deskdive](https://deskdive.dev/inside-deskdive/).

---

## Architektur

![Vier-Schichten-Architektur von DeskDive](../../assets/deskdive-how-it-works.png)

DeskDive hält Sicherheitsprüfungen außerhalb des Modells. Jede Anfrage aus UI, CLI, MCP-Host oder Foreground-Agent läuft über einen einzelnen lokalen Daemon, der Rechte und lokale `Confirm`-Abfragen prüft, bevor er an austauschbare Modelle und native OS-Backends weiterleitet. Siehe [docs/architecture.md](../../docs/architecture.md).

---

## Sicherheit und Datenabfluss

| Befehl / Modus | Verlässt den Rechner | Ziel |
| --- | --- | --- |
| `deskdive self-check` | Nichts (strikt lokale Offline-Prüfung) | Lokal |
| `doctor` / `doctor --auth` | Probes / authentifizierte HTTP-Katalog- & WS-Prüfung (ohne Medien) | Konfigurierte Ziele |
| Lokales `Ollama` (`127.0.0.1`) | Nichts verlässt das Gerät (LAN-Hosts verlassen das Gerät) | Loopback `127.0.0.1` |
| Cloud HTTP / Realtime APIs | HUD-bereinigte Frames, Prompts, optionales Mikrofon-Audio | Konfigurierte URL |

Keine eingebaute Telemetrie oder Absturzübertragung. Details zu `zeroize` und Logging: [SECURITY.md](../../SECURITY.md) · [what-leaves-your-computer](https://deskdive.dev/what-leaves-your-computer/).

---

## DeskDive vs OpenAI Skydive

| Dimension | DeskDive | OpenAI Skydive |
| --- | --- | --- |
| Lizenz | `MIT OR Apache-2.0` | Proprietär |
| Modelle | Beliebige lokale oder Cloud-Modelle in 5 Rollen | Nur OpenAI-Modelle |
| Plattformen | Linux (X11 & Wayland), macOS, Windows | macOS & Windows ChatGPT-App (kein Linux) |
| Schnittstellen | TUI (8 Sprachen), 18/19 CLI (`--json`), MCP, `agent_shell` | Consumer-Desktop-UI |
| Verteilung | Einzelbinary (`<= 25 MiB`), eigene Keys oder lokal | Abo-Tarif (siehe datierte Seiten) |

Datierte Preise und regionale Hinweise: [Vergleich](https://deskdive.dev/openai-skydive-alternative/) · [Kosten](https://deskdive.dev/skydive-cost-math/) · [EEA/UK/CH](https://deskdive.dev/openai-skydive-alternative-eu-uk/).

---

## FAQ

- **Brauche ich eine GPU oder einen API-Key?** Nein. `self-check`, `doctor` und Standard-`motor`/`verify` laufen ohne CUDA; `Ollama` funktioniert lokal.
- **Ersetzt DeskDive meinen Coding-Agent?** Nein. Hosts starten `deskdive mcp` ohne Einstellungsänderung, oder DeskDive startet installierte CLIs. Kompatibilität je CLI: [docs/host-protocol.md](../../docs/host-protocol.md#host-and-preset-compatibility-notes).
- **Was läuft auf Wayland, macOS und Windows?** X11 vollständig; Wayland aktuell nur Capture; macOS und Windows nativ mit dokumentierten Lücken in [docs/benchmarks.md](../../docs/benchmarks.md).
- **Welche Daten verlassen meinen Rechner?** Nur `127.0.0.1`, `::1` und `localhost` bleiben lokal; LAN und Cloud empfangen konfigurierte Daten. Siehe [what-leaves-your-computer](https://deskdive.dev/what-leaves-your-computer/).
- **Kann MCP Confirm bestätigen?** Nein. `Confirm` braucht einen lokalen HUD-Klick. `Unattended` gilt nur ab lokalem Start und lässt Sperren sowie geschützte Felder aktiv.
- **Wie prüfe ich offizielle Downloads?** Nur über GitHub Releases oder `deskdive.dev` laden und `SHA256SUMS` prüfen: [SECURITY.md](../../SECURITY.md#current-signing-and-audit-status).

---

## Dokumentation und Community

- **Handbücher**: [Architecture](../../docs/architecture.md) · [Configuration](../../docs/configuration.md) · [CLI &amp; TUI](../../docs/cli-and-tui.md) · [Host Protocol](../../docs/host-protocol.md) · [Realtime](../../docs/realtime.md) · [Session Events](../../docs/session-events.md) · [Benchmarks](../../docs/benchmarks.md) · [macOS](../../docs/macos.md) · [Windows](../../docs/windows.md) · [Wayland &amp; X11](../../docs/wayland.md)
- **Web & KI**: [deskdive.dev](https://deskdive.dev/de/) · [v0.5.0 Note](https://deskdive.dev/notes/v0-5-architecture/de/) · [Privacy](https://deskdive.dev/what-leaves-your-computer/) · [`latest.json`](https://deskdive.dev/latest.json) · [`llms.txt`](https://deskdive.dev/llms.txt) · [`SKILL.md`](../../skills/deskdive/SKILL.md)
- **Community**: [Discussions](https://github.com/lymvista/DeskDive/discussions) · [CONTRIBUTING.md](../../CONTRIBUTING.md) · [GOVERNANCE.md](../../GOVERNANCE.md) · [CODE_OF_CONDUCT.md](../../CODE_OF_CONDUCT.md) · [ACCESSIBILITY.md](../../ACCESSIBILITY.md) · [SECURITY.md](../../SECURITY.md#current-signing-and-audit-status) · [NOTICE](../../NOTICE) · [`MIT`](../../LICENSE-MIT) OR [`Apache-2.0`](../../LICENSE-APACHE)

<sub><strong>Offizielle Website &amp; Downloads:</strong> <a href="https://deskdive.dev/">deskdive.dev</a> und <a href="https://github.com/lymvista/DeskDive/releases">GitHub Releases</a>.</sub>

---

## Star History

Wenn DeskDive dir Zeit spart oder deinen Agents auf dem Desktop hilft, gib dem Repository gern einen Stern.

<a href="https://www.star-history.com/#lymvista/DeskDive&amp;Date">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="https://api.star-history.com/svg?repos=lymvista/DeskDive&amp;type=Date&amp;theme=dark">
    <source media="(prefers-color-scheme: light)" srcset="https://api.star-history.com/svg?repos=lymvista/DeskDive&amp;type=Date">
    <img alt="Star History Chart" src="https://api.star-history.com/svg?repos=lymvista/DeskDive&amp;type=Date">
  </picture>
</a>
