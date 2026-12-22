# wallr vs awww benchmark

> Local release-build comparison of wallpaper switching performance.
> Latency is command submission time, not measured presentation time.
> Lower latency, RAM, and CPU values are better.

- Date (UTC): 2026-12-22 14:51:25
- Host: ElitePC
- wallr client binary: `/home/programmersd/Projects/github/wallr/target/release/wallr`
- Benchmark IPC socket: `/run/user/1000/wallr-benchmark-20261222-145125.sock`
- awww namespace: `wallr-benchmark-20261222-145125`
- wallr version: wallr 0.9.0
- awww version: awww 0.12.1
- Wayland display: wayland-1
- wallr daemon FFmpeg linkage: dynamic (libavcodec.so.63, libavformat.so.63, libavutil.so.61, libswscale.so.10)
- Memory baseline: sampled after both daemons showed the same image for 5 seconds


## how to read this report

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
| wallr | 32.3 | 0.0% | 3 |
| awww | 2.6 | 0.0% | 1 |

| Program | RSS (MiB) | PSS (MiB) | Anonymous (MiB) | Private (MiB) | Non-anonymous RSS (MiB) |
|:--|--:|--:|--:|--:|--:|
| wallr | 32.3 | 22.3 | 6.1 | 20.9 | 26.2 |
| awww | 2.6 | 0.6 | 0.2 | 0.4 | 2.5 |

> 🏆 Winner (idle baseline RAM): awww: 12.33× leaner than wallr (2.6 MiB vs 32.3 MiB).
> ℹ️ CPU sample (idle baseline): wallr 0.0% vs awww 0.0% (one-second process CPU time).

## ⚡ Hot same-image static latency

This measures an idempotent request after both daemons already show the image.
🏆 The fastest mean latency wins this round.

| Command | Mean Wall Time [ms] | Change | Factor |
|:---|---:|---:|:---|
| `wallr set '/home/programmersd/Projects/github/wallr/samples/image_04.png' --duration 0 --no-theme` | 1.2 ± 1.1 |  |  |
| `awww img --namespace 'wallr-benchmark-20261222-145125' '/home/programmersd/Projects/github/wallr/samples/image_04.png'` | 14.1 ± 1.1 | +1050.0% | (11.5x slower) |

> 🏆 Winner: wallr: 11.75× faster than awww (1.2 ms vs 14.1 ms).

## 🚀 Zero-duration static path

Each timed command switches from a different static image with transitions disabled.
🏆 The fastest mean latency wins this round.
wallr uses `wl_shm` when the output has not used the GPU presentation path; otherwise it preserves the GPU surface protocol for compositor compatibility.

| Command | Mean Wall Time [ms] | Change | Factor |
|:---|---:|---:|:---|
| `wallr set '/home/programmersd/Projects/github/wallr/samples/image_04.png' --duration 0 --no-theme` | 10.7 ± 0.8 |  |  |
| `awww img --namespace 'wallr-benchmark-20261222-145125' '/home/programmersd/Projects/github/wallr/samples/image_04.png'` | 15.0 ± 2.4 | +40.8% | (1.4x slower) |

> 🏆 Winner: wallr: 1.40× faster than awww (10.7 ms vs 15.0 ms).

## 🔄 Distinct-image switch latency

This measures changing to several different images.
🏆 Each image below is its own round with its own winner.

### 🖼️ image_04.png
| Command | Mean Wall Time [ms] | Change | Factor |
|:---|---:|---:|:---|
| `wallr set '/home/programmersd/Projects/github/wallr/samples/image_04.png' --duration 0 --no-theme` | 11.5 ± 1.1 |  |  |
| `awww img --namespace 'wallr-benchmark-20261222-145125' '/home/programmersd/Projects/github/wallr/samples/image_04.png'` | 13.8 ± 0.8 | +19.7% |  |

> 🏆 Winner: wallr: 1.20× faster than awww (11.5 ms vs 13.8 ms).
### 🖼️ image_05.png
| Command | Mean Wall Time [ms] | Change | Factor |
|:---|---:|---:|:---|
| `wallr set '/home/programmersd/Projects/github/wallr/samples/image_05.png' --duration 0 --no-theme` | 12.7 ± 0.8 |  |  |
| `awww img --namespace 'wallr-benchmark-20261222-145125' '/home/programmersd/Projects/github/wallr/samples/image_05.png'` | 14.3 ± 2.2 | +12.9% |  |

> 🏆 Winner: wallr: 1.13× faster than awww (12.7 ms vs 14.3 ms).
### 🖼️ image_06.png
