#!/usr/bin/env bash
set -euo pipefail

# Reproducible decoder benchmark. This measures decode/transfer behavior, not
# compositor presentation or GPU render time.

root_dir=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
if [[ "${1:-}" == --help || "${1:-}" == -h ]]; then
    printf 'usage: BENCHMARK_FFMPEG_LINKAGE=dynamic|static %s [video]\n' "$0"
    printf 'dynamic FFmpeg is the default; static mode requires scripts/install-static-ffmpeg.sh.\n'
    exit 0
fi
input=${1:-"$root_dir/assets/demo.mkv"}
# defaults: the demo clip and a timestamped report under benchmarks/.
# both can be overridden from the environment or the first argument.
report=${BENCHMARK_REPORT:-"$root_dir/benchmarks/video-$(date -u +%Y%m%d-%H%M%S).md"}
ffmpeg_linkage=${BENCHMARK_FFMPEG_LINKAGE:-dynamic}
# read the workspace version straight from Cargo.toml - no cargo invocation
# just for a version string.
wallr_version=$(awk '/^\[workspace.package\]/{in_workspace=1; next} /^\[/{in_workspace=0} in_workspace && /^version =/{gsub(/[" ]/, "", $3); print $3; exit}' "$root_dir/Cargo.toml")

[[ -s "$input" ]] || { echo "error: missing video: $input" >&2; exit 2; }
# which cargo feature set corresponds to the requested linkage.
case "$ffmpeg_linkage" in
    dynamic) cargo_features=() ;;
    static) cargo_features=(--features static-ffmpeg) ;;
    *) echo "error: BENCHMARK_FFMPEG_LINKAGE must be dynamic or static" >&2; exit 2 ;;
esac
mkdir -p "$(dirname "$report")"
probe="$root_dir/target/release/examples/video_probe"
cargo build -q -p wallr-core --example video_probe --release "${cargo_features[@]}"
# don't trust the build flags - inspect the produced binary and see which
# ffmpeg it actually links.
command -v readelf >/dev/null || { echo "error: readelf is required to verify FFmpeg linkage" >&2; exit 2; }
dynamic_section=$(readelf -d "$probe" 2>/dev/null) || {
    echo "error: could not inspect video probe dynamic dependencies" >&2
    exit 2
}
ffmpeg_libraries=$(grep -oE 'libav[^]]*\.so[^]]*|libsw(scale|resample)[^]]*' <<<"$dynamic_section" \
    | sort -u || true)
if [[ -n "$ffmpeg_libraries" ]]; then
    if [[ "$ffmpeg_linkage" == static ]]; then
        echo "error: static FFmpeg requested, but the probe links: ${ffmpeg_libraries//$'\n'/, }" >&2
        echo "run scripts/install-static-ffmpeg.sh and build with BENCHMARK_FFMPEG_LINKAGE=static" >&2
        exit 2
    fi
    ffmpeg_linkage="dynamic (${ffmpeg_libraries//$'\n'/, })"
else
    if [[ "$ffmpeg_linkage" == dynamic ]]; then
        echo "error: dynamic FFmpeg requested, but no dynamic FFmpeg libraries were found" >&2
        echo "set BENCHMARK_FFMPEG_LINKAGE=static to benchmark this probe" >&2
        exit 2
    fi
    ffmpeg_linkage=static
fi

run_probe() {
    # runs the probe for one backend and captures both its output and bash's
    # time report (wall/user/sys seconds).
    local backend=$1
    TIMEFORMAT='wall_seconds=%R user_seconds=%U system_seconds=%S'
    { time "$probe" "$input" "$backend"; } 2>&1
}

# the probe exits non-zero on failure; tolerate that here so the `result: PASS`
# check below owns the failure path and prints the actionable message.
software=$(run_probe software || true)
if ! grep -qx 'result: pass' <<<"$software"; then
    printf 'error: software probe failed; no benchmark report generated\n%s\n' "$software" >&2
    exit 1
fi
# hardware backends are allowed to fail (no gpu, no driver) - the report just
# marks them unavailable.
vaapi=$(run_probe vaapi || true)
nvdec=$(run_probe nvdec || true)

# pull the numbers back out of the probe's human-readable output. ugly, but
# the probe's output format is stable and meant for exactly this.
frames=$(awk '/^decoded / {print $2; exit}' <<<"$software")
vaapi_frames=$(awk '/^decoded / {print $2; exit}' <<<"$vaapi")
nvdec_frames=$(awk '/^decoded / {print $2; exit}' <<<"$nvdec")
software_rate=$(sed -n 's/^decoded .* (\([0-9.]*\) fps,.*/\1/p' <<<"$software" | head -n1)
software_state=$(sed -n 's/^active backend: .* (state: \([^,]*\),.*/\1/p' <<<"$software" | head -n1)
vaapi_rate=$(sed -n 's/^decoded .* (\([0-9.]*\) fps,.*/\1/p' <<<"$vaapi" | head -n1)
vaapi_backend=$(sed -n 's/^active backend: \([^ ]*\) (state:.*/\1/p' <<<"$vaapi" | head -n1)
vaapi_state=$(sed -n 's/^active backend: .* (state: \([^,]*\),.*/\1/p' <<<"$vaapi" | head -n1)
nvdec_rate=$(sed -n 's/^decoded .* (\([0-9.]*\) fps,.*/\1/p' <<<"$nvdec" | head -n1)
nvdec_backend=$(sed -n 's/^active backend: \([^ ]*\) (state:.*/\1/p' <<<"$nvdec" | head -n1)
nvdec_state=$(sed -n 's/^active backend: .* (state: \([^,]*\),.*/\1/p' <<<"$nvdec" | head -n1)
software_drops=$(awk -F'dropped frames: ' '/^active backend:/ {gsub(/\).*/, "", $2); print $2; exit}' <<<"$software")
vaapi_drops=$(awk -F'dropped frames: ' '/^active backend:/ {gsub(/\).*/, "", $2); print $2; exit}' <<<"$vaapi")
nvdec_drops=$(awk -F'dropped frames: ' '/^active backend:/ {gsub(/\).*/, "", $2); print $2; exit}' <<<"$nvdec")
software_cpu=$(awk -F'[ =]' '/^wall_seconds=/ {printf "%.3f", $4 + $6; exit}' <<<"$software")
vaapi_cpu=$(awk -F'[ =]' '/^wall_seconds=/ {printf "%.3f", $4 + $6; exit}' <<<"$vaapi")
nvdec_cpu=$(awk -F'[ =]' '/^wall_seconds=/ {printf "%.3f", $4 + $6; exit}' <<<"$nvdec")

if [[ -z "$frames" || -z "$software_rate" || -z "$software_state" || -z "$software_drops" || -z "$software_cpu" ]]; then
    printf 'error: software probe output was incomplete; no benchmark report generated\n%s\n' "$software" >&2
    exit 1
fi

vaapi_reason=""
# a hw result only counts if it really stayed on hardware: right backend,
# hardware-active state, probe passed, and no fallback along the way.
if [[ $vaapi_backend != vaapi || $vaapi_state != 'hardware active' ]] || ! grep -qx 'result: pass' <<<"$vaapi" || ! grep -qx 'fallback occurred: false' <<<"$vaapi"; then
    vaapi_reason="probe failed, fell back, or did not remain hardware active (backend: ${vaapi_backend:-unavailable}, state: ${vaapi_state:-unavailable})"
    vaapi_frames='' vaapi_rate='' vaapi_cpu='' vaapi_drops=''
fi

nvdec_reason=""
if [[ $nvdec_backend != nvdec || $nvdec_state != 'hardware active' ]] || ! grep -qx 'result: pass' <<<"$nvdec" || ! grep -qx 'fallback occurred: false' <<<"$nvdec"; then
    nvdec_reason="probe failed, fell back, or did not remain hardware active (backend: ${nvdec_backend:-unavailable}, state: ${nvdec_state:-unavailable})"
    nvdec_frames='' nvdec_rate='' nvdec_cpu='' nvdec_drops=''
fi

# the report is plain markdown with a table; unavailable numbers print as
# "unavailable" so the table stays aligned.
{
    echo "# wallr video decoder benchmark"
    echo
    echo "Machine-specific decoder measurements. This report does not measure compositor presentation or GPU render time."
    echo
    printf -- '- Date (UTC): %s\n' "$(date -u '+%Y-%m-%d %H:%M:%S')"
    printf -- '- Host: %s\n' "$(uname -n)"
    printf -- '- Input: `%s`\n' "$input"
    printf -- '- wallr version: %s\n' "$wallr_version"
    printf -- '- FFmpeg linkage: %s\n' "$ffmpeg_linkage"
    echo
    echo "| Backend | Frames | Throughput (fps) | CPU time (s) | Decoder state | Dropped frames |"
    echo "|:--|--:|--:|--:|:--|--:|"
    printf '| Software | %s | %s | %s | %s | %s |\n' "${frames:-unavailable}" "${software_rate:-unavailable}" "${software_cpu:-unavailable}" "${software_state:-unavailable}" "${software_drops:-unavailable}"
    printf '| VAAPI | %s | %s | %s | %s | %s |\n' "${vaapi_frames:-unavailable}" "${vaapi_rate:-unavailable}" "${vaapi_cpu:-unavailable}" "${vaapi_state:-unavailable}" "${vaapi_drops:-unavailable}"
    printf '| NVDEC | %s | %s | %s | %s | %s |\n' "${nvdec_frames:-unavailable}" "${nvdec_rate:-unavailable}" "${nvdec_cpu:-unavailable}" "${nvdec_state:-unavailable}" "${nvdec_drops:-unavailable}"
    [[ -z $vaapi_reason ]] || printf '\n- VAAPI unavailable: %s.\n' "$vaapi_reason"
    [[ -z $nvdec_reason ]] || printf '\n- NVDEC unavailable: %s.\n' "$nvdec_reason"
} >"$report"

echo "Report saved to: $report"
