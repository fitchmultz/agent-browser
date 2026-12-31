# Fork instructions

Keep [AGENTS.md](AGENTS.md) identical to upstream. The fork rules below take precedence wherever the upstream instructions differ. When syncing upstream, replace the copy at the end of this file with the complete contents of `AGENTS.md`.

- Support and test Apple Silicon macOS and Linux (x86-64 and ARM64) only. Do not claim, build, or test Windows or Intel macOS support. The release workflow runs only in `vercel-labs/agent-browser`.
- Always use pnpm. Run `node scripts/check-version-sync.js` to check version parity and `pnpm run test:launcher` to test the launcher.
- Follow the [Agentic Engineering Baseline](https://fitchhub.com/standards/agent-baseline.md), the [Rust Engineering Standard](https://fitchhub.com/standards/rust.md), the [Standards Adoption Record](FORK_STANDARDS.md), and the machine-readable [standards record](.fitchhub/standards-record.json). Assume agents write and maintain all fork changes. Keep the patch small. Apply the full standards to new fork files, graduated Tier 2 files, and fork crates. Keep upstream lint and formatting profiles for Tier 3 mixed files and crates, and enforce the four axes on changed hunks and their interfaces. Leave untouched Tier 1 upstream files alone.
- Follow the [Oxlint and Oxfmt standard](https://fitchhub.com/standards/oxlint-oxfmt.md) for fork-owned JavaScript. Run `pnpm run check:fork-js` for the scoped format, type-aware lint, and compiler checks.
- Before writing new code, search the repository for existing functions that already do what you need, and call them instead of writing your own. Respect `.ignore` and reuse the existing owner of each type, schema, constant, parser, helper, and script.
- Give every unsafe operation its own `unsafe` block with a local `SAFETY:` proof and verify the affected paths. Release owned Chrome processes, CDP connections, and daemon resources on success, error, and cancellation. Leave attached browsers running.
- Run the fork checks below from the repository root. See the [standards record](.fitchhub/standards-record.json) for dependency waivers and [Clippy scope](FORK_STANDARDS.md#clippy-scope) for checks that cover all Rust targets. For Chrome-only verification, use the last command instead of the upstream end-to-end command.

```bash
cargo fmt --manifest-path cli/Cargo.toml -- --check
CARGO_BUILD_WARNINGS=deny cargo clippy --manifest-path cli/Cargo.toml --locked --all-targets -- -D warnings
cargo deny --manifest-path cli/Cargo.toml --locked check
CARGO_BUILD_WARNINGS=deny RUST_MIN_STACK=8388608 cargo nextest run --cargo-profile ci-test --manifest-path cli/Cargo.toml --locked --no-fail-fast
./tools/check-size.sh
node tools/check-waivers.mjs --probe
./tools/check-tier1.sh
./tools/check-pins.sh
shellcheck_bin="$(command -v shellcheck)" || { echo "ShellCheck is required" >&2; exit 1; }
"$shellcheck_bin" scripts/*.sh tools/*.sh skill-data/core/templates/*.sh
actionlint -shellcheck "$shellcheck_bin" .github/workflows/*.yml
CARGO_BUILD_WARNINGS=deny RUST_MIN_STACK=8388608 cargo test --profile ci-test --manifest-path cli/Cargo.toml --locked e2e -- --ignored --test-threads=1 --skip e2e_obscura --skip e2e_firefox --skip e2e_lightpanda
```

<!-- Upstream instructions, copied verbatim from AGENTS.md. -->

# AGENTS.md

Instructions for AI coding agents working with this codebase.

## Package Manager

This project uses **pnpm**. Always use `pnpm` instead of `npm` or `yarn` for installing dependencies, running scripts, etc. (e.g., `pnpm install`, `pnpm run build`).

## Code Style

- Do not use emojis in code, output, or documentation. Unicode symbols (✓, ✗, →, ⚠) are acceptable.
- In documentation and markdown, never use double hyphens (`--`) or em dashes as dashes. Rephrase the sentence instead.
- CLI colored output uses `cli/src/color.rs`. This module respects the `NO_COLOR` environment variable. Never use hardcoded ANSI color codes.
- CLI flags must always use kebab-case (e.g., `--auto-connect`, `--allow-file-access`). Never use camelCase for flags (e.g., `--autoConnect` is wrong).

## Documentation

Do not hard-wrap prose in documentation files such as Markdown, MDX, and READMEs; let the editor or renderer wrap text naturally.

Use the `technical-writer` skill (`.agents/skills/technical-writer/SKILL.md`) when you write or edit prose for this repo, including docs pages, READMEs, changelog entries, commit messages, PR descriptions, and issues.

When adding or changing user-facing features (new flags, commands, behaviors, environment variables, etc.), update **all** of the following:

1. `cli/src/output.rs` — `--help` output (flags list, examples, environment variables)
2. `README.md` — only when install, the quick start, or the command groups table changes. The README links to the docs site for details instead of repeating them
3. `skill-data/core/references/*.md`, plus `skill-data/core/SKILL.md` when the core workflow changes, so AI agents can find the feature. `skills get core` loads `SKILL.md` on every use, so keep it to the loop, refs, waits, common tasks, troubleshooting, safety, and its routing table; put flags, options, and edge cases in the matching reference, and add a routing row when you add a reference. Do **not** put feature content in `skills/agent-browser/SKILL.md`. That file is an intentionally thin discovery stub for `npx skills add` and exists only to redirect agents to `agent-browser skills get core`.
4. `docs/content/docs/` — the Geistdocs site (MDX pages); routing and API handlers live in `docs/src/app/`
5. Inline doc comments in the relevant source files

This applies to changes that either human users or AI agents would need to know about. Do not skip any of these locations.

## CLI/MCP Parity

When adding or changing any CLI command, flag, behavior, output, environment variable, or parser semantics, update the MCP server in `cli/src/mcp.rs` in the same change. MCP tools should stay in sync with canonical CLI behavior by delegating through the normal CLI parser where possible. If a CLI command has no dedicated MCP tool, add one or document why it is intentionally omitted. Add or update tests that prove the CLI and MCP surfaces remain aligned.

In the `docs/content/docs/` MDX files, always use HTML `<table>` syntax for tables (not markdown pipe tables). This matches the existing convention across the docs site. Page titles and descriptions live in frontmatter; do not duplicate the title as an H1 in the body.

For documentation changes, run `pnpm --filter docs test`, `pnpm --filter docs type-check`, `pnpm --filter docs build`, and `pnpm --filter docs test:routes`. The route suite starts its own production server. Its frozen migration fixtures cover the original public routes, metadata, content, anchors, and API contracts; only update affected fixtures when deliberately changing that contract.

The Vercel docs project uses `docs` as its Root Directory and must enable **Include source files outside of the Root Directory in the Build Step** (`sourceFilesOutsideRootDirectory`). Installation requires the repository's `pnpm-workspace.yaml`, root `pnpm-lock.yaml`, and `patches/`. Keep the docs `packageManager` pin aligned with the root and use the Corepack commands in `docs/vercel.json`; do not create a separate docs lockfile or disable frozen installs.

## Dashboard (packages/dashboard)

- Never use native browser dialogs (`alert`, `confirm`, `prompt`). Use shadcn/ui components (`Dialog`, `AlertDialog`, etc.) instead.
- Use param-case (kebab-case) for all file and folder names (e.g., `session-tree.tsx`, not `SessionTree.tsx`). The `ui/` directory follows shadcn conventions which already uses param-case.

## Releasing

Releases are manual, single-PR affairs. There is no changesets automation. The maintainer controls the changelog voice and format.

To prepare a release:

1. Create a branch (e.g. `prepare-v0.24.0`)
2. Bump `version` in `package.json`
3. Run `pnpm version:sync` to update `cli/Cargo.toml`, `cli/Cargo.lock`, and `packages/dashboard/package.json`
4. Write the changelog entry in `CHANGELOG.md` at the top, under a new `## <version>` heading, wrapped in `<!-- release:start -->` and `<!-- release:end -->` markers. Remove the `<!-- release:start -->` and `<!-- release:end -->` markers from the previous release entry so only the new release has markers.
5. Add a matching entry to `docs/content/docs/changelog.mdx` at the top (below the frontmatter)
6. Open a PR and merge to `main`

When the PR merges, CI compares `package.json` version to what's on npm. If it differs, it builds all 7 platform binaries, publishes to npm, and creates the GitHub release automatically. The GitHub release body is extracted from the content between the `<!-- release:start -->` and `<!-- release:end -->` markers in `CHANGELOG.md`.

### Writing the changelog

Review the git log since the last release and write the entry in `CHANGELOG.md`. Follow the existing format and voice. Group changes under `### New Features`, `### Bug Fixes`, `### Improvements`, etc. Bold the feature/fix name, then describe it concisely. Reference PR numbers in parentheses.

Wrap the release notes (everything between the `## <version>` heading and the previous version) in markers so CI can extract them for the GitHub release. Only the current release should have markers; remove the `<!-- release:start -->` and `<!-- release:end -->` markers from any previous release entry:

```markdown
## 0.24.1

<!-- release:start -->
### Bug Fixes

- Fixed **baz** not working when qux is enabled (#1235)

### Contributors

- @ctate
<!-- release:end -->

## 0.24.0

### New Features

- **Foo command** - Added `foo` command for bar (#1234)
```

Include a `### Contributors` section listing the GitHub usernames (with `@` prefix) of everyone who contributed to the release. Check the git log between the previous tag and HEAD to find them.

Do not prefix entries with commit hashes. Do not use the changesets `### Patch Changes` / `### Minor Changes` headings. Use descriptive section names instead.

### Docs changelog

The docs changelog at `docs/content/docs/changelog.mdx` mirrors `CHANGELOG.md` but uses a slightly different format. Each entry uses:

- A `v` prefix on the version (e.g. `## v0.24.0`)
- A date line with the full date: `<p className="text-[#888] text-sm">March 30, 2026</p>`
- A `---` separator between entries

Match the existing style in that file.

## Architecture

This is a Rust codebase. The browser automation daemon lives in `cli/src/native/` (daemon, actions, browser, CDP client, snapshot, state). The `--engine` flag selects Chrome vs Lightpanda. The `install` command downloads Chrome from Chrome for Testing directly.

## Testing

### Unit Tests

```bash
cd cli && cargo test
```

Runs all unit tests. These are fast and don't require Chrome.

### End-to-End Tests

```bash
cd cli && cargo test e2e -- --ignored --test-threads=1
```

Runs the e2e tests that launch real headless Chrome instances and exercise the full native daemon command pipeline. Requirements:

- Chrome must be installed
- Must run serially (`--test-threads=1`) to avoid Chrome instance contention
- Tests are `#[ignore]`'d so they don't run during normal `cargo test`

The e2e tests live in `cli/src/native/e2e_tests.rs` and cover: launch/close, navigation, snapshots, screenshots, form interaction, cookies, storage, tabs, element queries, viewport/emulation, domain filtering, diff, state management, error handling, and Phase 8 commands.

### Obscura adapter

From a source checkout:

```bash
cd cli
cargo test --locked -j 2 obscura -- --test-threads=1
OBSCURA_BIN=/absolute/path/to/obscura cargo test --locked -j 2 e2e_obscura -- --ignored --test-threads=1
```

The first command runs engine-independent regression tests and skips the two ignored E2E tests. The second explicitly verifies the binary: missing, empty, invalid, or unlaunchable `OBSCURA_BIN` fails rather than silently passing. The E2E tests use a loopback fixture, enable private-network access, isolate proxy settings, clear `AGENT_BROWSER_CDP`, `AGENT_BROWSER_AUTO_CONNECT`, and `AGENT_BROWSER_PROVIDER`, and require an owned Obscura process rather than an attached browser. Coverage includes explicit/automatic launch, navigation, JavaScript, a basic snapshot, and close, not full browser fidelity. A normal `cargo test` skips these ignored tests and is not evidence of real Obscura verification.

### Linting and Formatting

```bash
cd cli && cargo fmt -- --check   # Check formatting
cd cli && cargo clippy            # Lint
```

<!-- opensrc:start -->

## Source Code Reference

Source code for dependencies is available in `opensrc/` for deeper understanding of implementation details.

See `opensrc/sources.json` for the list of available packages and their versions.

Use this source code when you need to understand how a package works internally, not just its types/interface.

### Fetching Additional Source Code

To fetch source code for a package or repository you need to understand, run:

```bash
npx opensrc <package>           # npm package (e.g., npx opensrc zod)
npx opensrc pypi:<package>      # Python package (e.g., npx opensrc pypi:requests)
npx opensrc crates:<package>    # Rust crate (e.g., npx opensrc crates:serde)
npx opensrc <owner>/<repo>      # GitHub repo (e.g., npx opensrc vercel/ai)
```

<!-- opensrc:end -->
