# syntax=docker/dockerfile:1
#
# Cross-compiles the Windows release build (copilot.exe) on Linux with cargo-xwin.
#
#   docker build --output type=local,dest=dist .
#
# leaves dist/copilot.exe. cargo-xwin downloads the MSVC CRT and Windows SDK
# libraries, which are covered by Microsoft's licence terms.
#
# GPUI's Direct3D shaders are normally compiled with fxc.exe, which only runs on
# Windows; the compiled shaders are checked in under build/shaders and handed to
# the build with GPUI_SHADERS_DIR. Regenerate them with build/update-shaders.ps1
# when the gpui version changes.

FROM rust:1-bookworm AS build

RUN apt-get update \
    && apt-get install -y --no-install-recommends clang lld llvm \
    && rm -rf /var/lib/apt/lists/*

RUN cargo install --locked cargo-xwin

WORKDIR /src
# The toolchain the project pins, with the Windows target.
COPY rust-toolchain.toml ./
RUN rustup toolchain install "$(sed -n 's/^channel *= *"\(.*\)"/\1/p' rust-toolchain.toml)" \
        --profile minimal --target x86_64-pc-windows-msvc

COPY . .
ENV GPUI_SHADERS_DIR=/src/build/shaders \
    XWIN_CACHE_DIR=/xwin-cache
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/xwin-cache \
    --mount=type=cache,target=/src/target \
    cargo xwin build --release --locked --target x86_64-pc-windows-msvc -p copilot-app \
    && mkdir -p /out \
    && cp target/x86_64-pc-windows-msvc/release/copilot.exe /out/

FROM scratch AS export
COPY --from=build /out/copilot.exe /copilot.exe
