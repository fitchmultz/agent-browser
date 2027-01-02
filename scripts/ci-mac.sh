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
  if ! command -v rustup >/dev/null 2>&1; then
    echo "ERROR: rustup is required on PATH" >&2
    exit 1
  fi
  if ! RUSTUP_AUTO_INSTALL=0 rustup show active-toolchain >/dev/null 2>&1; then
    rustup toolchain install --no-self-update --target "$RUST_TARGET"
  fi
  local targets
  targets="$(rustup target list --installed)"
  if ! grep -qx "$RUST_TARGET" <<< "$targets"; then
    rustup target add "$RUST_TARGET"
  fi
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
    if (typeof pkg.packageManager !== "string" || pkg.packageManager.trim() === "") {
      process.stderr.write("ERROR: package.json must define a non-empty packageManager string\n");
      process.exit(1);
    }
    process.stdout.write(pkg.packageManager.split("+")[0].trim());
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

  cargo fetch --manifest-path cli/Cargo.toml --locked --target "$RUST_TARGET"

  env \
    -u HTTP_PROXY \
    -u HTTPS_PROXY \
    -u ALL_PROXY \
    -u NO_PROXY \
    -u http_proxy \
    -u https_proxy \
    -u all_proxy \
    -u no_proxy \
    CARGO_BUILD_WARNINGS=deny \
    RUST_MIN_STACK=8388608 \
    cargo nextest run \
      --cargo-profile ci-test \
      --manifest-path cli/Cargo.toml \
      --locked \
      --offline \
      --target "$RUST_TARGET" \
      --no-fail-fast
}

TMP_DIR=""

cleanup_global_install() {
  trap - EXIT INT TERM
  if [[ -n "$TMP_DIR" && -d "$TMP_DIR" ]]; then
    rm -rf -- "$TMP_DIR"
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

  TMP_DIR="$(mktemp -d "${TMPDIR:-/tmp}/agent-browser-global-install.XXXXXXXX")"
  trap cleanup_global_install EXIT
  trap 'cleanup_global_install; exit 130' INT
  trap 'cleanup_global_install; exit 143' TERM

  local packs_dir="${TMP_DIR}/packs"
  local npm_prefix="${TMP_DIR}/npm-prefix"
  local pkg_stage="${TMP_DIR}/pkg"
  mkdir -p "$packs_dir" "$npm_prefix"

  CARGO_BUILD_WARNINGS=deny \
    cargo build --release --manifest-path cli/Cargo.toml --locked --target "$RUST_TARGET"

  cp -R "packages/@agent-browser/${PACKAGE}" "$pkg_stage"
  rm -rf -- "${pkg_stage:?}/bin"
  mkdir -p "${pkg_stage}/bin"
  cp "cli/target/${RUST_TARGET}/release/agent-browser" "${pkg_stage}/bin/agent-browser"

  pnpm install --frozen-lockfile --ignore-scripts --filter agent-browser
  pnpm pack --pack-destination "$packs_dir"
  (cd "$pkg_stage" && npm pack --pack-destination "$packs_dir")
  ls -la "$packs_dir"

  local had_system_agent_browser=0
  if command -v agent-browser >/dev/null 2>&1; then
    had_system_agent_browser=1
  fi

  export NPM_CONFIG_PREFIX="$npm_prefix"
  export PATH="${npm_prefix}/bin:${PATH}"
  hash -r

  # Install with install scripts blocked
  npm install -g --omit=optional --ignore-scripts "$packs_dir"/*.tgz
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
  npm install -g --omit=optional "$packs_dir"/*.tgz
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
