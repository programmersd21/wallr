# benchmarks

the scripts cover separate workloads:

```sh
./scripts/benchmark-wallpapers.sh [image ...]
./scripts/benchmark-video.sh [video]
```

both benchmarks use dynamic ffmpeg by default. to require static linkage, set
`BENCHMARK_FFMPEG_LINKAGE=static`; prepare the toolchain with
`scripts/install-static-ffmpeg.sh` before building. each script verifies the
selected linkage and records it in the report. the wallpaper script also needs
a live wayland session, `hyperfine`, and awww. it starts isolated wallr and
awww daemons with temporary wallpaper layers. its switching rounds reset both
daemons to another image before each timed request, so they measure a real
switch rather than repeated no-op requests. the display is given
750 ms to settle before timing each switch, avoiding a benchmark-only burst of
outstanding compositor buffers. the initial memory baseline is sampled after
both daemons show the same image for five seconds. it reports command
submission latency, daemon memory, and one-second process cpu samples. the
report includes the rss change from the settled baseline to show memory
retained by the workload. submission latency does not measure when the new
image becomes visible. set
`WALLR_BIN` and `WALLR_DAEMON_BIN` to choose the binaries; use
`BENCHMARK_REPORT` to choose the report path. the script creates temporary
wallpaper layers during the run and removes its daemons afterward. systems
without ffmpeg development libraries can use the static helper and point both
override variables at the same verified static release build. the default
report path is `benchmarks/wallr-vs-awww.md`, so each run replaces the previous
report; set `BENCHMARK_REPORT` only when a separate report is needed.

dynamic builds use the default cargo features. static builds add
`--features static-ffmpeg`. the linkage variable selects and verifies the video
probe build; for wallpaper benchmarks it verifies the already-built daemon.
official release binaries remain statically linked.

the video script runs `video_probe` with software, vaapi, and nvdec. it measures
decoding, not compositor presentation, gpu rendering, or multi-monitor
playback. hardware results require a matching device and driver.

keep results with the host, compositor, gpu, driver, display layout, media,
and software versions. measurements from different machines are not directly
comparable. one run does not establish a universal winner.


## 0.13.0 measured notes (nyx, cachyos, dynamic ffmpeg)

idle settled static wallpaper, release build: wallr rss 32.7 mib / pss
13.4 mib / anonymous 6.1 mib / private 10.9 mib, 4 threads, 0.0% cpu (awww:
2.7 / 0.6 / 0.2 mib, 1 thread). most of wallr's rss is shared-library text
(26.7 mib non-anonymous): the daemon binary links the ffmpeg libraries and
the wgpu/vulkan stack even though the static path never initializes them, and
linux counts those shared pages in every mapped process's rss. pss and
anonymous memory are the comparable private-cost figures. splitting video
into a separate worker process was evaluated and deferred: the daemon would
still need the frame data, and copying decoded frames over ipc would offset
much of the saving while adding process-lifecycle failure modes. the static
path already avoids gpu initialization, the theme worker now starts lazily,
and allocator tuning (large allocations mmap-backed, trim on commit) keeps
freed frame memory out of the heap.

video probe on a generated 1080p30 clip (`benchmarks/video-20261227-072357.md`):
software decode 171 fps with zero dropped frames, vaapi hardware-active at
93 fps, nvdec unavailable on this host (no nvidia device) and correctly
reported as software fallback. two-output and 4k runs were not tested on
this machine (single output attached); multi-output results must come from a
dual-display host.

# endurance check

run `scripts/soak.sh --media FILE` to cycle media through the local daemon and
record rss, cpu ticks, thread count, open file descriptors, and per-output
playback details. supply multiple `--media` arguments to switch between files.
the default run lasts 2 hours and samples every 30 seconds. use
`--duration 14400` for an optional 4-hour check after major playback changes;
`--duration` and `--interval` can also shorten a local diagnostic run. the
script requires a running wayland daemon and does not create virtual outputs,
so multi-output checks need compositor-provided outputs.
