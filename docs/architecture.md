# Architecture and Extension Guide

DeskDive `v0.6.0` organizes the codebase into decoupled layers with unified execution lineage, explicit capability negotiation, and strict isolation between clean observations, human supervision, and external adapters.

## System overview

```mermaid
flowchart TB
  subgraph E["1. Entry Points"]
    UI["deskdive ui\n(Wizard + 4-view TUI)"]
    CLI["CLI commands\n(incl. events --jsonl, --json)"]
    MCP["deskdive mcp / connect\n(Persistent client registration)"]
    HUD["Native HUD & Tray\n(Pill, Companion, PlanPreview, AnnotationLayer)"]
  end

  subgraph C["2. Resident Daemon, Host & Boundaries"]
    IPC["Local IPC v2\n(Private Unix socket / SID-locked Named Pipe)"]
    HOST["ExternalHost & ExternalTask\n(Idempotency, ObservationViewport, priority Release)"]
    CLAIM["DesktopClaim per display server"]
    AGENT["Foreground agent process"]
    OWNER["Owner / Authority / Boundaries / Motion\n(Task/Utterance lineage, Bounded Hold, Soft Preemption)"]
    EV["SessionEventStream\n(Schema 1, default off)"]
  end

  subgraph M["3. Five-Role Inference & Session Context"]
    CTX["SessionContext\n(Append-only prompt epochs, handover projections)"]
    CAT["Catalog & RoutePlan\n(version = 2 TOML, 0600 credentials)"]
    EX["Bounded HTTP & Realtime WebSocket\n(FrameDelivery barrier, VoiceOutput)"]
  end

  subgraph S["4. Surfaces & Supervised Helpers"]
    X11["Linux X11\n(MIT-SHM, XTest, XI2, AT-SPI2)"]
    WL["Linux Wayland\n(ScreenShot2 / Portal, layer-shell)"]
    MAC["macOS\n(ScreenCaptureKit, CGEvent, AX, Vision, AppKit)"]
    WIN["Windows\n(Win32, UIA Job Object helper, DWM, ShellExecuteExW)"]
    EXT["ExternalSurface\n(Fixed gestures, RGB3/I420/JPEG/REPT)"]
    TAP["Frame Tap & Recording\n(Default off, clean-only, revocable)"]
  end

  E --> IPC --> HOST --> CLAIM --> OWNER
  OWNER -->|Selected prompt| AGENT
  AGENT -->|Bound callback| HOST
  AGENT -->|Optional loopback relay| EX
  OWNER -->|Latest eligible shell result| CTX
  OWNER --> EV
  OWNER --> CTX --> CAT --> EX
  OWNER --> S
  HUD --> OWNER
```

## Core architectural boundaries

1. **Entry points (`src/cli/`, `src/tui/`, `src/mcp.rs`, `src/connect/`, `src/overlay/`, `src/tray/`)**
   All human and agent surfaces route through the same host and daemon contracts. `deskdive connect` uses a compiled host descriptor table with shared leading UTF-8 BOM handling and atomic replacement (preserving BOM bytes on edited files). `src/overlay/` separates `AnnotationLayer` (retained bounds across repaints and monitor switches, normalized rectangles, optional hover-clear, `PointerHint` rings) and independent HUD monitor selection (`[ui] hud_monitor` / `--hud-monitor`) from control authority. Guide mode renders annotations with zero desktop execution.

2. **Resident daemon, external host, and idempotency (`src/daemon/`, `src/host/`)**
   `RuntimePaths` resolves once after display selection. A local X11 Owner takes a shared account lock and an exclusive server lock. All screens on that server share a listener and logs. Other sessions take the exclusive account lock. Changing `HOME` cannot create another ownership domain. IPC v2 uses a private Unix socket or a Windows named pipe restricted to the current user. `ExternalHost` separates explicit persistent client registration (`RegisterClient` / `RetireClient`) from short-lived IPC requests, coordinates `ExternalTurn` lifecycles, preserves canonical mutation idempotency (`GetResult`), exposes `HostCapabilities` (including `SurfaceCapabilities` and `semantic_only`), and issues priority scoped `Release` / `ReleaseAll` without queueing behind an active Hold.

3. **Unified task lineage, boundaries, and control (`src/control/`)**
   `Owner`, `Authority`, `PolicyGate`, and `Motion` decouple autonomous `Task` execution from individual `Utterance` turns (`turnComplete` / `response.done` never end a task; only the `finish` tool, task-kind completion rules, user stop, or task deadline ends it). Every step tracks `ProposalOrigin`, `StepRef`, `EvidenceRefs` (`EntryEvidenceRef` closed enums), and a 5-state `DispatchDisposition` (`not_dispatched`, `already_satisfied`, `dispatched`, `partial`, `uncertain`) separate from adapter receipt, application settlement, and post-action verification.
   - [Task kind (`run`, `plan`, `guide`) and explicit boundaries](configuration.md#task-kinds-and-boundaries) replace legacy review policies. [Pacing](configuration.md#pacing-grounding-and-hud-settings) controls pointer speed and the pause before a click.
   - `PolicyGate` evaluates `[boundaries]` rules (`private_apps`, `blocked_apps`, `blocked_regions`, `only_apps`, `open_url_hosts`, `blocked_actions`, `protect_password_managers`) and independent `[privacy]` observation visibility before actuation while leaving cleanup, `Release`, and `Stop` unblocked.
   - An [explicit workflow](./host-protocol.md#guarded-desktop-workflows) pins the surface, display layout and foreground window before the first step. Each effect needs fresh evidence and shares one deadline.
   - A Hold lasts 1 to 10,000 ms within the negotiated limit. The Owner renews a 60 ms lease every 25 ms. Cancellation, expiry and takeover start release independently of inference.
   - `Timed Action Block` accepts `1-3` steps with nondecreasing monotonic offsets and immutable expiry deadlines, re-admitting each step and discarding remaining steps without replay on expiry or cancellation.
   - `Soft Preemption` distinguishes `Superseded` (`committed_redirect`, `scene_invalidated`) from `Paused` (`PauseId` bracketing) so committed redirects keep the original task deadline without inventing a physical pause.
   - Live effect-edge preflight checks target/hit/focus evidence right before press edges. Physical takeover (`Physical`) runs strictly during active actuation intervals (`InputUse::Actuating`), beating companion hints (`PointerHint`, `RegionPointerHint`), synthetic inputs (`Synthetic`), and external injected input (`ExternalInjected`). Emergency stop works via double Escape, HUD `Stop`, `deskdive stop`, or Unix `SIGUSR1`.

4. **Session context, five-role inference, and realtime sync (`src/context/`, `src/models/`, `src/config/`)**
   `Owner`-managed `SessionContext` maintains typed task state, objectives, and pinned anchors outside append-only prompt epochs, projecting role-specific handovers without leaking raw rasters or adapter payloads. `Catalog` resolves `deskdive.toml` (`version = 2`) into a `RoutePlan` across bounded HTTP (with bounded temporal multi-frame bursts) and interactive WebSocket exchanges (with explicit `finish` and separate recovery limits). An optional memory-only `Ephemeral Visual History` ring (`<= 4 MiB`, `<= 5 s`, `luma` / `i420` / `off`, zeroized on revoke) supports short-horizon motion checks without disk persistence. Realtime adapters enforce `ImagePrerequisite`, recipient-specific `FrameDelivery` barriers (1 s fallback without blocking voice interruption), local-first cancellation, per-recipient adaptive pacing, verified `supports_store_false` client replay, and optional `/v1/audio/speech` `VoiceOutput`.

5. **Surfaces, framing, semantic snapshots, and supervised helpers (`src/desktop/`, `src/surface/`, `src/subprocess/`)**
   - `ObservationIndex` and `ObservationViewport` track up to 64 pixel-free observation records and up to 16 half-open `ViewRegion` tiles with integer rounding for both pixel-center projection and half-open crop coverage, rejecting stale or expired contexts (`stale_context`, `observation_expired`, `stream_stalled`).
   - Shared local frame records (`src/surface/frame.rs`) carry MessagePack metadata plus `RGB3`, `I420`, `JPEG`, or `REPT` payloads under a 32 MiB per-session budget with a 1-in-flight / 1-successor mailbox per recipient.
   - `ExternalSurface` binds one exclusive surface (`ExternalCapture` or opt-in `ExternalControl` with fixed gestures only, zero dynamic ops, `<= 4 KiB` read-only feedback, `SceneInvalidated`, and `ExternalOperator` signals).
   - Default-off `Frame Tap` shares clean excluded frames only when HUD visibility and exclusion coverage are verified, revoking immediately on protection, pause, takeover, or stop.
   - `src/subprocess/` supervises external evaluators, UIA helpers, and external surface adapters with `env_clear()` allowlists, Unix process groups, or Windows suspended Job Objects (`JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`), bounded I/O, and clean reaping.
   - Fault-contained semantic snapshots (`src/desktop/semantic/`) separate `snapshot` from `focused_entry` across X11/Wayland AT-SPI2 (`zbus`, compiled out only when neither `tray` nor `wayland` features are enabled), macOS bounded AX worker, and Windows out-of-process UIA helper. `[privacy] excluded_apps` rejects excluded or unidentified windows before semantic reads or crops.
   - Operator recording (`src/recording/`, defaulting to `include_hud = true`) and Still Export (`src/screenshots.rs`) remain completely separate from clean-only `Frame Tap`, AI observations, and memory.

6. **Passive event stream, operational logging, and private storage (`src/session_events/`, `src/logging/`, `src/private_fs/`, `src/telemetry/`)**
   When `[session_events] enabled = true`, `LocalSessionEvents` emits Schema `1` read-only `SessionFact` records (15 variants including `InputStateChanged` and `Gap`) while excluding rasters, raw commands, key identities, region labels, and adapter payloads. Operational logs (`src/logging/`) run off a bounded background writer with redaction, rotation, domain filters (`--log` / `[logging]`), and diskless fallback (`max_file_bytes = 0` or `stderr` defaults for management commands). Secrets live in environment variables or `0600` / native Win32 ACL storage (`src/private_fs/`) with `zeroize` buffer clearing on drop. Realtime barge-in recovery allows bare `Inspect` and `Wait` rebinding (`src/control/owner/dialogue.rs`), and Wayland physical takeover tracks clickpad buttons and slow motion rings (`src/control/owner/intervention.rs`).

## Foreground prompt routing

Local controls, literal dictation and authorized aliases take precedence. One Owner runs the native Brain, a direct agent or a relayed agent at a time. Each desktop-enabled agent needs a fresh MCP binding. The loopback relay shares the native HTTP spending limit and charges each attempt once as Brain usage. Missing usage stays unknown.

When the agent finishes, the Owner replaces the previous shell result and refreshes the native HTTP context. Only an eligible, sanitized reply can appear as quoted reference text, capped at 2,048 UTF-8 bytes. Revoked content and opaque agent history stay out of the reply. The result never enters persistent memory.

The HUD receives a destination selector and only its own bounded terminal replies. The optional speech line is transient. Recording that might include it must wait for the HUD to clear it. Optional Vision rows travel with their requesting client's image and never enter execution evidence.

## Where to extend DeskDive

| Task | Primary files |
| --- | --- |
| Add or adjust a model provider protocol | `src/models/catalog.rs`, `src/models/brain/`, `src/models/exchange/` |
| Add a local decision or verify backend | `src/models/decider/`, `src/models/verify/`, `engine/vlx/` |
| Adjust execution lineage, policy, or Hold | `src/control/lineage.rs`, `src/control/policy.rs`, `src/control/hold.rs`, `src/control/owner/` |
| Extend external host IPC or MCP dispatch | `src/host/external.rs`, `src/host/external/`, `src/mcp.rs`, `src/daemon/server.rs` |
| Implement an external surface adapter or frame format | `src/surface/external.rs`, `src/surface/frame.rs`, `src/surface/pacing.rs`, `src/surface/tap.rs` |
| Adjust supervised subprocess containment | `src/subprocess/mod.rs`, `src/subprocess/unix.rs`, `src/subprocess/windows.rs` |
| Fix semantic snapshot providers | `src/desktop/semantic/atspi.rs`, `src/desktop/semantic/ax.rs`, `src/desktop/semantic/uia.rs` |
| Fix platform desktop or overlay backends | `src/desktop/{x11,wayland,macos,win32}/`, `src/overlay/` |
| Adjust CLI, TUI, or host config registration | `src/cli/`, `src/tui/`, `src/connect/` |
| Update 9-locale UI copy | `src/i18n/catalog.rs`, `src/ui_copy.rs` |

See also [`host-protocol.md`](./host-protocol.md), [`realtime.md`](./realtime.md), [`session-events.md`](./session-events.md), [`windows.md`](./windows.md), [`macos.md`](./macos.md), and [`wayland.md`](./wayland.md).
