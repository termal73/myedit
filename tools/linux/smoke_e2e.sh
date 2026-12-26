#!/bin/sh
# Headless smoke test of a Linux AppImage built with --e2e: generates a large
# JSON Lines file, then runs the app under Xvfb (no window on any desktop)
# twice: "Buscar todas" (src/e2e.rs) and the JSON panel (src/json_e2e.rs).
# Screenshots (.bmp, taken by egui itself) go to <out>/find and <out>/json.
#
#   tools/linux/run.sh sh tools/linux/smoke_e2e.sh dist/MyEdit-<v>-e2e-x86_64.AppImage [size_mb] [out]
#
# Files larger than RAM: give the container less memory than the file, e.g.
#   MYEDIT_DOCKER_ARGS="--memory 2g" tools/linux/run.sh sh tools/linux/smoke_e2e.sh <AppImage> 6144
# (the default "Automático" policy then reads uncached; the peak RSS printed
# for each run shows that memory stays bounded).
set -eu
appimage=$(readlink -f "$1")
size_mb=${2:-2048}
out=${3:-/src/dist/e2e}
data=/tmp/myedit-smoke.jsonl

rm -rf "$out"
mkdir -p "$out/find" "$out/json"

if [ ! -f "$data" ] || [ "$(stat -c %s "$data")" -lt $((size_mb * 1024 * 1024)) ]; then
    echo "generating $data ($size_mb MB)..."
    python3 - "$data" "$size_mb" <<'PY'
import sys
path, mb = sys.argv[1], int(sys.argv[2])
target = mb * 1024 * 1024
levels = ["INFO", "WARN", "ERROR", "DEBUG"]
users = ["ana", "bruno", "carla", "dani", "elena"]
lines = []
for i in range(20000):
    lvl = levels[(i * 7) % 4]
    extra = ', "flag": "needle-%d"' % i if i % 997 == 0 else ""
    lines.append('{"id": %d, "level": "%s", "user": {"name": "%s", "age": %d}, "ms": %d, "msg": "request %d done"%s}\n'
                 % (i, lvl, users[i % 5], 20 + i % 50, (i * 37) % 5000, i, extra))
block = "".join(lines).encode()
written = 0
with open(path, "wb") as f:
    while written < target:
        f.write(block)
        written += len(block)
print(written, "bytes")
PY
fi
ls -l "$data"

export LIBGL_ALWAYS_SOFTWARE=1 APPIMAGE_EXTRACT_AND_RUN=1
run() {
    # Up to 10 minutes per run; the app closes its window when the script ends.
    start=$(date +%s)
    timeout 600 xvfb-run -a -s "-screen 0 1280x800x24" "$appimage" "$data" >"$1/stdout.txt" 2>"$1/stderr.txt" &
    job=$!
    # Peak resident memory of the app (VmHWM, sampled until it exits).
    peak=0
    while kill -0 "$job" 2>/dev/null; do
        pid=$(pgrep -f 'appimage_extracted.*/AppRun' | head -1 || true)
        if [ -n "$pid" ]; then
            hwm=$(awk '/^VmHWM:/ {print $2}' "/proc/$pid/status" 2>/dev/null || true)
            if [ -n "$hwm" ] && [ "$hwm" -gt "$peak" ]; then peak=$hwm; fi
        fi
        sleep 0.3
    done
    if wait "$job"; then status=ok; else status="exit $?"; fi
    echo "$(basename "$1"): $status in $(( $(date +%s) - start ))s, $(ls "$1"/*.bmp 2>/dev/null | wc -l) screenshots, peak RSS $((peak / 1024)) MB"
}

# Subshells with export: assignments prefixed to a shell function call are
# not passed to the commands it runs (dash).
(
    export MYEDIT_E2E_FIND='needle-[0-9]+' MYEDIT_E2E_REGEX=1 MYEDIT_E2E_DIR="$out/find" \
        MYEDIT_E2E_SHOTS=6 MYEDIT_E2E_INTERVAL_MS=400 MYEDIT_E2E_CLICK_ROW=3
    run "$out/find"
)
(
    export MYEDIT_E2E_JSON_DIR="$out/json" MYEDIT_E2E_JSON_FIELD=.level \
        MYEDIT_E2E_JSON_ROW='.user.age|>=|60' MYEDIT_E2E_JSON_EXPORT=1
    run "$out/json"
)
