#!/bin/sh
# Builds the Linux x86_64 release and packages it as an AppImage.
#
# Runs inside the build container (glibc 2.31 base, see tools/linux/):
#   tools/linux/run.sh tools/build_appimage.sh [--e2e] [--out DIR]
# On Windows, tools/build_appimage.ps1 does that through Kiri in WSL.
#
# Output (default dist/): MyEdit-<version>-x86_64.AppImage plus
# MyEdit-<version>-x86_64.AppImage.json ({version, size, sha256}). --e2e builds the test-automation
# variant (cargo feature e2e) as MyEdit-<version>-e2e-x86_64.AppImage; never
# publish that one. --debug builds the dev profile (honours the
# MYEDIT_UPDATE_URL / MYEDIT_UPDATE_PUBKEY overrides, for update tests).
#
# The AppImage bundles only the binary, the .desktop file and the icons: the
# binary links nothing but glibc (+ libgcc_s), and loads X11 / Wayland /
# xkbcommon / EGL / GL libraries at runtime with dlopen from the system.
set -eu

root=$(cd "$(dirname "$0")/.." && pwd)
out="$root/dist"
features=
suffix=
profile=release
while [ $# -gt 0 ]; do
    case "$1" in
        --e2e) features="--features e2e"; suffix="$suffix-e2e" ;;
        --debug) profile=dev; suffix="$suffix-debug" ;;
        --out) out="$2"; shift ;;
        *) echo "unknown option: $1" >&2; exit 2 ;;
    esac
    shift
done

target="${CARGO_TARGET_DIR:-$root/target}"
cd "$root"
# shellcheck disable=SC2086
cargo build --profile "$profile" --locked -p myedit-app $features
if [ "$profile" = dev ]; then bin="$target/debug/myedit"; else bin="$target/release/myedit"; fi
version=$("$bin" --version | sed -n 's/^My Edit //p')
[ -n "$version" ] || { echo "cannot read the version from $bin --version" >&2; exit 1; }

# glibc floor of the binary (must stay <= the oldest supported distro).
glibc=$(objdump -T "$bin" | grep -o 'GLIBC_[0-9.]*' | sort -uV | tail -1)
echo "binary needs $glibc; shared libraries linked:"
objdump -p "$bin" | awk '/NEEDED/ {print "  " $2}'

appdir="$target/appimage/MyEdit.AppDir"
rm -rf "$appdir"
mkdir -p "$appdir/usr/bin" "$appdir/usr/share/applications"
install -m 755 "$bin" "$appdir/usr/bin/myedit"
install -m 644 packaging/linux/MyEdit.desktop "$appdir/usr/share/applications/MyEdit.desktop"
cp packaging/linux/MyEdit.desktop "$appdir/MyEdit.desktop"
desktop-file-validate "$appdir/MyEdit.desktop"

icons="$target/appimage/icons"
cargo run --release --locked -q -p myedit-app --example icon_png -- "$icons" 16 24 32 48 64 128 256 512 >/dev/null
for s in 16 24 32 48 64 128 256 512; do
    mkdir -p "$appdir/usr/share/icons/hicolor/${s}x${s}/apps"
    cp "$icons/myedit-$s.png" "$appdir/usr/share/icons/hicolor/${s}x${s}/apps/myedit.png"
done
cp "$icons/myedit-256.png" "$appdir/myedit.png"
ln -s myedit.png "$appdir/.DirIcon"
ln -s usr/bin/myedit "$appdir/AppRun"

mkdir -p "$out"
name="MyEdit-$version$suffix-x86_64.AppImage"
rm -f "$out/$name" "$out/$name.json"
runtime=
if [ -f /opt/appimage-runtime-x86_64 ]; then runtime="--runtime-file /opt/appimage-runtime-x86_64"; fi
# shellcheck disable=SC2086
ARCH=x86_64 appimagetool --no-appstream $runtime "$appdir" "$out/$name"
size=$(stat -c %s "$out/$name")
sha=$(sha256sum "$out/$name" | cut -d' ' -f1)
printf '{"version": "%s", "size": %s, "sha256": "%s"}\n' "$version" "$size" "$sha" >"$out/$name.json"
echo "$out/$name ($size bytes, sha256 $sha, $glibc)"
