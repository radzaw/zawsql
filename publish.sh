#!/usr/bin/env bash
# Builds single-file executables of ZawSQL into dist/<rid>/.
# Usage: ./publish.sh [rid ...]      e.g. ./publish.sh linux-x64 win-x64
#
# The compiler runs in a Docker container (docker/Dockerfile), so nothing but Docker is needed and any machine can
# build all platforms. NATIVE=1 uses the Rust toolchain of this machine instead (CI does).
# Set VERSION (e.g. VERSION=1.2.0) to stamp the build; otherwise the version in Cargo.toml is used.
set -euo pipefail
cd "$(dirname "$0")"

rids=("$@")
[ $# -gt 0 ] || rids=(win-x64 linux-x64 linux-arm64 osx-x64 osx-arm64)

if [ -z "${NATIVE:-}" ]; then
  docker build -t zawsql-build docker
  export MSYS_NO_PATHCONV=1 # Git Bash on Windows would rewrite the container's paths
  here=$(pwd -W 2>/dev/null || pwd)
  # Git Bash and macOS hand files over as this user; on Linux they would belong to root.
  run_as=()
  [ "$(uname -s)" != Linux ] || run_as=(-e "CHOWN=$(id -u):$(id -g)")
  exec docker run --rm -v "$here:/src" -w /src \
    -v zawsql-build-cargo:/usr/local/cargo/registry -v zawsql-build-target:/target -v zawsql-build-xwin:/root/.cache \
    -e CARGO_TARGET_DIR=/target -e NATIVE=1 ${run_as[@]+"${run_as[@]}"} -e "VERSION=${VERSION:-}" \
    zawsql-build bash ./publish.sh "${rids[@]}"
fi

[ -z "${VERSION:-}" ] || export ZAWSQL_VERSION="$VERSION"
target_dir=${CARGO_TARGET_DIR:-target}
has() { command -v "$1" >/dev/null 2>&1; }

for rid in "${rids[@]}"; do
  exe=ZawSQL
  build=(cargo build)
  case "$rid" in
    win-x64)
      target=x86_64-pc-windows-msvc exe=ZawSQL.exe
      ! has cargo-xwin || { build=(cargo xwin build); export XWIN_ACCEPT_LICENSE=1; } ;;
    # zig links against an old glibc, so the executable runs on distributions older than the build machine.
    linux-x64) target=x86_64-unknown-linux-gnu build=(cargo zigbuild) glibc=.2.28 ;;
    linux-arm64) target=aarch64-unknown-linux-gnu build=(cargo zigbuild) glibc=.2.28 ;;
    osx-x64) target=x86_64-apple-darwin ;;
    osx-arm64) target=aarch64-apple-darwin ;;
    *) echo "Unknown platform: $rid" >&2; exit 2 ;;
  esac
  case "$rid" in osx-*) [ "$(uname -s)" = Darwin ] || build=(cargo zigbuild) ;; esac
  case "$rid" in linux-*) ;; *) glibc= ;; esac

  echo "Publishing $rid -> dist/$rid${VERSION:+ (version $VERSION)}"
  rustup target add "$target" >/dev/null 2>&1 || true
  "${build[@]}" --locked --release --target "$target$glibc"
  mkdir -p "dist/$rid"
  cp "$target_dir/$target/release/$exe" "dist/$rid/$exe"
  [ -z "${CHOWN:-}" ] || chown -R "$CHOWN" dist
done
