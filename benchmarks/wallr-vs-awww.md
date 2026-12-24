# wallr vs awww benchmark

> Local release-build comparison of wallpaper switching performance.
> Latency is command submission time, not measured presentation time.
> Lower latency, RAM, and CPU values are better.

- Date (UTC): 2026-12-24 15:54:38
- Host: nyx
- wallr client binary: `/home/programmersd/.cargo/bin/wallr`
- Benchmark IPC socket: `/run/user/1000/wallr-benchmark-20261224-155438.sock`
- awww namespace: `wallr-benchmark-20261224-155438`
- wallr version: wallr 0.10.0
- awww version: awww 0.12.1
- Wayland display: wayland-1
- wallr daemon FFmpeg linkage: dynamic (libavcodec.so.63, libavformat.so.63, libavutil.so.61, libswscale.so.10)
- Memory baseline: sampled after both daemons showed the same image for 5 seconds


## How to read this report

- **Latency:** time required to submit a wallpaper change.
- **RAM:** resident memory used by the daemon, shown in MiB.
- **CPU:** average process CPU use over a one-second sample.
- **Relative:** how much slower the second command was than wallr.
- **Verdict:** a winner is reported only for the workload actually measured.
- **Winner:** every step ends with a 🏆 winner line so you can skim the report.

- wallr daemon binary: `/home/programmersd/.cargo/bin/wallr-daemon`
- wallr daemon target: `/home/programmersd/.cargo/bin/wallr-daemon`
## 📊 Daemon baseline

| Program | RAM (MiB) | CPU | Threads |
|:--|--:|--:|--:|
| wallr | 32.3 | 0.0% | 4 |
| awww | 2.7 | 0.0% | 1 |

| Program | RSS (MiB) | PSS (MiB) | Anonymous (MiB) | Private (MiB) | Non-anonymous RSS (MiB) |
|:--|--:|--:|--:|--:|--:|
| wallr | 32.3 | 27.6 | 6.0 | 25.7 | 26.3 |
| awww | 2.7 | 0.9 | 0.2 | 0.6 | 2.6 |

> 🏆 Winner (idle baseline RAM): awww: 11.85× leaner than wallr (2.7 MiB vs 32.3 MiB).
> ℹ️ CPU sample (idle baseline): wallr 0.0% vs awww 0.0% (one-second process CPU time).

## ⚡ Hot same-image static latency

This measures an idempotent request after both daemons already show the image.
🏆 The fastest mean latency wins this round.

| Command | Mean Wall Time [ms] | Change | Factor |
|:---|---:|---:|:---|
| `wallr set '/home/programmersd/Projects/github/wallr/samples/image_04.png' --duration 0 --no-theme` | 2.8 ± 3.8 |  |  |
| `awww img --namespace 'wallr-benchmark-20261224-155438' '/home/programmersd/Projects/github/wallr/samples/image_04.png'` | 22.7 ± 3.2 | +718.2% | (8.2x slower) |

> 🏆 Winner: wallr: 8.11× faster than awww (2.8 ms vs 22.7 ms).

## 🚀 Zero-duration static path

Each timed command switches from a different static image with transitions disabled.
🏆 The fastest mean latency wins this round.
wallr uses `wl_shm` when the output has not used the GPU presentation path; otherwise it preserves the GPU surface protocol for compositor compatibility.

| Command | Mean Wall Time [ms] | Change | Factor |
|:---|---:|---:|:---|
| `wallr set '/home/programmersd/Projects/github/wallr/samples/image_04.png' --duration 0 --no-theme` | 14.6 ± 2.2 |  |  |
| `awww img --namespace 'wallr-benchmark-20261224-155438' '/home/programmersd/Projects/github/wallr/samples/image_04.png'` | 22.0 ± 3.2 | +50.9% | (1.5x slower) |

> 🏆 Winner: wallr: 1.51× faster than awww (14.6 ms vs 22.0 ms).

## 🔄 Distinct-image switch latency

This measures changing to several different images.
🏆 Each image below is its own round with its own winner.

### 🖼️ image_04.png
| Command | Mean Wall Time [ms] | Change | Factor |
|:---|---:|---:|:---|
| `wallr set '/home/programmersd/Projects/github/wallr/samples/image_04.png' --duration 0 --no-theme` | 15.9 ± 1.2 |  |  |
| `awww img --namespace 'wallr-benchmark-20261224-155438' '/home/programmersd/Projects/github/wallr/samples/image_04.png'` | 21.4 ± 3.2 | +34.9% | (1.3x slower) |

> 🏆 Winner: wallr: 1.35× faster than awww (15.9 ms vs 21.4 ms).
### 🖼️ image_05.png
| Command | Mean Wall Time [ms] | Change | Factor |
|:---|---:|---:|:---|
| `wallr set '/home/programmersd/Projects/github/wallr/samples/image_05.png' --duration 0 --no-theme` | 15.3 ± 1.8 |  |  |
| `awww img --namespace 'wallr-benchmark-20261224-155438' '/home/programmersd/Projects/github/wallr/samples/image_05.png'` | 20.8 ± 4.3 | +36.4% | (1.4x slower) |

> 🏆 Winner: wallr: 1.36× faster than awww (15.3 ms vs 20.8 ms).
### 🖼️ image_06.png
| Command | Mean Wall Time [ms] | Change | Factor |
|:---|---:|---:|:---|
| `wallr set '/home/programmersd/Projects/github/wallr/samples/image_06.png' --duration 0 --no-theme` | 14.3 ± 1.0 |  |  |
| `awww img --namespace 'wallr-benchmark-20261224-155438' '/home/programmersd/Projects/github/wallr/samples/image_06.png'` | 22.6 ± 2.4 | +58.4% | (1.6x slower) |

> 🏆 Winner: wallr: 1.58× faster than awww (14.3 ms vs 22.6 ms).

## 🧘 Post-workload resident state

This shows memory and CPU after all wallpaper changes finish.

| Program | RAM (MiB) | CPU | Threads |
|:--|--:|--:|--:|
| wallr | 32.6 | 0.0% | 4 |
| awww | 2.7 | 0.0% | 1 |

| Program | RSS (MiB) | PSS (MiB) | Anonymous (MiB) | Private (MiB) | Non-anonymous RSS (MiB) |
|:--|--:|--:|--:|--:|--:|
| wallr | 32.6 | 27.8 | 6.1 | 25.9 | 26.4 |
| awww | 2.7 | 0.9 | 0.2 | 0.6 | 2.6 |

RSS change from the settled baseline after the switching workload:

| Program | RSS change |
|:--|--:|
| wallr | +0.2 MiB |
| awww | +0.0 MiB |

> 🏆 Winner (post-workload RAM): awww: 11.93× leaner than wallr (2.7 MiB vs 32.6 MiB).
> ℹ️ CPU sample (post-workload): wallr 0.0% vs awww 0.0% (one-second process CPU time).

## 🩺 Daemon health

| Check | Result |
|:--|:--|
| wallr release daemon after workload | running |

## 🏁 Measured result

> 🏆 Overall winner: wallr: 5 round(s) won vs 2 for awww (0 tied).

wallr and awww are optimized for different trade-offs. This run measures
wallr's switching latency against awww's switching latency. It does not
establish a universal winner across all GPUs, compositors, resolutions,
idle states, animated images, or video formats.

Use the switching tables for latency decisions and the resident-state
table for idle RAM/CPU decisions.

Measured scope: this run reports the measured winner for each workload.
Static switching, idle resource use, and duplicate requests are not
universal claims; repeat the benchmark on the target compositor and GPU.

Report saved to: `/home/programmersd/Projects/github/wallr/benchmarks/wallr-vs-awww.md`
