#!/usr/bin/env bash
set -euo pipefail

usage() {
    cat <<'EOF'
usage: scripts/soak.sh --media FILE [--media FILE ...] [options]

options:
  --duration SEC   total run time (default: 86400)
  --interval SEC   sample and command interval (default: 30)
  --fps FPS        optional video frame-rate limit
  --log FILE       output log (default: soak-<timestamp>.log)
  --help           show this help

The script cycles through the supplied media, pauses and resumes playback,
and records daemon RSS, CPU, thread and file-descriptor counts plus `wallr
ipc info` output at each sample. It does not create virtual monitors.
Set WALLR_BIN to choose a local binary.
EOF
}

duration=86400
interval=30
log_file="soak-$(date -u +%Y%m%dT%H%M%SZ).log"
fps=""
media=()

while (($#)); do
    case "$1" in
        --duration)
            (($# >= 2)) || { echo 'missing value for --duration' >&2; exit 2; }
            duration=$2
            shift 2
            ;;
        --interval)
            (($# >= 2)) || { echo 'missing value for --interval' >&2; exit 2; }
            interval=$2
            shift 2
            ;;
        --fps)
            (($# >= 2)) || { echo 'missing value for --fps' >&2; exit 2; }
            fps=$2
            shift 2
            ;;
        --log)
            (($# >= 2)) || { echo 'missing value for --log' >&2; exit 2; }
            log_file=$2
            shift 2
            ;;
        --media)
            (($# >= 2)) || { echo 'missing value for --media' >&2; exit 2; }
            media+=("$2")
            shift 2
            ;;
        --help|-h)
            usage
            exit 0
            ;;
        *)
            echo "unknown option: $1" >&2
            usage >&2
            exit 2
            ;;
    esac
done

[[ $duration =~ ^[1-9][0-9]*$ ]] || { echo 'duration must be a positive integer' >&2; exit 2; }
[[ $interval =~ ^[1-9][0-9]*$ ]] || { echo 'interval must be a positive integer' >&2; exit 2; }
[[ -z $fps || $fps =~ ^[1-9][0-9]*$ ]] || { echo 'fps must be a positive integer' >&2; exit 2; }
((${#media[@]} > 0)) || { echo 'provide at least one --media file' >&2; exit 2; }

script_dir=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
project_root=$(cd -- "$script_dir/.." && pwd)
wallr_bin=${WALLR_BIN:-$project_root/target/release/wallr}
[[ -x $wallr_bin ]] || wallr_bin=$project_root/target/debug/wallr
[[ -x $wallr_bin ]] || { echo "wallr binary not found; build it or set WALLR_BIN" >&2; exit 1; }

for file in "${media[@]}"; do
    [[ -r $file ]] || { echo "media is not readable: $file" >&2; exit 2; }
done

daemon_pid() {
    pgrep -xo wallr-daemon || true
}

sample_process() {
    local pid=$1 stat status rss threads fds cpu
    [[ -r /proc/$pid/status ]] || return 1
    status=$(<"/proc/$pid/status")
    rss=$(awk '/^VmRSS:/ {print $2 " KiB"}' <<<"$status")
    threads=$(awk '/^Threads:/ {print $2}' <<<"$status")
    fds=$(find "/proc/$pid/fd" -mindepth 1 -maxdepth 1 2>/dev/null | wc -l)
    stat=$(<"/proc/$pid/stat")
    cpu=$(awk '{print $14 + $15}' <<<"$stat")
    printf 'pid=%s rss=%s threads=%s fds=%s cpu_ticks=%s' "$pid" "${rss:-unknown}" "${threads:-unknown}" "$fds" "$cpu"
}

log() {
    printf '[%s] %s\n' "$(date -u +%FT%TZ)" "$*" | tee -a "$log_file"
}

command_wallr() {
    timeout 10s "$wallr_bin" "$@"
}

log "soak started duration=${duration}s interval=${interval}s media=${#media[@]} binary=$wallr_bin"
failures=0
start=$SECONDS
next_media=0
cycle=0
while ((SECONDS - start < duration)); do
    file=${media[$next_media]}
    args=(set "$file" --no-theme)
    [[ -z $fps ]] || args+=(--fps "$fps")
    if command_wallr "${args[@]}" >/dev/null; then
        log "set ok file=$file"
    else
        log "ERROR set failed file=$file"
        failures=$((failures + 1))
    fi

    pid=$(daemon_pid)
    if [[ -n $pid ]]; then
        if sample=$(sample_process "$pid"); then
            log "sample $sample"
        else
            log "ERROR daemon disappeared while sampling pid=$pid"
            failures=$((failures + 1))
        fi
    else
        log 'ERROR wallr-daemon process not found'
        failures=$((failures + 1))
    fi

    if info=$(timeout 10s "$wallr_bin" ipc info 2>&1); then
        while IFS= read -r line; do
            case "$line" in
                outputs:*|\[*\]*|\ \ \ state:*|\ \ \ decoder:*|\ \ \ fps:*) log "playback $line" ;;
            esac
        done <<<"$info"
    else
        log "ERROR ipc info failed: $info"
        failures=$((failures + 1))
    fi

    if ((cycle > 0 && cycle % 10 == 0)); then
        if command_wallr ipc pause >/dev/null && command_wallr ipc resume >/dev/null; then
            log 'pause/resume ok'
        else
            log 'ERROR pause/resume failed'
            failures=$((failures + 1))
        fi
    fi

    next_media=$(((next_media + 1) % ${#media[@]}))
    cycle=$((cycle + 1))
    remaining=$((duration - (SECONDS - start)))
    ((remaining > 0)) || break
    sleep "$((remaining < interval ? remaining : interval))"
done

log "soak finished cycles=$cycle elapsed=$((SECONDS - start))s"
if ((failures > 0)); then
    log "soak failed: $failures required operation(s) failed"
    exit 1
fi
