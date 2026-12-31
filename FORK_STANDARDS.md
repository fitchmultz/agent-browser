# Standards Adoption Record

This fork applies [Agentic Engineering Baseline v1.8](https://fitchhub.com/standards/agent-baseline/v1.8.md), [Rust Engineering Standard v2.4](https://fitchhub.com/standards/rust/v2.4.md), and [Oxlint and Oxfmt v6.4](https://fitchhub.com/standards/oxlint-oxfmt/v6.4.md) at the ownership boundaries below. Machine-readable versions, standing waivers, and Tier 3 size ceilings live in [.fitchhub/standards-record.json](.fitchhub/standards-record.json). [Python v1.4](https://fitchhub.com/standards/python/v1.4.md) is not applicable because the fork adds or modifies no Python files.

## Ownership

- Tier 1: Keep untouched upstream files pristine on their native checks, including `AGENTS.md`, `cli/tests/cli_integration/session_limit_cli.rs`, `pip/macos/main.swift`, and the 32 oversized upstream files marked `size-exempt` in [.gitattributes](.gitattributes). `tools/check-tier1.sh` verifies in CI that none of these paths diverge from upstream commit `e461e8e92fc8b90d1952259f52b0351045ee6594`. Third-party vendored browser assets (`cli/src/native/a11y/axe.min.js`, `cli/src/native/react/installHook.js`) are marked `linguist-vendored`.
- Tier 2: Apply the full baseline, including Baseline Section 2.2 size limits with zero `sizeOverrides`, to fork-added files and graduated >50% fork-origin files (`.node-version`, `cli/src/native/browser_process.rs`, `cli/src/native/daemon.rs`). Fork-added files inside upstream packages or crates inherit their host formatter, base TypeScript configuration, and crate-root unsafe-code policy where applicable under Baseline Section 1.1. There are no fork-owned crates.
- Tier 3: Keep upstream lint and format profiles on the [mixed targets](#mixed-targets). Enforce machine-verifiable invariants, zero undefined behavior, deterministic lifetimes, and minimal surface area on every fork hunk and its interfaces. Tight finite `sizeOverrides` in [.fitchhub/standards-record.json](.fitchhub/standards-record.json) bound the 28 oversized Tier 3 files without restructuring upstream module layout.

## Fork-owned JavaScript

The pin verifier (`tools/check-pins.mjs`), its tests (`test/check-pins.test.mjs`), and the compiler-comment rule (`tools/oxlint-compiler-comments.mjs`) use Oxfmt, type-aware Oxlint with tsrs, and TypeScript with `checkJs` and `strict` enabled. The compiler-comment rule catches TypeScript directives that disable checks in JavaScript. The checks select these files explicitly, and Oxfmt also checks the three configuration files for this gate. Upstream packages, scripts, and tests keep their own configuration. The Baseline v1.8 waiver validator (`tools/check-waivers.mjs`) remains a verbatim copy of the published tool and runs as a separate CI check.

From the repo root, run `pnpm install --frozen-lockfile --ignore-scripts --filter .` to install the verifier dependencies. Run `pnpm run check:fork-js` for the same static checks as CI, `sh tools/check-pins.sh` to verify the repository pins, and `node --test test/check-pins.test.mjs` to exercise the verifier tests.

## Rust targets and tools

The single Rust 2021 package in `cli/Cargo.toml` builds the `agent-browser` binary, including its Tokio daemon and Unix FFI. Apply the CLI, async, and systems profiles at changed interfaces. Keep upstream's edition, Cargo lint settings, and rustfmt defaults under Baseline Section 1.1. `image` enables only the explicit features used by screenshots and visual diffs (`png`, `jpeg`, `webp`, `tiff`, `ico`), dropping unused codec and fuzzer dependencies. `zip` is updated to `9.10` and `scopeguard` is added for panic-free process teardown guards. `cli/deny.toml` enforces `cargo deny --locked check` in CI with zero CVEs, zero unsound advisories, and zero yanked crates; only the two upstream-only unmaintained direct dependencies (`chrono` `RUSTSEC-2026-0543` and `rustls-pemfile` `RUSTSEC-2025-0134`) are ignored under standing waiver `cargo-deny-upstream-unmaintained`.

- Native CI executes unit, integration, `native-e2e`, and `global-install` tests on `x86_64-unknown-linux-gnu` and `aarch64-apple-darwin` on both pull requests and pushes. Release cross-builds target `x86_64-unknown-linux-gnu`, `aarch64-unknown-linux-gnu`, `x86_64-unknown-linux-musl`, and `aarch64-unknown-linux-musl` in `vercel-labs/agent-browser` only. Cross-compilation alone does not verify runtime behavior.
- Rust `1.101.0` is pinned across `rust-toolchain.toml`, `.github/workflows/ci.yml`, `.github/workflows/release.yml`, and `docker/Dockerfile.build` (`rust:1.101.0-bookworm` by digest, with SHA-256-verified Zig `0.17.1` and `cargo-zigbuild 0.25.1`). Locked Tokio is `1.55.1`.
- Workflow checks use actionlint `1.7.12` and ShellCheck `0.12.0`. CI runs Node.js `26.15.1` (pinned in `.node-version`) and pnpm `11.1.3` with `--ignore-scripts` on Ubuntu and macOS. Node.js `26.13.1+` is the supported minimum; `package.json` keeps Node.js 24.x installable on a best-effort basis with no support guarantee.

## Verification

Disabling unused `image` default features shrinks the debug unwind tables below Apple ld64's 16 MiB compact unwind limit, so both Linux and Apple Silicon macOS run the unmodified `ci-test` profile with `CARGO_BUILD_WARNINGS=deny` and no package-level `opt-level` override.

Run these checks from the repository root. Set `target` to the supported Rust triple for each build. Use [CI](.github/workflows/ci.yml) for native test runs and the [release workflow](.github/workflows/release.yml) for the upstream-only build matrix. For documentation, launcher, and browser-specific checks, follow [the fork instructions](AGENTS.override.md).

```bash
cargo fmt --manifest-path cli/Cargo.toml -- --check
CARGO_BUILD_WARNINGS=deny cargo clippy --manifest-path cli/Cargo.toml --bins --locked -- -D warnings
cargo deny --manifest-path cli/Cargo.toml --locked check
CARGO_BUILD_WARNINGS=deny RUST_MIN_STACK=8388608 cargo test --profile ci-test --manifest-path cli/Cargo.toml --locked
CARGO_BUILD_WARNINGS=deny cargo build --release --manifest-path cli/Cargo.toml --locked --target "$target"
./tools/check-size.sh
node tools/check-waivers.mjs --probe
./tools/check-tier1.sh
./tools/check-pins.sh
shellcheck_bin="$(command -v shellcheck)" || { echo "ShellCheck is required" >&2; exit 1; }
"$shellcheck_bin" scripts/*.sh tools/*.sh skill-data/core/templates/*.sh
actionlint -shellcheck "$shellcheck_bin" .github/workflows/*.yml
```

Use the corresponding cross-linker and sysroot for Linux cross-builds. To exercise cancellation, child reaping, and descriptor lifetimes without end-to-end tests, run:

```bash
CARGO_BUILD_WARNINGS=deny RUST_MIN_STACK=8388608 cargo test --profile ci-test --manifest-path cli/Cargo.toml --locked --bin agent-browser -- \
  mcp::tests::run_command native::browser_process::tests:: native::daemon::tests:: \
  native::cdp::chrome::tests::lifetime_pipe native::cdp::chrome::tests::kill_and_wait \
  native::cdp::chrome::tests::forced_chrome_close native::actions::tests::close_current_browser \
  native::actions::tests::test_close_current_browser native::actions::tests::test_execute_close_without_browser \
  native::snapshot::perf_regressions:: cancelled_teardown shutdown_joins_late_chrome \
  pending_teardown cancelled_bidi_rollback close_checked_reports_unconfirmed_firefox_shutdown
```

### Clippy scope

The `rust-lint` job in [ci.yml](.github/workflows/ci.yml) checks production binaries with `--bins --locked -- -D warnings`. This is tracked as standing waiver `rust-clippy-bins-only` in [.fitchhub/standards-record.json](.fitchhub/standards-record.json) and probed by `node tools/check-waivers.mjs --probe` on every CI run.

With Clippy `0.1.101`, `cargo clippy --manifest-path cli/Cargo.toml --all-targets --locked -- -D warnings` reports 48 errors exclusively in untouched upstream test targets (for example, `cli/src/native/bidi/network.rs:2554`). Keep warnings fatal for the binary, run full test targets on both native CI platforms, and compare any test diagnostics against `git diff -U0 upstream/main...HEAD -- '*.rs'`. Do not add crate-wide allowances. When the probe exits 0, replace `--bins` with `--all-targets` in CI and the fork instructions and remove the waiver.

## Mixed targets

Compare the fork to the common ancestor with `git diff --name-status e461e8e92fc8b90d1952259f52b0351045ee6594 --`. This inventory uses upstream commit `e461e8e92fc8b90d1952259f52b0351045ee6594`. Refresh it when the patch changes.

### Modified Tier 3 Rust files (52)

- `cli/src/admission.rs`
- `cli/src/commands.rs`
- `cli/src/connection.rs`
- `cli/src/doctor/helpers.rs`
- `cli/src/doctor/launch.rs`
- `cli/src/doctor/webgpu.rs`
- `cli/src/flags.rs`
- `cli/src/main.rs`
- `cli/src/mcp.rs`
- `cli/src/native/actions.rs`
- `cli/src/native/bidi/client.rs`
- `cli/src/native/bidi/firefox.rs`
- `cli/src/native/bidi/interact.rs`
- `cli/src/native/bidi/session.rs`
- `cli/src/native/bidi/stream.rs`
- `cli/src/native/browser.rs`
- `cli/src/native/cdp/chrome.rs`
- `cli/src/native/cdp/client.rs`
- `cli/src/native/cdp/discovery.rs`
- `cli/src/native/cdp/lightpanda.rs`
- `cli/src/native/cdp/obscura.rs`
- `cli/src/native/cdp/types.rs`
- `cli/src/native/diff.rs`
- `cli/src/native/e2e_tests.rs`
- `cli/src/native/interaction.rs`
- `cli/src/native/parity_tests.rs`
- `cli/src/native/poppy.rs`
- `cli/src/native/snapshot.rs`
- `cli/src/native/state.rs`
- `cli/src/native/stream/cdp_loop.rs`
- `cli/src/native/stream/chat.rs`
- `cli/src/native/stream/dashboard.rs`
- `cli/src/native/stream/discovery.rs`
- `cli/src/native/stream/http.rs`
- `cli/src/native/stream/mod.rs`
- `cli/src/native/stream/origin.rs`
- `cli/src/native/stream/websocket.rs`
- `cli/src/native/webdriver/appium.rs`
- `cli/src/native/webdriver/backend.rs`
- `cli/src/native/webdriver/driver.rs`
- `cli/src/output.rs`
- `cli/src/pip.rs`
- `cli/src/session_settings/attach.rs`
- `cli/src/session_settings/plan.rs`
- `cli/src/session_settings/running.rs`
- `cli/src/session_settings/seed.rs`
- `cli/src/session_settings/spec.rs`
- `cli/src/session_settings/tests.rs`
- `cli/src/test_utils.rs`
- `cli/tests/cli_integration/dashboard_cli.rs`
- `cli/tests/cli_integration/pin_tab_cli.rs`
- `cli/tests/cli_integration/session_files_cli.rs`

### Other modified Tier 3 files (46)

- `.gitattributes`
- `.github/workflows/ci.yml`
- `.github/workflows/release.yml`
- `README.md`
- `agent-browser.schema.json`
- `bin/agent-browser.js`
- `cli/Cargo.lock`
- `cli/Cargo.toml`
- `docker/Dockerfile.build`
- `docker/docker-compose.yml`
- `docs/content/docs/cdp-mode.mdx`
- `docs/content/docs/commands.mdx`
- `docs/content/docs/configuration.mdx`
- `docs/content/docs/diffing.mdx`
- `docs/content/docs/engines/chrome.mdx`
- `docs/content/docs/index.mdx`
- `docs/content/docs/installation.mdx`
- `docs/content/docs/profiler.mdx`
- `docs/content/docs/security.mdx`
- `docs/content/docs/sessions.mdx`
- `docs/content/docs/webgpu.mdx`
- `docs/public/schema.json`
- `docs/tests/fixtures/docs-edits.json`
- `examples/eve/package.json`
- `package.json`
- `packages/@agent-browser/eve/package.json`
- `packages/@agent-browser/sandbox/mcp-tools.json`
- `packages/dashboard/src/app/pip/page.tsx`
- `packages/dashboard/src/store/stream.ts`
- `pnpm-lock.yaml`
- `scripts/build-all-platforms.sh`
- `scripts/build-pip.sh`
- `scripts/copy-native.js`
- `scripts/link-native.js`
- `scripts/native.js`
- `scripts/postinstall.js`
- `scripts/stage-native-packages.js`
- `skill-data/core/SKILL.md`
- `skill-data/core/references/authentication.md`
- `skill-data/core/references/commands.md`
- `skill-data/core/references/profiling.md`
- `skill-data/core/references/session-management.md`
- `skill-data/core/references/webgpu.md`
- `skill-data/electron/SKILL.md`
- `test/install.test.mjs`
- `test/launcher.test.mjs`

### Removed upstream files (4)

- `packages/@agent-browser/cli-darwin-x64/README.md`
- `packages/@agent-browser/cli-darwin-x64/package.json`
- `packages/@agent-browser/cli-win32-x64-msvc/README.md`
- `packages/@agent-browser/cli-win32-x64-msvc/package.json`
