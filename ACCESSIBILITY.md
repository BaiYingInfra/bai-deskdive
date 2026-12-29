# Accessibility Statement

DeskDive aims to remain usable across keyboard-only terminals, assistive environments, and multiple display scales. This document summarizes what is currently supported, known limitations, and how to report barriers.

## Keyboard navigation and pointing alternatives

- In `deskdive ui`, use `1`-`4` or `Tab` to switch views, arrow keys or Vim-style keys for lists, `Enter` to select, `Esc` to go back and `q` to quit. The boundary summary is read-only and includes the config path and a restart hint.
- `deskdive daemon status --json` offers a text alternative to HUD status. A missing handoff object means unknown. Standalone `deskdive run --text-only --headless` skips audio and the HUD. A connected desktop can still be observed and controlled.
- The ordinary HUD Pill starts at the top center until you reposition it. `[ui] hud_anchor` or `--hud-anchor` sets the docking anchor when the Pill is docked or dragged.
- Emergency stop works through keyboard, CLI, or signal alternatives in addition to the HUD `Stop` button: press `Esc` twice within 350 ms when physical input monitoring is active, run `deskdive stop`, or send `SIGUSR1` on Unix systems.
- During [credential handoff](./docs/configuration.md#d-manual-credential-handoff) for a confirmed protected field, wait for `handoff_ready: true` before typing, then resume when ready with the HUD, `/resume`, or CLI control.

## Languages, contrast, and text rendering

- DeskDive supports 9 UI locales: English (`en`), Simplified Chinese (`zh-CN`), Japanese (`ja`), Korean (`ko`), Spanish (`es`), Brazilian Portuguese (`pt-BR`), Russian (`ru`), German (`de`), and Turkish (`tr`).
- The terminal console respects `NO_COLOR`, provides printable ASCII fallbacks for limited consoles (such as Windows `conhost`), and reflows cleanly at narrow widths (including 79 columns).
- Desktop HUD scaling honors display DPI and user scale settings (`[ui] hud_scale` from `0.5` to `3.0`).
- HUD chrome provides high-contrast visual states on both light and dark wallpapers, and `Stop` stays at a fixed position during voice-preview updates.

## Known limitations

- Native Wayland input support depends on compositor capabilities and configured session options; GNOME does not provide `wlr-layer-shell` overlay support, and incomplete window coverage under `[privacy]` fails closed.
- DeskDive does not bundle a screen reader or standalone text-to-speech synthesizer.
- On Windows, `overlay_annotate` labels are currently visual-only. DeskDive does not expose them as a screen-reader live region or announce them automatically to NVDA. The overlay passes pointer events through to the underlying app, so hovering over a label exposes no separate screen-reader target. Ask the connected assistant to include equivalent hints in its text reply. [Issue #255](https://github.com/lymvista/DeskDive/issues/255) remains open for future opt-in accessibility work.
- Hardware testing of floating HUD announcements and live IME accessibility is still pending on macOS and Windows.
- Confirmed secure or protected text fields always block automated entry and trigger manual credential handoff. Ordinary text fields whose editability cannot be verified remain usable so assistive or custom editors are not blocked needlessly.

## Reporting accessibility barriers

If you encounter a keyboard trap, unreadable contrast, broken scaling, missing localized label, or screen-reader obstacle, open an issue in the repository issue tracker with:

1. Operating system, desktop session or terminal emulator, and display scale.
2. Active locale (`[ui] locale`) and whether `NO_COLOR` or ASCII mode is set.
3. Steps to reproduce and `deskdive doctor --json` output (redacting any private paths or identifiers).
