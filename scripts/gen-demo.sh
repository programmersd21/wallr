#!/usr/bin/env bash
# records assets/demo.mkv: cycles a few transition effects over the sample
# images while wf-recorder captures the screen. needs a running wallr daemon
# and a wlroots-ish compositor with wf-recorder.

set -euo pipefail

SCRIPT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
PROJECT_ROOT="$(cd -- "$SCRIPT_DIR/.." && pwd)"
cd "$PROJECT_ROOT"

# per-transition length, capture rate, and output file (first arg wins).
DURATION_MS="${DEMO_DURATION_MS:-2000}"
FPS="${DEMO_FPS:-60}"
OUT_MKV="${1:-assets/demo.mkv}"

if [[ ! "$DURATION_MS" =~ ^[1-9][0-9]*$ ]]; then
    printf '%s\n' "error: DEMO_DURATION_MS must be a positive integer" >&2
    exit 2
fi
# same 240 fps ceiling the daemon enforces.
if [[ ! "$FPS" =~ ^[1-9][0-9]{0,2}$ ]] || ((FPS > 240)); then
    printf '%s\n' "error: DEMO_FPS must be an integer from 1 to 240" >&2
    exit 2
fi

# the rotation order in the demo, one transition each.
EFFECTS=(
    fade
    wipe
    slide
    wave
    grow
    outer
)

# glob may find nothing, so check for an actual file before adding it.
IMAGES=()
for image in samples/*.png; do
    [[ -f "$image" ]] && IMAGES+=("$image")
done

if ((${#IMAGES[@]} == 0)); then
    printf '%s\n' "error: no samples/*.png found" >&2
    exit 1
fi

# prefer an existing build over rebuilding; release first because that's
# what the checked-in demo was made with.
if [[ -x ./target/release/wallr ]]; then
    WALLR=./target/release/wallr
elif [[ -x ./target/debug/wallr ]]; then
    WALLR=./target/debug/wallr
else
    printf '%s\n' "building wallr..."
    cargo build --release
    WALLR=./target/release/wallr
fi

if ! command -v wf-recorder >/dev/null 2>&1; then
    printf '%s\n' "error: wf-recorder is required" >&2
    exit 1
fi

mkdir -p -- "$(dirname -- "$OUT_MKV")"

REC_PID=""

# if the script dies (or is interrupted) mid-recording, stop the recorder so
# no orphan process keeps writing to the file.
cleanup() {
    if [[ -n "$REC_PID" ]] && kill -0 "$REC_PID" 2>/dev/null; then
# SIGINT, not kill: wf-recorder finalizes the mkv on interrupt.
kill -INT "$REC_PID" 2>/dev/null || true
        wait "$REC_PID" 2>/dev/null || true
    fi
}

trap cleanup EXIT INT TERM

# one transition per effect, with whatever flags show the effect off best.
run_transition() {
    local effect="$1"
    local image="$2"

    case "$effect" in
        fade)
            "$WALLR" set "$image" \
                --effect fade \
                --duration "${DURATION_MS}ms" \
                --easing bezier \
                --no-theme
            ;;
        wipe)
            "$WALLR" set "$image" \
                --effect wipe \
                --direction 1,0 \
                --duration "${DURATION_MS}ms" \
                --easing bezier \
                --no-theme
            ;;
        slide)
            "$WALLR" set "$image" \
                --effect slide \
                --direction 0,1 \
                --duration "${DURATION_MS}ms" \
                --easing bezier \
                --no-theme
            ;;
        wave)
            "$WALLR" set "$image" \
                --effect wave \
                --angle 45 \
                --duration "${DURATION_MS}ms" \
                --easing bezier \
                --no-theme
            ;;
        grow)
            "$WALLR" set "$image" \
                --effect grow \
                --origin bottom_right \
                --duration "${DURATION_MS}ms" \
                --easing bezier \
                --no-theme
            ;;
        outer)
            "$WALLR" set "$image" \
                --effect outer \
                --origin top_left \
                --duration "${DURATION_MS}ms" \
                --easing bezier \
                --no-theme
            ;;
        *)
            printf 'error: unknown effect: %s\n' "$effect" >&2
            return 1
            ;;
    esac
}

run_rotation() {
    local i effect image
    local duration_seconds

    # milliseconds -> seconds for `sleep`, with decimals.
    duration_seconds="$(awk "BEGIN { printf \"%.3f\", ${DURATION_MS} / 1000 }")"

    # walk the effects, wrapping around the image list independently.
    for i in "${!EFFECTS[@]}"; do
        effect="${EFFECTS[$i]}"
        image="${IMAGES[$((i % ${#IMAGES[@]}))]}"

        printf '[%d/%d] %-6s <- %s\n' \
            "$((i + 1))" \
            "${#EFFECTS[@]}" \
            "$effect" \
            "$(basename -- "$image")"

        run_transition "$effect" "$image"

        # wait out the transition, plus a little slack so the next set doesn't
        # cut it off mid-animation.
        sleep "$duration_seconds"
        sleep 0.5
    done
}

printf '%s\n' "=========================================="
printf '%s\n' "wallr Transition Demo"
printf '%s\n' "=========================================="
printf 'duration: %sms\n' "$DURATION_MS"
printf 'capture:  %sfps\n' "$FPS"
printf 'output:   %s\n' "$OUT_MKV"
printf '%s\n' "=========================================="

# doctor is informational here - a warning (no theme provider, say) shouldn't
# abort the demo.
"$WALLR" doctor || true

# give the compositor a moment to settle before capture starts.
printf '%s\n' "settling desktop..."
sleep 2

printf '%s\n' "starting wf-recorder..."

wf-recorder \
    -f "$OUT_MKV" \
    -r "$FPS" &

REC_PID=$!

# wf-recorder can die immediately (bad output path, no screencopy support);
# catch that before spending the whole rotation talking to a dead pipe.
sleep 3
if ! kill -0 "$REC_PID" 2>/dev/null; then
    wait "$REC_PID" || true
    printf '%s\n' "error: wf-recorder exited during startup" >&2
    exit 1
fi

run_rotation

printf '%s\n' "stopping recorder..."

kill -INT "$REC_PID" 2>/dev/null || true
if ! wait "$REC_PID"; then
    REC_PID=""
    printf '%s\n' "error: wf-recorder failed" >&2
    exit 1
fi
REC_PID=""

if [[ ! -s "$OUT_MKV" ]]; then
    printf '%s\n' "error: recording failed" >&2
    exit 1
fi

printf '%s\n' "=========================================="
printf 'MKV written to: %s\n' "$OUT_MKV"
printf '%s\n' "=========================================="
