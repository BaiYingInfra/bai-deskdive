---
name: deskdive
description: Alternativa open-source nativa en Rust a OpenAI Skydive para Linux, macOS y Windows. Binario único bajo 25 MiB con captura <6 ms, MCP stdio para agentes de código, pausa física y Confirm local.
---

<div align="center">

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="../../assets/deskdive-logo-dark.png">
  <source media="(prefers-color-scheme: light)" srcset="../../assets/deskdive-logo-light.png">
  <img alt="DeskDive" src="../../assets/deskdive-logo-light.png" width="260">
</picture>

<p><strong>Alternativa open-source nativa en Rust a OpenAI Skydive. Dale a cualquier modelo de IA o agente de código control nativo del escritorio en un solo binario bajo 25 MiB.</strong></p>

<p><a href="../../README.md">English</a> | <a href="../../README.zh-CN.md">简体中文</a> | <a href="../../docs/i18n/README.de.md">Deutsch</a> | <a href="../../docs/i18n/README.ja.md">日本語</a> | <a href="../../docs/i18n/README.ko.md">한국어</a> | <strong>Español</strong> | <a href="../../docs/i18n/README.pt-BR.md">Português</a> | <a href="../../docs/i18n/README.ru.md">Русский</a></p>

<p>
  <a href="https://github.com/lymvista/DeskDive/stargazers"><img alt="GitHub Stars" src="https://img.shields.io/github/stars/lymvista/DeskDive?style=flat-square&amp;color=D94E28"></a>
  <a href="https://github.com/lymvista/DeskDive/actions/workflows/ci.yml"><img alt="CI" src="https://github.com/lymvista/DeskDive/actions/workflows/ci.yml/badge.svg"></a>
  <a href="../../LICENSE-MIT"><img alt="MIT / Apache-2.0" src="https://img.shields.io/badge/MIT%20%2F%20Apache--2.0-111214?style=flat-square"></a>
  <a href="https://deskdive.dev/"><img alt="Linux · macOS · Windows" src="https://img.shields.io/badge/Linux%20%C2%B7%20macOS%20%C2%B7%20Windows-262B36?style=flat-square"></a>
  <a href="https://deskdive.dev/es/"><img alt="deskdive.dev" src="https://img.shields.io/badge/deskdive.dev-D94E28?style=flat-square"></a>
</p>

<p><a href="#inicio-rápido">Inicio rápido</a> · <a href="#verificado-en-4-entornos-de-escritorio">Mediciones</a> · <a href="#deskdive-vs-openai-skydive">DeskDive vs Skydive</a> · <a href="#preguntas-frecuentes">FAQ</a></p>

<img alt="DeskDive controlando Google Chrome y Excalidraw con exclusión de HUD, Confirm local y parada inmediata" src="../../assets/deskdive-demo.gif" width="880">

<sub>Ejecución en vivo: el HUD queda oculto en las capturas, las acciones delicadas se detienen en un diálogo local de Confirm y Stop responde en ~11 ms.</sub>

</div>

- **Velocidad nativa en Rust sin Electron.** Un único binario bajo `25 MiB` habla directo con Linux, macOS y Windows (captura 1080p X11 `<6 ms`, respuesta Stop `~11 ms`, sin GPU obligatoria).
- **Hecho para tu agente de código y cualquier modelo.** Conecta `Claude Code`, `Codex`, `OpenCode`, `Cursor`, `Antigravity` o `GitHub Copilot CLI` por stdio MCP (`6` hosts), lanza CLIs locales o trabaja con `Ollama`, `DeepSeek` y `Gemini Live`.
- **Tú mantienes el control.** Mover el ratón o pulsar una tecla pausa la ejecución y libera teclas retenidas al instante. Las acciones de riesgo esperan un clic local en `Confirm`, inaccesible desde MCP.

---

## Inicio rápido

### Configurar con tu agente de código (recomendado)

Pega este prompt en Claude Code, Codex, OpenCode, Cursor, Antigravity o GitHub Copilot CLI (o ejecuta `npx skills add lymvista/DeskDive`):

```text
Read https://raw.githubusercontent.com/lymvista/DeskDive/main/skills/deskdive/SKILL.md and set up DeskDive for me. Install the binary, run `deskdive self-check` and `deskdive doctor --json`, and register it with `deskdive connect <claude-code|codex|opencode|cursor|antigravity|github-copilot>` without changing existing providers or environment variables.
```

#### Prueba a pedirle a tu agente

- "Mira la pestaña abierta del navegador, averigua por qué la barra lateral se solapa en pantallas estrechas y corrige el CSS."
- "Abre los ajustes de la app local, recorre el flujo de exportación y dime si algún control falla."
- "Usa el modo Guide para resaltar dónde se configura el proxy sin hacer clic en nada."
- "Vigila la terminal donde corre la compilación y avísame cuando termine o aparezca un error."

### Instalar directamente (Linux, macOS, Windows)

```sh
# Linux o macOS (los binarios de Linux incluyen soporte Wayland)
curl -fsSL https://deskdive.dev/install.sh | sh
```

```powershell
# Windows (PowerShell)
irm https://deskdive.dev/install.ps1 | iex
```

Comprueba tu equipo antes de añadir claves (`self-check` es totalmente offline; `doctor` prueba los endpoints configurados):

```sh
deskdive self-check
deskdive doctor --json
```

<details>
<summary>Descargas directas v0.5.2, compilación desde fuente, SHA256SUMS y notas por sistema</summary>

| Plataforma | Archivo (`SHA256SUMS` junto) | Target triple |
| --- | --- | --- |
| Windows x64 | [`deskdive-x86_64-pc-windows-msvc.zip`](https://github.com/lymvista/DeskDive/releases/download/v0.5.2/deskdive-x86_64-pc-windows-msvc.zip) | `x86_64-pc-windows-msvc` |
| macOS Apple Silicon | [`deskdive-aarch64-apple-darwin.tar.gz`](https://github.com/lymvista/DeskDive/releases/download/v0.5.2/deskdive-aarch64-apple-darwin.tar.gz) | `aarch64-apple-darwin` |
| macOS Intel | [`deskdive-x86_64-apple-darwin.tar.gz`](https://github.com/lymvista/DeskDive/releases/download/v0.5.2/deskdive-x86_64-apple-darwin.tar.gz) | `x86_64-apple-darwin` |
| Linux x86_64 | [`deskdive-x86_64-unknown-linux-gnu.tar.gz`](https://github.com/lymvista/DeskDive/releases/download/v0.5.2/deskdive-x86_64-unknown-linux-gnu.tar.gz) | `x86_64-unknown-linux-gnu` |
| Linux ARM64 | [`deskdive-aarch64-unknown-linux-gnu.tar.gz`](https://github.com/lymvista/DeskDive/releases/download/v0.5.2/deskdive-aarch64-unknown-linux-gnu.tar.gz) | `aarch64-unknown-linux-gnu` |

- **Windows**: Mientras concluye la firma de producción, los binarios salen de GitHub Actions con verificación [`SHA256SUMS`](https://github.com/lymvista/DeskDive/releases/download/v0.5.2/SHA256SUMS)
- **macOS**: Sin firma ni notarización aún. Ejecuta `xattr -d com.apple.quarantine "$(command -v deskdive)"` tras comprobar el hash y concede Grabación de pantalla y Accesibilidad. [docs/macos.md](../../docs/macos.md)
- **Linux X11 / Wayland**: Incluye `--features wayland` sobre `GLIBC 2.39` (Ubuntu 24.04). En KDE Plasma ejecuta `deskdive register` una vez. [docs/wayland.md](../../docs/wayland.md)
- Las descargas oficiales solo están en GitHub Releases y `deskdive.dev`. Estado de firma: [SECURITY.md](../../SECURITY.md#current-signing-and-audit-status)

```sh
# Desde el código (v0.5.2, Rust 1.89+; añade --features wayland en Linux)
cargo install --locked --git https://github.com/lymvista/DeskDive
```

</details>

<sub>Actualizas desde v0.4? Consulta la <a href="https://deskdive.dev/notes/v0-5-architecture/es/">nota de arquitectura y actualización v0.5.0</a>.</sub>

### Cuatro formas de usar DeskDive

![Dos formas de conectar agentes de código con DeskDive: MCP stdio entrante y CLIs en primer plano salientes](../../assets/deskdive-agent-flow.png)

1. **Dar herramientas de escritorio a tu agente vía MCP**: `deskdive connect claude-code` (y `codex`, `opencode`, `cursor`, `antigravity`, `github-copilot`; 6 herramientas, `workflow_v1` hasta 12 pasos).
2. **Lanzar un agente en primer plano**: `agent_shell` ofrece 14 presets más `custom` (cada CLI conserva su sesión; consulta [docs/host-protocol.md](../../docs/host-protocol.md#host-and-preset-compatibility-notes) para notas por CLI).
3. **Ejecutar en local con Ollama**: apunta `brain` a `http://127.0.0.1:11434`, fija `max_session_micro_usd = 0` para bloquear llamadas en la nube de pago y conserva `motor`/`verify` locales ([modo local](https://deskdive.dev/local-first/) · [topes de coste](https://deskdive.dev/skydive-cost-math/)).
4. **Voz en vivo, anotaciones o modo Guide**: resalta elementos en pantalla sin hacer clic hasta cambiar de modo.

| Modo / política | Comportamiento | Límite |
| --- | --- | --- |
| `Standard` | Pide `Confirm` local en HUD ante pasos de riesgo | Por defecto; MCP no puede aprobar |
| `Reduced` | Omite avisos en ediciones habituales | Reglas, bloqueos y campos protegidos siguen activos |
| `Unattended` | También omite avisos de alto impacto integrados | Solo inicio local; la pausa vuelve a `Standard` |
| `Guide` | Solo observación y anotaciones | Sin inyección de entrada hasta cambiar de modo |
| `Watch` | Comprobaciones pasivas (desactivado por defecto) | La pausa puede dejar activos `Watch`/grabación |

---

## Verificado en 4 entornos de escritorio

![Tamaños oficiales de DeskDive y tiempos medidos por plataforma](../../assets/deskdive-benchmarks.png)

Los binarios oficiales pesan entre **`14.8-19.5 MiB`**, todos por debajo del límite de `25 MiB`.

| Plataforma | Tamaño | Mediciones destacadas | Alcance actual |
| --- | --- | --- | --- |
| **Linux X11** | `18.51 MiB` | `5.74 ms` captura 1080p, `10.74 ms` Stop | Captura, entrada, HUD y Confirm local |
| **Linux Wayland** | `18.51 MiB` | KWin `ScreenShot2` `21.24 ms`, Sway escala `1.0-1.5x` | Solo captura; entrada nativa pendiente de hardware |
| **macOS Apple Silicon** | `14.80 MiB` | `5.6-10.6 ms p50` liberación, OCR Vision `60.7 ms` | Captura nativa y escalado; USB HID pendiente |
| **Windows x64** | `19.50 MiB` | `2.6 ms` liberación Escape, `69.1 ms` foco UIA | Captura y entrada nativas; detalles en docs |

Tabla completa de compilaciones, pruebas y límites de hardware: [docs/benchmarks.md](../../docs/benchmarks.md) · [inside-deskdive](https://deskdive.dev/inside-deskdive/).

---

## Arquitectura

![Arquitectura de cuatro capas de DeskDive](../../assets/deskdive-how-it-works.png)

DeskDive mantiene las comprobaciones de seguridad fuera del modelo. Cada acción desde la interfaz, CLI, host MCP o agente en primer plano pasa por un único demonio local que valida permisos y `Confirm` antes de enrutar hacia modelos intercambiables y backends nativos. Ver [docs/architecture.md](../../docs/architecture.md).

---

## Seguridad y frontera de datos

| Comando / modo | Datos que salen | Destino |
| --- | --- | --- |
| `deskdive self-check` | Ninguno (comprobación offline) | Equipo local |
| `doctor` / `doctor --auth` | Sondas / catálogo HTTP autenticado y WS (sin multimedia) | Endpoints configurados |
| `Ollama` local (`127.0.0.1`) | Nada sale del equipo (LAN sí sale) | Loopback `127.0.0.1` |
| APIs nube HTTP / Realtime | Capturas sin HUD, prompts y audio opcional | URL configurada |

Sin analítica ni envío de fallos. Detalles: [SECURITY.md](../../SECURITY.md) · [what-leaves-your-computer](https://deskdive.dev/what-leaves-your-computer/).

---

## DeskDive vs OpenAI Skydive

| Dimensión | DeskDive | OpenAI Skydive |
| --- | --- | --- |
| Licencia | `MIT OR Apache-2.0` | Propietaria |
| Modelos | Cualquier modelo local o en la nube en 5 roles | Solo modelos OpenAI |
| Plataformas | Linux (X11 y Wayland), macOS, Windows | App ChatGPT macOS/Windows (sin Linux) |
| Interfaces | TUI (8 idiomas), 18/19 CLI (`--json`), MCP, `agent_shell` | UI de escritorio |
| Distribución | Binario único (`<= 25 MiB`), claves propias o local | Suscripción (ver páginas fechadas) |

Precios fechados y disponibilidad: [comparativa](https://deskdive.dev/openai-skydive-alternative/) · [coste](https://deskdive.dev/skydive-cost-math/) · [EEA/UK/CH](https://deskdive.dev/openai-skydive-alternative-eu-uk/).

---

## Preguntas frecuentes

- **Necesito GPU o clave de pago?** No. `self-check`, `doctor` y los valores por defecto funcionan sin CUDA; `Ollama` corre offline.
- **Sustituye a mi agente de código?** No. Los hosts lanzan `deskdive mcp` sin tocar tu config, o DeskDive lanza CLIs instaladas. Compatibilidad por CLI en [docs/host-protocol.md](../../docs/host-protocol.md#host-and-preset-compatibility-notes).
- **Qué funciona hoy en Wayland, macOS y Windows?** X11 completo; Wayland solo captura; macOS y Windows nativos con límites en [docs/benchmarks.md](../../docs/benchmarks.md).
- **Qué datos salen del equipo?** Solo `127.0.0.1`, `::1` y `localhost` quedan en local. Ver [what-leaves-your-computer](https://deskdive.dev/what-leaves-your-computer/).
- **Puede MCP aprobar Confirm?** No. Exige clic local en HUD. `Unattended` solo se activa localmente al iniciar y mantiene bloqueos y campos protegidos.
- **Cómo verifico los binarios oficiales?** Descarga solo de GitHub Releases o `deskdive.dev` y comprueba `SHA256SUMS`: [SECURITY.md](../../SECURITY.md#current-signing-and-audit-status).

---

## Documentación y comunidad

- **Guías**: [Architecture](../../docs/architecture.md) · [Configuration](../../docs/configuration.md) · [CLI &amp; TUI](../../docs/cli-and-tui.md) · [Host Protocol](../../docs/host-protocol.md) · [Realtime](../../docs/realtime.md) · [Session Events](../../docs/session-events.md) · [Benchmarks](../../docs/benchmarks.md) · [macOS](../../docs/macos.md) · [Windows](../../docs/windows.md) · [Wayland &amp; X11](../../docs/wayland.md)
- **Web e IA**: [deskdive.dev](https://deskdive.dev/es/) · [v0.5.0 Note](https://deskdive.dev/notes/v0-5-architecture/es/) · [Privacy](https://deskdive.dev/what-leaves-your-computer/) · [`latest.json`](https://deskdive.dev/latest.json) · [`llms.txt`](https://deskdive.dev/llms.txt) · [`SKILL.md`](../../skills/deskdive/SKILL.md)
- **Comunidad**: [Discussions](https://github.com/lymvista/DeskDive/discussions) · [CONTRIBUTING.md](../../CONTRIBUTING.md) · [GOVERNANCE.md](../../GOVERNANCE.md) · [CODE_OF_CONDUCT.md](../../CODE_OF_CONDUCT.md) · [ACCESSIBILITY.md](../../ACCESSIBILITY.md) · [SECURITY.md](../../SECURITY.md#current-signing-and-audit-status) · [NOTICE](../../NOTICE) · [`MIT`](../../LICENSE-MIT) OR [`Apache-2.0`](../../LICENSE-APACHE)

<sub><strong>Sitio oficial y descargas:</strong> <a href="https://deskdive.dev/">deskdive.dev</a> y <a href="https://github.com/lymvista/DeskDive/releases">GitHub Releases</a>.</sub>

---

## Star History

Si DeskDive te ahorra tiempo o ayuda a tus agentes en el escritorio, deja una estrella en el repositorio.

<a href="https://www.star-history.com/#lymvista/DeskDive&amp;Date">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="https://api.star-history.com/svg?repos=lymvista/DeskDive&amp;type=Date&amp;theme=dark">
    <source media="(prefers-color-scheme: light)" srcset="https://api.star-history.com/svg?repos=lymvista/DeskDive&amp;type=Date">
    <img alt="Star History Chart" src="https://api.star-history.com/svg?repos=lymvista/DeskDive&amp;type=Date">
  </picture>
</a>
