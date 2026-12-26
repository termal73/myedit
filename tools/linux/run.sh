#!/bin/sh
# Runs a command in the Linux build container (tools/linux/Dockerfile), with
# the repository mounted at /src. Works with any Docker-API engine: Kiri
# (preferred; its WSL socket is picked up automatically), Docker or Podman.
#
#   tools/linux/run.sh cargo test --workspace --release
#   tools/linux/run.sh tools/build_appimage.sh
#
# Cargo's registry and the target dir live in named volumes
# (myedit-cargo-registry, myedit-target), so rebuilds are incremental and
# nothing Linux-specific lands in the repository's own target/.
set -eu
here=$(cd "$(dirname "$0")" && pwd)
root=$(cd "$here/../.." && pwd)

kiri_sock=/var/lib/kiri-daemon/.kiri/run/docker.sock
if [ -z "${DOCKER_HOST:-}" ] && [ -S "$kiri_sock" ]; then
    export DOCKER_HOST="unix://$kiri_sock"
fi

# The tag follows the Dockerfile, so editing it rebuilds the image.
tag=$(sha256sum "$here/Dockerfile" | cut -c1-12)
image="myedit-linux-build:$tag"
if ! docker image inspect "$image" >/dev/null 2>&1; then
    docker build -t "$image" "$here" >&2
fi

tty=
if [ -t 0 ] && [ -t 1 ]; then tty=-it; fi
# shellcheck disable=SC2086
# MYEDIT_DOCKER_ARGS: extra `docker run` options (e.g. --memory 2g).
exec docker run --rm $tty ${MYEDIT_DOCKER_ARGS:-} \
    -v "$root:/src" \
    -v myedit-cargo-registry:/opt/cargo/registry \
    -v myedit-target:/target \
    -e CARGO_TARGET_DIR=/target \
    -e CARGO_TERM_COLOR="${CARGO_TERM_COLOR:-never}" \
    -w /src "$image" "$@"
