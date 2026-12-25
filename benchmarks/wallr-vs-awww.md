# wallr vs awww benchmark

> Local release-build comparison of wallpaper switching performance.
> Latency is command submission time, not measured presentation time.
> Lower latency, RAM, and CPU values are better.

- Date (UTC): 2026-12-25 16:38:48
- Host: nyx
- wallr client binary: `/home/programmersd/Projects/github/wallr/target/release/wallr`
- Benchmark IPC socket: `/run/user/1000/wallr-benchmark-20261225-163848.sock`
- awww namespace: `wallr-benchmark-20261225-163848`
- wallr version: wallr 0.11.0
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

- wallr daemon binary: `/home/programmersd/Projects/github/wallr/target/release/wallr-daemon`
- wallr daemon target: `/home/programmersd/Projects/github/wallr/target/release/wallr-daemon`
## 📊 Daemon baseline

| Program | RAM (MiB) | CPU | Threads |
|:--|--:|--:|--:|
| wallr | 32.4 | 0.0% | 4 |
| awww | 2.6 | 0.0% | 1 |

| Program | RSS (MiB) | PSS (MiB) | Anonymous (MiB) | Private (MiB) | Non-anonymous RSS (MiB) |
|:--|--:|--:|--:|--:|--:|
| wallr | 32.4 | 24.6 | 6.1 | 21.3 | 26.4 |
| awww | 2.6 | 0.5 | 0.2 | 0.4 | 2.5 |

> 🏆 Winner (idle baseline RAM): awww: 12.39× leaner than wallr (2.6 MiB vs 32.4 MiB).
> ℹ️ CPU sample (idle baseline): wallr 0.0% vs awww 0.0% (one-second process CPU time).

## ⚡ Hot same-image static latency

This measures an idempotent request after both daemons already show the image.
🏆 The fastest mean latency wins this round.

| Command | Mean Wall Time [ms] | Change | Factor |
|:---|---:|---:|:---|
| `wallr set '/home/programmersd/Projects/github/wallr/samples/image_04.png' --duration 0 --no-theme` | 2.0 ± 1.7 |  |  |
| `awww img --namespace 'wallr-benchmark-20261225-163848' '/home/programmersd/Projects/github/wallr/samples/image_04.png'` | 17.3 ± 1.9 | +750.0% | (8.5x slower) |

> 🏆 Winner: wallr: 8.65× faster than awww (2.0 ms vs 17.3 ms).

## 🚀 Zero-duration static path

Each timed command switches from a different static image with transitions disabled.
🏆 The fastest mean latency wins this round.
wallr uses `wl_shm` when the output has not used the GPU presentation path; otherwise it preserves the GPU surface protocol for compositor compatibility.

| Command | Mean Wall Time [ms] | Change | Factor |
|:---|---:|---:|:---|
| `wallr set '/home/programmersd/Projects/github/wallr/samples/image_04.png' --duration 0 --no-theme` | 11.4 ± 0.6 |  |  |
| `awww img --namespace 'wallr-benchmark-20261225-163848' '/home/programmersd/Projects/github/wallr/samples/image_04.png'` | 17.2 ± 2.0 | +50.8% | (1.5x slower) |

> 🏆 Winner: wallr: 1.51× faster than awww (11.4 ms vs 17.2 ms).

## 🔄 Distinct-image switch latency

This measures changing to several different images.
🏆 Each image below is its own round with its own winner.

### 🖼️ image_04.png
| Command | Mean Wall Time [ms] | Change | Factor |
|:---|---:|---:|:---|
| `wallr set '/home/programmersd/Projects/github/wallr/samples/image_04.png' --duration 0 --no-theme` | 11.5 ± 0.5 |  |  |
| `awww img --namespace 'wallr-benchmark-20261225-163848' '/home/programmersd/Projects/github/wallr/samples/image_04.png'` | 17.2 ± 1.5 | +49.9% | (1.5x slower) |

> 🏆 Winner: wallr: 1.50× faster than awww (11.5 ms vs 17.2 ms).
### 🖼️ image_05.png
| Command | Mean Wall Time [ms] | Change | Factor |
|:---|---:|---:|:---|
| `wallr set '/home/programmersd/Projects/github/wallr/samples/image_05.png' --duration 0 --no-theme` | 12.5 ± 0.5 |  |  |
| `awww img --namespace 'wallr-benchmark-20261225-163848' '/home/programmersd/Projects/github/wallr/samples/image_05.png'` | 16.9 ± 1.9 | +35.7% | (1.4x slower) |

> 🏆 Winner: wallr: 1.35× faster than awww (12.5 ms vs 16.9 ms).
### 🖼️ image_06.png
| Command | Mean Wall Time [ms] | Change | Factor |
|:---|---:|---:|:---|
| `wallr set '/home/programmersd/Projects/github/wallr/samples/image_06.png' --duration 0 --no-theme` | 12.0 ± 0.3 |  |  |
| `awww img --namespace 'wallr-benchmark-20261225-163848' '/home/programmersd/Projects/github/wallr/samples/image_06.png'` | 16.8 ± 2.3 | +40.2% | (1.4x slower) |

> 🏆 Winner: wallr: 1.40× faster than awww (12.0 ms vs 16.8 ms).

## 🧘 Post-workload resident state

This shows memory and CPU after all wallpaper changes finish.

| Program | RAM (MiB) | CPU | Threads |
|:--|--:|--:|--:|
| wallr | 32.7 | 0.0% | 4 |
| awww | 2.6 | 0.0% | 1 |

| Program | RSS (MiB) | PSS (MiB) | Anonymous (MiB) | Private (MiB) | Non-anonymous RSS (MiB) |
|:--|--:|--:|--:|--:|--:|
| wallr | 32.7 | 24.6 | 6.2 | 21.6 | 26.6 |
| awww | 2.6 | 0.5 | 0.2 | 0.4 | 2.5 |

RSS change from the settled baseline after the switching workload:

| Program | RSS change |
|:--|--:|
| wallr | +0.3 MiB |
| awww | +0.0 MiB |

> 🏆 Winner (post-workload RAM): awww: 12.50× leaner than wallr (2.6 MiB vs 32.7 MiB).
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
