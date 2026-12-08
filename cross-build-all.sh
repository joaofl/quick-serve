#!/bin/bash

set -eu

# Preflight checks: ensure Docker daemon and `cross` are available before starting
if ! command -v docker >/dev/null 2>&1; then
    echo "Docker is not installed or not in PATH. Please install Docker and try again."
    exit 1
fi

if ! docker info >/dev/null 2>&1; then
    echo "Docker daemon is not running or /var/run/docker.sock is not accessible. Start Docker and retry."
    exit 1
fi

if ! command -v cross >/dev/null 2>&1; then
    echo "'cross' is not installed or not in PATH. Install it with: cargo install cross"
    exit 1
fi

# List of target platforms
TARGETS=( \
x86_64-unknown-linux-gnu        \
x86_64-pc-windows-gnu           \
aarch64-unknown-linux-gnu       \
armv7-unknown-linux-gnueabihf   \
arm-unknown-linux-gnueabihf     \
)

rm -rf target/assets
mkdir -p target/assets

# Cross-compile for each target platform
for target in "${TARGETS[@]}"; do
    echo; echo "########################################################################################";
    echo "Cross-compiling for $target..."; echo
    cross build --release --target "$target"
done

# The tests need no external tools: each protocol is exercised by a client
# built into the end-to-end test suite.
echo; echo "########################################################################################"
echo "Running tests..."; echo
cross test

# Copy the compiled files
for target in "${TARGETS[@]}"; do
    ext=""
    if [[ "$target" == "x86_64-pc-windows-gnu" ]]; then
        ext=".exe"
    fi

    cp -vf target/${target}/release/quick-serve-gui${ext}   target/assets/quick-serve-gui-${target}${ext} || true
    cp -vf target/${target}/release/quick-serve${ext}       target/assets/quick-serve-${target}${ext} || true
done


# Releases are built and published by GitHub Actions when a version tag is
# pushed (.github/workflows/release.yml):
#   git tag v0.5.0 && git push origin v0.5.0

exit 0
