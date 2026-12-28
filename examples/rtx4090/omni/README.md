# RTX 4090 Native Omni Recipe (`vllm-omni-realtime` / `sglang-omni-realtime`)

This recipe runs DeskDive locally against a single 24 GB VRAM consumer GPU (`~23.1 GiB` usable free VRAM) with zero cloud APIs.

## Weight & VRAM Budget
- **Default**: 4-bit quantized `Qwen3-Omni-30B-A3B` (`~13.97 GiB` weight floor) at `max-model-len = 8192`, leaving at least `1 GiB` free VRAM headroom for KV cache and desktop rendering.
- **Rotation**: With `context_window = 8192`, DeskDive rotates the single local slot cleanly via drained Epoch Rotation at `6,144` tokens (`2,048` token reserve).
- **Excluded as single-card default**: Full FP8 `Qwen3-Omni-30B-A3B` (`~27.94 GiB` weights) exceeds a single 24 GB RTX 4090 and is not used as the default configuration.

## Offline Reproduction
1. Cache the 4-bit checkpoint and pin both the container image digest in `compose.yaml` and `OMNI_MODEL_REVISION` to the exact revision you cached.
2. Start the engine stack offline:
   ```bash
   HF_HUB_OFFLINE=1 docker compose -f examples/rtx4090/omni/compose.yaml up -d
   ```
3. Wait until `http://127.0.0.1:8091/health` returns `200`, then confirm `nvidia-smi` shows at least `1,024 MiB` free VRAM.
4. Launch DeskDive:
   ```bash
   deskdive run --config examples/rtx4090/omni/deskdive.toml
   ```

## Variants
- **`duplex = true` (`?duplex=1`)**: Enable only on checkpoints verified for combined audio/video frames (`video_frames` inside real audio appends and `playback.ack`). Tool-less duplex models set `tools = false` so DeskDive suppresses outbound tool declarations and rejects inbound tool calls.
- **`sglang-omni-realtime`**: Switch `kind = "sglang-omni-realtime"` and point `endpoint` to your local SGLang-Omni server. DeskDive preflights same-origin `GET /v1/realtime/capabilities` before opening the WebSocket, uses `sglang.input_image.append` with monotonic `sglang.t_ms`, and never sends `response.create`.

## Safety & Verification Targets
- Physical takeover stays bounded by `t2 - t0 <= 100 ms` using `InputEvent.at`.
- Silent-liveness watchdog emits one wait cue at `2 s` and retires stalled responses at `8 s` (`model_stalled`).
- Target gates on warmed single-card hardware: TTFA p95 `<= 1.0 s`, frame-to-action p95 `<= 1.0 s`, zero auto-replayed desktop effects on rotation failure.
