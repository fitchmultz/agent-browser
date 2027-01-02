#!/usr/bin/env bash
# Run macOS CI suites for agent-browser (Apple Silicon).
# Invoked by the shared macos-run.yml / macos-worker.yml workflows as:
#   bash scripts/ci-mac.sh <suite>
set -euo pipefail

if [[ "$#" -ne 1 ]]; then
  echo "Usage: scripts/ci-mac.sh <rust-cross|global-install>" >&2
  exit 1
fi

SUITE="$1"
REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$REPO_ROOT"

RUST_TARGET="aarch64-apple-darwin"
PACKAGE="cli-darwin-arm64"
BINARY="agent-browser-darwin-arm64"
RUST_VERSION="$(awk -F'"' '/^channel[[:space:]]*=/ { print $2; exit }' rust-toolchain.toml 2>/dev/null || true)"
RUST_VERSION="${RUST_VERSION:-1.101.0}"

append_path() {
  local dir="$1"
  if [[ -d "$dir" && ":$PATH:" != *":$dir:"* ]]; then
    PATH="${PATH:+$PATH:}$dir"
  fi
}

append_path "$HOME/.cargo/bin"
append_path "/opt/homebrew/opt/rustup/bin"
append_path "/opt/homebrew/bin"
export PATH

ensure_node() {
  if ! command -v node >/dev/null 2>&1; then
    echo "ERROR: node is required on PATH" >&2
    exit 1
  fi
}

ensure_rust() {
  if command -v rustup >/dev/null 2>&1; then
    local toolchains targets
    toolchains="$(rustup toolchain list)"
    if ! grep -q "^${RUST_VERSION}-" <<< "$toolchains"; then
      rustup toolchain install "$RUST_VERSION" --profile minimal --target "$RUST_TARGET"
    fi
    targets="$(rustup target list --installed --toolchain "$RUST_VERSION")"
    if ! grep -qx "$RUST_TARGET" <<< "$targets"; then
      rustup target add --toolchain "$RUST_VERSION" "$RUST_TARGET"
    fi
    return 0
  fi

  local rustc_version
  if command -v rustc >/dev/null 2>&1; then
    rustc_version="$(rustc --version)"
    if grep -q "^rustc ${RUST_VERSION} " <<< "$rustc_version"; then
      return 0
    fi
  fi

  curl --proto '=https' --tlsv1.2 -fsSL https://sh.rustup.rs | \
    sh -s -- -y --default-toolchain "$RUST_VERSION" --profile minimal --target "$RUST_TARGET"
  append_path "$HOME/.cargo/bin"
  export PATH
  hash -r
}

configure_sccache() {
  if [[ -z "${RUSTC_WRAPPER+x}" ]] && command -v sccache >/dev/null 2>&1; then
    export RUSTC_WRAPPER="sccache"
  fi
}

ensure_cargo_nextest() {
  if command -v cargo-nextest >/dev/null 2>&1; then
    return 0
  fi
  if command -v brew >/dev/null 2>&1; then
    HOMEBREW_NO_AUTO_UPDATE=1 HOMEBREW_NO_INSTALL_CLEANUP=1 brew install cargo-nextest
    hash -r
  fi
  if ! command -v cargo-nextest >/dev/null 2>&1; then
    echo "ERROR: cargo-nextest is required and could not be installed" >&2
    exit 1
  fi
}

ensure_pnpm() {
  if command -v pnpm >/dev/null 2>&1; then
    return 0
  fi
  local pkg_manager
  pkg_manager="$(node -e '
    const fs = require("node:fs");
    const pkg = JSON.parse(fs.readFileSync("package.json", "utf8"));
    const pm = typeof pkg.packageManager === "string" ? pkg.packageManager.split("+")[0] : "pnpm@11.1.3";
    process.stdout.write(pm);
  ')"
  if command -v npm >/dev/null 2>&1; then
    npm install -g "$pkg_manager"
    hash -r
  fi
  if ! command -v pnpm >/dev/null 2>&1 && command -v brew >/dev/null 2>&1; then
    HOMEBREW_NO_AUTO_UPDATE=1 HOMEBREW_NO_INSTALL_CLEANUP=1 brew install pnpm
    hash -r
  fi
  if ! command -v pnpm >/dev/null 2>&1; then
    echo "ERROR: pnpm is required and could not be installed" >&2
    exit 1
  fi
}

run_rust_cross() {
  ensure_node
  ensure_rust
  configure_sccache
  ensure_cargo_nextest

  CARGO_BUILD_WARNINGS=deny \
  RUST_MIN_STACK=8388608 \
    cargo nextest run \
      --cargo-profile ci-test \
      --manifest-path cli/Cargo.toml \
      --locked \
      --target "$RUST_TARGET" \
      --no-fail-fast
}

PACKS_DIR=""
NPM_PREFIX=""
PKG_BIN_DIR=""
PKG_BIN=""
CREATED_PKG_BIN_DIR=0

cleanup_global_install() {
  trap - EXIT INT TERM
  if [[ -n "$PACKS_DIR" && -d "$PACKS_DIR" ]]; then
    rm -rf -- "$PACKS_DIR"
  fi
  if [[ -n "$NPM_PREFIX" && -d "$NPM_PREFIX" ]]; then
    rm -rf -- "$NPM_PREFIX"
  fi
  if [[ -n "$PKG_BIN" && -f "$PKG_BIN" ]]; then
    rm -f -- "$PKG_BIN"
  fi
  if [[ "$CREATED_PKG_BIN_DIR" -eq 1 && -n "$PKG_BIN_DIR" && -d "$PKG_BIN_DIR" ]]; then
    rmdir -- "$PKG_BIN_DIR" 2>/dev/null || true
  fi
}

run_global_install() {
  ensure_node
  if ! command -v npm >/dev/null 2>&1; then
    echo "ERROR: npm is required on PATH" >&2
    exit 1
  fi
  ensure_pnpm
  ensure_rust
  configure_sccache

  local pkg_dir="packages/@agent-browser/${PACKAGE}"
  PKG_BIN_DIR="${pkg_dir}/bin"
  PKG_BIN="${PKG_BIN_DIR}/agent-browser"
  CREATED_PKG_BIN_DIR=0
  PACKS_DIR=""
  NPM_PREFIX=""

  trap cleanup_global_install EXIT
  trap 'cleanup_global_install; exit 130' INT
  trap 'cleanup_global_install; exit 143' TERM

  CARGO_BUILD_WARNINGS=deny \
    cargo build --release --manifest-path cli/Cargo.toml --locked --target "$RUST_TARGET"

  if [[ ! -d "$PKG_BIN_DIR" ]]; then
    CREATED_PKG_BIN_DIR=1
  fi
  mkdir -p "$PKG_BIN_DIR"
  cp "cli/target/${RUST_TARGET}/release/agent-browser" "$PKG_BIN"

  PACKS_DIR="$(mktemp -d "${TMPDIR:-/tmp}/agent-browser-packs.XXXXXXXX")"
  pnpm install --frozen-lockfile --ignore-scripts --filter agent-browser
  pnpm pack --pack-destination "$PACKS_DIR"
  (cd "$pkg_dir" && npm pack --pack-destination "$PACKS_DIR")
  ls -la "$PACKS_DIR"

  local had_system_agent_browser=0
  if command -v agent-browser >/dev/null 2>&1; then
    had_system_agent_browser=1
  fi

  NPM_PREFIX="$(mktemp -d "${TMPDIR:-/tmp}/agent-browser-npm-prefix.XXXXXXXX")"
  export NPM_CONFIG_PREFIX="$NPM_PREFIX"
  export PATH="${NPM_PREFIX}/bin:${PATH}"
  hash -r

  # Install with install scripts blocked
  npm install -g --omit=optional --ignore-scripts "$PACKS_DIR"/*.tgz
  hash -r
  agent-browser --version
  agent-browser --version

  # Verify first run linked the native binary (Unix)
  local symlink target
  symlink="$(npm prefix -g)/bin/agent-browser"
  target="$(readlink "$symlink")"
  echo "Symlink: $symlink"
  echo "Target: $target"
  if [[ "$target" != *"$BINARY"* ]]; then
    echo "ERROR: Symlink should point to native binary, not JS wrapper" >&2
    exit 1
  fi
  echo "Symlink correctly points to native binary"

  # Verify skills resolve from the linked binary
  agent-browser skills list | grep -E '^[[:space:]]*core[[:space:]]'

  # Verify uninstall removes the linked bin entry
  npm uninstall -g agent-browser "@agent-browser/${PACKAGE}"
  hash -r
  if [[ -e "$symlink" || -L "$symlink" ]]; then
    echo "ERROR: $symlink still exists after uninstall" >&2
    exit 1
  fi
  if [[ "$had_system_agent_browser" -eq 0 ]] && command -v agent-browser >/dev/null 2>&1; then
    echo "ERROR: agent-browser is still on PATH after uninstall" >&2
    exit 1
  fi

  # Install with install scripts allowed
  npm install -g --omit=optional "$PACKS_DIR"/*.tgz
  hash -r

  # Verify postinstall linked the native binary (Unix)
  symlink="$(npm prefix -g)/bin/agent-browser"
  target="$(readlink "$symlink")"
  echo "Symlink: $symlink"
  echo "Target: $target"
  if [[ "$target" != *"$BINARY"* ]]; then
    echo "ERROR: Symlink should point to native binary, not JS wrapper" >&2
    exit 1
  fi
  agent-browser --version

  cleanup_global_install
}

case "$SUITE" in
  rust-cross)
    run_rust_cross
    ;;
  global-install)
    run_global_install
    ;;
  *)
    echo "ERROR: Unknown macOS CI suite: $SUITE" >&2
    exit 1
    ;;
esac
