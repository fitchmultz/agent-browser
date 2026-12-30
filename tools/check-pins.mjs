#!/usr/bin/env node
import { readdirSync, readFileSync } from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { DockerfileParser } from "dockerfile-ast";
import { isAlias, isMap, isScalar, isSeq, LineCounter, parseDocument } from "yaml";

const COMMIT_SHA_RE = /^[0-9a-f]{40}$/;
const IMAGE_DIGEST_RE = /@sha256:[0-9a-f]{64}$/;
const SHA256_DIGEST_RE = /^sha256:[0-9a-f]{64}$/;

function lineOf(node, lineCounter) {
  const offset = node?.range?.[0];
  if (typeof offset === "number") {
    return lineCounter.linePos(offset).line;
  }
  return 1;
}

function resolveNode(node, doc) {
  let current = node;
  const seen = new Set();
  while (isAlias(current)) {
    if (seen.has(current)) {
      return null;
    }
    seen.add(current);
    current = current.resolve(doc);
  }
  return current;
}

function checkUsesValue(filePath, node, doc, lineCounter, errors) {
  const resolved = resolveNode(node, doc);
  const line = lineOf(node, lineCounter);
  if (!isScalar(resolved) || typeof resolved.value !== "string") {
    errors.push(`${filePath}:${line}: invalid uses value (expected string)`);
    return;
  }
  const val = resolved.value.trim();
  if (val.startsWith("./")) {
    return;
  }
  if (val.startsWith("docker://")) {
    if (!IMAGE_DIGEST_RE.test(val)) {
      errors.push(
        `${filePath}:${line}: unpinned docker uses: ${val} (expected @sha256:<64-hex-digest>)`,
      );
    }
    return;
  }
  const at = val.lastIndexOf("@");
  if (at === -1) {
    errors.push(`${filePath}:${line}: unpinned uses: ${val} (expected @<40-hex-sha>)`);
    return;
  }
  const ref = val.slice(at + 1);
  if (!COMMIT_SHA_RE.test(ref)) {
    errors.push(
      `${filePath}:${line}: unpinned uses: ${val} (ref "${ref}" is not a 40-hex commit SHA)`,
    );
  }
}

function checkContainerImage(filePath, label, node, doc, lineCounter, errors) {
  const resolved = resolveNode(node, doc);
  const line = lineOf(node, lineCounter);
  if (isScalar(resolved) && typeof resolved.value === "string") {
    const img = resolved.value.trim();
    if (!IMAGE_DIGEST_RE.test(img)) {
      errors.push(
        `${filePath}:${line}: unpinned ${label} image: ${img} (expected @sha256:<64-hex-digest>)`,
      );
    }
    return;
  }
  if (isMap(resolved)) {
    const imageNode = resolved.get("image", true);
    if (!imageNode) {
      errors.push(`${filePath}:${line}: ${label} mapping is missing image`);
      return;
    }
    const imageResolved = resolveNode(imageNode, doc);
    const imageLine = lineOf(imageNode, lineCounter);
    if (!isScalar(imageResolved) || typeof imageResolved.value !== "string") {
      errors.push(`${filePath}:${imageLine}: invalid ${label} image (expected string)`);
      return;
    }
    const img = imageResolved.value.trim();
    if (!IMAGE_DIGEST_RE.test(img)) {
      errors.push(
        `${filePath}:${imageLine}: unpinned ${label} image: ${img} (expected @sha256:<64-hex-digest>)`,
      );
    }
    return;
  }
  errors.push(`${filePath}:${line}: invalid ${label} definition`);
}

export function checkWorkflowContent(filePath, content) {
  const errors = [];
  const lineCounter = new LineCounter();
  const doc = parseDocument(content, { lineCounter });

  for (const err of doc.errors) {
    const pos = err.pos?.[0];
    const line = typeof pos === "number" ? lineCounter.linePos(pos).line : 1;
    errors.push(`${filePath}:${line}: YAML parse error: ${err.message}`);
  }
  if (errors.length > 0) {
    return errors;
  }

  const root = resolveNode(doc.contents, doc);
  if (!isMap(root)) {
    errors.push(`${filePath}:1: workflow root must be a YAML mapping`);
    return errors;
  }

  const jobs = resolveNode(root.get("jobs", true), doc);
  if (!isMap(jobs)) {
    return errors;
  }

  for (const pair of jobs.items) {
    const job = resolveNode(pair.value, doc);
    if (!isMap(job)) {
      continue;
    }

    const jobUses = job.get("uses", true);
    if (jobUses) {
      checkUsesValue(filePath, jobUses, doc, lineCounter, errors);
    }

    const container = job.get("container", true);
    if (container) {
      checkContainerImage(filePath, "container", container, doc, lineCounter, errors);
    }

    const services = resolveNode(job.get("services", true), doc);
    if (isMap(services)) {
      for (const svcPair of services.items) {
        const svcName = isScalar(svcPair.key) ? String(svcPair.key.value) : "service";
        checkContainerImage(filePath, `service ${svcName}`, svcPair.value, doc, lineCounter, errors);
      }
    }

    const steps = resolveNode(job.get("steps", true), doc);
    if (isSeq(steps)) {
      for (const stepItem of steps.items) {
        const step = resolveNode(stepItem, doc);
        if (!isMap(step)) {
          continue;
        }
        const stepUses = step.get("uses", true);
        if (stepUses) {
          checkUsesValue(filePath, stepUses, doc, lineCounter, errors);
        }
      }
    }
  }

  return errors;
}

export function checkDockerfileContent(filePath, content) {
  const errors = [];
  const dockerfile = DockerfileParser.parse(content);
  const stages = new Set();

  for (const from of dockerfile.getFROMs()) {
    const line = from.getRange().start.line + 1;
    const image = from.getImage();
    if (!image) {
      errors.push(`${filePath}:${line}: malformed FROM instruction`);
      continue;
    }
    const lower = image.toLowerCase();
    if (lower !== "scratch" && !stages.has(lower)) {
      const digest = from.getImageDigest();
      if (!digest) {
        errors.push(
          `${filePath}:${line}: unpinned FROM image: ${image} (expected @sha256:<64-hex-digest>)`,
        );
      } else if (!SHA256_DIGEST_RE.test(digest)) {
        errors.push(`${filePath}:${line}: invalid FROM sha256 digest: ${image}`);
      }
    }
    const stage = from.getBuildStage();
    if (stage) {
      stages.add(stage.toLowerCase());
    }
  }

  return errors;
}

function listMatchingFiles(dir, predicate) {
  let entries;
  try {
    entries = readdirSync(dir, { withFileTypes: true });
  } catch (err) {
    if (err && err.code === "ENOENT") {
      return [];
    }
    throw err;
  }
  return entries
    .filter((entry) => entry.isFile() && predicate(entry.name))
    .map((entry) => entry.name)
    .sort();
}

export function checkRepository(rootDir) {
  const errors = [];

  const workflowDir = path.join(rootDir, ".github", "workflows");
  const workflowFiles = listMatchingFiles(
    workflowDir,
    (name) => name.endsWith(".yml") || name.endsWith(".yaml"),
  );
  if (workflowFiles.length === 0) {
    errors.push("check-pins: no workflow files found in .github/workflows/");
  } else {
    for (const name of workflowFiles) {
      const relPath = path.posix.join(".github/workflows", name);
      const content = readFileSync(path.join(workflowDir, name), "utf8");
      errors.push(...checkWorkflowContent(relPath, content));
    }
  }

  const dockerDir = path.join(rootDir, "docker");
  const dockerFiles = listMatchingFiles(dockerDir, (name) => name.startsWith("Dockerfile"));
  if (dockerFiles.length === 0) {
    errors.push("check-pins: no Dockerfile files found in docker/");
  } else {
    for (const name of dockerFiles) {
      const relPath = path.posix.join("docker", name);
      const content = readFileSync(path.join(dockerDir, name), "utf8");
      errors.push(...checkDockerfileContent(relPath, content));
    }
  }

  return errors;
}

function parseArgs(argv) {
  let rootDir = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
  for (let i = 0; i < argv.length; i += 1) {
    if (argv[i] === "--root") {
      if (i + 1 >= argv.length) {
        throw new Error("Option --root requires a value.");
      }
      rootDir = path.resolve(argv[i + 1]);
      i += 1;
    } else {
      throw new Error(`Unknown argument: ${argv[i]}`);
    }
  }
  return rootDir;
}

const isMain = process.argv[1] && path.resolve(process.argv[1]) === fileURLToPath(import.meta.url);
if (isMain) {
  try {
    const rootDir = parseArgs(process.argv.slice(2));
    const errors = checkRepository(rootDir);
    if (errors.length > 0) {
      for (const err of errors) {
        process.stderr.write(`${err}\n`);
      }
      process.exit(1);
    }
  } catch (err) {
    process.stderr.write(`check-pins: ${err instanceof Error ? err.message : String(err)}\n`);
    process.exit(1);
  }
}
