#!/usr/bin/env bash
set -euo pipefail

cargo build 2>&1

exec sudo \
  WAYLAND_DISPLAY="${WAYLAND_DISPLAY:-wayland-1}" \
  XDG_RUNTIME_DIR="${XDG_RUNTIME_DIR:-/run/user/$(id -u)}" \
  RUST_LOG="${RUST_LOG:-info}" \
  ./target/debug/napd
