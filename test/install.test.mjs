import assert from 'node:assert/strict';
import { spawn, spawnSync } from 'node:child_process';
import { copyFile, mkdir, mkdtemp, readdir, readFile, readlink, realpath, rename, rm, stat, symlink, writeFile } from 'node:fs/promises';
import { createServer } from 'node:http';
import { tmpdir } from 'node:os';
import { dirname, isAbsolute, join } from 'node:path';
import test from 'node:test';
import { fileURLToPath } from 'node:url';
import { linkNative } from '../scripts/link-native.js';
import { emptyNativeBinaries, findNativeBinary, nativeTarget } from '../scripts/native.js';

const repositoryRoot = dirname(dirname(fileURLToPath(import.meta.url)));
const scriptsDir = join(repositoryRoot, 'scripts');
const payload = Buffer.from('#!/bin/sh\necho downloaded\n');

async function tempDir(t, prefix) {
  const directory = await mkdtemp(join(tmpdir(), prefix));
  t.after(() => rm(directory, { recursive: true, force: true }));
  return directory;
}

test('bin entry link survives the install directory being renamed', async (t) => {
  const root = await realpath(await tempDir(t, 'agent-browser-link-'));
  const staging = join(root, 'tmp', '.tmpABC123');
  const packageRoot = join(staging, 'lib', 'node_modules', 'agent-browser');
  const binary = join(packageRoot, 'bin', 'agent-browser-darwin-arm64');
  const entry = join(staging, 'bin', 'agent-browser');
  await mkdir(join(packageRoot, 'bin'), { recursive: true });
  await mkdir(dirname(entry), { recursive: true });
  await writeFile(join(packageRoot, 'bin', 'agent-browser.js'), '');
  await writeFile(binary, payload, { mode: 0o755 });
  await symlink('../lib/node_modules/agent-browser/bin/agent-browser.js', entry);

  const changed = linkNative({ packageRoot, binary, target: { binaryName: 'agent-browser-darwin-arm64' }, entries: [entry] });
  assert.equal(changed, true);
  assert.equal(isAbsolute(await readlink(entry)), false);

  const final = join(root, 'tools');
  await rename(staging, final);
  const resolved = await realpath(join(final, 'bin', 'agent-browser'));
  assert.equal(resolved, join(final, 'lib', 'node_modules', 'agent-browser', 'bin', 'agent-browser-darwin-arm64'));
});

test('an empty platform package binary is skipped and named by the launcher', { skip: !nativeTarget()?.packageName }, async (t) => {
  const packageRoot = await tempDir(t, 'agent-browser-empty-pkg-');
  const target = nativeTarget();
  await mkdir(join(packageRoot, 'bin'));
  await copyFile(join(repositoryRoot, 'bin', 'agent-browser.js'), join(packageRoot, 'bin', 'agent-browser.js'));
  await mkdir(join(packageRoot, 'scripts'));
  for (const name of ['native.js', 'link-native.js']) {
    await copyFile(join(scriptsDir, name), join(packageRoot, 'scripts', name));
  }
  await writeFile(join(packageRoot, 'package.json'), '{"type":"module"}\n');
  const platformDir = join(packageRoot, 'node_modules', ...target.packageName.split('/'));
  await mkdir(join(platformDir, 'bin'), { recursive: true });
  await writeFile(join(platformDir, 'package.json'), JSON.stringify({ name: target.packageName }));
  const emptyBinary = join(platformDir, 'bin', target.file);
  await writeFile(emptyBinary, '');

  assert.equal(findNativeBinary(packageRoot, target), null);
  assert.deepEqual(emptyNativeBinaries(packageRoot, target), [await realpath(emptyBinary)]);

  const result = spawnSync(process.execPath, [join(packageRoot, 'bin', 'agent-browser.js')], {
    encoding: 'utf8',
  });
  assert.equal(result.status, 1);
  assert.match(result.stderr, /0 bytes/);
  assert.ok(result.stderr.includes(target.file));
});

test('findNativeBinary skips an empty local binary and uses the platform package', async (t) => {
  const packageRoot = await tempDir(t, 'agent-browser-native-');
  await mkdir(join(packageRoot, 'bin'));
  const target = nativeTarget('linux', 'arm64', 'glibc');

  await writeFile(join(packageRoot, 'bin', target.binaryName), '');
  assert.equal(findNativeBinary(packageRoot, target), null);

  const packageDir = join(packageRoot, 'node_modules', target.packageName);
  await mkdir(join(packageDir, 'bin'), { recursive: true });
  await writeFile(join(packageDir, 'package.json'), JSON.stringify({ name: target.packageName }));
  const packaged = join(packageDir, 'bin', target.file);
  await writeFile(packaged, payload);
  assert.equal(findNativeBinary(packageRoot, target), await realpath(packaged));
});

// A regression must fail red, not hang CI.
const POSTINSTALL_TIMEOUT_MS = 30_000;
const postinstallTest = (name, fn) => test(name, { timeout: POSTINSTALL_TIMEOUT_MS }, fn);

// Runs postinstall in a temp package with the GitHub download pointed at a
// local server. `respond` handles every request the installer makes.
async function runPostinstall(t, respond, { failChmod = false } = {}) {
  const packageRoot = await tempDir(t, 'agent-browser-postinstall-');
  const server = createServer(respond);
  await new Promise((resolve) => server.listen(0, '127.0.0.1', resolve));
  const origin = `http://127.0.0.1:${server.address().port}`;
  t.after(async () => {
    server.closeAllConnections();
    await new Promise((resolve) => server.close(resolve));
  });

  await mkdir(join(packageRoot, 'scripts'));
  await mkdir(join(packageRoot, 'bin'));
  await writeFile(join(packageRoot, 'package.json'), '{"type":"module","version":"0.0.0"}\n');
  for (const name of ['postinstall.js', 'native.js', 'link-native.js']) {
    await copyFile(join(scriptsDir, name), join(packageRoot, 'scripts', name));
  }
  await writeFile(
    join(packageRoot, 'bootstrap.mjs'),
    `import https from 'node:https';
import http from 'node:http';
import os from 'node:os';
import fs from 'node:fs';
import childProcess from 'node:child_process';
import { syncBuiltinESMExports } from 'node:module';

const realGet = https.get;
// Only the github.com origin is served locally; the path is kept.
https.get = (url, callback) =>
  url.startsWith('https://github.com/')
    ? http.get(url.replace('https://github.com', ${JSON.stringify(origin)}), callback)
    : realGet(url, callback);
os.platform = () => 'darwin';
os.arch = () => 'arm64';
if (${failChmod}) {
  fs.chmodSync = () => {
    throw new Error('permission denied');
  };
}
childProcess.execSync = () => {
  throw new Error('no subprocesses in tests');
};
syncBuiltinESMExports();
await import('./scripts/postinstall.js');
`,
  );

  const child = spawn(process.execPath, [join(packageRoot, 'bootstrap.mjs')], {
    cwd: packageRoot,
    env: { PATH: process.env.PATH },
    stdio: ['ignore', 'pipe', 'pipe'],
  });
  let stdout = '';
  child.stdout.on('data', (data) => (stdout += data));
  child.stderr.on('data', (data) => (stdout += data));
  t.after(() => child.kill());
  const status = await new Promise((resolve, reject) => {
    child.once('error', reject);
    child.once('close', resolve);
  });
  assert.equal(status, 0, stdout);
  const binDir = join(packageRoot, 'bin');
  return { stdout, files: await readdir(binDir), binary: join(binDir, 'agent-browser-darwin-arm64') };
}

async function assertInstalled(result) {
  assert.deepEqual(result.files, ['agent-browser-darwin-arm64']);
  assert.deepEqual(await readFile(result.binary), payload);
  assert.equal((await stat(result.binary)).mode & 0o111, 0o111);
}

const failedDownloadCases = [
  {
    name: '404 response',
    respond: (_req, res) => res.writeHead(404).end('missing'),
  },
  {
    name: 'empty 200 response',
    respond: (_req, res) => res.writeHead(200).end(),
  },
  {
    name: 'truncated response',
    respond: (_req, res) => {
      res.writeHead(200, { 'Content-Length': 1000 });
      res.write('partial');
      setImmediate(() => res.destroy());
    },
  },
  {
    name: 'non-https redirect',
    respond: (_req, res) => res.writeHead(302, { Location: 'http://127.0.0.1:1/final' }).end(),
  },
  {
    name: 'invalid redirect Location',
    respond: (_req, res) => res.writeHead(302, { Location: 'http://' }).end(),
  },
];

test('failed downloads report an error and leave no file in bin/', async (t) => {
  for (const { name, respond } of failedDownloadCases) {
    await t.test(name, { timeout: POSTINSTALL_TIMEOUT_MS }, async (st) => {
      const result = await runPostinstall(st, respond);
      assert.match(result.stdout, /Could not download native binary/);
      assert.deepEqual(result.files, []);
    });
  }
});

postinstallTest('a chmod failure is reported separately and keeps the downloaded binary', async (t) => {
  const result = await runPostinstall(t, (_req, res) => res.writeHead(200).end(payload), { failChmod: true });
  assert.match(result.stdout, /Could not make the downloaded native binary executable: permission denied/);
  assert.doesNotMatch(result.stdout, /Could not download native binary/);
  assert.deepEqual(result.files, ['agent-browser-darwin-arm64']);
  assert.deepEqual(await readFile(result.binary), payload);
});

postinstallTest('download follows 301, 302, 307, and 308 relative and absolute redirects', async (t) => {
  const hops = [
    { status: 301, location: '/step-302', expectedPath: null },
    { status: 302, location: 'https://github.com/step-307', expectedPath: '/step-302' },
    { status: 307, location: '/step-308', expectedPath: '/step-307' },
    { status: 308, location: 'https://github.com/final', expectedPath: '/step-308' },
  ];
  let hopIndex = 0;
  const result = await runPostinstall(t, (req, res) => {
    if (req.url === '/final') {
      return res.writeHead(200).end(payload);
    }
    const hop = hops[hopIndex++];
    assert.ok(hop, `unexpected request ${req.url}`);
    if (hop.expectedPath) {
      assert.equal(req.url, hop.expectedPath);
    }
    res.writeHead(hop.status, { Location: hop.location }).end();
  });
  assert.equal(hopIndex, hops.length);
  await assertInstalled(result);
});

postinstallTest('20 redirects are followed and a 21st fails', async (t) => {
  let hops = 0;
  const ok = await runPostinstall(t, (req, res) => {
    if (req.url === '/final') return res.writeHead(200).end(payload);
    if (++hops > 20) return res.writeHead(500).end();
    res.writeHead(302, { Location: hops === 20 ? '/final' : '/hop' }).end();
  });
  await assertInstalled(ok);

  const loop = await runPostinstall(t, (_req, res) => res.writeHead(302, { Location: '/loop' }).end());
  assert.match(loop.stdout, /more than 20 redirects/);
  assert.deepEqual(loop.files, []);
});
