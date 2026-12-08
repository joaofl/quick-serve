#!/bin/sh
# Checks the Windows build from Linux, before CI does: clippy for Windows,
# then the tests, run under Wine. Needs podman (or docker); the first run
# builds the image, which takes a few minutes.
#
#   ./check-windows.sh              # clippy and every test
#   ./check-windows.sh clippy       # clippy only
#   ./check-windows.sh test nfs     # tests, with cargo test's arguments
set -eu

engine=$(command -v podman || command -v docker)
image=quick-serve-windows-check

$engine build -q -t $image - > /dev/null <<'EOF'
FROM docker.io/library/rust:latest
ARG DEBIAN_FRONTEND=noninteractive
RUN dpkg --add-architecture i386 && apt-get update \
 && apt-get install -y --no-install-recommends gcc-mingw-w64-x86-64 wine wine64 \
 && rm -rf /var/lib/apt/lists/* \
 && rustup target add x86_64-pc-windows-gnu && rustup component add clippy
ENV CARGO_TARGET_X86_64_PC_WINDOWS_GNU_RUNNER=wine \
    WINEDEBUG=-all \
    CARGO_TARGET_DIR=/src/target/windows
EOF

run() {
    $engine run --rm -v "$PWD":/src:Z -v quick-serve-cargo:/usr/local/cargo/registry -w /src $image "$@"
}

what=${1:-all}
[ $# -gt 0 ] && shift
target=--target=x86_64-pc-windows-gnu
case $what in
    clippy) run cargo clippy $target --all-targets -- -D warnings ;;
    test)   run cargo test $target "$@" ;;
    # Wine lists no network interfaces: the one test about them is skipped
    all)    run sh -c "cargo clippy $target --all-targets -- -D warnings && cargo test $target --no-fail-fast -- --skip prints_the_reachable_urls" ;;
    *)      echo "usage: $0 [clippy | test [ARGS] ]" >&2; exit 2 ;;
esac
