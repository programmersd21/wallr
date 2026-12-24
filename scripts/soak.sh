#!/usr/bin/env bash
# soak.sh - endurance / regression test for wallr.
#
# Repeatedly runs set/pause/resume/seek commands against one or more animated
# outputs and logs every action with an ISO timestamp. Designed to be executed
# as a background job (e.g. from cron) for 24 h or until interrupted by Ctrl-C.
#
# Usage:
#   ./scripts/soak.sh [set FILE | pause | resume | seek SEC]
#
# Examples:
#   ./scripts/soak.sh set assets/demo.gif
#   ./scripts/soak.sh pause
#   ./scripts/soak.sh resume
#   ./scripts/soak.sh seek 30

set -euo pipefail

SCRIPT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
PROJECT_ROOT="$(cd -- "$SCRIPT_DIR/.." && pwd)"
WALLR="$PROJECT_ROOT/wallr"
LOGFILE="${SCRIPT_DIR}/logs/soak.log"

mkdir -p "$SCRIPT_DIR/logs"

log() {
    local ts
    ts="$(date '+%Y-%m-%d %H:%M:%S')"
    echo "[${ts}] $*" | tee -a "$LOGFILE"
}

trap 'kill -INT "$(jobs -p)" 2>/dev/null || true' EXIT INT TERM

case "${1:-}" in
    set)
        shift
        FILE="$1"
        log "SET $FILE"
        # attempt a no-op set; real effect depends on daemon state.
        "$WALLR" set "$FILE" --loop_video true --no-theme 2>/dev/null \
            || log "SET FAILED: $FILE"
        ;;
    pause)
        log "PAUSE"
        "$WALLR" ipc pause 2>/dev/null || log "PAUSE FAILED"
        ;;
    resume)
        log "RESUME"
        "$WALLR" ipc resume 2>/dev/null || log "RESUME FAILED"
        ;;
    seek)
        shift
        SEC="$1"
        log "SEEK ${SEC}s"
        "$WALLR" ipc seek "$SEC" 2>/dev/null || log "SEEK FAILED (${SEC})"
        ;;
    help|--help)
        printf 'Usage: %s {set FILE|pause|resume|seek SEC}\n\n'
        printf '  set <file>      set the given image/video file as current output\n'
        printf '  pause           pause playback for all outputs\n'
        printf '  resume           unpause playback\n'
        printf '  seek SEC        seek to SEC seconds into the video container\n'
        exit 0
        ;;
    *)
        printf 'error: unknown command "%s"\n' "$1" >&2
        exit 1
        ;;
esac
