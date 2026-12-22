import {
  copyFileSync,
  existsSync,
  lstatSync,
  mkdirSync,
  statSync,
  symlinkSync,
} from 'node:fs';
import { spawnSync } from 'node:child_process';
import { dirname, join, resolve } from 'node:path';

// Optional local-only directories linked from the primary checkout.
// `.claude` is intentionally excluded because it may hold `.claude/worktrees/`.
const SHARED_LOCAL_DIRS = ['.hindsight', '.codegraph'];

// Gitignored instruction and hook files that live only in the primary checkout.
// Copied rather than symlinked so Windows needs no Developer Mode or elevation
// and edits inside a worktree never mutate the canonical checkout.
const COPIED_LOCAL_FILES = [
  'AGENTS.md',
  'CLAUDE.md',
  join('.claude', 'settings.json'),
];

const BEADS_PULL_TIMEOUT_MS = 15_000;

function isSamePath(left, right) {
  if (process.platform === 'win32') {
    return left.toLowerCase() === right.toLowerCase();
  }
  return left === right;
}

function pathExists(targetPath) {
  try {
    lstatSync(targetPath);
    return true;
  } catch {
    return false;
  }
}

function isDirectory(dirPath) {
  try {
    return statSync(dirPath).isDirectory();
  } catch {
    return false;
  }
}

function linkOptionalDir(rootPath, worktreePath, dirName) {
  const sourcePath = join(rootPath, dirName);
  const targetPath = join(worktreePath, dirName);

  if (pathExists(targetPath) || !isDirectory(sourcePath)) return;

  // Directory junctions need no elevation on Windows and stay ignored by Git.
  const linkType = process.platform === 'win32' ? 'junction' : 'dir';
  try {
    symlinkSync(sourcePath, targetPath, linkType);
  } catch (error) {
    if (error && typeof error === 'object' && error.code === 'EEXIST') return;
    throw error;
  }
}

function copyOptionalFile(rootPath, worktreePath, relFile) {
  const sourcePath = join(rootPath, relFile);
  const targetPath = join(worktreePath, relFile);

  if (pathExists(targetPath) || !existsSync(sourcePath)) return;

  mkdirSync(dirname(targetPath), { recursive: true });
  copyFileSync(sourcePath, targetPath);
}

function installFrontendDependencies(worktreePath) {
  if (existsSync(join(worktreePath, 'node_modules'))) return;

  // Node 22 on Windows rejects spawning `.cmd` shims directly without `shell: true`.
  const result = spawnSync(
    'npm',
    ['ci', '--prefer-offline', '--no-audit', '--no-fund'],
    {
      cwd: worktreePath,
      stdio: 'inherit',
      shell: process.platform === 'win32',
    },
  );

  if (result.error) {
    console.error(result.error.message);
    process.exit(1);
  }

  if (result.status !== 0) {
    process.exit(result.status ?? 1);
  }
}

function pullBeadsBestEffort(worktreePath) {
  // Best-effort refresh from the shared Dolt remote; missing `bd`, a stopped
  // server, or offline runs must never block worktree creation.
  try {
    spawnSync('bd', ['dolt', 'pull'], {
      cwd: worktreePath,
      timeout: BEADS_PULL_TIMEOUT_MS,
      stdio: 'ignore',
      windowsHide: true,
    });
  } catch {
    // Intentionally ignored so worktree setup remains non-fatal.
  }
}

const rawRootPath = process.env.ORCA_ROOT_PATH?.trim();
if (!rawRootPath) process.exit(0);

const rootPath = resolve(rawRootPath);
const worktreePath = resolve(process.env.ORCA_WORKTREE_PATH?.trim() || process.cwd());
if (isSamePath(rootPath, worktreePath)) process.exit(0);

for (const dirName of SHARED_LOCAL_DIRS) {
  linkOptionalDir(rootPath, worktreePath, dirName);
}

for (const relFile of COPIED_LOCAL_FILES) {
  copyOptionalFile(rootPath, worktreePath, relFile);
}

installFrontendDependencies(worktreePath);
pullBeadsBestEffort(worktreePath);
