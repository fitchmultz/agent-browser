# Standards adoption record

This fork applies the [Agentic Engineering Baseline v1.9](https://fitchhub.com/standards/agent-baseline/v1.9.md), [Rust v2.4.2](https://fitchhub.com/standards/rust/v2.4.2.md), and [Oxlint and Oxfmt v6.5](https://fitchhub.com/standards/oxlint-oxfmt/v6.5.md). The [standards record](.fitchhub/standards-record.json) pins these releases and lists the dependency waivers and finite file-size limits. Run the [fork checks](AGENTS.override.md) from the repository root.

## Sync with upstream

[The upstream revision](.fitchhub/upstream-revision) identifies the exact commit used for ownership checks. [The change list](.fitchhub/upstream-changes.txt) names only upstream paths the fork has modified or removed. Keep it sorted in byte order, with one literal path per line. Do not add fork-created files to this list.

- **Tier 1:** `sh tools/check-tier1.sh` enumerates the upstream tree, checks that every listed path exists there, and compares all other paths with both `HEAD` and the working tree. This protects untouched sources, upstream compiler configs and declarations, vendored assets, and the original `AGENTS.md`. The override must end with the exact upstream instructions. Keep a full Git history for this check.
- **Tier 2:** Apply the full standards to new fork code and graduates. `.gitattributes`, `.node-version`, `scripts/build-pip.sh`, `cli/src/native/browser_process.rs`, and `cli/src/native/daemon.rs` have graduated. Rust modules inside the upstream crate inherit its formatter, edition, and crate-root unsafe policy. This fork has no independent Rust crate.
- **Tier 3:** Keep upstream profiles on untouched lines in mixed files. Enforce the four baseline axes on changed code and its interfaces. Bound oversized upstream modules with the individual ceilings in the standards record. Remove a ceiling when the module fits the default limits or graduates to Tier 2.

At each sync, compare `git diff --name-status "$(git merge-base upstream/main HEAD)" HEAD` with the change list. Review additions, removals, and surviving fork lines before updating the revision and list. Check the [size attributes](.gitattributes) and [search exclusions](.ignore) against their producers. The sandbox tool catalog comes from `pnpm mcp-tools:sync`; the Rust snapshot test checks it. Both published configuration schemas remain searchable.

## Fork-owned JavaScript

Install the verifier dependencies with `pnpm install --frozen-lockfile --ignore-scripts --filter .`. The root uses the same pnpm release as the upstream docs project. Run `pnpm run check:fork-js`, `sh tools/check-pins.sh`, and `node --test test/check-pins.test.mjs`.

The [compiler project](tsconfig.json) checks JavaScript and declarations in `tools/` and the pin verifier tests, including the [published waiver validator](https://fitchhub.com/standards/agent-baseline/v1.9/check-waivers.mjs). It uses strict declaration checks, exact optional properties, and Node globals. The [Oxlint profile](.oxlintrc.fork.jsonc) pairs type-aware lint with a compiler-comment rule for directives the native check misses. Only synchronous `nodeTest` registration in the verifier test uses the Node test profile. Nested tests still require Promise handling. The CLI exports no TypeScript declaration entrypoint.

## Rust and native verification

The upstream `cli` package builds one Rust 2021 binary. The [toolchain](rust-toolchain.toml) and [CI workflow](.github/workflows/ci.yml) own the version pins and commands. The native test and installation matrices cover Apple Silicon macOS and Linux x86-64 and ARM64. [Nextest](https://nexte.st/docs/design/why-process-per-test/) runs each test in its own process so one test cannot change another’s environment. Tests that create daemon sockets use separate temporary directories. The Linux x86-64 browser jobs run in parallel: one runs Firefox tests serially, and the other runs Chromium, Lightpanda, Obscura, and recording tests. The [release workflow](.github/workflows/release.yml) runs only in the upstream repository. Cross-builds are not runtime evidence.

Use `pnpm run build:source` for a packaged desktop build with the dashboard. A Rust-only build can embed a placeholder. For focused lifetime checks, run:

```bash
CARGO_BUILD_WARNINGS=deny RUST_MIN_STACK=8388608 cargo test --profile ci-test --manifest-path cli/Cargo.toml --locked --bin agent-browser -- \
  connection::tests::lifecycle:: mcp::tests::run_command \
  native::browser_process::tests:: native::daemon::tests:: native::cdp::chrome::tests::process:: \
  native::actions::tests::close_current_browser native::actions::tests::test_close_current_browser \
  native::actions::tests::test_execute_close_without_browser native::snapshot::perf_regressions:: \
  cancelled_teardown shutdown_joins_late_chrome pending_teardown cancelled_bidi_rollback \
  close_checked_reports_unconfirmed_firefox_shutdown
```

### Clippy scope

Run `sh tools/check-clippy.sh` with `jq` installed. The script checks production with fatal warnings, then checks all targets with `--keep-going` and `-D warnings`. The [upstream test inventory](.fitchhub/upstream-clippy.tsv) records each finding by path, first and last lines, starting column, lint code, and first line in the upstream revision. Every primary span must still match upstream. A new, changed, or resolved finding fails the check. Review the diagnostic and its ownership instead of regenerating the list. Once upstream tests pass, remove the inventory and run Clippy directly on all targets.

### Dependency checks

[Cargo deny](cli/deny.toml) rejects vulnerabilities, unsound dependencies, and yanked releases. The only ignored advisories concern unmaintained dependencies used by untouched upstream code. Each applies only to the `agent-browser` dependent. Cargo deny rejects unused ignores and available compatible patches. `node tools/check-waivers.mjs --probe` enforces the separate approval and expiry records. Remove the matching ignore and waiver together when upstream replaces the dependency.
