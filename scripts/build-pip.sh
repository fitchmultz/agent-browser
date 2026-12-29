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
swiftc -O -target "arm64-apple-macos$min_macos" "$src" -o "$out"
chmod +x "$out"
echo "✓ Built $out"

for profile in debug release; do
  dir="$root/cli/target/$profile"
  if [[ -x "$dir/agent-browser" ]]; then
    cp "$out" "$dir/agent-browser-pip"
    echo "✓ Copied to $dir/agent-browser-pip"
  fi
done
