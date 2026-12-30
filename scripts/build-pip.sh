#!/usr/bin/env bash
# Build the macOS PiP helper for Apple Silicon.
# Writes bin/agent-browser-pip-darwin and copies it next to any local cargo build
# so `agent-browser pip` finds it from a source checkout.
set -euo pipefail

root="$(cd "$(dirname "$0")/.." && pwd)"
src="$root/pip/macos/main.swift"
out="$root/bin/agent-browser-pip-darwin"
min_macos="12.0"

if [[ "$(uname -sm)" != "Darwin arm64" ]]; then
  echo "Skipping the PiP helper: it builds on Apple Silicon only."
  exit 0
fi

mkdir -p "$root/bin"
tmp=
cleanup() {
  trap - EXIT INT TERM
  if [[ -n "$tmp" ]]; then
    rm -f -- "$tmp"
  fi
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM
tmp="$(mktemp "$root/bin/.agent-browser-pip-darwin.XXXXXX")"
swiftc -O -target "arm64-apple-macos$min_macos" "$src" -o "$tmp"
chmod 0755 "$tmp"
mv -f -- "$tmp" "$out"
tmp=
echo "✓ Built $out"

for profile in debug release; do
  dir="$root/cli/target/$profile"
  if [[ -x "$dir/agent-browser" ]]; then
    tmp="$(mktemp "$dir/.agent-browser-pip.XXXXXX")"
    cp -- "$out" "$tmp"
    chmod 0755 "$tmp"
    mv -f -- "$tmp" "$dir/agent-browser-pip"
    tmp=
    echo "✓ Copied to $dir/agent-browser-pip"
  fi
done
