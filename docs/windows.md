# Windows Setup, UIA Helper, and Capture Isolation

DeskDive supports Windows 10 and Windows 11 (`x86_64`) with a current-SID-locked Named Pipe IPC endpoint, DPI-aware layered HUD rendering, supervised out-of-process UI Automation (UIA) reads, and native URL launching.

## Suspended Job Object helper supervision (`src/subprocess/windows.rs`)

External evaluators, external surface adapters, and the out-of-process UIA helper run under a Windows Job Object configured with `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`:

- Child processes start suspended, are assigned to the Job Object (`CreateJobObjectW` + `SetInformationJobObject` + `AssignProcessToJobObject`) before resuming, and run with a cleared environment allowlist.
- Closing or cancelling the supervisor terminates the entire job (`TerminateJobObject`), reaping both the leader process and any descendants holding stdout/stderr handles so pipe reads never hang.

## Out-of-process UIA semantic snapshot (`deskdive.exe --deskdive-uia-helper`)

To isolate COM/MTA stalls and protect sensitive fields, Windows semantic snapshots (`snapshot` and `focused_entry`) run inside a supervised helper invoked with `--deskdive-uia-helper`:

- Reads properties via `windows` `0.62.2` `GetCurrentPropertyValueEx` and checks unsupported attributes with `CheckNotSupported` (no manual COM vtable offset arithmetic).
- Separates `Unavailable` (helper/query unsupported or failed) from `Protected` (confirmed password or sensitive field) so privacy protection persists rather than collapsing into generic missing data.
- Enforces `[privacy] excluded_apps` using native process/window identity; untitled windows participate in app-exclusion coverage checks (an empty title alone does not reject the window when identity resolves cleanly).
- Semantic snapshots use a `1.5 s` helper budget on Windows so a real UIA walk can finish: on a two-monitor Windows desktop an 89-node snapshot took `250-300 ms` end to end, longer than the `250 ms` budget used for stateless probes, so every semantic-only `desktop_observe` failed with `semantic_only unavailable`. Other platforms keep the `250 ms` bound.
- On Windows 10 LTSC KVM (`19044`), live `FocusedEntry` and `Snapshot` queries against foreground `notepad.exe` returned the exact HWND, app name, PID, process lifetime, `protected: false`, and all 27 Notepad UIA nodes (`69.09 ms` end-to-end `FocusedEntry`, `72.53 ms` end-to-end `Snapshot`, working set `11,501,568 B`, peak working set `12,128,256 B` / `11.57 MiB`).

## Window geometry and exact-HWND focus checks

- **`DWMWA_EXTENDED_FRAME_BOUNDS` separation**: Visible window bounds read via `DwmGetWindowAttribute(DWMWA_EXTENDED_FRAME_BOUNDS)` (alongside `DWMWA_CLOAKED`) are exposed as separate visible metadata and never silently shift screenshot capture coordinates.
- **Exact-HWND foreground verification**: Foreground focus checks reconcile the exact window handle before admitting text entry or re-evaluating pending confirmation cards, preventing title-collision ambiguity across windows or multi-monitor setups.

## Text entry and confirmation

DeskDive treats CRLF, LF and CR as logical line breaks while preserving the reviewed text. Native multiline controls receive a carriage return. Verified editable web controls receive Shift+Return. Single-line and unclassified controls refuse multiline input before typing. A terminal Return may submit or execute a line and receives high-impact review handling.

Focus must stay on the same child window or verified UIA editor throughout entry. A change after a sent prefix produces a partial result. DeskDive never replays that prefix automatically. An explicit Shift+Enter chord keeps its own risk checks.

For app aliases use the exact executable name, such as `Code.exe`. The word `del` in prose, an app ID or a URL path alone does not act as a Delete key. Only URL and app launches skip the pixel comparison after approval. Both still check focus and display geometry.

## App identity and privilege boundaries

Window visibility and input checks both match `Editor` and `Editor.exe`. Use the exact app identity for `[boundaries] only_apps`, `blocked_apps`, and `private_apps`. Windows resolves `launch_app` targets to either an executable filename (such as `cmd.exe`) or a registered Start-app `AppUserModelID` (AUMID). For executable targets, `blocked_apps` matches the exact filename or its `.exe` stem ignoring ASCII case: `cmd` blocks `CMD.EXE` while `mycmd.exe` remains a different program. An executable filename rule does not necessarily match a registered `AppUserModelID`, so list both the executable filename and the registered `AppUserModelID` when restricting a Start or packaged app. `only_apps` always requires the exact ID. Check the window owner when a shell runs inside Windows Terminal or an IDE. To hide content too, use `[boundaries] private_apps` or `[privacy] excluded_apps` with the actual app IDs as in [recipe C](./configuration.md#c-shell-and-password-manager). Recognized password managers stay protected by `[boundaries] protect_password_managers = true`.

Use [recipe F](./configuration.md#f-windows-appcontainer-and-uac) to distinguish two failures.

| Symptom | What to check |
| --- | --- |
| `deskdive daemon status --json` reports `permission_denied` (exit 5) | The client cannot open the daemon pipe. AppContainer isolation is one possible cause. Run both processes as the same user in the regular desktop session and keep the pipe ACL intact. |
| An action reports `input_unavailable` with reason `elevated_target` | The target runs at higher integrity than DeskDive. Open a normal instance or operate it manually. DeskDive also refuses input if it cannot establish integrity. |

UAC can switch to a secure desktop that DeskDive cannot observe. Handle that prompt yourself. [Review settings](./cli-and-tui.md#choosing-review-at-owner-startup) cannot grant Windows privileges. Releasing held input never waits for an integrity check.

## Capture exclusion and Hide fallback

- DeskDive uses Windows Graphics Capture (WGC) for supported single displays. If D3D11 does not support the requested output size, DeskDive resizes the same frame on the CPU. Multi-display captures, basic virtual adapters and systems without WGC use GDI. DeskDive rejects the frame if it cannot verify HUD exclusion.
- When Windows display affinity (`SetWindowDisplayAffinity` / `GetWindowDisplayAffinity`) is effective, optional `[ui] share_annotations = true` allows sharing only the separate non-interactive passive annotation layer. Pill, Panel, Canvas, Confirm, review previews, and `REC` remain strictly excluded.
- When `GetWindowDisplayAffinity` returns `0` (for example on virtual basic display adapters such as `Microsoft Basic Display Adapter` inside offline VMs), DeskDive refuses passive-layer sharing and falls back to hiding every HUD layer during capture.
- Recordings that include the HUD reuse unchanged `128x128` pixel canvas tiles. Clean recording stops if a HUD layer becomes exposed, even if the next frame reuses earlier desktop pixels.

## Native `open_url` (`ShellExecuteExW`)

`open_url` invokes `ShellExecuteExW` directly (`src/desktop/win32/launcher.rs`) instead of spawning a shell script, allowing clean launch and foreground activation of the registered default handler without shell quoting hazards.

## UTF-8 BOM preservation in `deskdive connect`

Windows PowerShell and editors frequently write JSON config files starting with a UTF-8 BOM (`EF BB BF`). `deskdive connect` normalizes the BOM when parsing, updates only the DeskDive entry atomically, and restores the original BOM bytes on write.

## Native Win32 ACL private storage (`src/private_fs/windows.rs`)

DeskDive enforces private file and directory permissions directly through Win32 security descriptor APIs without spawning PowerShell:

- New directories use a protected `OICI` user-only DACL (`O:{user}D:P(A;OICI;GA;;;{user})`), while new files use a protected non-inheritable user-only DACL (`O:{user}D:P(A;;GA;;;{user})`).
- The daemon named pipe uses the same current-user-only DACL without granting `ALL APPLICATION PACKAGES`. Sandboxed AppContainer clients can receive Win32 error `5` (`ERROR_ACCESS_DENIED`). The CLI distinguishes blocked IPC (exit `5`) from an unavailable daemon (exit `4`). Run `deskdive mcp` in your regular medium-integrity session.
- Credential files remain strict (`TokenUser`-only protected DACL, single link, no reparse point).
- Existing logs, telemetry ledgers, and memory files created by earlier releases with inherited DACLs upgrade cleanly in place on opt-in open, including populated legacy directories (preserving child access via `OICI` propagation) and elevated Administrator tokens whose default object owner is `TokenOwner` (migrated to `TokenUser` only after checking identity, link count, reparse status, and absence of explicit non-user allow ACEs). Already `TokenUser`-owned files and directories upgrade without requesting `WRITE_OWNER`.

## Annotation accessibility boundaries

Passive overlay annotations are visual-only by default. See [`ACCESSIBILITY.md`](../ACCESSIBILITY.md) for current screen-reader limits on Windows. Live MSAA live-region delivery probing confirmed event delivery without stealing window activation (`73.26 ms` Russian, `101.89 ms` English), while end-to-end NVDA speech output remains untested in offline automation.

## Verified Windows 10 KVM baseline (`v0.5.0`) and gated items

The baseline below predates the WGC observation and tiled recording changes. Checking GPU scaling, HUD pixel exclusion, GDI fallback and Media Foundation output requires a live Windows session.

Tested on offline Windows 10 LTSC (`19044`, `1920x1080`, `144.0 DPI` / `1.50x`, `EnableLUA=0`):
- `doctor --json`: `6/6 ok: true` (physical input monitoring, input injection, DPI scaling, Hide fallback capture exclusion, Media Foundation H.264 recording).
- `native_win32_suite.exe` (`v0.5.0`): `77/0/15` default, `private_fs::` `12/0/0`, `win32::launcher::` `3/0/0`, `host::observation::tests::snapshot_budget_covers_a_slow_windows_uia_walk` `1/0/0`, and 4/4 live Session 1 ignored specials (`protected_hud_uses_native_capture_until_a_layer_loses_affinity`, `clicks_and_pointer_state_follow_the_primary_button_setting`, `exact_hwnd_foreground_and_dwm_visible_bounds_keep_capture_geometry_independent`, and `untitled_window_outside_roi_rejects_full_source_and_passive_capture`). Earlier `v0.5.0` RC runs (`61/0/15` default, `8/8` `--ignored`) also verified the MSAA live-region delivery probe, sub-120 wheel deltas, `1,000` interleaved `SendInput` reports in `309.53 ms`, file reparse-point refusal, and suspended Job Object reaping.
- Physical escape & hardware topology (earlier `v0.5.0` RC): real QMP HID Escape relinquishment `t2 - t0 = 2.57 ms <= 100 ms`; `xhci-hotplug` (`MICE 2 -> unplug qahid.0 -> MICE 1 -> plug -> MICE 2`) kept daemon PID `4388` and nonce `ready`; `no-mouse` boot passed `doctor 6/6` and daemon `ready`.
- Stress & posture (`v0.5.0`): strict `20/20` start/stop cycles (`SR=0 ST=0 SP=0`, `20` unique nonces, `state=ready`, `grant_owner=null`, post-stop `status` exit `4`), `Unattended` pause disarm with IPC `session resume` refused (`exit 5`), broken-pipe stderr `mcp --print-config --review-policy unattended` refused (`exit 2`, `0` stdout bytes; `--version` exit `0`), and `3/3` forced-termination recoveries (`S1=0`, confirmed death, `PRE_CLEANUP_VK=[]`, fresh nonce, `S2=0 ST2=0 SP=0`, post-stop exit `4`). Earlier `v0.5.0` RC runs also recorded `3.40-10.56 s/cycle` start/stop timing, `5/5` `taskkill /F` recoveries (`0` stuck keys pre-cleanup), and crisp `1.50x` DPI Pill and console TUI captures.
- Gated items: positive GPU-backed `WDA_EXCLUDEFROMCAPTURE` readback, multi-display excluded-foreground verification, live default-browser `ShellExecuteExW` launch (offline image lacks an HTTP handler), end-to-end NVDA speech output, Windows-host-built UIA helper integration test binaries (cross-compiled test exe embeds the Linux host `CARGO_BIN_EXE_deskdive` path), and CI unpacked release archive sizing (`x86_64-pc-windows-msvc`).
