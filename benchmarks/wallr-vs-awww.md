# historical wallpaper benchmark snapshot

This run was recorded on 2026-12-25 with wallr 0.11.0 and the earlier
benchmark report format. It is retained as a historical measurement, not as
a current 0.12.0 result or a general comparison.

- Host: nyx
- Compositor session: Wayland
- awww version: 0.12.1
- FFmpeg linkage: dynamic
- Memory baseline: both daemons showed the same image for five seconds
- Latency: command submission time, not image presentation time

## command submission latency

| Workload | wallr mean | awww mean |
|:--|--:|--:|
| Same-image request | 2.0 ms | 17.3 ms |
| Static image switch | 11.4 ms | 17.2 ms |
| Distinct image 04 | 11.5 ms | 17.2 ms |
| Distinct image 05 | 12.5 ms | 16.9 ms |
| Distinct image 06 | 12.0 ms | 16.8 ms |

## resident memory

| Sample | wallr RSS | awww RSS |
|:--|--:|--:|
| Settled baseline | 32.4 MiB | 2.6 MiB |
| After workload | 32.7 MiB | 2.6 MiB |
| RSS change | +0.3 MiB | +0.0 MiB |

The measurements describe one host, compositor, driver, build and workload.
They do not establish comparative performance across other systems. The
current benchmark script reports measurements without assigning an overall
winner. Run it again on the target machine before using these figures.
