# Benchmarks and Verified Platform Boundaries

All `v0.5.2` and `v0.6.0` release measurements below come from verified stripped builds (`lto = "fat"`, `codegen-units = 1`, `opt-level = "s"`, `image`/`tiny-skia` `opt-level = 3`, `panic = "unwind"`, `strip = "symbols"`) and real platform runs. Unmeasured or hardware-gated paths are listed directly alongside passing numbers.

## Release binary sizes (`v0.6.0` candidate, `v0.5.2` ceiling & `v0.5.1` baselines, fat-LTO stripped)

All platforms share a single **`<= 25 MiB` (`26,214,400 B`)** unpacked stripped binary ceiling starting in `v0.5.2`. Attribution review triggers above `22 MiB` (`23,068,672 B`) or `+2 MiB` (`2,097,152 B`) net growth over the equivalent `v0.5.1` binary.

### Candidate `v0.6.0` stripped release builds (commit `5821535`, fat-LTO stripped)

All six built targets stay well below the `22 MiB` attribution watch line and well below `+2 MiB` growth.

| Target | Stripped Bytes | MiB | Comparison Base | Delta | Headroom Below `25 MiB` | SHA256 |
| --- | ---: | ---: | --- | ---: | ---: | --- |
| **Linux x64** (`--no-default-features`, `rustc 1.101.0`) | `17,531,296` | `16.719` | `17,241,856` (`v0.5.2`) | `+289,440` (`+0.276 MiB`) | `8,683,104` (`8.281 MiB`) | `a68c201e43e3fb6d00ab00a6bff2d0c383e3b70ef4c8d1297717fc86fe41d5bc` |
| **Linux x64** (`default`, `rustc 1.101.0`) | `18,634,888` | `17.772` | `18,346,448` (`v0.5.2`) | `+288,440` (`+0.275 MiB`) | `7,579,512` (`7.228 MiB`) | `4b726a706eb534233100feda119d5d1f0c267a06f352bceb4dd6d52c4115f519` |
| **Linux x64** (`--no-default-features --features wayland`, `rustc 1.101.0`) | `19,358,128` | `18.461` | `19,026,008` (`v0.5.2`) | `+332,120` (`+0.317 MiB`) | `6,856,272` (`6.539 MiB`) | `354c2778309d5d6b25df3b216ea293326a62c9982dd0f3ac2e0c59797ee32fe9` |
| **Linux x64** (`--features wayland`, `rustc 1.101.0`) | `19,735,768` | `18.821` | `19,408,640` (`v0.5.2`) | `+327,128` (`+0.312 MiB`) | `6,478,632` (`6.179 MiB`) | `680bba44ac3c2a4cb94a35e34e55a5532772f63e255da1a49865b09e57048316` |
| **Windows x64** (`x86_64-pc-windows-gnu`, ref build; official release ships `msvc`) | `16,585,728` | `15.817` | `16,555,008` (`v0.5.2`) | `+30,720` (`+0.029 MiB`) | `9,628,672` (`9.183 MiB`) | `c616af1abcbbc768f219d9a3f68b052c58bbd041f8df1a894f25475ac27a5bbc` |
| **macOS Apple Silicon** (`aarch64-apple-darwin`, native `rustc 1.101.0`, `MACOSX_DEPLOYMENT_TARGET=11.0`) | `15,668,976` | `14.943` | `15,519,328` (`v0.5.2`) | `+149,648` (`+0.143 MiB`) | `10,545,424` (`10.057 MiB`) | `4b804c5069d5230de6aec15ec102902a77e90071e3ac884f41e1a345ecf33c8b` |

Growth over `v0.5.2` (`+0.029` to `+0.317 MiB`; Linux Wayland `+0.953 MiB` and macOS Apple Silicon `+0.585 MiB` over `v0.5.1`) stays well under the `22 MiB` review line while removing the legacy per-step approval runtime (`-572` net lines across `src/` non-test files vs `086a0ee`) and adding TOML `version = 2` explicit boundaries, autonomous `Task` execution with standalone `finish`, ephemeral luma history, display/observation controls, and post-audit safety/lifecycle fixes. Official CI-only release targets (`x86_64-pc-windows-msvc`, `aarch64-unknown-linux-gnu`, `x86_64-apple-darwin`) remain gated on Release CI.

### Official `v0.5.2` Release artifacts (commit `629a2292`)

| Target | Archive | Archive Bytes | Unpacked Bytes | Unpacked MiB | Headroom Below `25 MiB` |
| --- | --- | ---: | ---: | ---: | ---: |
| **Windows x64** (`x86_64-pc-windows-msvc`) | `deskdive-x86_64-pc-windows-msvc.zip` | `8,414,309` | `20,448,256` | `19.501` | `5,766,144` (`5.499 MiB`) |
| **Linux x86_64** (`--features wayland`) | `deskdive-x86_64-unknown-linux-gnu.tar.gz` | `8,785,827` | `19,407,600` | `18.509` | `6,806,800` (`6.491 MiB`) |
| **Linux ARM64** (`--features wayland`) | `deskdive-aarch64-unknown-linux-gnu.tar.gz` | `8,253,997` | `17,376,008` | `16.571` | `8,838,392` (`8.429 MiB`) |
| **macOS Intel** (`x86_64-apple-darwin`) | `deskdive-x86_64-apple-darwin.tar.gz` | `7,733,989` | `16,646,736` | `15.876` | `9,567,664` (`9.124 MiB`) |
| **macOS Apple Silicon** (`aarch64-apple-darwin`) | `deskdive-aarch64-apple-darwin.tar.gz` | `7,286,811` | `15,519,360` | `14.800` | `10,695,040` (`10.200 MiB`) |

`SHA256SUMS` (`522 B`) verifies all five archives on `https://github.com/lymvista/DeskDive/releases/tag/v0.5.2`. Windows x64, Linux x64, Linux ARM64, and macOS Intel archives were built by GitHub Actions run `51964559292`; macOS Apple Silicon (`aarch64-apple-darwin`) was built natively on Apple Silicon from tag `v0.5.2` (`MACOSX_DEPLOYMENT_TARGET=11.0`, `rustc 1.100.1`) after hosted ARM64 macOS CI jobs were cancelled prior to step execution. Windows `x86_64-pc-windows-msvc` PE metadata verified as `DeskDive / deskdive.exe / 0.5.2.0`.

### Candidate `v0.5.2` stripped release builds (commit `a23121d`, fat-LTO stripped)

All six built targets stay well below the `22 MiB` attribution watch line and well below `+2 MiB` growth.

| Target | Stripped Bytes | MiB | Comparison Base | Delta | Headroom Below `25 MiB` | SHA256 |
| --- | ---: | ---: | --- | ---: | ---: | --- |
| **Linux x64** (`--no-default-features`, `rustc 1.101.0`) | `17,241,856` | `16.443` | `16,958,712` (`v0.5.0`) | `+283,144` (`+0.270 MiB`) | `8,972,544` (`8.557 MiB`) | `46246035190f19d673d4376e56dfa799540a8d261be0e4eb177e017c3a40d831` |
| **Linux x64** (`default`, `rustc 1.101.0`) | `18,346,448` | `17.497` | `18,016,432` (`v0.5.0`) | `+330,016` (`+0.315 MiB`) | `7,867,952` (`7.503 MiB`) | `17f6e0707380a9dbbb0724d2906f44ee0a3965eeed57196584c563631ca03ec6` |
| **Linux x64** (`--no-default-features --features wayland`, `rustc 1.101.0`) | `19,026,008` | `18.145` | `18,549,160` (`v0.5.0`) | `+476,848` (`+0.455 MiB`) | `7,188,392` (`6.855 MiB`) | `003cb20b55ce6fbadff78740d175cb96843d560958a3b5d7fa22e619a63852c8` |
| **Linux x64** (`--features wayland`, `rustc 1.101.0`) | `19,408,640` | `18.510` | `18,736,048` (`v0.5.1`) | `+672,592` (`+0.641 MiB`) | `6,805,760` (`6.490 MiB`) | `d62b9ac1f3d12b5d4733e85aacf5a7cf5864a9d7ddd7967cfe181e024329443b` |
| **Windows x64** (`x86_64-pc-windows-gnu`, `rustc 1.96.0`, ref build; official release ships `msvc`) | `16,555,008` | `15.788` | `15,929,344` (`v0.5.0`) | `+625,664` (`+0.597 MiB`) | `9,659,392` (`9.212 MiB`) | `d20a0d84f76db2b18da30bc26cd1899ef506d768d2af07ae42888e12867f40fa` |
| **macOS Apple Silicon** (`aarch64-apple-darwin`, native `rustc 1.100.1`, `MACOSX_DEPLOYMENT_TARGET=11.0`) | `15,519,328` | `14.800` | `15,055,504` (`v0.5.1`) | `+463,824` (`+0.442 MiB`) | `10,695,072` (`10.200 MiB`) | `5bea86e510097dc33d4319b6168fb6e42b18778da848d7d9e7d8c050d016a80d` |

Growth (`+0.27` to `+0.64 MiB`) covers the `vllm-omni`/`sglang-omni` dialects, HTTP streaming sentence speech, 3-OS background button press adapters, KDE portal/`niri`/virtual input Wayland paths, dual-mode MCP `2026-07-28` handles, Turkish `tr` Unicode/ASCII catalogs, audit remediation fixes (watchdog dispatch-to-body coverage, correction reset barrier, independent negotiated epoch validation, synchronous speech-prefix settlement on cancel), and Windows ARM64 `native-tls` (gated strictly to `aarch64-pc-windows-msvc`). Official CI-only release targets (`x86_64-pc-windows-msvc`, `aarch64-unknown-linux-gnu`, `x86_64-apple-darwin`) remain gated on Release CI.

### Historical `v0.5.0` local stripped builds (prior `21 MiB` ceiling)

| Target | Stripped Bytes | MiB | Aligned `v0.4.2` Base | Delta vs `v0.4.2` | Headroom Below `21 MiB` |
| --- | ---: | ---: | ---: | ---: | ---: |
| **Linux x86_64** (`default`) | `18,016,432` | `17.182` | `14,388,472` | `+3,627,960` (`+3.460 MiB`) | `4,003,664` (`3.818 MiB`) |
| **Linux x86_64** (`--no-default-features`) | `16,958,712` | `16.173` | `13,438,720` | `+3,519,992` (`+3.357 MiB`) | `5,061,384` (`4.827 MiB`) |
| **Linux x86_64** (`--features wayland`) | `18,934,600` | `18.057` | `15,125,696` | `+3,808,904` (`+3.632 MiB`) | `3,085,496` (`2.943 MiB`) |
| **Linux x86_64** (`--no-default-features --features wayland`) | `18,549,160` | `17.690` | `14,730,320` | `+3,818,840` (`+3.642 MiB`) | `3,470,936` (`3.310 MiB`) |
| **Windows x64** (`x86_64-pc-windows-gnu`, ref build; official release ships `msvc`) | `15,929,344` | `15.191` | `12,515,328` | `+3,414,016` (`+3.256 MiB`) | `6,090,752` (`5.809 MiB`) |
| **macOS Apple Silicon** (`aarch64-apple-darwin`) | `15,039,024` | `14.342` | `11,756,616` | `+3,282,408` (`+3.130 MiB`) | `6,981,072` (`6.658 MiB`) |

Official CI-only targets (`aarch64-unknown-linux-gnu`, `x86_64-apple-darwin`, `x86_64-pc-windows-msvc`) are enforced against the same `22,020,096 B` unpacked ceiling in Release CI before artifact publication.

### Official `v0.5.1` Release artifacts (commit `9a5fb901`, `v0.5.2` comparison baseline)

| Target | Archive | Archive Bytes | Unpacked Bytes | Unpacked MiB | Headroom Below `25 MiB` |
| --- | --- | ---: | ---: | ---: | ---: |
| **Windows x64** (`x86_64-pc-windows-msvc`) | `deskdive-x86_64-pc-windows-msvc.zip` | `8,096,481` | `19,671,040` | `18.760` | `6,543,360` (`6.240 MiB`) |
| **Linux x64** (`--features wayland`) | `deskdive-x86_64-unknown-linux-gnu.tar.gz` | `8,473,368` | `18,736,048` | `17.868` | `7,478,352` (`7.132 MiB`) |
| **Linux ARM64** (`--features wayland`) | `deskdive-aarch64-unknown-linux-gnu.tar.gz` | `7,962,062` | `16,785,912` | `16.008` | `9,428,488` (`8.992 MiB`) |
| **macOS Intel** (`x86_64-apple-darwin`) | `deskdive-x86_64-apple-darwin.tar.gz` | `7,522,847` | `16,177,272` | `15.428` | `10,037,128` (`9.572 MiB`) |
| **macOS Apple Silicon** (`aarch64-apple-darwin`) | `deskdive-aarch64-apple-darwin.tar.gz` | `7,054,843` | `15,055,504` | `14.358` | `11,158,896` (`10.642 MiB`) |

`SHA256SUMS` (`522 B`) verifies all five archives on `https://github.com/lymvista/DeskDive/releases/tag/v0.5.1`. Windows and Linux archives were built by GitHub Actions run `51810157336`; macOS archives were built natively on Apple Silicon (`MACOSX_DEPLOYMENT_TARGET=11.0`, `rustc 1.100.1`) due to hosted macOS runner capacity constraints. Windows `x86_64-pc-windows-msvc` PE metadata verified as `DeskDive / deskdive.exe / 0.5.1.0`.

### Official `v0.5.0` Release artifacts (GitHub Actions run `51790473863`, commit `fd314687`)

| Target | Archive | Archive Bytes | Unpacked Bytes | Unpacked MiB | Headroom Below `21 MiB` |
| --- | --- | ---: | ---: | ---: | ---: |
| **Windows x64** (`x86_64-pc-windows-msvc`) | `deskdive-x86_64-pc-windows-msvc.zip` | `8,096,396` | `19,670,016` | `18.759` | `2,350,080` (`2.241 MiB`) |
| **Linux x86_64** (`--features wayland`) | `deskdive-x86_64-unknown-linux-gnu.tar.gz` | `8,474,171` | `18,735,792` | `17.868` | `3,284,304` (`3.132 MiB`) |
| **Linux ARM64** (`--features wayland`) | `deskdive-aarch64-unknown-linux-gnu.tar.gz` | `7,962,565` | `16,785,912` | `16.008` | `5,234,184` (`4.992 MiB`) |
| **macOS Intel** (`x86_64-apple-darwin`) | `deskdive-x86_64-apple-darwin.tar.gz` | `7,473,507` | `16,099,832` | `15.354` | `5,920,264` (`5.646 MiB`) |
| **macOS Apple Silicon** (`aarch64-apple-darwin`) | `deskdive-aarch64-apple-darwin.tar.gz` | `6,996,129` | `14,940,144` | `14.248` | `7,079,952` (`6.752 MiB`) |

`SHA256SUMS` (`522 B`) verifies all five archives on `https://github.com/lymvista/DeskDive/releases/tag/v0.5.0`. Windows `x86_64-pc-windows-msvc` PE metadata verified as `DeskDive / deskdive.exe / 0.5.0.0`.

Growth attribution (`acc5e6b`): all six targets stay below the `19 MiB` watch line (`2.943` to `6.658 MiB` headroom) due to the unified `v0.5.0` adapters, foreground `agent_shell` presets, guarded `workflow_v1`, `PolicyGate`, `ExternalSurface`, `SessionEventStream`, bounded operational logging, native Win32 ACL `private_fs`, `zeroize`, semantic snapshot providers, 8-locale UI copy, system proxy resolution, and safety audit fixes (`392` packages in `Cargo.lock`, `0` forbidden crates, `0` D-Bus crates under `--no-default-features`).

## Startup and peak RSS (CLI and helpers)

| Invocation | Platform | Wall Time | Peak RSS | Notes |
| --- | --- | ---: | ---: | --- |
| `deskdive --version` | Linux (`wayland` build) | `1.05 ms` | `6,236 KB` | `/usr/bin/time -v` |
| `deskdive doctor --json` | Linux (`wayland` build) | `1,701.84 ms` | `48,612 KB` | Full display and capability probe |
| Minimal evaluator subprocess (`/bin/sh`) | Linux | `2.39 ms` | `1,844 KB` | `printf '{"verdict":"pass"}\n'` baseline |
| `deskdive.exe --deskdive-uia-helper` | Windows 10 LTSC KVM | `69.09 ms` / `72.53 ms` | `11.57 MiB` (`12,128,256 B`) | End-to-end `FocusedEntry` and 27-node Notepad `Snapshot` |
| Linux AT-SPI2 semantic provider | Linux X11 / Wayland | In-process | No separate helper | Compiled out only when neither `tray` nor `wayland` features are enabled |
| macOS AX semantic provider | Apple M4 (`macOS 27.0`) | `252.12 ms` timeout | In-process | Permanent hang containment check |

## Hold release and relinquishment timing (`t2 - t0 <= 100 ms`)

A passing takeover needs a measured release within 100 ms, known zero held inputs and no unresolved edges. One held input and an unknown count both fail and appear separately in the report. The measurements below predate renewable Holds.

| Platform | Scenario | Measured `t2 - t0` | Status |
| --- | --- | ---: | --- |
| **Linux X11** (`native_linux_suite --features wayland`) | Release after XKB layout switch | `48.15 us` | PASS |
| **Linux X11** | Keymap invalidation | `808.796 us` | PASS |
| **Linux X11** | Cancel during drag | `637.557 us` | PASS |
| **Linux X11** | Priority release during drag | `395.116 us` | PASS |
| **Linux X11** | Cancel during Calm dwell | `702.964 us` | PASS |
| **Linux X11** | Remapped held key | `43.989 us` | PASS |
| **macOS Apple Silicon** (`macOS 27.0`) | `QuartzEventTap` release during permanent AX hang | `5.613708 ms` | PASS (synthetic tap) |
| **Windows 10 LTSC KVM** | Real QMP HID Escape during drag, modifier, and wait | `2.56667 ms` | PASS |
| **Linux Wayland** | Physical `evdev` hardware takeover | Not measured | Hardware-gated (no `/dev/input/event*` in container) |
| **macOS Apple Silicon** | Physical USB HID F8/Escape (`pid == 0`) | Not measured | Hardware-gated (remote host has no physical HID operator) |

## `PlaybackPrecision` behavior across platforms

Realtime and speech-output paths report `PlaybackPrecision` honestly (`Confirmed`, `Estimated`, or `Unknown` default). Setting `strict_confirmed_playback = true` on a provider fails configuration unless the backend confirms actual playback completion (`PlaybackPrecision::Confirmed`). Unconfirmed paths never fabricate completion timestamps or silently satisfy strict confirmation requirements.

## Four-platform verification summary (`v0.5.0`)

- **Latest `066d12e` receipts**: Linux `--features wayland` suite passed **`2,791/0/12`** on **X11 `:98`** (this validates feature-enabled code paths, not native Wayland hardware actuation). macOS Apple M4 (`macOS 27.0`) release Vision OCR measured **`60.7 ms`** against its `300 ms` budget. Windows WGC vs GDI speed comparison remains **unmeasured**.
- **Earlier `v0.5.0` RC Linux (`default` and `--features wayland`)**: `2,118` top-level passed / `0` failed / `12` ignored (`+61` nested) on `default`; `2,258` top-level passed / `0` failed / `13` ignored (`+69` nested) on `--features wayland`; `--bin deskdive` `14/0/0` (`default`) and `15/0/0` (`wayland`); `fault_matrix_suite` `16/0/2` and `compound_stress_suite` `7/0/1` (incl. `48` fault cycles, `100k` log flood/rotation, `SIGKILL` recovery); isolated `dbus-run-session` `native_linux_suite --features wayland` `48/0/1` (incl. X11 AT-SPI2 live window identity protection, `1 kHz` XTEST burst, slow XI2 cadence); `engine/vlx` pytest `74 passed, 3 skipped`.
- **macOS (`macOS 27.0`, Apple M4, 4K 2x Retina)**: `lib 549/0/7`, `attached_failure_suite 2/0`, `control_suite 205/0`, `issue1_gemini_suite 44/0`, `logging_suite 28/0`, `models_brain_suite 113/0`, `realtime_suite 20/0`, `tui_suite 23/0` (`0` failed, `0` release warnings), plus Aqua GUI `3/3` `ScreenCaptureKit` lib `--ignored` passes, `20/20` start/stop stress (RSS `213,440 -> 213,472 KB`), `5/5` `kill -9` recoveries (`KEYS=[] BTNS=[]`), `12/12` concurrent IPC, `0` crash reports.
- **Windows 10 Enterprise LTSC KVM (`19044`, `1920x1080`, `1.50x`, `EnableLUA=0`)**: `native_win32_suite.exe` `61/0/15` plus `8/8` live Session 1 `--ignored` passes (MSAA live-region delivery `73.26 ms` / `101.89 ms`, sub-120 wheel deltas, `1,000` `SendInput` reports in `309.53 ms`, reparse-point refusal, suspended Job Object reaping, untitled-window exclusion coverage, exact-HWND + DWM visible bounds, ineffective-WDA Hide fallback, `2.57 ms` QMP Escape), `private_fs::` lib suite `8/0/0` (populated legacy directory `OICI` propagation, elevated `TokenOwner` migration, `WRITE_OWNER`-free upgrades), live UIA helper (`69.09/72.53 ms`, `PeakWS 11.57 MiB`), `xhci-hotplug` (`DEVICE_DELETED`, PID `4388` preserved), `no-mouse` (`doctor 6/6`), `10/10` start/stop (`47,149,056 -> 47,194,112 B`), `5/5` `taskkill /F` (`0` stuck keys).
- **Linux Wayland Docker (`--network none --session wayland`)**: KWin `5.27.11` (`hud_visible: true`, `confirmation_available: false`, `frame_tap: "unavailable"`), GNOME Shell `46.0` (`hud_visible: false`, `frame_tap: "unavailable"`), and Sway `1.10.1` (`via grim`, `hud_visible: true`, `frame_tap: "unavailable"`, `record start` -> `no_ffmpeg`). Hyprland remains gated in headless Docker (`CBackend::create() failed`).

## Earlier `v0.4.x` reference baselines

Prior `v0.4.0` to `v0.4.2` reference benchmarks remain unchanged for historical comparison:
- Live X11 `1920x1080` `MIT-SHM` capture: `5.74 ms p50` / `8.71 ms p95`.
- Live X11 focus check: `2.3 us p50`.
- `SteelmanLabs/Dexter-1-0.8B` (`engine/dexter`, RTX 4090): `40.97 ms` cold -> `24.83 ms` paired-cache.
- `omlab/VLX-Decide-1.0-2B` (`engine/vlx`, RTX 4090): `403.71 ms p50`.
- Decider comparison (RTX 4090, 46-case fixture): `LiquidAI/d1-2B` `41/46` (`9.5 ms` text / `111.3 ms` vision), `StrandsAgents/strands-decider-E2B` `40/46` (`48.7 ms` / `135.0 ms`), `omlab/VLX-Decide-1.0-2B` `38/46` (`36.6 ms` / `171.7 ms`).

## Uncovered environments and gated items

- Wayland native input actuation (Stage 3), trusted confirmation (Stage 4), and physical `evdev` `t2 - t0` measurements.
- Windows effective `WDA_EXCLUDEFROMCAPTURE` positive readback (KVM basic display adapter returns `0`, exercising only the full-HUD Hide fallback), multi-display Windows exclusion, default-browser `open_url` delivery (offline image has no HTTP browser), end-to-end NVDA speech output, and Windows-host-built UIA helper test binaries (cross-compiled exe embeds Linux build-host `CARGO_BIN_EXE_deskdive`).
- macOS physical USB HID (`pid == 0`), multi-display spanning Retina capture, and native `x86_64-apple-darwin` hardware execution.
- Live physical-microphone acoustic clap gating, spoken Stop/redirect, and real-app protected-entry Frame Tap revocation (covered via synthetic-PCM and loopback suites).
- Hyprland on physical GPUs and GNOME without `wlr-layer-shell`.

Issues and PRs with `deskdive doctor --json` output are welcome.
