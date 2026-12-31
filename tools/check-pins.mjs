#!/usr/bin/env node
import { readdirSync, readFileSync } from "node:fs";
import path from "node:path";
import { DockerfileParser } from "dockerfile-ast";
import { isAlias, isMap, isNode, isScalar, isSeq, LineCounter, parseDocument } from "yaml";

const COMMIT_SHA_RE = /^[0-9a-f]{40}$/;
const IMAGE_DIGEST_RE = /@sha256:[0-9a-f]{64}$/;
const SHA256_DIGEST_RE = /^sha256:[0-9a-f]{64}$/;

/**
 * @param {unknown} node
 * @param {LineCounter} lineCounter
 */
function lineOf(node, lineCounter) {
  const offset = isNode(node) ? node.range?.[0] : undefined;
  if (typeof offset === "number") {
    return lineCounter.linePos(offset).line;
  }
  return 1;
}

/**
 * @param {unknown} node
 * @param {import("yaml").Document} doc
 */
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

/**
 * @param {string} filePath
 * @param {unknown} node
 * @param {import("yaml").Document} doc
 * @param {LineCounter} lineCounter
 * @param {string[]} errors
 */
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

/**
 * @param {string} filePath
 * @param {string} label
 * @param {unknown} node
 * @param {import("yaml").Document} doc
 * @param {LineCounter} lineCounter
 * @param {string[]} errors
 */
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

/**
 * @param {string} filePath
 * @param {import("yaml").YAMLMap} job
 * @param {import("yaml").Document} doc
 * @param {LineCounter} lineCounter
 * @param {string[]} errors
 */
function checkWorkflowJob(filePath, job, doc, lineCounter, errors) {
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

/**
 * @param {string} filePath
 * @param {string} content
 * @returns {string[]}
 */
export function checkWorkflowContent(filePath, content) {
  const lineCounter = new LineCounter();
  const doc = parseDocument(content, { lineCounter });
  const errors = doc.errors.map((err) => {
    const line = lineCounter.linePos(err.pos[0]).line;
    return `${filePath}:${line}: YAML parse error: ${err.message}`;
  });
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
    if (isMap(job)) {
      checkWorkflowJob(filePath, job, doc, lineCounter, errors);
    }
  }

  return errors;
}

/**
 * @param {string} filePath
 * @param {string} content
 * @returns {string[]}
 */
export function checkDockerfileContent(filePath, content) {
  const errors = [];
  const dockerfile = DockerfileParser.parse(content);
  const stages = new Set();

  for (const from of dockerfile.getFROMs()) {
    const line = from.getRange().start.line + 1;
    const image = from.getImage();
    if (image === null || image === "") {
      errors.push(`${filePath}:${line}: malformed FROM instruction`);
      continue;
    }
    const lower = image.toLowerCase();
    if (lower !== "scratch" && !stages.has(lower)) {
      const digest = from.getImageDigest();
      if (digest === null || digest === "") {
        errors.push(
          `${filePath}:${line}: unpinned FROM image: ${image} (expected @sha256:<64-hex-digest>)`,
        );
      } else if (!SHA256_DIGEST_RE.test(digest)) {
        errors.push(`${filePath}:${line}: invalid FROM sha256 digest: ${image}`);
      }
    }
    const stage = from.getBuildStage();
    if (stage !== null && stage !== "") {
      stages.add(stage.toLowerCase());
    }
  }

  return errors;
}

/**
 * @param {string} dir
 * @param {(name: string) => boolean} predicate
 */
function listMatchingFiles(dir, predicate) {
  let entries;
  try {
    entries = readdirSync(dir, { withFileTypes: true });
  } catch (err) {
    if (err instanceof Error && "code" in err && err.code === "ENOENT") {
      return [];
    }
    throw err;
  }
  return entries
    .filter((entry) => entry.isFile() && predicate(entry.name))
    .map((entry) => entry.name)
    .sort();
}

/**
 * @param {string} rootDir
 * @returns {string[]}
 */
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

/** @param {string[]} argv */
function parseArgs(argv) {
  let rootDir = path.resolve(import.meta.dirname, "..");
  const args = argv.values();
  for (const arg of args) {
    if (arg !== "--root") {
      throw new Error(`Unknown argument: ${arg}`);
    }
    const next = args.next();
    if (next.done) {
      throw new Error("Option --root requires a value.");
    }
    rootDir = path.resolve(next.value);
  }
  return rootDir;
}

if (import.meta.main) {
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
