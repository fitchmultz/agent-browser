# Fork instructions

Keep [AGENTS.md](AGENTS.md) identical to upstream. These fork rules take precedence where they differ.

## Scope & Tooling

- Supported and tested platforms: **Apple Silicon macOS** (`aarch64-apple-darwin`) and **Linux** (`x86_64` / `aarch64`) only. Do not claim, build, or test Windows or Intel macOS support.
- Always use `pnpm` (never `npm` or `yarn`).

## Fork Engineering Baseline

Follow the [Agentic Engineering Baseline](https://fitchhub.com/standards/agent-baseline.md) for fork-owned changes. Keep the diff against upstream minimal.

- Do not introduce `unsafe` without a local `SAFETY:` proof of its invariants and verification that the affected paths have no undefined behavior.
- Tear down owned Chrome processes, CDP connections, and daemon resources deterministically on success, error, and cancellation. Leave attached browsers running.

## Code & Documentation Conventions

- No emojis in code, CLI output, or docs (Unicode symbols `✓`, `✗`, `→`, `⚠` are fine). Never use `--` as a prose dash, and do not hard-wrap Markdown/MDX prose.
- Route all CLI color formatting through `cli/src/color.rs` (respects `NO_COLOR`; never hardcode ANSI escapes). All CLI flags use `--kebab-case`.
- In `docs/content/docs/**/*.mdx`, use HTML `<table>` elements instead of Markdown pipe tables.
- In `packages/dashboard`, use `kebab-case` file/folder names and shadcn `Dialog`/`AlertDialog` components (never native `alert`/`confirm`/`prompt`).

## Feature & CLI/MCP Parity Checklist

Whenever adding or changing user-facing CLI commands, flags, behaviors, outputs, or environment variables, update in the same change:
1. `cli/src/output.rs` (`--help` flags, examples, env vars)
2. `cli/src/mcp.rs` (keep MCP tools aligned by delegating through the canonical CLI parser, or document intentional omissions; cover parity with tests)
3. `README.md` and the Geistdocs pages in `docs/content/docs/`
4. `skill-data/core/SKILL.md` (overview/workflows) and `skill-data/core/references/*.md` (reference detail). **Never** add feature content to `skills/agent-browser/SKILL.md`. It is a thin discovery stub redirecting to `agent-browser skills get core`.

## Releases

Bump `version` in `package.json`, run `pnpm version:sync` (verified by `node scripts/check-version-sync.js`), add the top entry in `CHANGELOG.md` wrapped in the sole `<!-- release:start -->` / `<!-- release:end -->` markers (grouped under `### New Features` / `### Bug Fixes` / `### Improvements` / `### Contributors`, without commit hashes), and mirror it in `docs/content/docs/changelog.mdx`. The release workflow only runs in the upstream repository.

## Verification

```bash
node scripts/check-version-sync.js
pnpm run test:launcher
pnpm --filter docs test
pnpm --filter docs type-check
pnpm --filter docs build
pnpm --filter docs test:routes
cargo fmt --manifest-path cli/Cargo.toml -- --check
# Lint the CLI binary without test targets.
cargo clippy --manifest-path cli/Cargo.toml --bins -- -D warnings
cargo test --manifest-path cli/Cargo.toml
# For Chrome-only verification, run this serially instead of the e2e command in AGENTS.md:
cargo test e2e --manifest-path cli/Cargo.toml -- --ignored --test-threads=1 --skip e2e_obscura --skip e2e_firefox --skip e2e_lightpanda
```
