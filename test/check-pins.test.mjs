import assert from "node:assert/strict";
import test from "node:test";
import { checkDockerfileContent, checkWorkflowContent } from "../tools/check-pins.mjs";

const VALID_SHA = "3d3c42e5aac5ba805825da76410c181273ba90b1";
const VALID_DIGEST = `sha256:${"a".repeat(64)}`;

test("catches unpinned flow-style YAML steps and accepts SHA-pinned flow steps", () => {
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
  assert.match(unpinnedErrors[0], /:7:.*unpinned uses: actions\/checkout@v4/);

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

test("validates workflow container, service, docker uses, and reusable job pins", () => {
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
  assert.match(errors[0], /unpinned container image: ubuntu:24\.04/);
  assert.match(errors[1], /unpinned service redis image: redis:7/);
  assert.match(errors[2], /unpinned service postgres image: postgres:16@sha256:deadbeef/);
  assert.match(errors[3], /unpinned docker uses: docker:\/\/alpine:3\.20/);
  assert.match(errors[4], /unpinned uses: org\/repo\/\.github\/workflows\/reusable\.yml@main/);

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

test("validates multi-stage Dockerfiles with platform flags, continuations, stage refs, and scratch", () => {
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
  assert.match(errors[0], /:2:.*unpinned FROM image: debian:bookworm-slim/);
  assert.match(errors[1], /:3:.*invalid FROM sha256 digest: alpine:3\.20@sha256:short/);
  assert.match(errors[2], /:4:.*malformed FROM instruction/);
});
