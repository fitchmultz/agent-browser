/**
 * Locates the native agent-browser binary for this host.
 *
 * Shared by bin/agent-browser.js and scripts/postinstall.js. Kept free of
 * subprocesses because the launcher imports it on every wrapped invocation.
 */

import { existsSync, statSync } from 'fs';
import { createRequire } from 'module';
import { dirname, join } from 'path';
import { platform, arch } from 'os';

// Uses the process report instead of spawning `ldd`, which costs a shell
// startup on every call.
export function hostLibc() {
  if (platform() !== 'linux') return null;
  process.report.excludeNetwork = true;
  const report = process.report.getReport();
  if (report.header.glibcVersionRuntime) return 'glibc';
  if (report.sharedObjects.some((path) => /(?:^|\/)ld-musl-|libc\.musl-/.test(path))) return 'musl';
  // A statically linked Node has no loaded libc in its process report.
  const loaderArch = arch() === 'arm64' ? 'aarch64' : 'x86_64';
  return existsSync(`/lib/ld-musl-${loaderArch}.so.1`) ? 'musl' : 'glibc';
}

/**
 * Describes where the binary for a host can live:
 * - packageName/file: the per-platform optional dependency and its executable
 * - binaryName: the file name used inside this package's bin/ directory
 *   (postinstall download, source builds and linked installs)
 */
export function nativeTarget(os = platform(), cpuArch = arch(), libc = os === 'linux' ? hostLibc() : null) {
  let archKey;
  switch (cpuArch) {
    case 'x64':
    case 'x86_64':
      archKey = 'x64';
      break;
    case 'arm64':
    case 'aarch64':
      archKey = 'arm64';
      break;
    default:
      return null;
  }

  switch (os) {
    case 'darwin':
      if (archKey !== 'arm64') return null;
      return {
        packageName: '@agent-browser/cli-darwin-arm64',
        file: 'agent-browser',
        binaryName: 'agent-browser-darwin-arm64',
      };
    case 'linux': {
      const musl = libc === 'musl';
      return {
        packageName: `@agent-browser/cli-linux-${archKey}-${musl ? 'musl' : 'gnu'}`,
        file: 'agent-browser',
        binaryName: `agent-browser-linux-${musl ? 'musl-' : ''}${archKey}`,
      };
    }
    case 'android':
      return { packageName: null, binaryName: `agent-browser-android-${archKey}` };
    default:
      return null;
  }
}

// A zero-byte file is a leftover of a failed download, never a runnable binary.
function isUsableFile(path) {
  try {
    return statSync(path).size > 0;
  } catch {
    return false;
  }
}

// Returns the platform package binary path whether or not it exists, or null.
function platformPackageBinaryPath(packageRoot, target) {
  if (!target.packageName) return null;
  try {
    const require = createRequire(join(packageRoot, 'package.json'));
    const manifest = require.resolve(`${target.packageName}/package.json`);
    return join(dirname(manifest), 'bin', target.file);
  } catch {
    return null;
  }
}

// Returns existing zero-byte candidates, so callers can name them.
export function emptyNativeBinaries(packageRoot, target) {
  const paths = [join(packageRoot, 'bin', target.binaryName)];
  const packaged = platformPackageBinaryPath(packageRoot, target);
  if (packaged) paths.push(packaged);
  return paths.filter((path) => existsSync(path) && !isUsableFile(path));
}

// Returns the binary inside the installed platform package, or null.
export function platformPackageBinary(packageRoot, target) {
  const binary = platformPackageBinaryPath(packageRoot, target);
  return binary && isUsableFile(binary) ? binary : null;
}

// Returns the binary to run: a file already in bin/, else the platform package.
export function findNativeBinary(packageRoot, target) {
  const binary = join(packageRoot, 'bin', target.binaryName);
  return isUsableFile(binary) ? binary : platformPackageBinary(packageRoot, target);
}
