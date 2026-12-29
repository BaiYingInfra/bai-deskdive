# macOS Setup and Display Capture

DeskDive supports Apple Silicon (`aarch64-apple-darwin`) and Intel (`x86_64-apple-darwin`). Use the archive for your processor or build from source with Cargo.

## First launch and permissions

- **Gatekeeper on downloaded binaries**: If macOS warns on the downloaded `deskdive` binary because it is not notarized yet, inspect it in System Settings -> Privacy & Security (Open Anyway) or clear the quarantine attribute after verifying `SHA256SUMS`:
  ```sh
  xattr -d com.apple.quarantine "$(command -v deskdive)"
  ```
- **Screen Recording and Accessibility**: macOS prompts separately for Screen Recording (display capture) and Accessibility (pointer and keyboard control). After enabling DeskDive in System Settings -> Privacy & Security, quit and reopen your terminal or coding agent host so the updated permissions apply.
- **Notch, safe-area HUD, and menu bar tray**: DeskDive reads `NSScreen.safeAreaInsets` and AppKit `visibleFrame` automatically to keep the pill, popover, and bottom-right companion inside the usable display area. Add extra top padding with `--hud-top-offset <PX>`. Left-clicking the monochrome template `NSStatusBar` icon opens Quick Controls; right-clicking opens the native menu.
- **Headless runs.** `deskdive run --headless`, `deskdive mcp --headless` and `deskdive mcp --print-config` skip AppKit initialization. `--hud auto` tries to open a HUD and tolerates an unavailable overlay. With no trusted HUD, a required confirmation fails with `confirmation_unavailable`.

## Display capture (`ScreenCaptureKit` and Quartz fallback)

- By default, DeskDive takes individual screenshots with `SCScreenshotManager` on macOS 14 and later. Older releases use Quartz. ScreenCaptureKit can downscale a single display before copying pixels. Pointer coordinates stay in native display pixels.
- Build from source with the macOS 14 SDK or newer. The Objective-C bridge (`build.rs`) defaults to `MACOSX_DEPLOYMENT_TARGET=11.0`, matching the release workflow.
- If you override `MACOSX_DEPLOYMENT_TARGET`, keep it below `14.0` to retain the runtime Quartz fallback on older systems.

On macOS 12.3 and later, set `macos_stream_idle_secs` under `[screenshots]` to a positive integer to reuse a ScreenCaptureKit stream between observations. The stream closes after that many idle seconds. The default is `0`. Captures spanning displays or exceeding the 32 MiB pixel buffer budget use individual screenshots.

If you stop the stream from macOS, DeskDive refuses further captures until you restart DeskDive. Recording uses a separate stream and waits for the speech line to clear before its first frame when the HUD may be visible.

## Optional Vision text recognition

DeskDive checks entry protection before capture for text recognition. An unavailable probe cannot clear a previously protected window.

Enable `native_ocr = true` under `[ui]` to request local text recognition when a clean image has fewer than four usable named controls. It defaults to false. A supervised Vision helper receives only the JPEG already being returned to that client. It gets 300 ms including eligibility checks and never starts a second capture.

The image metadata can contain `ocr` with `source = "ocr"`, up to 60 `rows` and a `truncated` flag. Each row has text and pixel bounds relative to the top left of the delivered image, including any crop. Treat those strings as untrusted visual hints. They confer no accessibility node ID, editability or approval.

Semantic-only requests, unchanged replies, review, Frame Tap, configured app exclusions and missing clear-entry evidence suppress OCR. Late results are discarded. A handoff waits for the helper and delivery to retire.

## Bounded AX snapshots, Quartz Hold/Release, and app exclusion (`v0.5.0`)

- **Bounded read-only AX semantic snapshot**: Semantic reads (`snapshot` and `focused_entry`) run through a bounded worker with a `250 ms` timeout so a permanently hung Accessibility provider cannot stall capture or input release. Under a synthetic permanent AX hang on Apple Silicon M4 (`macOS 27.0`), the snapshot timed out cleanly at `252.12 ms` while `QuartzEventTap` released active inputs in `5.61 ms` (`<= 100 ms` bound).
- **Quartz press-time Hold/Release & physical F8**: `Bounded Hold` retains exact press-time keycodes and modifier transitions across release/clone cleanup, and recognizes physical Quartz F8 down/up events for conversational pointing hints (always taking precedence over companion hints).
- **Local confirmation.** Wait 250 ms after the review appears, then click Confirm or Run with your mouse or trackpad. Press and release on the same button. Stop and Cancel act on press.
- **Stable Bundle IDs.** Use the exact Bundle ID, such as `com.apple.Terminal`, for `aliases.apps.<id>.macos` and in `[boundaries] only_apps`, `blocked_apps`, `private_apps`, and `[privacy] excluded_apps`. The app identity stays the same across capture, Accessibility, focus and pointer checks even when the exclusion list is empty. Untitled windows participate in coverage checks. A missing required identity blocks the operation. See [recipe C](./configuration.md#c-shell-and-password-manager).

## Focused text-entry checks and IME

- **AX focus evidence**: DeskDive distinguishes unsupported attributes (`-25205`) from `kAXErrorNoValue` (`-25212`) across both the system-wide and foreground-application focus queries. Secure input, secure fields, conflicting focus, timeouts, `-25205`, and mixed results always block text entry while keeping key and button releases unblocked.
- **Protected text entry.** Confirmed secure/protected fields always block typing, printable keys, and paste and trigger manual credential handoff. Ordinary fields whose editability cannot be verified (for example `-25212` with no secure signal) remain usable; focus is still checked before dispatch, and confirmed protection persists for the same target until fresh clear evidence arrives.
- **Manual credential handoff.** A protected field stops automated entry even with [Unattended review](./cli-and-tui.md#choosing-review-at-owner-startup). Wait for `HandoffReady` before typing. Finish sign-in, move away from sensitive content and resume on the physical HUD or the Owner's local console. See [recipe D](./configuration.md#d-manual-credential-handoff) for what to do if sharing or recording is still active.
- **Inline IME composition**: `NSTextInputClient` preedit, underline, selection range, replacement range, UTF-16 surrogate pairs, single commit, Escape cancellation, and hide/restore preservation use dual-architecture (`x86_64` `objc_msgSend_stret`, `arm64` `objc_msgSend`) calling conventions.

## Verified on Apple Silicon (`v0.5.0`)

Tested on bare-metal Apple M4 (`macOS 27.0 (26A428)`, `4K 3840x2160` 2x Retina, `1920x1080` logical):
- `v0.5.0` release build (`acc5e6b`): `15,039,024 B` (`14.342 MiB`) stripped (earlier RC build measured `14,571,336 B` / `13.896 MiB` with `strip -x`, `0` release warnings and `0` `fetch_update` warnings on `rustc 1.100.1`).
- Release Vision OCR (`066d12e`, Apple M4): **`60.7 ms`** against its `300 ms` budget. Capture downscaling requests reduced dimensions through native `ScreenCaptureKit` (no unconditional GPU execution claim is made).
- Suites (`15/15` green on M4, `1,478 passed, 0 failed, 19 ignored`): `lib 634/0/7` (including `desktop::macos::launcher::tests`), `native_macos_suite 42/0/10`, `control_suite 231/0`, `safety_v04_suite 60/0`, `surface_loopback_suite 112/0/1`, `daemon_suite 58/0`, `mcp_suite 66/0`, `cli_suite 50/0`, `contracts_suite 57/0`, `logging_suite 29/0`, `authority_suite 42/0`, `block_suite 27/0`, `verify_suite 26/0`, `compound_stress_suite 9/0/1`, and `tui_suite 35/0`. Earlier `v0.5.0` RC Aqua runs also verified `3/3` `ScreenCaptureKit` lib `--ignored` checks (`0.52 s`, `0.19 s`, `0.50 s`) and `6/6` automatable `native_macos_suite` `--ignored` checks (including `ime_input.m`, Quartz hold/release, AX secure field blocking, untitled/unidentified exclusion, and permanent AX hang containment).
- Live CLI, MCP, events, and recording: Aqua `doctor --json` `6/6 ok: true`, `self-check --json` all `true`, closed-stderr `mcp --print-config --review-policy unattended` exit `2`, localized human stderr review lines, and `Unattended` with strict entry disarming to `standard` on pause with IPC `session resume` refused (`exit 5`). Earlier `v0.5.0` RC Aqua runs also verified `desktop_observe(include_image=false)` returning live AX semantic tree, `overlay_annotate` + clean JPEG isolation (`0` HUD/shape pixels leaked), `events --jsonl --after 0` emitting Schema `1` `SessionFact` lines, VideoToolbox H.264 recording, and `connect` UTF-8 BOM preservation.
- Stress & visual inspection: settled `20/20` start/stop cycles (`0.5 s` settle, `SR=0 ST=0 SP=0`, `20` unique nonces, `state=ready`, `grant_owner=null`, post-stop `status` exit `4`, RSS `213,984 -> 213,968 KB`), `5/5` `kill -9` socket recoveries (`PRE_CLEANUP_KEYS=[] BTNS=[]`, fresh nonces, post-stop exit `4`), `0` crash reports, and crisp 2x Retina Pill renders (including restricted `Standard` `标准 / 拒绝名单` and `Unattended` + `strict_entry` dark captures). Earlier `v0.5.0` RC runs also verified `12/12` concurrent IPC requests, Guide, `REC`, and German TUI renders.
- Live checks still needed include stream latency and shutdown, physical pointer confirmation, USB HID keyboard F8/Escape (`pid == 0`), `screen_capture_kit_multiple_displays` and native `x86_64-apple-darwin` execution.

## Multi-display opt-in verification

With two extended displays connected and Screen Recording permission granted, leave a visible window on screen and run the live opt-in tests from the repository root:

```sh
cargo test --locked --lib screen_capture_kit_ -- --ignored --test-threads=1
```

If a display disappears mid-run or `ScreenCaptureKit` cannot identify every requested HUD window, capture fails explicitly instead of returning stale coordinates or capturing the visible HUD. Pass `monitor_id` in `desktop_observe` to target a single display.
