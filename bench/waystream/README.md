# Native takeover benchmark

Real 1080p Chromium on headless Sway/Pixman. The shipping Axum bridge and
Chromium canvas receiver are compared with WayVNC's shipping default Tight/RFB
mode on the same machine and storyboard. The sender is pinned to two CPUs;
the receiving Chromium runs separately. The live test reports CPU, WebSocket
frame bytes (RFB bytes for WayVNC), update cadence, and receive-to-canvas p95
per regime. It does not measure internet or reverse-tunnel latency.

Install Chromium, Sway, wayvnc, Rust, a C compiler, Node (22+), Python 3.11+
with venv and taskset. Choose two allowed CPUs that are not SMT siblings;
leave at least one separate CPU for the receiving Chromium. `--trace` also
retains about 2 GiB of raw screen pixels to verify codec timing and fidelity.

```sh
cd bench/waystream
python3 -m venv .venv
.venv/bin/pip install -r requirements.txt
cargo build --manifest-path native/Cargo.toml --release --locked
.venv/bin/python waystream_live.py --cpus 0,1 --out results/check --trace
taskset -c 0,1 native/target/release/waystream_replay results/check/trace > results/check/encode.jsonl
node waystream_decode.mjs results/check/trace > results/check/decode.jsonl
```

Use `--no-chrome-sandbox` only if a benchmark VM cannot run Chromium's
sandbox and only with this loopback fixture. Replay feeds every compositor
capture to the shipping codec. Join the encoder and decoder logs by frame
index and take nearest-rank p95 of their summed latencies per regime, not
including unchanged frames that produced no bytes. The shipping decoder is
checked pixel by pixel against the independently captured framebuffer; any
RGB change aborts. The cold keyframe is reported separately from the four
steady-storyboard regimes.
