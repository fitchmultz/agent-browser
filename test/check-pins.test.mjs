import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { mkdtempDisposableSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { test as nodeTest } from "node:test";
import { fileURLToPath } from "node:url";
import { checkDockerfileContent, checkWorkflowContent } from "../tools/check-pins.mjs";

const VALID_SHA = "3d3c42e5aac5ba805825da76410c181273ba90b1";
const VALID_DIGEST = `sha256:${"a".repeat(64)}`;

nodeTest("rejects compiler suppressions without flagging non-directives", () => {
  using dir = mkdtempDisposableSync(join(tmpdir(), "agent-browser-lint-"));
  const cwd = new URL("../", import.meta.url);
  const oxlint = fileURLToPath(new URL("./bin/oxlint", import.meta.resolve("oxlint/package.json")));

  /** @param {...(string | { name: string, source: string })} sources */
  function lint(...sources) {
    const fixtures = sources.map((source, index) => {
      const fixture = join(
        dir.path,
        typeof source === "string" ? `fixture-${index}.mjs` : source.name,
      );
      writeFileSync(fixture, typeof source === "string" ? source : source.source);
      return fixture;
    });
    const result = spawnSync(
      process.execPath,
      [oxlint, "-c", ".oxlintrc.fork.jsonc", "--format", "agent", ...fixtures],
      { cwd, encoding: "utf8" },
    );
    if (result.error !== undefined) {
      throw result.error;
    }
    return { status: result.status, output: result.stdout + result.stderr };
  }

  const valid = lint(
    'export const fixture = "// @ts-nocheck";',
    "// @ts-nocheckTS2345\nexport const fixture = 1;",
    "// @TS-NOCHECKK\nexport const fixture = 1;",
    {
      name: "allowed.test-d.ts",
      source: '// @ts-expect-error: strings are not numbers\nexport const x: number = "one";',
    },
    "/* explanation\n * @ts-expect-error\n */\nexport const fixture = 1;",
  );
  assert.equal(valid.status, 0, valid.output);

  const invalid = lint(
    '/// \t@TS-NOCHECK\nexport const fixture = Math.abs("1");',
    '// @TS-NOCHECKK\nexport const fixture = Math.abs("1");',
    '// @ts-expect-errorTS2345\nexport const fixture = Math.abs("1");',
    '// @ts-ignoreTS2345\nexport const fixture = Math.abs("1");',
    '/* explanation\n * @ts-expect-error */\nexport const fixture = Math.abs("1");',
  );
  assert.equal(invalid.status, 1, invalid.output);
  assert.equal(
    invalid.output.match(/compiler-comments\(ban-ts-comment\).*prohibited/gu)?.length,
    5,
    invalid.output,
  );

  const hidden = lint(
    ...[
      "// @TS-NOCHECKK",
      "/* text\r * @ts-ignore */",
      "/* text\u2028 * @ts-ignore */",
      "/* text\u2029 * @ts-ignore */",
    ].map((comment, index) => ({
      name: `hidden-${index}.ts`,
      source: `${comment}\nexport const x: string = 1;`,
    })),
  );
  assert.equal(hidden.status, 1, hidden.output);
  assert.equal(
    hidden.output.match(/compiler-comments\(ban-ts-comment\)/gu)?.length,
    4,
    hidden.output,
  );

  const unusedEnable = lint("/* oxlint-enable compiler-comments/ban-ts-comment */");
  assert.equal(unusedEnable.status, 1, unusedEnable.output);
  assert.match(unusedEnable.output, /Unused oxlint-enable directive/u);
  assert.doesNotMatch(unusedEnable.output, /Disabling compiler-comments\/ban-ts-comment/u);

  for (const rule of ["compiler-comments/ban-ts-comment", "typescript/ban-ts-comment"]) {
    const disabled = lint(`/* oxlint-disable ${rule} */\nexport const fixture = 1;`);
    assert.equal(disabled.status, 1, disabled.output);
    assert.match(disabled.output, /Disabling compiler-comments\/ban-ts-comment is prohibited/u);
  }
});

nodeTest("catches unpinned flow-style YAML steps and accepts SHA-pinned flow steps", () => {
  const unpinned = `name: CI
on: push
jobs:
  lint:
    runs-on: ubuntu-latest
    steps:
      - { name: Checkout, uses: actions/checkout@v4 }
`;
  const unpinnedErrors = checkWorkflowContent(".github/workflows/ci.yml", unpinned);
  assert.equal(unpinnedErrors.length, 1);
  assert.match(unpinnedErrors[0] ?? "", /:7:.*unpinned uses: actions\/checkout@v4/);

  const pinned = `name: CI
on: push
jobs:
  lint:
    runs-on: ubuntu-latest
    steps:
      - { name: Checkout, uses: actions/checkout@${VALID_SHA} }
      - { uses: ./local-action }
`;
  assert.deepEqual(checkWorkflowContent(".github/workflows/ci.yml", pinned), []);
});

nodeTest("validates workflow container, service, docker uses, and reusable job pins", () => {
  const bad = `name: CI
on: push
jobs:
  build:
    runs-on: ubuntu-latest
    container:
      image: ubuntu:24.04
    services:
      redis: redis:7
      postgres:
        image: postgres:16@sha256:deadbeef
    steps:
      - uses: docker://alpine:3.20
  reuse:
    uses: org/repo/.github/workflows/reusable.yml@main
`;
  const errors = checkWorkflowContent(".github/workflows/ci.yml", bad);
  assert.equal(errors.length, 5);
  assert.match(errors[0] ?? "", /unpinned container image: ubuntu:24\.04/);
  assert.match(errors[1] ?? "", /unpinned service redis image: redis:7/);
  assert.match(errors[2] ?? "", /unpinned service postgres image: postgres:16@sha256:deadbeef/);
  assert.match(errors[3] ?? "", /unpinned docker uses: docker:\/\/alpine:3\.20/);
  assert.match(
    errors[4] ?? "",
    /unpinned uses: org\/repo\/\.github\/workflows\/reusable\.yml@main/,
  );

  const good = `name: CI
on: push
jobs:
  build:
    runs-on: ubuntu-latest
    container:
      image: ubuntu:24.04@${VALID_DIGEST}
    services:
      redis: redis:7@${VALID_DIGEST}
      postgres:
        image: postgres:16@${VALID_DIGEST}
    steps:
      - uses: docker://alpine:3.20@${VALID_DIGEST}
  reuse:
    uses: org/repo/.github/workflows/reusable.yml@${VALID_SHA}
`;
  assert.deepEqual(checkWorkflowContent(".github/workflows/ci.yml", good), []);
});

nodeTest(
  "validates multi-stage Dockerfiles with platform flags, continuations, stage refs, and scratch",
  () => {
    const validMultiStage = `FROM --platform=linux/amd64 \\
  rust:1.101.0-bookworm@${VALID_DIGEST} AS builder
RUN cargo build --release

FROM builder AS packager
RUN cp target/release/app /app

FROM scratch
COPY --from=packager /app /app
`;
    assert.deepEqual(checkDockerfileContent("docker/Dockerfile.build", validMultiStage), []);

    const invalidMultiStage = `FROM rust:1.101.0-bookworm@${VALID_DIGEST} AS builder
FROM debian:bookworm-slim AS runtime
FROM alpine:3.20@sha256:short
FROM
`;
    const errors = checkDockerfileContent("docker/Dockerfile.build", invalidMultiStage);
    assert.equal(errors.length, 3);
    assert.match(errors[0] ?? "", /:2:.*unpinned FROM image: debian:bookworm-slim/);
    assert.match(errors[1] ?? "", /:3:.*invalid FROM sha256 digest: alpine:3\.20@sha256:short/);
    assert.match(errors[2] ?? "", /:4:.*malformed FROM instruction/);
  },
);
