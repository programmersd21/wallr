# wallr vs awww benchmark

> Local release-build comparison of wallpaper switching performance.
> Latency is command submission time, not measured presentation time.
> Lower latency, RAM, and CPU values are better.

- Date (UTC): 2026-12-26 07:10:15
- Host: nyx
- wallr client binary: `/home/programmersd/Projects/github/wallr/target/release/wallr`
- Benchmark IPC socket: `/run/user/1000/wallr-benchmark-20261226-071015.sock`
- awww namespace: `wallr-benchmark-20261226-071015`
- wallr version: wallr 0.12.0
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
| wallr | 32.6 | 0.0% | 4 |
| awww | 2.7 | 0.0% | 1 |

| Program | RSS (MiB) | PSS (MiB) | Anonymous (MiB) | Private (MiB) | Non-anonymous RSS (MiB) |
|:--|--:|--:|--:|--:|--:|
| wallr | 32.6 | 16.8 | 6.1 | 15.4 | 26.5 |
| awww | 2.7 | 0.5 | 0.2 | 0.4 | 2.5 |

Resources (idle baseline): wallr=32.6 MiB, awww=2.7 MiB; CPU wallr=0.0%, awww=0.0%.

## Same-image request latency

This measures an idempotent request after both daemons already show the image.
The table reports the measured mean and spread for each command.

| Command | Mean Wall Time [ms] | Change | Factor |
|:---|---:|---:|:---|
| `wallr set '/home/programmersd/Projects/github/wallr/samples/image_04.png' --duration 0 --no-theme` | 1.8 ± 1.3 |  |  |
| `awww img --namespace 'wallr-benchmark-20261226-071015' '/home/programmersd/Projects/github/wallr/samples/image_04.png'` | 18.3 ± 2.4 | +930.4% | (10.3x slower) |

Latency: wallr=1.8 ms, awww=18.3 ms.

## Static image switching

Each timed command switches from a different static image with transitions disabled.
The table reports the measured mean and spread for each command.
wallr uses `wl_shm` when the output has not used the GPU presentation path; otherwise it preserves the GPU surface protocol for compositor compatibility.

| Command | Mean Wall Time [ms] | Change | Factor |
|:---|---:|---:|:---|
| `wallr set '/home/programmersd/Projects/github/wallr/samples/image_04.png' --duration 0 --no-theme` | 11.6 ± 0.8 |  |  |
| `awww img --namespace 'wallr-benchmark-20261226-071015' '/home/programmersd/Projects/github/wallr/samples/image_04.png'` | 17.5 ± 1.8 | +50.8% | (1.5x slower) |

Latency: wallr=11.6 ms, awww=17.5 ms.

## Distinct-image switching

This measures changing to several different images.
Each image below is measured as a separate workload.

### image_04.png
| Command | Mean Wall Time [ms] | Change | Factor |
|:---|---:|---:|:---|
| `wallr set '/home/programmersd/Projects/github/wallr/samples/image_04.png' --duration 0 --no-theme` | 12.8 ± 1.5 |  |  |
| `awww img --namespace 'wallr-benchmark-20261226-071015' '/home/programmersd/Projects/github/wallr/samples/image_04.png'` | 16.9 ± 2.3 | +31.9% | (1.3x slower) |

Latency: wallr=12.8 ms, awww=16.9 ms.
### image_05.png
| Command | Mean Wall Time [ms] | Change | Factor |
|:---|---:|---:|:---|
| `wallr set '/home/programmersd/Projects/github/wallr/samples/image_05.png' --duration 0 --no-theme` | 12.6 ± 0.3 |  |  |
| `awww img --namespace 'wallr-benchmark-20261226-071015' '/home/programmersd/Projects/github/wallr/samples/image_05.png'` | 17.6 ± 2.6 | +40.3% | (1.4x slower) |

Latency: wallr=12.6 ms, awww=17.6 ms.
### image_06.png
| Command | Mean Wall Time [ms] | Change | Factor |
|:---|---:|---:|:---|
| `wallr set '/home/programmersd/Projects/github/wallr/samples/image_06.png' --duration 0 --no-theme` | 12.4 ± 0.3 |  |  |
| `awww img --namespace 'wallr-benchmark-20261226-071015' '/home/programmersd/Projects/github/wallr/samples/image_06.png'` | 17.2 ± 3.1 | +38.6% | (1.4x slower) |

Latency: wallr=12.4 ms, awww=17.2 ms.

## Post-workload resident state

This shows memory and CPU after all wallpaper changes finish.

| Program | RAM (MiB) | CPU | Threads |
|:--|--:|--:|--:|
| wallr | 32.8 | 0.0% | 4 |
| awww | 2.7 | 0.0% | 1 |

| Program | RSS (MiB) | PSS (MiB) | Anonymous (MiB) | Private (MiB) | Non-anonymous RSS (MiB) |
|:--|--:|--:|--:|--:|--:|
| wallr | 32.8 | 17.0 | 6.2 | 15.6 | 26.7 |
| awww | 2.7 | 0.5 | 0.2 | 0.4 | 2.5 |

RSS change from the settled baseline after the switching workload:

| Program | RSS change |
|:--|--:|
| wallr | +0.2 MiB |
| awww | +0.0 MiB |

Resources (post-workload): wallr=32.8 MiB, awww=2.7 MiB; CPU wallr=0.0%, awww=0.0%.

## Daemon health

| Check | Result |
|:--|:--|
| wallr release daemon after workload | running |

## Scope

Results apply to this host, compositor, GPU and workload.
Latency measures command submission, not presentation.
Repeat on the target system before drawing broader conclusions.

Report saved to: `/home/programmersd/Projects/github/wallr/benchmarks/wallr-vs-awww.md`
