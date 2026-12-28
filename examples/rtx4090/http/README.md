# RTX 4090 Generic HTTP Streaming Duplex Recipe

This recipe composes four concurrent local loopback services on a single 24 GB RTX 4090 with zero cloud APIs and zero per-engine HTTP duplex adapters:
1. OpenAI-compatible VLM (`:8001`)
2. OpenAI-compatible STT (`:8002`)
3. OpenAI-compatible streaming `24 kHz` mono PCM16 TTS (`:8003`, `stream_sentences = true`)
4. `Holo-3.1` / `Holo2` grounder (`:8004`, `thinking = false`, `grounding_space = "norm1000"`)

## Offline Reproduction
1. Cache the four model checkpoints locally and pin all image digests in `compose.yaml`.
2. Start all four services offline:
   ```bash
   HF_HUB_OFFLINE=1 docker compose -f examples/rtx4090/http/compose.yaml up -d
   ```
3. Verify each loopback endpoint responds locally and `nvidia-smi` retains at least `1,024 MiB` free VRAM headroom.
4. Launch DeskDive:
   ```bash
   deskdive run --config examples/rtx4090/http/deskdive.toml
   ```

## Voice Timing & Barge-In Notes
- `early_asr_ms = 120`, `min_silence_ms = 360`, `min_speech_ms = 100`, and `pacing = "fast"` keep turn latency tight on local hardware.
- `stream_sentences = true` begins synthesizing sentence one immediately from visible assistant text while zero tool deltas have appeared. On the first late tool delta, speech candidacy closes permanently, the playback cursor snapshots, queued audio cancels and flushes, and tool execution completes without aborting the brain request.
- On Linux, audio playback reports `PlaybackPrecision::Unknown`: interruption and flush still run immediately, no heard prefix is fabricated, and `strict_confirmed_playback = true` is rejected.

## Grounding Settings
- `grounding_space = "norm1000"` enforces `configured_space` as a hard constraint while preserving explicitly labeled pixel responses.
- `thinking = false` sends both `enable_thinking: false` and `thinking: false` for Holo2/Holo-3.1 compatibility.
- `grounding_refine = "off"` keeps single-pass full-frame localization by default (offline RTX 4090 `Holo-3.1-0.8B` hit `126/130` positives at `96.9%` in single-pass PNG mode vs `52/150` in tight `640x480` two-pass crops); set `"auto"` only for grounders trained on tight crops.

## Target Gates
- Warmed single-card hardware targets: TTFA p95 `<= 1.5 s`, frame-to-action p95 `<= 1.5 s`, zero unconfirmed playback claimed confirmed, and `t2 - t0 <= 100 ms`.
