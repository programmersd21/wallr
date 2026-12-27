# wallr vs awww benchmark

> Local release-build comparison of wallpaper switching performance.
> Latency is command submission time, not measured presentation time.
> Lower latency, RAM, and CPU values are better.

- Date (UTC): 2026-12-27 08:09:45
- Host: nyx
- wallr client binary: `/home/programmersd/Projects/github/wallr/target/release/wallr`
- Benchmark IPC socket: `/run/user/1000/wallr-benchmark-20261227-080945.sock`
- awww namespace: `wallr-benchmark-20261227-080945`
- wallr version: wallr 0.13.0
- awww version: awww 0.12.1
- Wayland display: wayland-1
- wallr daemon FFmpeg linkage: dynamic (libavcodec.so.63, libavformat.so.63, libavutil.so.61, libswscale.so.10)
- Memory baseline: sampled after both daemons showed the same image for 5 seconds


## Measurements

- **Latency:** time required to submit a wallpaper change.
- **RAM:** resident memory used by the daemon, shown in MiB.
- **CPU:** average process CPU use over a one-second sample.
- **Relative:** how much slower the second command was than wallr.

- wallr daemon binary: `/home/programmersd/Projects/github/wallr/target/release/wallr-daemon`
- wallr daemon target: `/home/programmersd/Projects/github/wallr/target/release/wallr-daemon`
## Daemon baseline

| Program | RAM (MiB) | CPU | Threads |
|:--|--:|--:|--:|
| wallr | 33.0 | 0.0% | 5 |
| awww | 2.7 | 0.0% | 1 |

| Program | RSS (MiB) | PSS (MiB) | Anonymous (MiB) | Private (MiB) | Non-anonymous RSS (MiB) |
|:--|--:|--:|--:|--:|--:|
| wallr | 33.0 | 13.5 | 6.1 | 11.0 | 26.9 |
| awww | 2.7 | 0.6 | 0.2 | 0.5 | 2.5 |

Resources (idle baseline): wallr=33.0 MiB, awww=2.7 MiB; CPU wallr=0.0%, awww=0.0%.

## Same-image request latency

This measures an idempotent request after both daemons already show the image.
The table reports the measured mean and spread for each command.

| Command | Mean Wall Time [ms] | Change | Factor |
|:---|---:|---:|:---|
| `wallr set '/home/programmersd/Projects/github/wallr/samples/image_04.png' --duration 0 --no-theme` | 8.4 ± 7.6 |  |  |
| `awww img --namespace 'wallr-benchmark-20261227-080945' '/home/programmersd/Projects/github/wallr/samples/image_04.png'` | 52.6 ± 6.7 | +526.1% | (6.3x slower) |

Latency: wallr=8.4 ms, awww=52.6 ms.

## Static image switching

Each timed command switches from a different static image with transitions disabled.
The table reports the measured mean and spread for each command.
wallr uses `wl_shm` when the output has not used the GPU presentation path; otherwise it preserves the GPU surface protocol for compositor compatibility.

| Command | Mean Wall Time [ms] | Change | Factor |
|:---|---:|---:|:---|
| `wallr set '/home/programmersd/Projects/github/wallr/samples/image_04.png' --duration 0 --no-theme` | 32.3 ± 1.3 |  |  |
| `awww img --namespace 'wallr-benchmark-20261227-080945' '/home/programmersd/Projects/github/wallr/samples/image_04.png'` | 47.5 ± 6.8 | +47.0% | (1.5x slower) |

Latency: wallr=32.3 ms, awww=47.5 ms.

## Distinct-image switching

This measures changing to several different images.
Each image below is measured as a separate workload.

### image_04.png
| Command | Mean Wall Time [ms] | Change | Factor |
|:---|---:|---:|:---|
| `wallr set '/home/programmersd/Projects/github/wallr/samples/image_04.png' --duration 0 --no-theme` | 40.7 ± 18.4 |  |  |
| `awww img --namespace 'wallr-benchmark-20261227-080945' '/home/programmersd/Projects/github/wallr/samples/image_04.png'` | 47.7 ± 7.9 | +17.4% |  |

Latency: wallr=40.7 ms, awww=47.7 ms.
### image_05.png
| Command | Mean Wall Time [ms] | Change | Factor |
|:---|---:|---:|:---|
| `wallr set '/home/programmersd/Projects/github/wallr/samples/image_05.png' --duration 0 --no-theme` | 38.1 ± 2.3 |  |  |
| `awww img --namespace 'wallr-benchmark-20261227-080945' '/home/programmersd/Projects/github/wallr/samples/image_05.png'` | 45.4 ± 7.0 | +18.9% |  |

Latency: wallr=38.1 ms, awww=45.4 ms.
### image_06.png
| Command | Mean Wall Time [ms] | Change | Factor |
|:---|---:|---:|:---|
| `wallr set '/home/programmersd/Projects/github/wallr/samples/image_06.png' --duration 0 --no-theme` | 36.1 ± 2.8 |  |  |
| `awww img --namespace 'wallr-benchmark-20261227-080945' '/home/programmersd/Projects/github/wallr/samples/image_06.png'` | 41.2 ± 4.6 | +14.1% |  |

Latency: wallr=36.1 ms, awww=41.2 ms.

## Post-workload resident state

This shows memory and CPU after all wallpaper changes finish.

| Program | RAM (MiB) | CPU | Threads |
|:--|--:|--:|--:|
| wallr | 33.3 | 0.0% | 5 |
| awww | 2.7 | 0.0% | 1 |

| Program | RSS (MiB) | PSS (MiB) | Anonymous (MiB) | Private (MiB) | Non-anonymous RSS (MiB) |
|:--|--:|--:|--:|--:|--:|
| wallr | 33.3 | 13.7 | 6.2 | 11.2 | 27.0 |
| awww | 2.7 | 0.6 | 0.2 | 0.5 | 2.5 |

RSS change from the settled baseline after the switching workload:

| Program | RSS change |
|:--|--:|
| wallr | +0.2 MiB |
| awww | +0.0 MiB |

Resources (post-workload): wallr=33.3 MiB, awww=2.7 MiB; CPU wallr=0.0%, awww=0.0%.

## Daemon health

| Check | Result |
|:--|:--|
| wallr release daemon after workload | running |

## Scope

Results apply to this host, compositor, GPU and workload.
Latency measures command submission, not presentation.
Repeat on the target system before drawing broader conclusions.

Report saved to: `/home/programmersd/Projects/github/wallr/benchmarks/wallr-vs-awww.md`
