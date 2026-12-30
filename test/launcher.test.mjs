import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import { chmod, copyFile, mkdir, mkdtemp, readFile, readlink, realpath, rm, symlink, writeFile } from 'node:fs/promises';
import { constants as osConstants, tmpdir } from 'node:os';
import { dirname, join } from 'node:path';
import { fileURLToPath } from 'node:url';
import test from 'node:test';
import { nativeTarget } from '../scripts/native.js';

const repositoryRoot = dirname(dirname(fileURLToPath(import.meta.url)));
const launcherPath = join(repositoryRoot, 'bin', 'agent-browser.js');
const sharedModules = ['native.js', 'link-native.js'];
const installationGuide = 'https://github.com/fitchmultz/agent-browser/blob/main/docs/content/docs/installation.mdx';

// Creates a package directory holding the launcher and the modules it imports.
async function createPackage(t, packageRoot) {
  if (!packageRoot) {
    packageRoot = await mkdtemp(join(tmpdir(), 'agent-browser-launcher-'));
    t.after(() => rm(packageRoot, { recursive: true, force: true }));
  }
  await mkdir(join(packageRoot, 'bin'), { recursive: true });
  await mkdir(join(packageRoot, 'scripts'), { recursive: true });
  await writeFile(join(packageRoot, 'package.json'), '{"type":"module"}\n');
  await copyFile(launcherPath, join(packageRoot, 'bin', 'agent-browser.js'));
  await chmod(join(packageRoot, 'bin', 'agent-browser.js'), 0o755);
  for (const name of sharedModules) {
    await copyFile(join(repositoryRoot, 'scripts', name), join(packageRoot, 'scripts', name));
  }
  return packageRoot;
}

async function writeFakeBinary(path, marker) {
  await mkdir(dirname(path), { recursive: true });
  await writeFile(
    path,
    `#!/bin/sh
printf '%s\\n' ${JSON.stringify(marker)} "$@"
`,
  );
  await chmod(path, 0o755);
}

// Installs a fake platform package, as npm does for optionalDependencies.
async function writePlatformPackage(packageRoot, packageName, file, marker) {
  const directory = join(packageRoot, 'node_modules', ...packageName.split('/'));
  await mkdir(directory, { recursive: true });
  await writeFile(join(directory, 'package.json'), JSON.stringify({ name: packageName }));
  await writeFakeBinary(join(directory, 'bin', file), marker);
  return join(directory, 'bin', file);
}

async function runLauncher(t, { platform, arch, binaries = [], platformPackage, args, postinstall = false }) {
  const packageRoot = await createPackage(t);
  if (postinstall) {
    await copyFile(join(repositoryRoot, 'scripts/postinstall.js'), join(packageRoot, 'scripts/postinstall.js'));
  }
  const bootstrapPath = join(packageRoot, 'bootstrap.mjs');

  await writeFile(
    bootstrapPath,
    `import { createRequire, syncBuiltinESMExports } from 'node:module';

const require = createRequire(import.meta.url);
const os = require('node:os');
os.platform = () => ${JSON.stringify(platform)};
os.arch = () => ${JSON.stringify(arch)};
${postinstall ? `require('node:child_process').execSync = () => {
  throw new Error('no system Chrome in tests');
};` : ''}
syncBuiltinESMExports();

await import('${postinstall ? './scripts/postinstall.js' : './bin/agent-browser.js'}');
`,
  );
  for (const { name, marker } of binaries) {
    const path = join(packageRoot, 'bin', name);
    if (marker) await writeFakeBinary(path, marker);
    else await writeFile(path, '');
  }
  if (platformPackage) {
    await writePlatformPackage(packageRoot, platformPackage.name, platformPackage.file, platformPackage.marker);
  }

  const result = spawnSync(process.execPath, [bootstrapPath, ...args], {
    cwd: packageRoot,
    encoding: 'utf8',
    env: postinstall ? { ...process.env, npm_config_user_agent: 'pnpm/11.0.0' } : process.env,
  });
  return { ...result, packageRoot };
}

test('Android runs the source-built binary instead of Linux musl', async (t) => {
  const result = await runLauncher(t, {
    platform: 'android', arch: 'arm64', args: ['--version'],
    binaries: [
      { name: 'agent-browser-android-arm64', marker: 'native' },
      { name: 'agent-browser-linux-musl-arm64', marker: 'musl' },
    ],
  });
  assert.equal(result.status, 0, result.stderr);
  assert.equal(result.stdout.trim(), 'native\n--version');
});

test('Android rejects empty binaries and postinstall shows Termux setup without downloading', async (t) => {
  const options = {
    platform: 'android', arch: 'arm64', args: [],
    binaries: [{ name: 'agent-browser-android-arm64' }],
  };
  const launch = await runLauncher(t, options);
  assert.equal(launch.status, 1);
  assert.match(launch.stderr, /empty .*\n.*\n.*Termux/);
  assert.ok(launch.stderr.includes(installationGuide));
  const install = await runLauncher(t, { ...options, postinstall: true });
  assert.equal(install.status, 0, install.stderr);
  assert.match(install.stdout, /No prebuilt Android binary/);
  assert.ok(install.stdout.includes(installationGuide));
  assert.match(install.stdout, /pkg install x11-repo && pkg install chromium which/);
  assert.doesNotMatch(install.stdout, /Downloading native binary|Native binary ready/);
  assert.equal(await readFile(join(install.packageRoot, 'bin', '.install-method'), 'utf8'), 'pnpm');
});

test('macOS ARM64 launcher keeps selecting the ARM64 executable', async (t) => {
  const args = ['--version'];
  const result = await runLauncher(t, {
    platform: 'darwin',
    arch: 'arm64',
    binaries: [
      { name: 'agent-browser-darwin-arm64', marker: 'arm64-binary-ran' },
    ],
    args,
  });

  assert.equal(result.status, 0, result.stderr);
  assert.deepEqual(result.stdout.trim().split('\n'), ['arm64-binary-ran', ...args]);
});

test('Linux launcher runs the binary from the platform package', async (t) => {
  const args = ['--version'];
  const result = await runLauncher(t, {
    platform: 'linux',
    arch: 'x64',
    platformPackage: { name: '@agent-browser/cli-linux-x64-gnu', file: 'agent-browser', marker: 'platform-package-ran' },
    args,
  });

  assert.equal(result.status, 0, result.stderr);
  assert.deepEqual(result.stdout.trim().split('\n'), ['platform-package-ran', ...args]);
});

test('materializing the binary brings the macOS PiP helper along', async (t) => {
  const packageRoot = await createPackage(t);
  const binary = await writePlatformPackage(packageRoot, '@agent-browser/cli-darwin-arm64', 'agent-browser', 'cli');
  await writeFakeBinary(join(dirname(binary), 'agent-browser-pip-darwin'), 'pip');
  const { materializeBinary } = await import(join(packageRoot, 'scripts', 'link-native.js'));

  const destination = materializeBinary(packageRoot, binary, { binaryName: 'agent-browser-darwin-arm64' });

  assert.equal(destination, join(packageRoot, 'bin', 'agent-browser-darwin-arm64'));
  assert.match(await readFile(join(packageRoot, 'bin', 'agent-browser-pip-darwin'), 'utf8'), /pip/);
});

test('launcher reports a missing platform package', async (t) => {
  const result = await runLauncher(t, { platform: 'darwin', arch: 'arm64', args: ['--version'] });

  assert.equal(result.status, 1);
  assert.match(result.stderr, /@agent-browser\/cli-darwin-arm64/);
});

test('launcher exits non-zero when the native binary is terminated by a signal', async (t) => {
  const packageRoot = await createPackage(t);
  const bootstrapPath = join(packageRoot, 'bootstrap.mjs');
  await writeFile(
    bootstrapPath,
    `import { createRequire, syncBuiltinESMExports } from 'node:module';

const require = createRequire(import.meta.url);
const os = require('node:os');
os.platform = () => 'linux';
os.arch = () => 'x64';
syncBuiltinESMExports();

await import('./bin/agent-browser.js');
`,
  );
  const binaryPath = join(packageRoot, 'bin', 'agent-browser-linux-x64');
  await writeFile(binaryPath, '#!/bin/sh\nkill -TERM $$\n');
  await chmod(binaryPath, 0o755);

  const result = spawnSync(process.execPath, [bootstrapPath], {
    cwd: packageRoot,
    encoding: 'utf8',
  });

  assert.equal(result.status, 128 + osConstants.signals.SIGTERM);
});

test('optional dependencies match the supported native packages', async () => {
  const { optionalDependencies } = JSON.parse(await readFile(join(repositoryRoot, 'package.json'), 'utf8'));
  const targets = [
    nativeTarget('darwin', 'arm64'),
    ...['x64', 'arm64'].flatMap((arch) => ['glibc', 'musl'].map((libc) => nativeTarget('linux', arch, libc))),
  ];
  assert.deepEqual(Object.keys(optionalDependencies).sort(), targets.map((t) => t.packageName).sort());
  assert.equal(nativeTarget('android', 'arm64').packageName, null);
});

// The remaining tests install a platform package for the real host.
const target = nativeTarget();

test('first run through a bin symlink relinks it to the native binary', { skip: !target?.packageName }, async (t) => {
  const prefix = await mkdtemp(join(tmpdir(), 'agent-browser-global-'));
  t.after(() => rm(prefix, { recursive: true, force: true }));
  const packageRoot = await createPackage(t, join(prefix, 'lib', 'node_modules', 'agent-browser'));
  await writePlatformPackage(packageRoot, target.packageName, target.file, 'native-ran');
  const entry = join(prefix, 'bin', 'agent-browser');
  await mkdir(dirname(entry), { recursive: true });
  await symlink('../lib/node_modules/agent-browser/bin/agent-browser.js', entry);

  const first = spawnSync(entry, ['--version'], { encoding: 'utf8' });
  assert.equal(first.status, 0, first.stderr);
  assert.deepEqual(first.stdout.trim().split('\n'), ['native-ran', '--version']);

  // The link now targets a copy inside this package's own bin directory, so
  // package managers still recognize and remove it on uninstall.
  const linkedBinary = join(await realpath(packageRoot), 'bin', target.binaryName);
  assert.equal(await readlink(entry), join('..', 'lib', 'node_modules', 'agent-browser', 'bin', target.binaryName));
  assert.equal(await realpath(entry), linkedBinary);

  const second = spawnSync(entry, ['snapshot'], { encoding: 'utf8' });
  assert.equal(second.status, 0, second.stderr);
  assert.deepEqual(second.stdout.trim().split('\n'), ['native-ran', 'snapshot']);
});

test('linkNative leaves bin entries that do not target the launcher', { skip: !target?.packageName }, async (t) => {
  const { linkNative } = await import('../scripts/link-native.js');
  const packageRoot = await realpath(await createPackage(t));
  const binary = await writePlatformPackage(packageRoot, target.packageName, target.file, 'native-ran');

  const otherPackage = await createPackage(t);
  const foreignLink = join(packageRoot, 'foreign-link');
  await symlink(join(otherPackage, 'bin', 'agent-browser.js'), foreignLink);
  const regularFile = join(packageRoot, 'regular-file');
  await copyFile(launcherPath, regularFile);

  const changed = linkNative({ packageRoot, binary, target, entries: [foreignLink, regularFile] });

  assert.equal(changed, false);
  assert.equal(await readlink(foreignLink), join(otherPackage, 'bin', 'agent-browser.js'));
  assert.equal(await readFile(regularFile, 'utf8'), await readFile(launcherPath, 'utf8'));
});

test('linkNative rewrites the pnpm shim that runs this launcher', { skip: !target?.packageName }, async (t) => {
  const { linkNative } = await import('../scripts/link-native.js');
  const pnpmHome = await mkdtemp(join(tmpdir(), 'agent-browser-pnpm-'));
  t.after(() => rm(pnpmHome, { recursive: true, force: true }));
  const packageRoot = await createPackage(t, join(pnpmHome, 'global', 'v11', 'abc123', 'node_modules', 'agent-browser'));
  const binary = await writePlatformPackage(packageRoot, target.packageName, target.file, 'native-ran');
  const launcher = join(packageRoot, 'bin', 'agent-browser.js');

  const shim = join(pnpmHome, 'bin', 'agent-browser');
  await mkdir(dirname(shim), { recursive: true });
  await writeFile(shim, `#!/bin/sh\nexec node "${launcher}" "$@"\n# cmd-shim-target=${launcher}\n`, { mode: 0o755 });

  assert.equal(linkNative({ packageRoot, binary, target, entries: [launcher] }), true);
  const content = await readFile(shim, 'utf8');
  assert.match(content, new RegExp(`^# cmd-shim-target=${launcher.replace(/[.*+?^${}()|[\]\\]/g, '\\$&')}$`, 'm'));
  assert.doesNotMatch(content, /exec node/);

  const result = spawnSync(shim, ['--version'], { encoding: 'utf8' });
  assert.equal(result.status, 0, result.stderr);
  assert.deepEqual(result.stdout.trim().split('\n'), ['native-ran', '--version']);
});

test('linkNative leaves a pnpm shim for another target untouched', { skip: !target?.packageName }, async (t) => {
  const { linkNative } = await import('../scripts/link-native.js');
  const pnpmHome = await mkdtemp(join(tmpdir(), 'agent-browser-pnpm-'));
  t.after(() => rm(pnpmHome, { recursive: true, force: true }));
  const packageRoot = await createPackage(t, join(pnpmHome, 'global', 'v11', 'abc123', 'node_modules', 'agent-browser'));
  const binary = await writePlatformPackage(packageRoot, target.packageName, target.file, 'native-ran');

  const shim = join(pnpmHome, 'bin', 'agent-browser');
  const original = '#!/bin/sh\nexec node "/elsewhere/agent-browser.js" "$@"\n# cmd-shim-target=/elsewhere/agent-browser.js\n';
  await mkdir(dirname(shim), { recursive: true });
  await writeFile(shim, original, { mode: 0o755 });

  linkNative({ packageRoot, binary, target, entries: [join(packageRoot, 'bin', 'agent-browser.js')] });
  assert.equal(await readFile(shim, 'utf8'), original);
});
