# Host Protocol, ExternalSurface, and Companion Reference

DeskDive's IPC v2 protocol connects persistent external clients (such as MCP hosts or local orchestrators), headless runners, companion UIs, and exclusive `ExternalSurface` adapters to the single-writer `Owner`.

## 1. Persistent client lifecycle and `ExternalRequest`

Short-lived IPC requests do not define client identity. External hosts register explicitly via `RegisterClient`, receive `ExternalReply::Registered(HostCapabilities)`, and clean up with `RetireClient`. All 64-bit identifiers (`RequestId`, `ViewId`, `surface_id`, `binding_generation`, `sequence`, `turn_id`, `proposal_id`, `report_id`) serialize as **decimal strings in JSON** and native integers in MessagePack.

`ExternalRequest` variants (`snake_case`, `deny_unknown_fields`):

| Variant | Purpose |
| --- | --- |
| `register_client` / `retire_client` | Allocate or retire a `ClientId` scope. |
| `capabilities` | Query live runtime and backend capabilities without opening a turn. |
| `bind_shell` | Bind a foreground agent shell session to the active `Owner` runtime. |
| `legacy_submit` | Submit a legacy compatible prompt request through the Owner admission path. |
| `begin_turn` / `take_command` / `finish` | Coordinate `ExternalTurn` lifecycle (`Working`, `Executing`, `Reviewing(ReviewId)`, `Finished`, `Cancelled`). Grants and approvals always stay with `Owner`. |
| `observe` | Capture image + `ObservationViewport` (`include_image` defaults to `true`). Setting `include_image: false` requests a semantic-only `SemanticSnapshot` where supported and **rejects** `monitor_id`, `roi`, `max_size`, and `since_observation_id`. |
| `crop` | Request a region crop from an existing `ObservationRef` (retains original raster before delivery scaling). |
| `annotate` | Update Guide-mode `AnnotationLayer` with zero execution authority. |
| `act` | Submit `ExternalAction` (`update`, guarded `workflow` or bounded `hold`) bound to `ObservationRef`, `CoordinateSpace`, and `SubmitOptions`. |
| `release` / `release_all` | Priority scoped release of one `StepRef` or all held inputs. Never queues behind an active Hold. |
| `wait` / `verify` | Wait up to `duration_ms` or run verification for a `StepRef`. |
| `get_result` | Look up canonical mutation state (`pending`, `in_flight`, `begun`, `command`, `submitted`, `completed`, `refused`) by `RequestId`. |
| `companion` | Send sequenced `CompanionSignal` hints (never grants approval). |
| `read_session_events` | Read Schema `1` `SessionEvent` records after cursor `after`. |

`ExternalReply` returns `workflow` (a submission receipt plus ordered checkpoint images), `registered`, `acknowledged`, `image` (`ObserveResult` + `ObservationViewport`), `semantic` (`SemanticSnapshot`), `result` (`RequestState`), `status` (`SecondaryStatus`), or `events` (`Vec<SessionEvent>`).

## 2. `HostCapabilities`, `SurfaceCapabilities`, and `action_admission`

`HostCapabilities::for_client(client)` negotiates capabilities down from `Owner` and the bound surface:

- `surface`: `SurfaceCapabilities { kind, binding_generation, gestures, max_hold_ms, frame_formats, regions }`.
- Note: `max_hold_ms` is the immutable internal ceiling (capped at `1000`; `0` when Hold or priority `Release` is unavailable).
  - `kind`: `native`, `external_capture`, or `external_control`.
  - `gestures`: `{ move, click, drag, scroll, key, hold, text }`.
  - `max_hold_ms`: capped at `1000` (`0` when Hold or priority `Release` is unavailable).
- `operations` (`HostOperations`): `observe`, `semantic_only`, `crop`, `annotate`, `act`, `release`, `wait`, `verify`, `get_result`, `external_turn`, `take_command`, `companion`, `read_session_events`.
  - `workflow_v1` enables guarded workflows on a capable native host. `desktop_post_v1` enables extended automatic post-action images. Treat absent flags as false.
  - `semantic_only` is enabled only when `observe` is true and `kind == native`.
  - On `external_capture`, `gestures` are cleared and `act`, `release`, and `action_admission` are forced to `false`.
- Top-level flags: `intervention`, `confirmation`, `preflight`, `client_scope`, `action_admission`, `text_entry`.

Headless `run` mode keeps `observe`, `act`, and `release` available as supported by the surface. Emergency stop remains available through double Escape (when physical input monitoring is active), `deskdive stop`, or Unix `SIGUSR1`.

### Handoff status in IPC v2

IPC v2 preserves the optional read-only compatibility field `review: Option<ReviewStatus>` on **`SupervisionStatus`, `HostCapabilities` and `SecondaryStatus` only** for older clients, while internal control reads `HandoffStatus` (`handoff_ready`, `local_resume_required`). A sender may omit it. Missing status means **unknown**, including on older daemons. Never infer unrestricted access or permission to resume from an absent field.

| Field | Wire meaning |
| --- | --- |
| `handoff_ready` | Optional boolean. `false` means wait for capture and sharing to stop. `true` means manual entry is ready. `null` means no handoff is in progress. |
| `local_resume_required` | When true, an IPC client cannot resume the session until local protected handoff clears. |
| `app_scope` | Compatibility summary describing configured boundary app lists (`unrestricted`, `denylist`, `allowlist`, or `allowlist_and_denylist`). |

Read current status after a task-kind change, takeover, pause or Resume. The summary omits rule lists, window titles, commands, images and credentials.

`StatusCurrent` can also include `handoff_stop_failed` and native `capabilities`. A missing field means unknown. Legacy `Status` keeps its existing shape. Set `--review-policy <standard|reduced|unattended>` at [local Owner startup](./cli-and-tui.md#choosing-review-at-owner-startup). An attached host inherits that choice. MCP rejects review overrides in tool arguments, including nested ones, with JSON-RPC `-32602`. Neither an adapter nor a companion can confirm or resume on the operator's behalf.

An Unattended pause disarms to Standard. A protected-entry handoff must first reach `handoff_ready: true`. Both require a verified physical HUD Resume or the Owner's local interactive console. Reconnecting, session reset and IPC Resume cannot satisfy that requirement. MCP `session_resume` is a read-only check.

## 3. Canonical mutation idempotency

Mutations (`BeginTurn`, `TakeCommand`, `LegacySubmit`, `Annotate`, `Act`, `Release`, `Finish`) compare exact normalized `CanonicalMutation` payloads within `(instance, session, client, turn)`. Replaying an identical `RequestId` returns the existing `RequestState` without double-dispatch; reusing a `RequestId` with a different payload returns `idempotency_conflict`.

### Guarded desktop workflows

Use the existing `desktop_act` tool after receiving a full, uncropped observation. Supply exactly one of `action`, `update` or `workflow`. A workflow requires a decimal-string `request_id`, `source_normalized` coordinates and automatic post-action handling. The latter two are defaults. Unknown properties are rejected. Example tool arguments follow.

```json
{
  "request_id": "42",
  "coordinates": "source_normalized",
  "workflow": {
    "steps": [
      {"move": {"target": {"point": {"x": 0.4, "y": 0.6}}}},
      {"wait": {"ms": 150}},
      {"scroll": {"target": {"point": {"x": 0.4, "y": 0.6}}, "delta": -2}}
    ],
    "checkpoints": [2]
  },
  "return_observation": true
}
```

The host checks the same surface binding, display layout, source bounds, foreground identity and outer window geometry throughout. A pointer step must also hit that window. Losing the pin stops the remaining steps. Native Wayland cannot supply this guarantee. The Owner checks policy, app exclusions, protected entry and review at each step.

| Limit | Value |
| --- | --- |
| Steps | 1 to 12, with at least one effect. Use `move`, `click`, `scroll`, `type_text`, `press_key` or `wait`. |
| Clicks and scrolling | 1 to 3 clicks per step. Nonzero scroll delta from -20 to 20. |
| Text and keys | 256 Unicode scalars across all text steps. One to eight nonblank keys per chord. |
| Wait | Up to 1,000 ms each and 2,000 ms total. |
| Canonical request | 16,384 bytes including backing slots. |
| Deadline | Earliest of turn expiry, grant expiry and 12 seconds after acceptance. Review, waits, capture and encoding count. |

`run` tasks execute workflow steps within explicit `[boundaries]` and `[privacy]` rules. `guide` refuses workflows. `plan` returns a plan with no dispatch or images. Query `session_status` with `get_result` and the same ID for settlement. Finish is unavailable while work is pending.

`checkpoints` accepts up to three strictly increasing, one-based step numbers before the final step. The example requests one checkpoint after the wait and a separate final image. Checkpoints are independent of `return_observation` and appear only on first delivery. Each JPEG has a limit of 786,432 bytes and a 100 ms encoding budget. At most four images travel in a reply. If the final image is unavailable, check `observation_error` and request a fresh observation. Do not repeat an action to recover an image. A lookup cannot replay or recapture them. Only a newly captured, delivered final image can become the next implicit target. Review, protected entry, exclusion, revocation and handoff suppress image delivery.

### Post-action options

`return_observation` defaults to false. MCP callers can request a fresh image for move, click, scroll, drag, text, key, an actuating block or a workflow. Wait-only requests, inspect, overlays, hold, release and semantic actions cannot request this image. After a crop, obtain a full observation before requesting an automatic image or a workflow. Use `desktop_observe` with `roi` for another crop.

`post_action = "client_managed"` is limited to point moves, clicks and scrolls. It skips optional verification while retaining intervention, boundary and progress checks. A client can still ask for an image on these actions.

### Foreground agent requests

With `shell_v1` in `StatusCurrent`, select a configured profile or pass an empty profile to select the local Brain. A caller generates a UUID for `Start` and uses the same ID for `Read` or `Cancel`. If the acknowledgement is lost, read the result without replaying Start. Only one terminal reply is retained until the next accepted start or reset. Status contains no reply text. A required callback must use the invocation's `mcp --attach-only` binding. An absent or stale Owner ends the callback.

#### Host and preset compatibility notes

- `deskdive connect <host>` configures the 7 supported MCP hosts (`claude-code`, `codex`, `gemini-cli`, `opencode`, `cursor`, `antigravity`, `github-copilot`).
- `dsh` has no `deskdive connect dsh` command; use it via the `agent_shell` preset or manual stdio MCP configuration.
- `cline` does not accept MCP desktop delivery in `agent_shell` and requires `desktop = "off"`.

## 4. `RefusalCode` and `PolicyDecision`

Exact `RefusalCode` values (`snake_case`):

- Admission & review: `confirmation_unavailable`, `input_unavailable`, `intervention_unavailable`, `protected_entry`, `entry_evidence_required`
- Freshness & preflight: `stale_target`, `stale_context`, `observation_expired`, `stream_stalled`, `preflight_unavailable`
- Policy & adapters: `policy_denied`, `policy_unavailable`, `surface_revoked`, `adapter_unavailable`, `helper_containment_unavailable`
- Protocol & delivery: `idempotency_conflict`, `result_unavailable`, `frame_delivery_unavailable`, `frame_delivery_timeout`

`PolicyDecision` evaluates to `pass`, `require_review { source, reason }` (`source`: `local_policy | entry_evidence | external_evaluator`; `reason`: `action_restricted | unknown_focus | evaluator_requested`), or `deny(PolicyReason)` (`app_not_allowed`, `url_host_not_allowed`, `action_not_allowed`, `identity_unavailable`, `protected_entry`, `entry_evidence_required`, `external_denied`, `evaluator_unavailable`, `expired`). Cleanup and key release bypass policy evaluation.

The [precedence rules](./configuration.md#precedence) combine verdicts as `Deny > RequireReview > Pass`. A local denial skips the evaluator. Explicit `review_actions` and evaluator reviews still require physical confirmation under Unattended. Each step of a block is checked separately. Earlier steps may have executed when a later step is refused.

The supervised evaluator receives one JSON line per request (up to 8 KiB) and returns one verdict, for example `{"verdict":"require_review"}` (up to 256 bytes). The deadline is at most 250 ms. Failure denies the effect. For `open_url`, `app` is `null` and `url_host` contains the hostname. The request omits the full URL and action payload. App rules cover window and app targets, including both drag endpoints. See [TOML v1 rules](./configuration.md#policy-rules-in-toml-v1).

## 5. `ObservationViewport` and `ViewRegion`

Every image observation carries an `ObservationViewport`:
- `view_id`, `source` (`ObservationRef`), `source_bounds` (`Rect`), `source_raster` `(u32, u32)`, `crop` (`Rect`, half-open in source raster pixels before delivery scaling), `delivered_raster` `(u32, u32)`, `topology_revision`, `layout_revision`, and up to `16` non-overlapping half-open `ViewRegion` tiles (`{ id, x, y, w, h, source_width, source_height }`).
- `CoordinateSpace` selects either `source_normalized` or `view_normalized(ViewId)`.
- Pixel centers project with inclusive endpoint integer rounding; crop coverage uses half-open ceil/floor integer rounding so partial edge pixels are never lost.
- Up to `64` pixel-free observation records stay indexed in `ObservationIndex` to detect `stale_context`, `observation_expired`, and `stream_stalled`.

## 6. `ExternalSurface` wire contract and local frame framing

An external surface binds exclusively via a lock file (`ExternalSurface::attach`) as either `external_capture` or opt-in `external_control` (`[surface.external] allow_control = true`, text separately gated by `allow_text = true`).

- **Fixed gestures only** (`SurfaceGesture`): `Move`, `Click`, `Drag`, `Scroll`, `Key`, `Hold`, and literal `Text` (no dynamic ops).
- **Control messages (`RuntimeMessage`)**: `describe`, `capture`, `dispatch`, `cancel { binding, step }`, `release_all`, `revoke`, `health_challenge`, `frame_ack`, `close`.
- **Adapter messages (`AdapterMessage`)**: `description`, `frame` (followed immediately by one binary `LocalFrame` record), `received`, `settled` (`AdapterSettlement`), `invalidated` (`SceneInvalidated`), `external_operator` (`binding`, `report_id`), `health_response`, `frame_ack`, `close`.
- **Read-only feedback cap**: `AdapterSettlement.feedback` is flat untrusted `BTreeMap<String, Scalar>` (`bool | number | string`), capped at **`4,096` bytes** and **`32` fields**.
- **Binary `LocalFrame` record (`src/surface/frame.rs`)**:
  - Header: `u32be length` (excluding itself), `u16be metadata_length`, MessagePack `FrameMetadata` (`<= 8 KiB`), 4-byte format tag (`RGB3`, `I420`, `JPEG`, or `REPT`), and payload (`<= 8 MiB`).
  - Limits: `MAX_PIXELS = 2,097,152`, `MAX_DIMENSION = 8,192`, `MAX_FPS = 30` (default `15`), shared per-session `FrameBudget = 32 MiB`.
  - Each recipient uses a `1`-in-flight / `1`-successor `FrameMailbox` with explicit `FrameAck::Delivered(seq)` or `FrameAck::Skipped(seq)`.
  - `REPT` references an acknowledged base sequence (`repeat_base`) with matching binding, bounds, dimensions, `layout_revision`, and `source_revision`. Passive frames keep observation ID `0` on the metadata struct and cannot establish a foreground repeat base; wire frame sequence IDs start at `1`.

## 7. `Frame Tap` sharing and revocation

Default-off (`[frame_tap] enabled = false`) local frame sharing emits clean excluded frames only when the HUD is visible and capture exclusion is verified. It revokes immediately and discards queued/repeat-base frames on protected entry, confirmation review, pause, takeover, or stop.

## 8. `CompanionSignal`, `PointerHint`, and IPC v2 error reporting

`CompanionSignal` (`snake_case`, `deny_unknown_fields`): `request_status`, `pause`, `stop`, `submit_prompt { text }`, `voice_gate_hint { open }`, and `pointer_hint(PointerHint)`.

`PointerHint` binds to `{ source, display_id, bounds, topology_revision, point, ttl_ms }` (TTL measured from local receipt, independent of the companion clock). Physical F8 and takeover always preempt companion hints. `SecondaryStatus` retains `state`, `pause_cause`, `error_pause` (omitted when false), `active`, `recording`, `microphone_active` and `pending_review`. The optional [`review` summary](#handoff-status-in-ipc-v2) is independent of whether a confirmation card is pending.

Local IPC remains at `IPC_PROTOCOL_VERSION = 2`. `DaemonStatus` exposes `prompt_report: true` so attached clients can send `PromptWithReport { text, nonce }` (matching the active daemon instance nonce) and receive both the terminal `CommandOutcome` and any typed `FailureDetail`, including when a terminal failure follows `AppliedUnverified`. Session status snapshots also expose `error_pause: bool`, distinguishing an error-triggered pause (when `pause_cause` is `None`) from an operator or physical takeover pause.

See [`session-events.md`](./session-events.md) for the read-only event stream and [`realtime.md`](./realtime.md) for interactive model synchronization.
