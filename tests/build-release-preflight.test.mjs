// tests/build-release-preflight.test.mjs — 构建脚本缺少 npm/cargo、打包脚本/契约文件时的提示与退出行为（node:test，零依赖）。
import test from 'node:test';
import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import {
  requiredTools,
  findMissingTools,
  formatMissingEnvironment,
  requiredRepoFiles,
  findMissingRepoFiles,
  formatMissingRepoFiles,
} from '../scripts/build-release.mjs';

const ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');
const SCRIPT = path.join(ROOT, 'scripts', 'build-release.mjs');

/** 构造缺少工具链的受限环境：PATH 为空、HOME/APPDATA 指向空临时目录。 */
function restrictedEnv(tmpHome) {
  const env = { ...process.env };
  for (const key of Object.keys(env)) {
    if (['path', 'home', 'userprofile', 'appdata'].includes(key.toLowerCase())) delete env[key];
  }
  env.PATH = '';
  env.HOME = tmpHome;
  env.USERPROFILE = tmpHome;
  env.APPDATA = tmpHome;
  return env;
}

test('requiredTools: 完整构建需要 npm 与 cargo，并包含平台打包工具', () => {
  const darwin = requiredTools('darwin', false);
  const dLabels = darwin.map((t) => t.label);
  assert.ok(dLabels.includes('npm'));
  assert.ok(dLabels.includes('cargo'));
  for (const tool of ['sips', 'iconutil', 'plutil', 'ditto']) assert.ok(dLabels.includes(tool), tool);
  const win = requiredTools('win32', false).map((t) => t.label);
  assert.ok(win.includes('npm') && win.includes('cargo') && win.includes('PowerShell'));
  assert.equal(requiredTools('win32', false).find((t) => t.label === 'npm').command, 'npm.cmd');
});

test('requiredTools: --skip-build 不要求 npm/cargo，仅需平台打包工具', () => {
  for (const platform of ['darwin', 'win32']) {
    const labels = requiredTools(platform, true).map((t) => t.label);
    assert.ok(!labels.includes('npm'), platform);
    assert.ok(!labels.includes('cargo'), platform);
    assert.ok(labels.length > 0, platform);
  }
});

test('findMissingTools: 缺少 npm 和 cargo 时逐项返回（顺序稳定）', () => {
  const missing = findMissingTools('darwin', false, (cmd) => !['npm', 'cargo'].includes(cmd));
  assert.deepEqual(missing.map((t) => t.label), ['npm', 'cargo']);
  const none = findMissingTools('darwin', false, () => true);
  assert.deepEqual(none, []);
});

test('formatMissingEnvironment: 中文提示包含安装方向、PATH 提示，且不含异常堆栈/ENOENT', () => {
  const missing = findMissingTools('darwin', false, (cmd) => !['npm', 'cargo'].includes(cmd));
  const message = formatMissingEnvironment(missing, 'darwin');
  assert.ok(message.includes('[缺少构建环境]'));
  assert.ok(message.includes('npm') && message.includes('Node.js 20+'));
  assert.ok(message.includes('cargo') && message.includes('rustup.rs'));
  assert.ok(message.includes('export PATH='));
  assert.ok(message.includes('未执行任何'));
  assert.ok(!message.includes('spawnSync'));
  assert.ok(!message.includes('ENOENT'));
  assert.ok(!/\n\s+at /.test(message));
  // Windows 提示不应出现 macOS 专属命令
  const winMessage = formatMissingEnvironment(findMissingTools('win32', false, () => false), 'win32');
  assert.ok(winMessage.includes('PowerShell'));
  assert.ok(!winMessage.includes('export PATH'));
});

test('--help 在受限环境仍可直接使用并退出 0', () => {
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'dsh-build-env-help-'));
  try {
    const r = spawnSync(process.execPath, [SCRIPT, '--help'], { cwd: ROOT, env: restrictedEnv(tmp), encoding: 'utf8' });
    assert.equal(r.status, 0, r.stderr);
    assert.match(r.stdout, /用法：node scripts\/build-release\.mjs/);
  } finally {
    fs.rmSync(tmp, { recursive: true, force: true });
  }
});

test('requiredRepoFiles: 覆盖 package-contract、平台打包脚本、README 与图标源', () => {
  const darwinSkip = requiredRepoFiles('darwin', true);
  for (const rel of ['Cargo.toml', 'README.md', 'scripts/release/package-contract.mjs', 'scripts/package-macos.sh', 'design/brand-icon.png', 'web/dist/index.html']) {
    assert.ok(darwinSkip.includes(rel), rel);
  }
  const darwinFull = requiredRepoFiles('darwin', false);
  assert.ok(!darwinFull.includes('web/dist/index.html'), '完整构建会重新生成 web/dist');
  assert.ok(darwinFull.includes('scripts/package-macos.sh'));
  const win = requiredRepoFiles('win32', true);
  assert.ok(win.includes('scripts/release/package-contract.mjs'));
  assert.ok(win.includes('scripts/package-release.ps1'));
  assert.ok(win.includes('README.md'));
  assert.ok(!win.includes('scripts/package-macos.sh'));
});

test('findMissingRepoFiles: 按存在性注入返回缺失的契约/打包脚本（顺序稳定）', () => {
  const darwinMissing = findMissingRepoFiles('darwin', '/fixture-root', true, (p) => /Cargo\.toml$/.test(p));
  assert.deepEqual(darwinMissing, [
    'README.md',
    'scripts/release/package-contract.mjs',
    'scripts/package-macos.sh',
    'design/brand-icon.png',
    'web/dist/index.html',
  ]);
  const winMissing = findMissingRepoFiles('win32', '/fixture-root', false, () => false);
  assert.deepEqual(winMissing, ['Cargo.toml', 'README.md', 'scripts/release/package-contract.mjs', 'scripts/package-release.ps1']);
  assert.deepEqual(findMissingRepoFiles('darwin', '/fixture-root', true, () => true), []);
});

test('formatMissingRepoFiles: 中文提示列出缺失文件与 web/dist 构建指引，不含异常堆栈', () => {
  const missing = ['scripts/release/package-contract.mjs', 'scripts/package-macos.sh', 'web/dist/index.html'];
  const message = formatMissingRepoFiles(missing, true);
  assert.ok(message.includes('[缺少打包脚本或文件]'));
  for (const rel of missing) assert.ok(message.includes(rel), rel);
  assert.ok(message.includes('npm ci && npm run build'));
  assert.ok(message.includes('本次未执行任何'));
  assert.ok(!message.includes('构建开始'));
  assert.ok(!message.includes('spawnSync'));
  assert.ok(!message.includes('ENOENT'));
  assert.ok(!/\n\s+at /.test(message));
  // 仅缺打包脚本时不必打印 web/dist 指引
  const scriptOnly = formatMissingRepoFiles(['scripts/release/package-contract.mjs'], false);
  assert.ok(scriptOnly.includes('[缺少打包脚本或文件]'));
  assert.ok(!scriptOnly.includes('npm ci && npm run build'));
});

test('--skip-build 缺少打包工具时打印中文提示并以 1 退出，不进入打包、不抛堆栈', () => {
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'dsh-build-env-skip-'));
  try {
    const r = spawnSync(process.execPath, [SCRIPT, '--skip-build'], {
      cwd: ROOT,
      env: restrictedEnv(tmp),
      encoding: 'utf8',
      timeout: 20000,
    });
    assert.equal(r.status, 1, '应在预检处以退出码 1 结束（不是未捕获异常）');
    const output = (r.stdout || '') + (r.stderr || '');
    assert.ok(output.includes('[缺少构建环境]'), output);
    const expectedTool = process.platform === 'darwin' ? 'sips' : 'PowerShell';
    assert.ok(output.includes(expectedTool), output);
    assert.ok(output.includes('未执行任何'), output);
    assert.ok(!output.includes('构建开始'), '环境不完整不应开始构建/打包');
    assert.ok(!output.includes('构建失败：'), '预检提示不应走异常捕获分支');
    assert.ok(!/\n\s+at /.test(output), '不应输出异常堆栈');
  } finally {
    fs.rmSync(tmp, { recursive: true, force: true });
  }
});
