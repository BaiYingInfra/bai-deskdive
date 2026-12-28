# Configuration Guide (`deskdive.toml` v2)

DeskDive stores configuration in `~/.config/deskdive/deskdive.toml` (or pass `--config <FILE>` on any command). Secrets never belong in `deskdive.toml`.

Start with the [annotated template](../deskdive.example.toml) or jump to [task kinds and boundaries](#task-kinds-and-boundaries), the [runtime matrix](#runtime-matrix), [recipes A to G](#operational-recipes) or [DSH setup](./cli-and-tui.md#dsh-official-manual-recipes). The [safety guide](../SECURITY.md#what-can-go-wrong-and-how-to-stop) covers the risks and stop controls for each choice.

## Options reference

The **Owner** is the process that controls the desktop. A client attached to a daemon uses that daemon's settings. DeskDive `v0.6.0` uses TOML schema `version = 2` with autonomous task kinds and explicit boundaries.

Dotted keys name the TOML table and field. For example, `control.task_kind` means `task_kind` under `[control]`. File edits take effect when you restart the Owner. Reconnecting a client or reloading memory does not reread these settings.

| TOML key | Default | Allowed values | CLI / TUI | Reload / restart | Key effect |
| --- | --- | --- | --- | --- | --- |
| `control.task_kind` | `"run"` | `run`, `plan`, `guide` | TOML / CLI | Owner launch | Sets whether tasks execute (`run`), only plan (`plan`), or only observe and annotate (`guide`). |
| `control.pacing` | `"standard"` | `calm`, `standard`, `fast` | Setup wizard / TUI System / local HUD | Live pacing control, restart for file edits | Adjusts [pointer speed and the pause before a click](#pacing-grounding-and-hud-settings). |
| `control.default_capture_source` | `"foreground_display"` | `foreground_display`, `full_desktop` | TOML | Restart | Chooses the display with largest foreground overlap when `monitor_id` and `roi` are omitted. |
| `control.visual_history` | `"luma"` | `luma`, `i420`, `off` | TOML | Restart | Single memory-only low-detail ring (`<= 4 MiB`, `<= 5 s` TTL, zeroized on revoke). |
| `control.color_change_detection` | `false` | `true`, `false` | TOML | Restart | Advisory equal-luma tile color change detector. |
| `control.visible_reply_bytes` | `32768` | Integer `2000` to `262144` | TOML | Restart | UTF-8 cap for visible replies, separate from the context budget. |
| `control.audio_topology` | `profile = "unknown"` | `unknown`, `shared_acoustic`, `isolated` | TOML | Restart | Explicit echo-gate topology profile; `isolated` requires matching active input and output IDs. |
| `routing.prompt_target` | `"local_brain"` | `local_brain`, `agent_shell` | Live picker | Session or restart | Choose a prompt destination independently of the five roles. |
| `shell.selected` | Unset | Configured profile ID | Live picker | Session or restart | Select an installed agent. Required for `agent_shell`. |
| `shell.timeout_secs` | `900` | Integer `1` to `86400` | TOML | Restart | Bound the whole agent turn. |
| `shells.<id>.route` | `"native"` | `native`, `relay` | TOML | Restart | Use the agent's own model settings or a DeskDive HTTP route. |
| `shells.<id>.relay_brain` | `routing.brain` | Provider ID or role route | TOML | Restart | Override the model for `relay` only. |
| `ui.voice_transcript` | `false` | Boolean | TOML | Restart | Show one private speech line on the HUD. |
| `ui.native_ocr` | `false` | Boolean | TOML | Restart | Allow macOS Vision to supplement eligible image replies. |
| `screenshots.macos_stream_idle_secs` | `0` | Nonnegative integer | TOML | Restart | Leave at `0` for one-shot capture. A positive value sets the idle timeout in seconds for a reusable [macOS capture stream](./macos.md#display-capture-screencapturekit-and-quartz-fallback). |
| `control.max_session_micro_usd` | Unset | Nonnegative integer in millionths of a US dollar | TOML | Restart | Limit metered calls. `0` permits only free local routes. |
| `control.max_task_responses` | Unset | Positive integer (`>= 1`) | TOML | Restart | Optional per-task model response limit. Omit for unlimited autonomous tasks. |
| `control.max_task_secs` | Unset | Positive integer in seconds (`>= 1`) | TOML | Restart | Optional per-task wall-clock duration limit. Omit for unlimited autonomous tasks. |
| `control.monitor_id` | Default desktop area | Display ID string | TOML | Restart | Sets the default display for capture. Clients can override the display per observation request. If the selected display disappears, capture fails until it returns or you change the setting. |
| `control.conversational_pointing` | `false` | `true`, `false` | Hold physical F8 when enabled | Restart | Point out a location during conversation without issuing a click. |
| `boundaries.private_apps` | `[]` | Array of exact app IDs | TOML / `deskdive config private-app` | Restart | Hide matching apps from capture and block actuation. |
| `boundaries.blocked_apps` | `[]` | Array of exact app IDs | TOML / `deskdive config block-app` | Restart | Block actuation against matching app targets. |
| `boundaries.blocked_regions` | `[]` | Array of `{display, x, y, width, height}` | TOML / `deskdive config block-region` | Restart | Display-local pixel rectangles off-limits to moves, clicks, drag segments, scrolls, holds, and continuous motor points. |
| `boundaries.only_apps` | `[]` | Array of exact app IDs | TOML | Restart | When nonempty, restricts actuation to these exact app IDs. |
| `boundaries.open_url_hosts` | `[]` | Array of hostnames | TOML | Restart | When nonempty, limits explicit `open_url` requests to these hosts. |
| `boundaries.blocked_actions` | `[]` | Array of public action classes | TOML | Restart | Refuse listed effect classes before dispatch. |
| `boundaries.protect_password_managers` | `true` | `true`, `false` | TOML | Restart | Protect unminimized, uncloaked recognized password managers independently of `[privacy] excluded_apps`. |
| `privacy.excluded_apps` | `[]` | Array of exact app IDs | TOML | Restart | Hide matching apps from capture; always overrides `privacy.allowed_apps`. |
| `privacy.allowed_apps` | `[]` | Array of exact app IDs | TOML | Restart | Independent observation allowlist; unverified identity or incomplete Wayland coverage fails closed. |
| `privacy.allow_desktop` | `false` | `true`, `false` | TOML | Restart | Include desktop background when an observation allowlist is active. |
| `privacy.allow_primary_taskbar` | `false` | `true`, `false` | TOML | Restart | Include primary taskbar/panel when an observation allowlist is active. |
| `background.apps` | `[]` | Array of exact app IDs | TOML | Restart | Optional apps eligible for supported background button actions. |
| `frame_tap.enabled` | `false` | `true`, `false` | TOML | Restart | Share clean frames with a local authenticated subscriber while active. |
| `session_events.enabled` | `false` | `true`, `false` | TOML | Restart | Keep the local [Schema 1 event stream](./session-events.md) for `deskdive events`. |

A standalone `hold` in Run accepts 1 to 10,000 ms, subject to the backend limit. Only the Owner renews the lease. Stop and Release remain available across boundaries.

The TUI shows a read-only summary of effective task kind, boundaries, observation policy, config path, and a restart hint. Edit boundary lists in the Owner's file with your own editor or via `deskdive config block-app|unblock-app|private-app|block-region|unblock-region`. There is no embedded TOML editor.

### Boundary rules in TOML v2

Use `version = 2`. All `[boundaries]` lists default to empty, and `protect_password_managers` defaults to `true`. An empty list adds no restriction. Use only these 11 public `ActionClass` names in `blocked_actions`:

`move`, `click`, `scroll`, `drag`, `text`, `key`, `hold`, `launch_app`, `focus_window`, `open_url`, `still_export`.

Other internal classes are rejected. App lists match exact identifiers: `.desktop` ID on Linux, executable filename (or `.exe` stem) or `AppUserModelID` on Windows, and Bundle ID on macOS. Wildcards and regexes are rejected. Region entries use display-local physical pixels (`display`, `x`, `y`, `width`, `height`) mapped to signed virtual-desktop half-open rectangles; if display geometry changes or shrinks and a region cannot be resolved safely, actuation fails closed with `boundary_unresolved`.

`open_url` checks the normalized HTTP or HTTPS hostname against `open_url_hosts` without resolving a default browser. Host matches are exact and case-insensitive. Include subdomains separately. Browser navigation, redirects and URLs typed into another app are outside this check. To block explicit URL launches, add `blocked_actions = ["open_url"]` under `[boundaries]`.

[Guarded workflows](./host-protocol.md#guarded-desktop-workflows) are available by default on capable native hosts. The Owner checks every step against `[boundaries]` and protected-entry rules before dispatch.

## Task kinds and boundaries

<a id="action-matrix"></a>

DeskDive `v0.6.0` decouples autonomous `Task` execution from individual `Utterance` turns (`turnComplete` / `response.done` never end a task; only the `finish` tool, task-kind completion rules, user stop, or internal task budget ends it) and replaces legacy review prompts with three task kinds plus explicit boundaries:

| Condition | `run` (default) | `plan` | `guide` |
| --- | --- | --- | --- |
| Desktop observation & planning | Allowed within `[privacy]` | Allowed within `[privacy]` | Allowed within `[privacy]` |
| Pointer / keyboard dispatch | Allowed within `[boundaries]` | Blocked | Blocked (annotations only) |
| `launch_app`, `open_url`, `still_export` | Allowed within `[boundaries]` | Blocked | Blocked |
| `blocked_regions` & drag segments | Enforced (`Release`/`Stop` exempt) | No dispatch | No dispatch |
| Confirmed protected/secure text entry | Blocked + manual handoff | No dispatch | No dispatch |
| Ordinary unknown-editability text fields | Allowed (focus still checked) | No dispatch | No dispatch |
| Physical takeover (`InputUse::Actuating`) | Immediate stop + release | N/A | N/A |
| `deskdive stop`, `SIGUSR1`, HUD `Stop`, Esc x2 | Immediate stop + release | Stops planning | Stops guidance |

### Runtime matrix

| Launch shape | Display / HUD | Emergency stop & resume |
| --- | --- | --- |
| `deskdive run` | Visible HUD pill | Physical takeover during actuation, Esc x2, HUD `Stop`, `deskdive stop`, Unix `SIGUSR1`. |
| `deskdive run --headless` | HUD hidden | Esc x2 (when monitored), `deskdive stop`, Unix `SIGUSR1`. |
| `deskdive daemon start` | Shared resident Owner | Clients attach via local IPC v2; daemon keeps its own `task_kind` and `[boundaries]`. |
| `deskdive mcp` (standalone) | Optional display / HUD | Acquires `runtime.lock` for `run` tasks; `plan` and `guide` skip `runtime.lock`. |
| Protected handoff | Capture/sharing paused | Wait for `handoff_ready: true` before typing secrets; resume locally once focus leaves the secret field. |

### Precedence

For every candidate step, the Owner evaluates in order:

1. Active stop, pause, takeover, or protected handoff (`Release` and `Stop` always proceed).
2. `task_kind` (`guide` allows annotations only; `plan` dispatches nothing).
3. Confirmed protected text field isolation and `protect_password_managers` display coverage checks.
4. `boundaries.private_apps`, `boundaries.blocked_apps`, `boundaries.only_apps`, `boundaries.blocked_actions`, `boundaries.open_url_hosts`, and `boundaries.blocked_regions` (including drag segments and continuous motor sample points).
5. Live target/focus preflight right before press edges, then dispatch and post-action verification.

## Operational recipes

Choose one starting point. Merge snippets into the corresponding tables in your config, keeping each header and key only once. Restart the Owner after editing. If a daemon is already running, check `deskdive daemon status --json` before starting another client.

<a id="a-attended-daily-dev"></a>

### A. Autonomous daily dev

Keep the HUD visible while working in an editor. `run` executes directly within any configured `[boundaries]`.

```toml
version = 2

[control]
task_kind = "run"

[boundaries]
blocked_actions = []
```

```sh
deskdive run --text-only
```

### B. Trusted local sandbox

Run an autonomous coding agent in a disposable desktop with only the files and accounts it needs. Block explicit app launches, URL opens, and still exports.

```toml
version = 2

[control]
task_kind = "run"

[boundaries]
only_apps = []
blocked_apps = []
blocked_actions = ["launch_app", "open_url", "still_export"]
```

With no resident daemon, run standalone stdio MCP in the sandbox:

```sh
deskdive mcp
```

An IDE inside `only_apps` can still expose its integrated terminal, and an agent's own shell tools run outside DeskDive. Restrict the sandbox itself.

### C. Shell and password manager

Block input to sensitive apps and separately exclude them from observations. This Windows example uses executable names for both lists; if you restrict a packaged or Start app launched by `AppUserModelID`, add its registered `AppUserModelID` too. Check which program actually owns the window, especially when a terminal hosts the shell.

```toml
version = 2

# blocked_apps governs actions. private_apps and privacy.excluded_apps hide pixels.
[boundaries]
blocked_apps = ["cmd.exe", "powershell.exe", "pwsh.exe", "WindowsTerminal.exe", "KeePassXC.exe"]
protect_password_managers = true

[privacy]
excluded_apps = ["cmd.exe", "powershell.exe", "pwsh.exe", "WindowsTerminal.exe", "KeePassXC.exe"]
```

`blocked_apps` alone leaves pixels visible. `private_apps` or `privacy.excluded_apps` blocks observation of covered displays before cropping. Hide excluded windows before retrying. Substitute Bundle IDs on macOS or desktop entry IDs on Linux. A password manager's browser extension may share the browser's identity.

### D. Manual credential handoff

Leave Frame Tap off and disable passive Watch. Keep credentials out of prompts and the clipboard.

```toml
version = 2

[boundaries]
protect_password_managers = true

[frame_tap]
enabled = false

[watch]
enabled = false
```

1. On a confirmed protected text field, DeskDive refuses automated entry, pauses, revokes control, releases held input, and clears pending sensitive data. Check any partial result before continuing.
2. **Do not type while `handoff_ready` is `false`.** Wait for `handoff_ready: true`. Capture, queued frame delivery, Frame Tap, Watch, and recording must be quiet. If they cannot stop, keep the session paused, stop recording, and shut down the Owner before typing.
3. Type directly into the app, finish sign-in, and move focus away from secrets. Check the screen before resuming via the HUD or `/resume` in the Owner's console. Sharing and recording stay off. Handoff takes no automatic screenshot and never replays an interrupted entry.

### E. WSL2, WSLg and read-only containers

Keep a working `DISPLAY` or an explicit [Wayland session](./wayland.md#session-selection). A read-only `/tmp/.X11-unix` can still contain a usable socket. If the display is missing or unreachable and `/tmp/.X11-unix/X0` is a local socket, test it for one command.

```sh
DISPLAY=:0 deskdive doctor --session x11
```

If access is refused, check that you are in the right desktop session and have its X11 authorization. With no usable display, run a text conversation without forcing a display backend.

```sh
deskdive run --headless --text-only
```

On a connected display, `--headless` only hides the HUD and `--text-only` only disables standalone audio. For a separate virtual display test, use the following only on writable Linux with `xvfb-run`, Xvfb and `xauth` installed. The wrapper manages local authorization and cleanup. It does not supply a physical operator or access to the Windows desktop.

```sh
xvfb-run -a deskdive doctor
```

### F. Windows AppContainer and UAC

Check a running daemon from PowerShell in your regular desktop account.

```powershell
deskdive daemon status --json
$LASTEXITCODE
```

- `permission_denied` (exit 5) means the client could not access IPC. An AppContainer can cause this. Run the client and daemon in the same ordinary user session. Keep the pipe permissions intact.
- `input_unavailable` with reason `elevated_target` concerns the target window. Use a non-elevated instance or complete the task manually. A UAC secure desktop may be unobservable. Handle its prompt yourself. See [Windows privilege boundaries](./windows.md#app-identity-and-privilege-boundaries).

### G. Air-gapped local LAN

Use a separate `deskdive.toml` with only local routes. This example assumes a vision-capable Ollama model installed under the tag `local-vision`. Substitute your installed tag and, if needed, the address of a trusted isolated LAN server. Start the Owner with this file. If you attach to a running daemon, its existing routes and budget still apply.

```toml
version = 2

[providers.lan]
kind = "ollama"
endpoint = "http://127.0.0.1:11434"
model = "local-vision"

[routing]
speech = "disabled"
brain = "lan"
decide = "local"
motor = "direct"
verify = "os"

[control]
max_session_micro_usd = 0
```

```sh
deskdive run --config ./deskdive.toml --text-only
```

Any spend limit blocks unpriced calls and stops new billable requests once known spend reaches the limit. At zero, only `FreeLocal` routes remain eligible. A local `seppia` provider qualifies for `FreeLocal`. A generic `openai-compat` endpoint on localhost has no such guarantee. Relay calls share the session limit. DeskDive cannot cap an external client’s own model calls.

`Local` is a hostname and address heuristic that includes private LAN addresses and `.local` names. It provides no firewall attestation. LAN servers receive screen data. Verify network isolation, proxy settings and the server's own outbound access independently.

## Foreground destination and local aliases

This example sends prompts to an installed Codex CLI. Use `prompt_target = "local_brain"` to keep the normal Brain route. Merge the keys into existing tables.

```toml
[routing]
prompt_target = "agent_shell"

[shell]
selected = "work"
timeout_secs = 900

[shells.work]
kind = "codex"
desktop = "required"
route = "native"

[aliases.apps.editor]
linux = "code"
windows = "Code.exe"
macos = "com.microsoft.VSCode"

[aliases.phrases]
"open my editor" = { launch_app = "editor" }
"switch to editor" = { focus_window = "editor" }
"show docs" = { open_url = "https://example.org/docs" }
"clear my annotations" = { action = "clear" }
```

Set `route = "relay"` to use the selected Brain for one agent invocation. Optionally set `relay_brain` to another configured provider. Relay supports `codex`, `claude`, `opencode` and `gemini` with matching turn-based HTTP formats or a compatible Chat endpoint. Unsupported combinations [fail before launch](host-protocol.md#foreground-agent-requests). Continuous realtime profiles run through the native Brain.

Profile and app IDs use 1 to 48 ASCII letters, digits, underscores or hyphens. Built-in agents use fixed launch settings. A custom profile uses `kind = "custom"`, an absolute `executable` and an `argv` array. For Agent Client Protocol use `transport = "acp"`. For one-shot text use `transport = "text"` and `desktop = "off"`. Prefer stdin. `input = "argument"` requires one whole `"{prompt}"` element and can expose the prompt in process listings. Keep credentials, environment overrides and shell commands out of profiles.

`desktop = "required"` needs a fresh attachment to the current Owner. `"off"` omits DeskDive desktop access. The agent retains its own local permissions. Replace nonempty legacy `[uplinks]` definitions manually before loading. An empty table is accepted and omitted on save.

Built-in foreground `agent_shell` presets (14 named presets plus `custom`):

| Preset `kind` | Tier | Executable | Transport | Desktop attachment |
| --- | --- | --- | --- | --- |
| `claude` | A | `claude` | `ndjson` | Supported (`claude_config`, honors `CLAUDE_CONFIG_DIR`) |
| `codex` | A | `codex` | `ndjson` | Supported (`codex_override`, honors `CODEX_HOME`) |
| `agy` | A | `agy` | `acp` | Supported (`acp`) |
| `opencode` | A | `opencode` | `acp` | Supported (`acp`) |
| `gemini` | A | `gemini` | `acp` | Supported (`acp`) |
| `dsh` | A | `dsh` | `acp` | Supported (`acp`; no `connect dsh` command, manual stdio MCP also works) |
| `cursor` | B | `cursor-agent` | `acp` | Supported (`acp`) |
| `copilot` | B | `copilot` | `acp` | Supported (`acp`) |
| `qwen` | B | `qwen` | `acp` | Supported (`acp`) |
| `goose` | B | `goose` | `acp` | Supported (`acp`) |
| `droid` | B | `droid` | `acp` | Supported (`acp`) |
| `grok` | B | `grok` | `acp` | Supported (`acp`) |
| `cline` | B | `cline` | `acp` | **`desktop = "off"` required** (`McpDelivery::None`) |
| `kiro` | B | `kiro-cli` | `acp` | Supported (`acp`) |
| `custom` | A | *(configured)* | `acp` / `text` | Supported on `acp`; `desktop = "off"` on `text` |

Aliases match the whole phrase after case, spacing and terminal punctuation normalization, up to 80 characters. The allowed `action` values are `clear`, `scroll_up`, `scroll_down`, `page_up` and `page_down`. URLs must be literal HTTP or HTTPS addresses. Patterns, recursion, command templates and reserved controls such as Stop are rejected.

Only CLI, TUI, local text and positively addressed final speech can trigger aliases. An unavailable or denied match ends locally. The expanded operation still checks `[boundaries]`. Use exact desktop entry IDs on Linux, executable names on Windows and bundle IDs on macOS. Focusing requires one matching window.

## Why five roles (and why you only need one model)

DeskDive separates desktop automation into five independent roles under `[routing]`:

| Role | What it does | Built-in default (no model needed) |
| --- | --- | --- |
| `speech` | Turns voice into text or forwards realtime audio | `"disabled"` (or `"passthrough"` for realtime voice and screen models) |
| `brain` | Reads the goal and screenshot, plans the next step | `"disabled"` until configured for local reasoning |
| `decide` | Fast yes/no/choice guardrails (addressability, predicates) | `"local"` (built-in deterministic rules) |
| `motor` | Translates a target into pointer coordinates | `"direct"` (direct coordinates, zero CUDA) |
| `verify` | Checks whether an action changed the expected screen/window state | `"os"` (instant OS predicate checks, zero CUDA) |

You can reuse one provider across multiple roles and override `model` per role:

```toml
version = 2

[providers.shared]
kind = "deepseek-chat"
endpoint = "https://api.deepseek.com"
api_key_env = "DEEPSEEK_API_KEY"
credential_name = "work"
thinking = false

[routing]
speech = "disabled"
brain = { provider = "shared", model = "deepseek-chat" }
decide = "local"
motor = "direct"
verify = { provider = "shared", model = "deepseek-reasoner" }

[control]
task_kind = "run"
model_timeout_secs = 60

[ui]
locale = "en"
hud_scale = 1.0
```

## Explicit model IDs (no hidden stale defaults)

Generic and local provider kinds do **not** silently inject hardcoded legacy model IDs. Set `model = "<your-model-id>"` explicitly (on `[providers.<name>]` or per role inside `[routing]`) for:

- `openai`, `openai-compat`, `openai-compatible`, `openai-responses`
- `anthropic`
- `gemini-http`
- `ollama`
- `openai-transcribe`
- `cerebras`
- `sglang-omni`, `openai-grounding`

If `model` is omitted on these kinds, DeskDive returns a configuration error. Official single-protocol endpoints keep aligned defaults: `deepseek-chat` -> `deepseek-chat`, `gemini-live` -> `gemini-4-live`, and `qwen-omni-realtime` -> `qwen3.8-omni-flash-realtime`.

## Storing API keys privately

Use environment variables (`DEEPSEEK_API_KEY`, `GEMINI_API_KEY`, `DASHSCOPE_API_KEY`, `OPENAI_API_KEY`, `ANTHROPIC_API_KEY`) or DeskDive's owner-only credentials store (`~/.config/deskdive/env`, `chmod 600`):

```sh
# Preferred: reads one secret from stdin (never appears in process argv)
printf '%s\n' "$DEEPSEEK_API_KEY" | deskdive credential set work

# Inspect stored key names (values are never printed)
deskdive credential list
```

Local loopback endpoints (`127.0.0.1`, `localhost`) skip API keys unless you explicitly set `api_key_env` or `credential_name`.

## Pacing, grounding and HUD settings

The [options reference](#options-reference) covers task kinds and boundaries. Other `[control]` fields adjust how the desktop reacts.

- `grounding_space` sets the coordinate units for an `openai-grounding` motor. Choose `"pixel"` for zero-based pixels in the image sent to the model, `"normalized"` for values from 0 to 1, or `"norm1000"` for integers from 0 to 1000. Leave it unset to use the adapter's default. DeskDive maps the returned point from the delivered image to the desktop once.
- `pacing` defaults to `"standard"` for human-readable motion. `"fast"` minimizes the pre-click pause. `"calm"` adds a 300 ms guard before clicking. After the guard, DeskDive cancels the click if it cannot read the pointer position or the pointer is at least 3 pixels from the target.
- `wayland_monitor` defaults to `false`. It enables read-only evdev monitoring for physical interruption tracking on Linux Wayland.
- `wayland_input` defaults to `false`. Opt-in gate for Wayland RemoteDesktop portal input experiments; remains hardware-gated without verified Hold release on the target compositor.
- `wayland_restore_token` defaults to `false`. It permits storing only the ScreenCast selection token privately so repeated Wayland captures can reuse the chosen screen. It grants no input rights.

### Voice capture timing and wake words

Under `[control]`, optional voice settings govern local speech segmentation and wake-word gating:

- `microphone` selects an input by its exact ID from `deskdive doctor --list-microphones`. Use a nonempty string with no leading or trailing whitespace or control characters. Spaces inside the ID are allowed. Omit the field for the system default. An unavailable or ambiguous ID fails explicitly. Run `deskdive doctor --test-microphone` to check the configured input locally.
- `wake_enabled`: `false` by default. When `true`, spoken commands must start with one of `wake_words` before being forwarded to the Brain, and raw audio passthrough to audio-capable Brains is disabled.
- `wake_words`: `[]` by default. Required and must be non-empty when `wake_enabled = true`; entries cannot be blank or contain literal credentials.
- `early_asr_ms`: `250` by default (milliseconds; must be `<= min_silence_ms`). Pause threshold at which a controlled HTTP transcriber (`openai-transcribe`) may send an early preview before the utterance commits.
- `min_silence_ms`: `600` by default (milliseconds; must be `>= early_asr_ms`). Trailing silence required to commit an utterance on a controlled HTTP transcriber. When `[control.speech_eot]` predicts an incomplete turn, the silence window can extend up to `2 * min_silence_ms`.
- `min_speech_ms`: `100` by default (milliseconds; must be `>= 1`). Minimum voiced duration required before starting an utterance, filtering brief isolated noise bursts.

**Wake-word matching rules:**
- Matching checks the start of the transcript after trimming leading whitespace, case-insensitively for ASCII wake words.
- ASCII wake words require a boundary after the word (end of text, whitespace, or an ASCII or fullwidth comma, colon or exclamation mark) so `"Dive"` does not match `"Diver"`. Non-ASCII wake words match as a direct prefix without requiring a space.
- If multiple entries match, the longest wake word wins and the matched prefix plus trailing separators are stripped before execution. Spoken `stop` / `cancel` cues during an active turn still work with or without a wake word.

**Local transcription requirement:**
- When `wake_enabled = true`, DeskDive refuses to stream raw microphone PCM to remote speech endpoints (`"Wake words require local transcription"`). Pair `wake_enabled = true` with a loopback HTTP transcriber (`127.0.0.1`, `::1`, or `localhost`, such as `whisper.cpp`, `faster-whisper`, or `LocalAI` using `kind = "openai-transcribe"`).
- If `[control.speech_eot]` is also configured with `wake_enabled = true`, its `endpoint` must likewise resolve to a loopback host (`127.0.0.1`, `::1`, or `localhost`).

### HUD and language

Set the following fields under `[ui]`.

- `locale`: `"en"`, `"zh-cn"`, `"ja"`, `"ko"`, `"es"`, `"pt-br"`, `"ru"`, `"de"`, `"tr"`
- `hud_style`: `"pill"`, `"companion"`, `"tray-only"`
- `hud_anchor`: `"top-left"`, `"top-right"`, `"middle-left"`, `"middle-right"`, `"bottom-left"`, `"bottom-right"`
- `hud_scale`: `0.5` to `3.0`
- `hud_monitor`: optional display identifier pinning HUD placement independently of the captured display. Can be overridden per invocation with `--hud-monitor <ID>`.
- `share_annotations`: `false` by default. On Windows, allows only the separate non-interactive passive annotation layer to be shared when display affinity exclusion is effective. Pill, Panel, Canvas, PlanPreview, and REC remain excluded.

CLI HUD overrides (per invocation):
- `--hud auto`: falls back gracefully without failing when no overlay surface is available (disclosed in host status).
- `--hud-monitor <ID>`: overrides `[ui] hud_monitor` for the invocation.
- `--locale`, `--hud-style`, `--hud-anchor`, `--hud-scale`, `--hud-top-offset`, `--skin`.

## Privacy, Boundaries, Surface, Frame Tap, Events, Companion, and Voice Output

These optional tables reject unknown keys. See the [options reference](#options-reference) for defaults and [boundary rules](#boundary-rules-in-toml-v2) for target matching. Configure only helpers you trust.

```toml
[surface]
source = "native"

# Set source to "external" and uncomment the adapter to use its frames.
# [surface.external]
# program = "/path/to/surface-adapter"
# args = []
# allow_control = false
# allow_text = false

[frame_tap]
enabled = false
max_fps = 15

[session_events]
enabled = false

[logging]
level = "warn"
format = "text"
max_file_bytes = 2097152
# file = "daemon.log"

[companion]
enabled = false
allow_prompts = false
voice_gate = false
allow_pointer_hint = false

[voice_output]
enabled = false
# endpoint = "https://..."
# model = "..."
# voice = "..."
# sample_rate = 24000
```

- `[privacy]` enforces an independent Observation Allowlist (`allowed_apps`, `allow_desktop`, `allow_primary_taskbar`) alongside `excluded_apps`. Exclusions always override inclusions, desktop and primary taskbar each default off, and unverified identity or incomplete Wayland window coverage fails closed.
- `[control] default_capture_source` defaults to `"foreground_display"` (selecting the display with the largest physical-pixel overlap with the foreground window when `monitor_id` and `roi` are omitted). Set `"full_desktop"` or pass explicit `full_desktop = true` / `monitor_id` to override. Display switches invalidate prior targets even at identical dimensions.
- `[control] audio_topology` defaults to `profile = "unknown"` (conservative echo suppression). Only explicit `profile = "isolated"` matched to verified active `verified_input_id` and `verified_output_id` bypasses energy-based echo suppression; emergency stop always runs before echo filtering.
- `[control] visual_history` selects one memory-only low-detail ring (`"luma"` at `256x160` 15 FPS default, `"i420"` at `256x160` 12 FPS, or `"off"`, `<= 4 MiB` total, `<= 5 s` TTL, immediately revoked and scrubbed on privacy change, pause, reset, or rebinding). `[control] color_change_detection` (default `false`) enables advisory equal-luma tile color change detection.
- `[control] visible_reply_bytes` defaults to `32768` (`2000` to `262144` UTF-8 bytes) independently of the token budget for recent turns. The Decider sees at most 2,000 characters of complete history entries.
- `[frame_tap] max_fps` accepts 1 to 30 and defaults to 15. Sharing stops on unverified exclusion, protected entry, pause or stop.
- When events are enabled, run `deskdive events --jsonl --after <sequence>` to read the [Schema 1 event stream](./session-events.md).
- `[logging]` accepts per-domain levels such as `"warn,control=debug"`, `format` as `"text"` or `"jsonl"` and an optional `file`. Use `--log`, `--log-format` or `--log-file` for one invocation. A valid `RUST_LOG` overrides the level filter. Read rotated logs with `deskdive daemon logs`.
- `[companion]` controls companion prompts, voice gating and pointer hints. Physical takeover and F8 always supersede companion hints.
- `[voice_output]` enables optional `/v1/audio/speech` PCM synthesis for committed final replies. It stays silent when the Brain itself emits audio.

## Provider-level options (`[providers.<name>]`)

- `timeout_secs`: optional positive integer (`>= 1`).
- `vision_max_edge`: optional positive pixel limit (`>= 1`); HTTP Brain defaults to `1280` without upscaling.
- `vision_detail`: optional image detail (`auto`, `low`, `high`, or `original`); Gemini Live uses high resolution for omitted, `auto` or `high`, low for `low` and omits `mediaResolution` for `original`.
- `voice`: optional [preset voice](https://ai.google.dev/gemini-api/docs/live-api/capabilities#change-voice-and-language) for Gemini Live replies, such as `"Kore"`. Set it on the provider bound to `brain`. Gemini HTTP and Gemini Decisions reject it.
- `reasoning_effort`, `thinking_budget`, `thinking`: optional thinking controls for Gemini Live and Gemini HTTP. Leave all three unset for the model default, or choose one that your model supports. `reasoning_effort` (`minimal`, `low`, `medium`, `high` or `xhigh`) sends `thinkingLevel`. `thinking_budget` sends `thinkingBudget` in tokens, where `-1` lets the model decide and `0` requests no thinking. On its own, `thinking = true` or `false` sends a budget of `-1` or `0`. [Supported values](https://ai.google.dev/gemini-api/docs/thinking#thinking-levels) depend on the model: `gemini-live-1` and `gemini-4-live` support neither budgets nor `xhigh`, so use only `reasoning_effort` up to `high` there.
- `temperature` (`0` to `2`), `top_p` (`0` to `1`): optional sampling values sent only to Gemini Live and Gemini HTTP. A Gemini HTTP `decide` route uses `temperature = 0` when it is unset.
- `http_headers`: optional map of non-secret public HTTP headers sent on HTTP model and transcription requests only (never on proxy handshakes or WebSocket upgrades).
- `transcription_language`: optional BCP 47 tag sent only on Speech transcription requests, independent of `[ui] locale`.
- `supports_store_false`: opt-in confirmation that a Responses endpoint actually honors `store: false` for client-managed replay (unverified endpoints refuse replay).
- `tools`: explicit toggle for conversational mode (`tools = false` disables tool execution routes).
- `strict_confirmed_playback`: when `true`, fails configuration unless the provider supports confirmed playback timing (`PlaybackPrecision::Confirmed`).
- `[providers.<name>.lifecycle]`: optional capability declarations (`install_snapshot`, `drain`, `frame_delivery`, `pointing`, all `false` by default) for realtime/lifecycle endpoints. See [`realtime.md`](./realtime.md).
- `[providers.<name>.cache]`: optional prompt caching fields (`prompt_cache_key`, `anthropic_breakpoint`, `gemini_prefix`, `cache_prompt`, `id_slot`, `keep_alive`).

Ollama Cloud credentials: only HTTPS requests targeting `ollama.com` resolve the default Ollama Cloud API key; HTTP, localhost, custom endpoints, and lookalike hostnames never receive a default cloud key unless `api_key_env` or `credential_name` is set explicitly.

## Optional local recording, screenshots, watch, and EOT

- `[recording]` (human-initiated only via CLI/TUI/popover; never exposed to AI models or MCP): `output_dir`, `include_hud` (`true` by default), `max_disk_mb` (optional cap; old recordings are never auto-deleted).
- `[screenshots]` (Still Export, off by default): set `dir` to enable one clean frame export per turn via `save_screenshot` in `run` tasks. Paths and image bytes never enter model feedback or memory.
- `[watch]`: optional passive monitor (`enabled = false`, `interval_ms = 2000`, `allow_remote = false`, optional `max_calls`, `condition`).
- `[control.speech_eot]`: optional external HTTP end-of-turn sidecar (`enabled = false`, optional `endpoint`, `timeout_ms`, `threshold`).

## Network proxies

Model HTTP requests and WebSocket upgrades honor `HTTP_PROXY`, `HTTPS_PROXY`, `ALL_PROXY` (and lowercase variants) plus `NO_PROXY`, supporting `http://` CONNECT tunnels and `socks5://` / `socks5h://` proxies. When no explicit proxy rule applies, system proxy settings are consulted on macOS and Windows. A failed WebSocket tunnel is never retried directly. Unsupported proxy schemes fail cleanly without leaking credentials. Provider-configured `http_headers` are never attached to proxy handshakes or WebSocket upgrade requests. Default `doctor` and `provider test` probes connect directly without authentication headers. Use `doctor --auth` to check active routes through the configured transport with their credentials.

## Upgrading from v1 and v0.3

DeskDive reads v1 and v0.3 settings and warns when it converts retired fields. Legacy `execution_mode = "step_confirm"` becomes `task_kind = "plan"`, which previews actions without sending input. Invalid types, conflicting fields and embedded credentials still block migration. Preview the changes before writing the file.

```sh
# Preview the exact unified diff without modifying anything
deskdive config migrate --preview

# Apply the migration after saving a private backup
deskdive config migrate --apply
```

Run `deskdive config show --json` afterwards to verify the resolved providers, task kind, and boundary rules.
