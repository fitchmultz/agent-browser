# Standards Adoption Record

This fork applies [Agentic Engineering Baseline v1.5](https://fitchhub.com/standards/agent-baseline/v1.5.md), Section 1, and [Rust Engineering Standard v2.2](https://fitchhub.com/standards/rust/v2.2.md) at the ownership boundaries below. [Oxlint and Oxfmt v6.2](https://fitchhub.com/standards/oxlint-oxfmt/v6.2.md) is not applicable: the fork owns no new JavaScript or TypeScript files. [Python v1.4](https://fitchhub.com/standards/python/v1.4.md) is not applicable: the fork adds or modifies no Python files.

## Ownership

- Tier 1: Keep upstream files, including `AGENTS.md`, `cli/Cargo.toml`, `cli/Cargo.lock`, and `cli/tests/cli_integration/session_limit_cli.rs`, on their native checks. Do not reformat them or include them in new fork lint configurations.
- Tier 2: The fork owns `AGENTS.override.md` and `FORK_STANDARDS.md`. Apply the full baseline to these files and to new files and crates, including substantial new subsystems extracted from patches. There are no fork-owned crates.
- Tier 3: Keep the upstream lint and format profiles on the [mixed targets](#mixed-targets). Enforce machine-verifiable invariants, zero undefined behavior, deterministic lifetimes, and minimal surface area on every fork hunk and its interfaces. This ownership rule requires no waiver.

## Rust targets and tools

The single Rust 2021 package in `cli/Cargo.toml` builds the `agent-browser` binary, including its Tokio daemon and Unix FFI. Apply the CLI, async, and systems profiles at changed interfaces. Keep upstream's edition, Cargo lint settings, dependencies, and rustfmt defaults. The package declares no feature combinations, library target, or minimum Rust version. Test the default configuration, including binary unit tests and the `cli_integration` and `poppy_join_cli` integration targets. The build script and unmodified tests remain upstream-owned.

- Native CI executes tests on `x86_64-unknown-linux-gnu` and `aarch64-apple-darwin`. Run the native commands below on each supported host. Build Linux artifacts for `x86_64-unknown-linux-gnu`, `aarch64-unknown-linux-gnu`, `x86_64-unknown-linux-musl`, and `aarch64-unknown-linux-musl`. Cross-compilation alone does not verify runtime behavior.
- CI tracks stable Rust. The adoption check on Apple Silicon resolved rustc, rustdoc, and Cargo 1.101.0, Clippy 0.1.101, rustfmt 1.12.0-stable, and locked Tokio 1.49.0. The Linux cross-build image uses Rust 1.88.
- Workflow checks use actionlint 1.7.12 and ShellCheck 0.12.0. CI runs Node.js 26.15.1 (pinned in `.node-version`) and pnpm 11.1.3 on Ubuntu and macOS. Node.js 26.13.1+ is the supported minimum; the `package.json` engines entry for Node.js 24.22.3+ (24.x) is best-effort only, with no support guarantee.

## Verification

On Apple Silicon, the unoptimized test binary exceeds the [Apple linker's 16 MiB compact unwind limit](https://github.com/rust-lang/rust/issues/159105). With Rust 1.101.0 and `CARGO_BUILD_WARNINGS=deny`, both the default test profile and `ci-test` fail at link time. The macOS job optimizes only the `agent-browser` package at level 1, retaining debug assertions, overflow checks, and fatal warnings. Omit the `--config` argument on Linux to match Linux CI. Remove the override when the unmodified profile passes with warnings denied.

Run these checks from the repository root. Set `target` to the supported Rust triple for each build. Use [CI](.github/workflows/ci.yml) for native test runs and the [release workflow](.github/workflows/release.yml) for the upstream-only build matrix. For documentation, launcher, and browser-specific checks, follow [the fork instructions](AGENTS.override.md).

```bash
cargo fmt --manifest-path cli/Cargo.toml -- --check
CARGO_BUILD_WARNINGS=deny cargo clippy --manifest-path cli/Cargo.toml --bins --locked -- -D warnings
CARGO_BUILD_WARNINGS=deny RUST_MIN_STACK=8388608 cargo test --profile ci-test --config 'profile.ci-test.package.agent-browser.opt-level=1' --manifest-path cli/Cargo.toml --locked
CARGO_BUILD_WARNINGS=deny cargo build --release --manifest-path cli/Cargo.toml --locked --target "$target"
shellcheck_bin="$(command -v shellcheck)" || { echo "ShellCheck is required" >&2; exit 1; }
"$shellcheck_bin" scripts/*.sh skill-data/core/templates/*.sh
actionlint -shellcheck "$shellcheck_bin" .github/workflows/*.yml
```

Use the corresponding cross-linker and sysroot for Linux cross-builds. To exercise cancellation, child reaping, and descriptor lifetimes without end-to-end tests, run:

```bash
CARGO_BUILD_WARNINGS=deny RUST_MIN_STACK=8388608 cargo test --profile ci-test --config 'profile.ci-test.package.agent-browser.opt-level=1' --manifest-path cli/Cargo.toml --locked --bin agent-browser -- \
  mcp::tests::run_command native::browser_process::tests:: native::cdp::chrome::tests::lifetime_pipe \
  native::cdp::chrome::tests::kill_and_wait native::cdp::chrome::tests::forced_chrome_close \
  native::actions::tests::close_current_browser native::actions::tests::test_close_current_browser \
  native::actions::tests::test_execute_close_without_browser native::snapshot::perf_regressions:: \
  cancelled_teardown shutdown_joins_late_chrome pending_teardown cancelled_bidi_rollback \
  close_checked_reports_unconfirmed_firefox_shutdown
```

### Clippy scope

The existing `rust-lint` job in [ci.yml](.github/workflows/ci.yml) checks production binaries with `--bins --locked -- -D warnings`. This retains upstream's production lint scope under Baseline Section 1. It is a temporary exception to the Rust Section 10.1 all-target command, not permission to suppress warnings on changed lines.

At adoption on Apple Silicon with Clippy 0.1.101, the probe below reported 48 errors in the binary test target. All 48 primary locations fell outside fork hunks. For example, untouched `cli/src/native/bidi/network.rs:2554`, `:2555`, and `:2557` trigger `clippy::inconsistent_digit_grouping` on the timestamp literals. Fixing those diagnostics locally would edit upstream-only tests. Keep warnings fatal for the binary, run tests on both native CI platforms, and compare test diagnostics against `git diff -U0 upstream/main...HEAD -- '*.rs'`. Do not add crate-wide allowances.

```bash
cargo clippy --manifest-path cli/Cargo.toml --all-targets --locked -- -D warnings
```

Recheck on every upstream sync or toolchain change. When the probe passes on the supported lint runners, replace `--bins` with `--all-targets` in CI and the fork instructions, and remove this exception in the same change.

## Mixed targets

Compare the fork to the common ancestor with `git diff --name-status upstream/main...HEAD`. At adoption the fork point was `879d395ebe80cb7f81d4725341d76e478bbc7844`. A direct `git diff upstream/main` also shows upstream-only changes. For example, [upstream's screenshot diff update](https://github.com/vercel-labs/agent-browser/commit/9e068c8645f512f8854337d19bb93e831ac10979) changed `cli/Cargo.toml` and `cli/Cargo.lock` after the fork point. Both files remain byte-identical to the common ancestor. Refresh this inventory when the patch changes.

```bash
git diff --exit-code upstream/main...HEAD -- AGENTS.md cli/Cargo.toml cli/Cargo.lock cli/tests/cli_integration/session_limit_cli.rs
tail -c "$(wc -c < AGENTS.md)" AGENTS.override.md | cmp - AGENTS.md
```

### Modified Rust files (50)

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
- `cli/src/native/browser_process.rs`
- `cli/src/native/cdp/chrome.rs`
- `cli/src/native/cdp/client.rs`
- `cli/src/native/cdp/discovery.rs`
- `cli/src/native/cdp/lightpanda.rs`
- `cli/src/native/cdp/obscura.rs`
- `cli/src/native/cdp/types.rs`
- `cli/src/native/daemon.rs`
- `cli/src/native/e2e_tests.rs`
- `cli/src/native/parity_tests.rs`
- `cli/src/native/poppy.rs`
- `cli/src/native/recording.rs`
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
- `cli/src/session_settings/attach.rs`
- `cli/src/session_settings/plan.rs`
- `cli/src/session_settings/running.rs`
- `cli/src/session_settings/seed.rs`
- `cli/src/session_settings/spec.rs`
- `cli/src/session_settings/tests.rs`
- `cli/tests/cli_integration/pin_tab_cli.rs`
- `cli/tests/cli_integration/session_files_cli.rs`

### Other modified files (40)

- `.github/workflows/ci.yml`
- `.github/workflows/release.yml`
- `.node-version`
- `README.md`
- `agent-browser.schema.json`
- `bin/agent-browser.js`
- `docker/Dockerfile.build`
- `docker/docker-compose.yml`
- `docs/content/docs/cdp-mode.mdx`
- `docs/content/docs/commands.mdx`
- `docs/content/docs/configuration.mdx`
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
- `pnpm-lock.yaml`
- `scripts/build-all-platforms.sh`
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
