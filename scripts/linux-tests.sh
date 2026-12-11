#!/bin/sh
# Runs the library tests in Linux containers: musl and glibc, arm64 and
# x86-64. On a host of the other architecture the tests run emulated, and
# those that time the sampler may fail. Exits non-zero if any run fails.
#
# Usage: scripts/linux-tests.sh [image platform]...
#   default: rust:alpine linux/arm64, rust:latest linux/arm64,
#            rust:alpine linux/amd64, rust:latest linux/amd64
set -eu
cd "$(dirname "$0")/.."
[ $# -gt 0 ] || set -- rust:alpine linux/arm64 rust:latest linux/arm64 \
  rust:alpine linux/amd64 rust:latest linux/amd64
failed=0
while [ $# -ge 2 ]; do
  image=$1 platform=$2
  shift 2
  tag=$(echo "$image-$platform" | tr ':/' '--')
  echo "== $image $platform"
  docker run --rm --platform "$platform" -v "$PWD":/src -v "otelprofile-$tag-target":/target \
    -v "otelprofile-$tag-cargo":/usr/local/cargo/registry -e CARGO_TARGET_DIR=/target \
    -e RUSTFLAGS="${RUSTFLAGS:-}" -w /src "$image" sh -c '
      if command -v apk > /dev/null; then apk add -q musl-dev make g++; fi
      cargo test --lib --all-features' || failed=1
done
exit $failed
