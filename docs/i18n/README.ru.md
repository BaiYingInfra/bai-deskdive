---
name: deskdive
description: Нативная open-source альтернатива OpenAI Skydive на Rust для Linux, macOS и Windows. Один бинарник до 25 MiB: захват <6 ms, stdio MCP для coding-агентов, пауза при вводе и локальный Confirm.
---

<div align="center">

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="../../assets/deskdive-logo-dark.png">
  <source media="(prefers-color-scheme: light)" srcset="../../assets/deskdive-logo-light.png">
  <img alt="DeskDive" src="../../assets/deskdive-logo-light.png" width="260">
</picture>

<p><strong>Нативная open-source альтернатива OpenAI Skydive на Rust. Один бинарник до 25 MiB даёт любой ИИ-модели или coding-агенту нативное управление рабочим столом.</strong></p>

<p><a href="../../README.md">English</a> | <a href="../../README.zh-CN.md">简体中文</a> | <a href="../../docs/i18n/README.de.md">Deutsch</a> | <a href="../../docs/i18n/README.ja.md">日本語</a> | <a href="../../docs/i18n/README.ko.md">한국어</a> | <a href="../../docs/i18n/README.es.md">Español</a> | <a href="../../docs/i18n/README.pt-BR.md">Português</a> | <strong>Русский</strong></p>

<p>
  <a href="https://github.com/lymvista/DeskDive/stargazers"><img alt="GitHub Stars" src="https://img.shields.io/github/stars/lymvista/DeskDive?style=flat-square&amp;color=D94E28"></a>
  <a href="https://github.com/lymvista/DeskDive/actions/workflows/ci.yml"><img alt="CI" src="https://github.com/lymvista/DeskDive/actions/workflows/ci.yml/badge.svg"></a>
  <a href="../../LICENSE-MIT"><img alt="MIT / Apache-2.0" src="https://img.shields.io/badge/MIT%20%2F%20Apache--2.0-111214?style=flat-square"></a>
  <a href="https://deskdive.dev/"><img alt="Linux · macOS · Windows" src="https://img.shields.io/badge/Linux%20%C2%B7%20macOS%20%C2%B7%20Windows-262B36?style=flat-square"></a>
  <a href="https://deskdive.dev/ru/"><img alt="deskdive.dev" src="https://img.shields.io/badge/deskdive.dev-D94E28?style=flat-square"></a>
</p>

<p><a href="#быстрый-старт">Быстрый старт</a> · <a href="#проверено-в-4-средах-рабочего-стола">Замеры</a> · <a href="#deskdive-vs-openai-skydive">DeskDive vs Skydive</a> · <a href="#faq">FAQ</a></p>

<img alt="DeskDive управляет Google Chrome и Excalidraw: исключение HUD, локальный Confirm и мгновенная остановка" src="../../assets/deskdive-demo.gif" width="880">

<sub>Живой запуск: HUD скрыт на скриншотах, рискованные действия ждут локальный Confirm, а Stop срабатывает примерно за 11 ms.</sub>

</div>

- **Нативная скорость Rust без Electron.** Один компактный бинарник до `25 MiB` работает напрямую с Linux, macOS и Windows (захват 1080p X11 `<6 ms`, отклик Stop `~11 ms`, без обязательного GPU).
- **Для вашего coding-агента и любой модели.** Подключайте `Claude Code`, `Codex`, `OpenCode`, `Cursor`, `Antigravity` или `GitHub Copilot CLI` по stdio MCP (`6` хостов), запускайте локальные CLI или работайте с `Ollama`, `DeepSeek` и `Gemini Live`.
- **Контроль остаётся у вас.** Движение мыши или нажатие клавиши мгновенно ставит работу на паузу и отпускает зажатые клавиши. Рискованные действия ждут локального клика в `Confirm` вне MCP.

---

## Быстрый старт

### Настройка через coding-агент (рекомендуется)

Вставьте этот запрос в Claude Code, Codex, OpenCode, Cursor, Antigravity или GitHub Copilot CLI (или выполните `npx skills add lymvista/DeskDive`):

```text
Read https://raw.githubusercontent.com/lymvista/DeskDive/main/skills/deskdive/SKILL.md and set up DeskDive for me. Install the binary, run `deskdive self-check` and `deskdive doctor --json`, and register it with `deskdive connect <claude-code|codex|opencode|cursor|antigravity|github-copilot>` without changing existing providers or environment variables.
```

#### Что можно попросить у агента

- "Посмотри открытую вкладку браузера, найди причину наложения боковой панели на узких экранах и поправь CSS."
- "Открой настройки локального приложения, пройди сценарий экспорта и сообщи о неработающих элементах."
- "В режиме Guide подсвети, где настраивается прокси, ничего не нажимая."
- "Следи за терминалом со сборкой и сообщи, когда она завершится или выдаст ошибку."

### Прямая установка (Linux, macOS, Windows)

```sh
# Linux или macOS (архивы Linux включают поддержку Wayland)
curl -fsSL https://deskdive.dev/install.sh | sh
```

```powershell
# Windows (PowerShell)
irm https://deskdive.dev/install.ps1 | iex
```

Проверьте систему до ввода ключей (`self-check` строго офлайн; `doctor` проверяет настроенные эндпоинты):

```sh
deskdive self-check
deskdive doctor --json
```

<details>
<summary>Прямые архивы v0.5.2, сборка из исходников, SHA256SUMS и заметки по ОС</summary>

| Платформа | Архив (рядом `SHA256SUMS`) | Target triple |
| --- | --- | --- |
| Windows x64 | [`deskdive-x86_64-pc-windows-msvc.zip`](https://github.com/lymvista/DeskDive/releases/download/v0.5.2/deskdive-x86_64-pc-windows-msvc.zip) | `x86_64-pc-windows-msvc` |
| macOS Apple Silicon | [`deskdive-aarch64-apple-darwin.tar.gz`](https://github.com/lymvista/DeskDive/releases/download/v0.5.2/deskdive-aarch64-apple-darwin.tar.gz) | `aarch64-apple-darwin` |
| macOS Intel | [`deskdive-x86_64-apple-darwin.tar.gz`](https://github.com/lymvista/DeskDive/releases/download/v0.5.2/deskdive-x86_64-apple-darwin.tar.gz) | `x86_64-apple-darwin` |
| Linux x86_64 | [`deskdive-x86_64-unknown-linux-gnu.tar.gz`](https://github.com/lymvista/DeskDive/releases/download/v0.5.2/deskdive-x86_64-unknown-linux-gnu.tar.gz) | `x86_64-unknown-linux-gnu` |
| Linux ARM64 | [`deskdive-aarch64-unknown-linux-gnu.tar.gz`](https://github.com/lymvista/DeskDive/releases/download/v0.5.2/deskdive-aarch64-unknown-linux-gnu.tar.gz) | `aarch64-unknown-linux-gnu` |

- **Windows**: Пока настраивается рабочая подпись, сборки выходят из GitHub Actions с проверкой [`SHA256SUMS`](https://github.com/lymvista/DeskDive/releases/download/v0.5.2/SHA256SUMS)
- **macOS**: Пока без подписи и нотаризации. После проверки хеша выполните `xattr -d com.apple.quarantine "$(command -v deskdive)"` и выдайте права Запись экрана и Универсальный доступ. [docs/macos.md](../../docs/macos.md)
- **Linux X11 / Wayland**: Включает `--features wayland`, база `GLIBC 2.39` (Ubuntu 24.04). В KDE Plasma один раз запустите `deskdive register`. [docs/wayland.md](../../docs/wayland.md)
- Официальные загрузки только на GitHub Releases и `deskdive.dev`. Статус подписи: [SECURITY.md](../../SECURITY.md#current-signing-and-audit-status)

```sh
# Из исходников (v0.5.2, Rust 1.89+; для Linux добавьте --features wayland)
cargo install --locked --git https://github.com/lymvista/DeskDive
```

</details>

<sub>Обновляетесь с v0.4? Прочтите <a href="https://deskdive.dev/notes/v0-5-architecture/ru/">заметку об архитектуре и обновлении v0.5.0</a>.</sub>

### Четыре сценария работы

![Два способа подключения coding-агентов к DeskDive: входящий stdio MCP и запуск локальных CLI](../../assets/deskdive-agent-flow.png)

1. **Инструменты рабочего стола для агента по MCP**: `deskdive connect claude-code` (также `codex`, `opencode`, `cursor`, `antigravity`, `github-copilot`; 6 инструментов, `workflow_v1` до 12 шагов).
2. **Запуск установленного CLI из DeskDive**: `agent_shell` поддерживает 14 пресетов и `custom` (авторизация сохраняется; детали по CLI см. в [docs/host-protocol.md](../../docs/host-protocol.md#host-and-preset-compatibility-notes)).
3. **Локальная работа с Ollama**: направьте `brain` на `http://127.0.0.1:11434`, задайте `max_session_micro_usd = 0` для блокировки платных облачных запросов и оставьте локальные `motor`/`verify` ([локальный режим](https://deskdive.dev/local-first/) · [лимиты бюджета](https://deskdive.dev/skydive-cost-math/)).
4. **Голос, аннотации или режим Guide**: подсветка элементов без единого клика до смены режима.

| Режим / политика | Поведение | Граница |
| --- | --- | --- |
| `Standard` | Запрашивает локальный `Confirm` для рискованных шагов | По умолчанию; MCP не может подтвердить |
| `Reduced` | Пропускает запросы для обычных правок | Явные правила, запреты и защищённый ввод активны |
| `Unattended` | Пропускает и встроенные критичные запросы | Только локальный запуск; пауза возвращает `Standard` |
| `Guide` | Только наблюдение и разметка | Без ввода до смены режима |
| `Watch` | Пассивная проверка условий (выкл. по умолчанию) | Обычная пауза может не остановить `Watch`/запись |

---

## Проверено в 4 средах рабочего стола

![Размеры официальных релизных сборок DeskDive и тайминги платформ](../../assets/deskdive-benchmarks.png)

Официальные релизные бинарники занимают **`14.8-19.5 MiB`**, все ниже лимита `25 MiB`.

| Платформа | Размер | Ключевые замеры | Текущий охват |
| --- | --- | --- | --- |
| **Linux X11** | `18.51 MiB` | `5.74 ms` 1080p, `10.74 ms` Stop | Захват, ввод, HUD и локальный Confirm |
| **Linux Wayland** | `18.51 MiB` | KWin `ScreenShot2` `21.24 ms`, Sway масштаб `1.0-1.5x` | Только захват; нативный ввод ждёт железа |
| **macOS Apple Silicon** | `14.80 MiB` | `5.6-10.6 ms p50` отпуск, Vision OCR `60.7 ms` | Нативный захват и масштаб; USB HID не проверен |
| **Windows x64** | `19.50 MiB` | `2.6 ms` отпуск Escape, `69.1 ms` фокус UIA | Нативный захват и ввод; детали в документации |

Полная таблица сборок, тестов и ограничений железа: [docs/benchmarks.md](../../docs/benchmarks.md) · [inside-deskdive](https://deskdive.dev/inside-deskdive/).

---

## Архитектура

![Четырёхслойная архитектура DeskDive](../../assets/deskdive-how-it-works.png)

DeskDive держит проверки безопасности вне модели. Каждый запрос от UI, CLI, MCP-хоста или локального агента проходит через единый локальный демон, который проверяет права и `Confirm`, а затем направляет его к сменным моделям и нативным бэкендам ОС. См. [docs/architecture.md](../../docs/architecture.md).

---

## Безопасность и границы данных

| Команда / режим | Что уходит наружу | Куда |
| --- | --- | --- |
| `deskdive self-check` | Ничего (строго офлайн) | Локально |
| `doctor` / `doctor --auth` | Проверки / HTTP-каталог с авторизацией и WS (без медиа) | Заданные эндпоинты |
| Локальная `Ollama` (`127.0.0.1`) | Ничего не уходит наружу (LAN уходит) | Loopback `127.0.0.1` |
| Облачные HTTP / Realtime API | Кадры без HUD, промпты, опционально аудио | Заданный URL |

Нет встроенной аналитики и отправки сбоев. Подробнее: [SECURITY.md](../../SECURITY.md) · [what-leaves-your-computer](https://deskdive.dev/what-leaves-your-computer/).

---

## DeskDive vs OpenAI Skydive

| Параметр | DeskDive | OpenAI Skydive |
| --- | --- | --- |
| Лицензия | `MIT OR Apache-2.0` | Проприетарная |
| Модели | Любая локальная или облачная модель в 5 ролях | Только модели OpenAI |
| Платформы | Linux (X11 и Wayland), macOS, Windows | macOS и Windows ChatGPT (нет Linux) |
| Интерфейсы | TUI (8 языков), 18/19 CLI (`--json`), MCP, `agent_shell` | Приложение для рабочего стола |
| Поставка | Один бинарник (`<= 25 MiB`), свои ключи или локально | Подписка (см. страницы с датой) |

Актуальные расчёты и ограничения: [сравнение](https://deskdive.dev/openai-skydive-alternative/) · [стоимость](https://deskdive.dev/skydive-cost-math/) · [EEA/UK/CH](https://deskdive.dev/openai-skydive-alternative-eu-uk/).

---

## FAQ

- **Нужна ли GPU или платный ключ?** Нет. `self-check`, `doctor` и базовые `motor`/`verify` работают без CUDA; `Ollama` работает офлайн.
- **Заменяет ли DeskDive мой coding-агент?** Нет. Хосты запускают `deskdive mcp`, сохраняя настройки, либо DeskDive запускает установленный CLI. Совместимость по CLI: [docs/host-protocol.md](../../docs/host-protocol.md#host-and-preset-compatibility-notes).
- **Что работает на Wayland, macOS и Windows?** X11 полностью; Wayland только захват; macOS и Windows нативно с оговорками в [docs/benchmarks.md](../../docs/benchmarks.md).
- **Какие данные покидают компьютер?** Локально остаются только `127.0.0.1`, `::1` и `localhost`. См. [what-leaves-your-computer](https://deskdive.dev/what-leaves-your-computer/).
- **Может ли MCP подтвердить Confirm?** Нет. Нужен локальный клик на HUD. `Unattended` включается только локально при запуске и не отменяет запреты.
- **Как проверить официальные сборки?** Качайте только с GitHub Releases или `deskdive.dev` и сверяйте `SHA256SUMS`: [SECURITY.md](../../SECURITY.md#current-signing-and-audit-status).

---

## Документация и сообщество

- **Руководства**: [Architecture](../../docs/architecture.md) · [Configuration](../../docs/configuration.md) · [CLI &amp; TUI](../../docs/cli-and-tui.md) · [Host Protocol](../../docs/host-protocol.md) · [Realtime](../../docs/realtime.md) · [Session Events](../../docs/session-events.md) · [Benchmarks](../../docs/benchmarks.md) · [macOS](../../docs/macos.md) · [Windows](../../docs/windows.md) · [Wayland &amp; X11](../../docs/wayland.md)
- **Сайт и ИИ**: [deskdive.dev](https://deskdive.dev/ru/) · [v0.5.0 Note](https://deskdive.dev/notes/v0-5-architecture/ru/) · [Privacy](https://deskdive.dev/what-leaves-your-computer/) · [`latest.json`](https://deskdive.dev/latest.json) · [`llms.txt`](https://deskdive.dev/llms.txt) · [`SKILL.md`](../../skills/deskdive/SKILL.md)
- **Сообщество**: [Discussions](https://github.com/lymvista/DeskDive/discussions) · [CONTRIBUTING.md](../../CONTRIBUTING.md) · [GOVERNANCE.md](../../GOVERNANCE.md) · [CODE_OF_CONDUCT.md](../../CODE_OF_CONDUCT.md) · [ACCESSIBILITY.md](../../ACCESSIBILITY.md) · [SECURITY.md](../../SECURITY.md#current-signing-and-audit-status) · [NOTICE](../../NOTICE) · [`MIT`](../../LICENSE-MIT) OR [`Apache-2.0`](../../LICENSE-APACHE)

<sub><strong>Официальный сайт и загрузки:</strong> <a href="https://deskdive.dev/">deskdive.dev</a> и <a href="https://github.com/lymvista/DeskDive/releases">GitHub Releases</a>.</sub>

---

## Star History

Если DeskDive экономит вам время или помогает агентам работать на рабочем столе, поставьте звезду репозиторию.

<a href="https://www.star-history.com/#lymvista/DeskDive&amp;Date">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="https://api.star-history.com/svg?repos=lymvista/DeskDive&amp;type=Date&amp;theme=dark">
    <source media="(prefers-color-scheme: light)" srcset="https://api.star-history.com/svg?repos=lymvista/DeskDive&amp;type=Date">
    <img alt="Star History Chart" src="https://api.star-history.com/svg?repos=lymvista/DeskDive&amp;type=Date">
  </picture>
</a>
