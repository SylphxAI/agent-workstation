# HQ #599 P3: remote desktop video and browser snapshots

This standalone prototype changes no workstation runtime. It compares two candidates on one Chromium dashboard fixture. See [the recorded outcome](RESULTS.md). Neither prototype cleared all promotion gates.

## Reproduce

On Linux, install Chromium, Sway, wayvnc, ffmpeg, Python 3.11 with `venv`, a Rust toolchain, a C compiler and `taskset`. Budget ~2 GiB for each raw 1080p trace and select two allowed CPUs (prefer cores that do not share an SMT sibling). First run downloads Python wheels, Rust crates and the public `cl100k_base` vocabulary; the browser fixture itself is loopback-only.

```sh
cd bench/hq599-p3
./run.sh --cpus 0,1 --out results/recheck
.venv/bin/python -m unittest -v test_bench
```

In a benchmark-only VM that cannot run Chromium's own sandbox, append `--no-chrome-sandbox`. Do not use that flag for live browsing. `--only stream` or `--only ax` runs one lane; `--ax-repeats` defaults to 3. A run writes per-frame codec records, per-update RFB records, per-turn AX records, a marked scoped screenshot, and host metadata; outputs under `results/` are not tracked.

## What the numbers mean

- **Streaming.** Chromium renders a 1920×1080 console on headless Sway/Pixman. A single outstanding `zwlr_screencopy_manager_v1` v3 `copy_with_damage` waits on the compositor fd. Sway 1.7 does not implement `ext-image-copy-capture-v1`; its damage/ready events supply equivalent input for this trial. Rust tightens dirty rectangles against the prior RGB buffer to suppress compositor overdamage. No bandwidth-to-sleep interval, buffer polling, or network transport is implemented. A one-shot 75 ms inactivity deadline in replay triggers a lossless repair from the last captured frame; it does not request new capture. The fixture lets scroll settle before opening a modal.
- **Same-trace baselines.** Full-frame Pillow PNG (`compress_level=1`); FFmpeg/PyAV libx264 `ultrafast`, `zerolatency`, CRF 23, no B frames, 4:2:0 and 4:4:4; FFmpeg/PyAV libaom (realtime, `cpu-used=8`, CRF 32, no lag, `tune-content=screen`) with libdav1d decode. Hybrid uses native libavcodec QOI or Pillow/libwebp lossless rects; sustained high damage uses the same x264 4:2:0. Codec bitrate is payload plus prototype rect/packet lengths (no network/WebSocket overhead); these are operating points, not bitrate- or quality-matched rate-distortion curves.
- **Live baseline.** The installed wayvnc/neatvnc uses Tight/basic zlib on a private UNIX RFB socket, its shipping-default 30-fps cap, and a view-only decoder. This runs the same storyboard separately; wire bytes, update cadence, decoder latency and server CPU are measured. No isolated wayvnc encoder wall timestamp is exposed. Use the same-trace PNG baseline for full encode/decode timings; do not treat RFB receive time as encode time or compare the two streams as equal FPS.
- **Timing/CPU/quality.** Encode and decode p50/p95 are per transmitted update, including color conversion for video, excluding file staging, quality checks, delivery and display. Server CPU gate = replay encoder process CPU + measured capture/refinement CPU less measured trace-recording CPU (estimated; excludes compositor, browser and decoder). Normalize to 2 × observed storyboard wall time. Decoder CPU, gross capture CPU and trace I/O are separate in JSON. Values above 100% in replay mean the workload would backlog at the observed rate, not that affinity was bypassed. Fidelity is changed RGB pixels, RGB PSNR, and 11×11 Gaussian luma SSIM on quiet/settle frames; exact lossless reconstruction is also asserted on every hybrid still update. The 60 Hz producer does not imply 60 delivered frames/s.
- **AX.** The comparison binary calls the unmodified shipping Rust `Web::snapshot`. The candidate recursively follows flattened OOPIF target sessions, joins AX trees at frame owners, and sends revisioned ordered splices with stable IDs. Closed-shadow and OOPIF actions are exercised on the fixture. The receiver applies the JSON deltas and compares ordered lines byte-for-byte against a fresh CDP full extraction each turn. Byte/token counts describe the actual compact wire JSON for each path; `cl100k_base` is exact, no char estimate. Latency ends after extraction + diff + serialization (not tokenization, second oracle extraction, actions or canvas capture). Modal-inert owners should omit their child tree. The scoped canvas crop uses fixture-known mark geometry and verifies the click; it does not benchmark vision-model localization.
