# Build image for the Linux x86_64 release of My Edit (AppImage).
#
# Ubuntu 20.04 (glibc 2.31) so the binary runs on every supported Ubuntu LTS
# (20.04, 22.04, 24.04) and most other distros of the same age or newer.
# Used by tools/build_appimage.sh; works with any Docker-API engine (Kiri,
# Docker, Podman).
FROM ubuntu:20.04

ARG RUST_VERSION=1.100.0
# appimagetool / static type2 runtime (no libfuse2 needed on the target).
ARG APPIMAGETOOL_URL=https://github.com/AppImage/appimagetool/releases/download/1.9.1/appimagetool-x86_64.AppImage
ARG APPIMAGETOOL_SHA256=ed4ce84f0d9caff66f50bcca6ff6f35aae54ce8135408b3fa33abfc3cb384eb0
ARG APPIMAGE_RUNTIME_URL=https://github.com/AppImage/type2-runtime/releases/download/continuous/runtime-x86_64
# "continuous" moves: after an update, check the new runtime and change this.
ARG APPIMAGE_RUNTIME_SHA256=617aa77314d57c8b8e4fae9c3f0b35af7b30d5529cb69e98f64f92510ed98a46

ENV DEBIAN_FRONTEND=noninteractive \
    RUSTUP_HOME=/opt/rustup \
    CARGO_HOME=/opt/cargo \
    PATH=/opt/cargo/bin:$PATH

# Build deps for eframe (glow) / winit (X11 + Wayland) / glutin (EGL+GLX),
# plus Xvfb + Mesa (llvmpipe) for the headless e2e smoke test.
RUN apt-get update && apt-get install -y --no-install-recommends \
        ca-certificates curl file git pkg-config build-essential python3 \
        libx11-dev libxcursor-dev libxrandr-dev libxi-dev libxext-dev \
        libxkbcommon-dev libxkbcommon-x11-dev libwayland-dev \
        libgl1-mesa-dev libegl1-mesa-dev libfontconfig1-dev \
        xvfb xauth libgl1-mesa-dri fonts-dejavu-core fonts-noto-cjk \
        desktop-file-utils binutils \
    && rm -rf /var/lib/apt/lists/*

RUN curl -fsSL https://sh.rustup.rs | sh -s -- -y --no-modify-path \
        --profile minimal --default-toolchain ${RUST_VERSION} \
        --component clippy --component rustfmt \
    && rustc --version && cargo --version

# The runtime is fetched here, once, instead of by appimagetool on every build.
RUN curl -fsSL -o /usr/local/bin/appimagetool ${APPIMAGETOOL_URL} \
    && curl -fsSL -o /opt/appimage-runtime-x86_64 ${APPIMAGE_RUNTIME_URL} \
    && echo "${APPIMAGETOOL_SHA256}  /usr/local/bin/appimagetool" | sha256sum -c - \
    && echo "${APPIMAGE_RUNTIME_SHA256}  /opt/appimage-runtime-x86_64" | sha256sum -c - \
    && chmod +x /usr/local/bin/appimagetool

# No FUSE inside containers: AppImages (appimagetool itself, and the smoke
# test of ours) run by extracting themselves.
ENV APPIMAGE_EXTRACT_AND_RUN=1

WORKDIR /src
