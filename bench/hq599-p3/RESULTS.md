# HQ #599 P3 measured results

**Do not promote either prototype.** Both missed a pass gate; neither hybrid nor AX hit its explicit kill threshold. This rejects the tested candidates for this promotion cycle, not the underlying capabilities or workstream.

Measured 2026-12-03 UTC at prototype code `b1c8355eae05333d9cae034ab48403cdbe26a3e7` with the [reproducer](README.md#reproduce). Real Chromium 156.0.8078.114, Sway 1.7/Pixman, AMD EPYC 9454P exposed by **KVM**. All benchmark processes pinned to guest CPUs 0 and 1, 8 GiB cgroup memory, 4-vCPU cgroup quota but 2-CPU affinity. CPU-only **sandbox evidence, not physical bare metal**. The first compatible rerun also missed the streaming CPU and AX p95 gates; this is one fixture, not a population-wide claim. See [exact machine-readable measurement data](evidence.json).

## Streaming

215 actual 1080p compositor callbacks: 34 idle/cursor, 42 typing, 133 scroll, 5 transition/settle, 1 setup. Scroll targeted 60 Hz. Chromium produced 146 rAF callbacks in 2.608 s, and the capture delivered 133 damage callbacks; not a verified 60 FPS stream. The installed real VNC server was `wayvnc 0.5.0 / neatvnc 0.5.4`, transporting Tight/basic zlib. Source tap recorded every callback, including no-op damage.

Gate (2-vCPU sender budget) | QOI + x264 | WebP + x264
---|---:|---:
Idle ≤3% | 1.33% PASS | 1.42% PASS
Scroll ≤35% | 37.08% FAIL | 39.57% FAIL
Any idle/typing/scroll >60% (KILL) | not tripped | not tripped
Settled RGB exact | 3 frames, PASS | 3 frames, PASS
x264 exercised in scroll only (excluding ≤180 ms transition) | PASS | PASS

**Bandwidth, CPU and latency.** CPU is percent of a 2-vCPU budget; replay rows add measured estimated capture/refinement CPU, VNC rows report actual server CPU. p50/p95 milliseconds are per transmitted update. Live RFB encode latency is not isolated; the PNG baseline supplies the full-frame encode comparator.

Codec | Regime | Updates | CPU % | kbps | Encode p50/p95 ms | Decode p50/p95 ms | Serial p50/p95 ms
---|---|---:|---:|---:|---:|---:|---:
PNG full-frame | idle | 34 | 50.46 | 64809.78 | 59.73/71.03 | 19.68/24.10 | 80.62/90.30
PNG full-frame | typing | 42 | 57.74 | 74649.75 | 59.43/64.17 | 18.56/23.32 | 78.77/88.36
PNG full-frame | scroll | 133 | 154.59 | 209826.98 | 58.99/62.89 | 19.84/23.31 | 78.85/84.93
PNG full-frame | settle | 5 | 22.58 | 31381.75 | 59.13/61.01 | 20.55/23.36 | 80.25/81.78
x264 4:2:0 | idle | 34 | 12.74 | 311.98 | 13.22/15.35 | 2.87/3.34 | 16.35/18.30
x264 4:2:0 | typing | 42 | 15.62 | 22.33 | 13.59/15.47 | 2.85/3.93 | 16.40/21.32
x264 4:2:0 | scroll | 133 | 46.52 | 8189.68 | 14.35/18.86 | 3.45/5.44 | 18.25/25.16
x264 4:2:0 | settle | 5 | 7.91 | 1712.45 | 18.26/21.76 | 3.59/4.96 | 23.17/26.17
x264 4:4:4 | idle | 34 | 11.74 | 482.98 | 11.28/16.26 | 9.21/12.62 | 20.60/31.74
x264 4:4:4 | typing | 42 | 14.67 | 24.25 | 11.85/14.43 | 9.09/12.33 | 21.23/28.52
x264 4:4:4 | scroll | 133 | 42.13 | 7954.68 | 12.30/16.24 | 9.35/12.00 | 21.72/27.31
x264 4:4:4 | settle | 5 | 6.57 | 1776.94 | 14.09/16.94 | 9.45/11.31 | 23.53/28.26
libaom screen AV1 | idle | 34 | 15.75 | 15.83 | 11.97/18.52 | 2.07/3.24 | 14.10/20.92
libaom screen AV1 | typing | 42 | 16.68 | 12.53 | 11.08/13.06 | 2.05/2.32 | 13.21/15.19
libaom screen AV1 | scroll | 133 | 76.72 | 1886.73 | 16.61/20.03 | 2.64/3.48 | 19.25/23.51
libaom screen AV1 | settle | 5 | 12.47 | 289.18 | 17.21/36.48 | 2.86/5.38 | 20.07/41.86
Hybrid QOI | idle | 21 | 1.33 | 83.88 | 0.09/0.21 | 0.34/0.88 | 0.44/1.08
Hybrid QOI | typing | 23 | 1.91 | 47.86 | 0.06/0.28 | 0.19/1.46 | 0.27/1.75
Hybrid QOI | scroll | 134 | 37.08 | 13983.57 | 10.69/14.46 | 2.13/3.71 | 13.00/17.19
Hybrid QOI | settle | 5 | 7.98 | 14581.41 | 14.14/29.66 | 2.38/150.76 | 16.52/178.63
Hybrid WebP | idle | 21 | 1.42 | 80.90 | 0.25/0.43 | 0.25/0.30 | 0.50/0.68
Hybrid WebP | typing | 23 | 1.99 | 44.71 | 0.21/0.51 | 0.23/0.34 | 0.45/0.86
Hybrid WebP | scroll | 134 | 39.57 | 13049.66 | 11.45/14.76 | 2.13/5.18 | 13.66/20.37
Hybrid WebP | settle | 5 | 8.72 | 12062.76 | 11.06/39.12 | 4.10/17.15 | 13.60/56.17
WayVNC Tight/zlib | idle | 22 | 8.98 | 1543.48 | not isolated | 0.10/0.23 | not measured
WayVNC Tight/zlib | typing | 23 | 1.55 | 58.14 | not isolated | 0.08/0.16 | not measured
WayVNC Tight/zlib | scroll | 69 | 44.17 | 71827.75 | not isolated | 9.16/15.74 | not measured
WayVNC Tight/zlib | settle | 3 | 9.07 | 13236.30 | not isolated | 6.42/14.21 | not measured

**Settled frame fidelity.** All tested still updates reconstructed exactly. Compared video operates at independent codec settings, not identical bitrate/quality. Intervals below are min–max across the quiet/settle frames, not the first motion-transition sample.

Codec | Frames | Changed RGB pixels | RGB PSNR (dB) | Luma SSIM
---|---:|---:|---:|---:
PNG full-frame | 2 | 0 | ∞ | 1.000000
x264 4:2:0 | 2 | 2,067,151–2,067,981 | 33.63–33.88 | 0.991036–0.992257
x264 4:4:4 | 2 | 2,068,408–2,068,721 | 35.59–36.20 | 0.991168–0.992344
libaom screen AV1 | 2 | 2,067,393–2,067,419 | 33.77–33.81 | 0.993226–0.993618
Hybrid QOI | 3 | 0 | ∞ | 1.000000
Hybrid WebP | 3 | 0 | ∞ | 1.000000

Screen-tuned libaom exceeded the 60% kill reference at 72.57% encoder CPU alone (76.72% incl. capture). The hybrid delivered exact settled text, but exceeded 35% sender scroll CPU and did not verify real-time delivery/pacing. Keep current WayVNC; before reopening promotion, reduce the full-frame color conversion/x264 cost and rerun with a real paced transport and physical two-core host.

## Browser snapshots

Three cold Chromium runs × 10 turns. Dashboard has 511 top-document controls; browser process proves two nested OOPIF target sessions. Shipping finds both shadow roots but neither OOPIF. Unified discovers all 12 target controls per run (3 per surface). Modal/full subtree changes are scored, not dropped.

Gate | Measured | Result
---|---|---
Stateful token reduction ≥55% aggregate (27 turns) | 87.07% | PASS
Stateful token reduction ≥55% every turn (strict reading) | -1.23% worst (modal close restores the tree); modal open also below 55% | FAIL
Candidate extraction + diff p95 ≤120 ms | 87.48/127.80 ms p50/p95; shipping 102.94/150.60 ms | FAIL
Candidate p95 >300 ms (KILL) | 127.80 ms | not tripped
Discovery lift ≥20 pp vs non-piercing DOM | +100 pp (0/36 → 36/36); +50 pp vs shipping (18/36 → 36/36) | PASS
Diff drift 0% | 0/30 mismatches against fresh full AX | PASS
Scoped canvas fallback | 147×101 crop, 1,879 PNG bytes, fixture mark clicked in 3/3 runs | PASS

Exact turn sizes below are for repeat 1; all repeats and timings are in `evidence.json`.

Step | Action | Shipping bytes | Diff bytes | Shipping cl100k tokens | Diff cl100k tokens
---:|---|---:|---:|---:|---:
1 | initial | 60828 | 63218 | 21138 | 21377
2 | refresh | 60846 | 112 | 21141 | 35
3 | filter | 60823 | 89 | 21139 | 33
4 | open-shadow | 60833 | 115 | 21142 | 43
5 | closed-shadow | 60843 | 115 | 21145 | 42
6 | outer-frame | 60843 | 118 | 21145 | 42
7 | inner-frame | 60843 | 122 | 21145 | 43
8 | open-modal | 445 | 309 | 149 | 86
9 | close-modal+canvas | 60858 | 63307 | 21146 | 21407
10 | insert-delete | 60875 | 429 | 21146 | 156

Retain flattened-frame discovery as a correctness result. Before another promotion run, test event-driven AX invalidation to eliminate redundant full reads, and represent modal visibility as state over a retained tree so close can restore it without retransmitting it. The current delta protocol proves reconstruction, not navigation/race safety in production.

**Verification:** 143 Rust repository tests and 5 prototype tests passed (`CARGO_INCREMENTAL=0`, `cargo test -j 1`). No runtime changes, merge, or production verification.
