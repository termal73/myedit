#!/bin/sh
# End-to-end test of the Linux self-update, AppImage -> AppImage, against a
# LOCAL server only (python http.server on 127.0.0.1) with a throwaway
# ed25519 key: never the real update server.
#
#   tools/linux/run.sh sh tools/linux/update_e2e.sh
#
# 1. Builds the current version (debug + e2e: debug builds honour
#    MYEDIT_UPDATE_URL / MYEDIT_UPDATE_PUBKEY) and the same code as
#    version +1 patch, both as AppImages.
# 2. Serves latest.json (Windows part + signed "linux" object) and the new
#    AppImage, starts the old AppImage under Xvfb with MYEDIT_E2E_UPDATE=1
#    (installs the update as soon as it is announced).
# 3. Checks: the old process exits, $APPIMAGE now is the new version, the
#    previous one is kept as .old, and the new version is running with the
#    same file argument.
set -eu
root=$(cd "$(dirname "$0")/../.." && pwd)
w=/tmp/myedit-update-e2e
rm -rf "$w"
mkdir -p "$w/srv" "$w/app" "$w/home"

# --- the two versions
sh "$root/tools/build_appimage.sh" --debug --e2e --out "$w/build-old" | tail -1
old_img=$(ls "$w"/build-old/*.AppImage)
old_v=$(python3 -c "import json,sys; print(json.load(open(sys.argv[1]))['version'])" "$old_img.json")
new_v=$(python3 -c "import sys; a,b,c=sys.argv[1].split('-')[0].split('.'); print(f'{a}.{b}.{int(c)+1}')" "$old_v")
mkdir -p "$w/src2"
cp -r "$root/Cargo.toml" "$root/Cargo.lock" "$root/crates" "$root/tools" "$root/packaging" "$w/src2/"
python3 - "$w/src2" "$old_v" "$new_v" <<'PY'
import re, sys, pathlib
root, old, new = pathlib.Path(sys.argv[1]), sys.argv[2], sys.argv[3]
toml = root / "crates/app/Cargo.toml"
toml.write_text(toml.read_text().replace(f'version = "{old}"', f'version = "{new}"', 1))
lock = root / "Cargo.lock"
lock.write_text(lock.read_text().replace(f'name = "myedit-app"\nversion = "{old}"', f'name = "myedit-app"\nversion = "{new}"'))
PY
CARGO_TARGET_DIR=/target/update-new sh "$w/src2/tools/build_appimage.sh" --debug --e2e --out "$w/build-new" | tail -1
new_img=$(ls "$w"/build-new/*.AppImage)
echo "old $old_v -> new $new_v"

# --- throwaway signing key and the manifest
# (PyNaCl: the OpenSSL of the build image cannot sign raw ed25519 messages)
python3 -c 'import nacl' 2>/dev/null || {
    apt-get update -qq >/dev/null && apt-get install -y -qq python3-nacl >/dev/null
}
cp "$new_img" "$w/srv/new.AppImage"
sha=$(sha256sum "$w/srv/new.AppImage" | cut -d' ' -f1)
size=$(stat -c %s "$w/srv/new.AppImage")
# Linux signatures are bound to the platform: "linux-x64:{version}:{sha256}".
keys=$(python3 - "linux-x64:$new_v:$sha" <<'PY'
import sys, nacl.signing
k = nacl.signing.SigningKey.generate()
print(k.verify_key.encode().hex(), k.sign(sys.argv[1].encode()).signature.hex())
PY
)
pub=${keys% *}
sig=${keys#* }
cat >"$w/srv/latest.json" <<EOF
{"version": "$new_v", "notes": "prueba local", "platform": "windows-x64",
 "exe": {"url": "http://127.0.0.1:8765/none.exe", "size": 1, "sha256": "00"},
 "sig": "00",
 "linux": {"version": "$new_v", "url": "http://127.0.0.1:8765/new.AppImage",
           "size": $size, "sha256": "$sha", "sig": "$sig"}}
EOF
(cd "$w/srv" && python3 -m http.server 8765 --bind 127.0.0.1 >"$w/http.log" 2>&1) &
http=$!
Xvfb :42 -screen 0 1280x800x24 -nolisten tcp >/dev/null 2>&1 &
xvfb=$!
sleep 1

# --- run the old version, as installed by a user
cp "$old_img" "$w/app/MyEdit.AppImage"
chmod 755 "$w/app/MyEdit.AppImage"
echo "hola" >"$w/doc.txt"
export DISPLAY=:42 LIBGL_ALWAYS_SOFTWARE=1 APPIMAGE_EXTRACT_AND_RUN=1 HOME="$w/home" \
    XDG_CACHE_HOME="$w/home/.cache" XDG_CONFIG_HOME="$w/home/.config" \
    MYEDIT_UPDATE_URL=http://127.0.0.1:8765/latest.json MYEDIT_UPDATE_PUBKEY="$pub" \
    MYEDIT_E2E_UPDATE=1
start=$(date +%s)
"$w/app/MyEdit.AppImage" "$w/doc.txt" >"$w/old.out" 2>&1 &
old=$!
status=fail
for _ in $(seq 1 120); do
    if ! kill -0 "$old" 2>/dev/null; then status=exited; break; fi
    sleep 1
done
echo "old process: $status after $(( $(date +%s) - start ))s"
sleep 5
ok=1
installed=$(APPIMAGE_EXTRACT_AND_RUN=1 "$w/app/MyEdit.AppImage" --version)
previous=$(APPIMAGE_EXTRACT_AND_RUN=1 "$w/app/MyEdit.AppImage.old" --version 2>/dev/null || echo missing)
echo "installed: $installed / kept: $previous"
[ "$installed" = "My Edit $new_v" ] || ok=0
[ "$previous" = "My Edit $old_v" ] || ok=0
[ "$(stat -c %a "$w/app/MyEdit.AppImage")" = 755 ] || { echo "mode changed"; ok=0; }
# The restarted app gets "--" before the files it reopens.
running=$(ps -eo args | grep -v grep | grep -c "AppRun -- $w/doc.txt" || true)
echo "new version running with the document: $running process(es)"
ps -eo pid,args | grep -i 'apprun\|appimage' | grep -v grep || true
[ "$running" -ge 1 ] || ok=0
[ "$status" = exited ] || ok=0
echo "requests:"; cat "$w/http.log"
pkill -f appimage_extracted || true
kill "$http" "$xvfb" 2>/dev/null || true
if [ $ok = 1 ]; then echo "UPDATE E2E: OK"; else echo "UPDATE E2E: FAILED"; cat "$w/old.out"; exit 1; fi
