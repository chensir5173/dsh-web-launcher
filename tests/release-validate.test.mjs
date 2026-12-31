// tests/release-validate.test.mjs — 发布前置校验器（scripts/release/validate.mjs）的夹具测试（node:test，零第三方依赖）。
import test from 'node:test';
import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import {
  STRICT_STABLE_TAG_RE,
  ReleaseValidationError,
  parseStableTag,
  isRealCalendarDate,
  parseCargoPackageVersion,
  extractChangelogSection,
  extractReleaseNotes,
  validateRelease,
  validateSourceVersions,
  createGitReader,
  runCli,
} from '../scripts/release/validate.mjs';

const ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');
const VALIDATE_SCRIPT = path.join(ROOT, 'scripts', 'release', 'validate.mjs');
const VERSION = '0.4.0';
const TAG = `v${VERSION}`;
const DATE = '2026-12-23';
const BODY = '### 新增\n\n- 功能 A。';

const BASE_FILES = {
  'Cargo.toml': [
    '[package]',
    'name = "dsh-web-launcher"',
    `version = "${VERSION}"`,
    'edition = "2024"',
    '',
    '[dependencies]',
    'serde = { version = "1" }',
    '',
  ].join('\n'),
  'Cargo.lock': [
    'version = 4',
    '',
    '[[package]]',
    'name = "dsh-web-launcher"',
    `version = "${VERSION}"`,
    '',
    '[[package]]',
    'name = "serde"',
    'version = "1.0.0"',
    '',
  ].join('\n'),
  'web/package.json': JSON.stringify({ name: 'web', version: VERSION }, null, 2) + '\n',
  'web/package-lock.json': JSON.stringify({ name: 'web', version: VERSION, packages: { '': { name: 'web', version: VERSION } } }, null, 2) + '\n',
  'CHANGELOG.md': [
    '# 更新日志',
    '',
    '## [v0.3.0] - 2026-01-01',
    '',
    '旧版本正文。',
    '',
    `## [${TAG}] - ${DATE}`,
    '',
    BODY,
    '',
    '## [v0.5.0] - 2027-01-01',
    '',
    '下一版本正文，不应混入当前小节。',
    '',
  ].join('\n'),
};

function gitEnv(extra = {}) {
  return {
    ...process.env,
    GIT_CONFIG_NOSYSTEM: '1',
    GIT_AUTHOR_NAME: 'release-test',
    GIT_AUTHOR_EMAIL: 'release-test@example.invalid',
    GIT_COMMITTER_NAME: 'release-test',
    GIT_COMMITTER_EMAIL: 'release-test@example.invalid',
    ...extra,
  };
}

function git(cwd, args, extra = {}) {
  const result = spawnSync('git', ['-c', 'commit.gpgsign=false', '-c', 'tag.gpgsign=false', ...args], {
    cwd,
    env: gitEnv(extra),
    encoding: 'utf8',
  });
  if (result.error) throw result.error;
  if (result.status !== 0) {
    throw new Error(`git ${args.join(' ')} 失败（退出码 ${result.status}）：${result.stderr || result.stdout}`);
  }
  return result.stdout.trim();
}

/** 创建临时仓库：写入文件 → git init → 提交 → 按需打 annotated tag。返回 { dir, commit, cleanup }。 */
function makeFixture({ files = BASE_FILES, version = VERSION, tag = `v${version}`, annotated = true, createTag = true } = {}) {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'dsh-release-validate-'));
  for (const [rel, content] of Object.entries(files)) {
    if (content === null) continue;
    const target = path.join(dir, rel);
    fs.mkdirSync(path.dirname(target), { recursive: true });
    fs.writeFileSync(target, content, 'utf8');
  }
  git(dir, ['init', '-q']);
  git(dir, ['add', '-A']);
  git(dir, ['commit', '-q', '-m', 'release fixture']);
  const commit = git(dir, ['rev-parse', 'HEAD']);
  if (createTag) {
    if (annotated) git(dir, ['tag', '-a', tag, '-m', `release ${tag}`, commit]);
    else git(dir, ['tag', tag, commit]);
  }
  return { dir, commit, cleanup: () => fs.rmSync(dir, { recursive: true, force: true }) };
}

function withFiles(overrides) {
  return { ...BASE_FILES, ...overrides };
}

function runValidate(args, env = {}) {
  // tag 触发的 GitHub Actions 作业自带 GITHUB_REF_NAME（以及可能存在的 RELEASE_*），
  // 若继承进子进程会覆盖夹具仓库的 tag / 目录，使“未显式给 tag”等用例与 CI 环境耦合。
  const baseEnv = { ...process.env };
  delete baseEnv.RELEASE_TAG;
  delete baseEnv.GITHUB_REF_NAME;
  delete baseEnv.RELEASE_REPO;
  delete baseEnv.RELEASE_ROOT;
  const cleanEnv = { ...baseEnv, ...env };
  return spawnSync(process.execPath, [VALIDATE_SCRIPT, ...args], {
    cwd: ROOT,
    env: cleanEnv,
    encoding: 'utf8',
    timeout: 20000,
  });
}

function expectFailure(result, code, pattern) {
  assert.equal(result.status, 1, `应退出 1：stdout=${result.stdout} stderr=${result.stderr}`);
  const output = (result.stdout || '') + (result.stderr || '');
  assert.ok(output.includes(code), `输出应包含原因代码 ${code}：${output}`);
  if (pattern) assert.match(output, pattern);
  assert.ok(!/\n\s+at /.test(output), `不应输出异常堆栈：${output}`);
}

test('parseStableTag: 只接受严格稳定 vX.Y.Z，拒绝预发布、构建元数据、前导零与短/长格式', () => {
  assert.equal(parseStableTag('v0.4.0'), '0.4.0');
  assert.equal(parseStableTag('v10.20.30'), '10.20.30');
  for (const tag of [
    'v0.4.0-rc.1',
    'v0.4.0-beta',
    'v0.4.0+build',
    'v0.4.0-1',
    '0.4.0',
    'v0.4',
    'v0.4.0.1',
    'v01.4.0',
    'v0.04.0',
    'v0.4.00',
    'refs/tags/v0.4.0',
    'V0.4.0',
    'v0.4.0 ',
    '',
    null,
  ]) {
    assert.throws(() => parseStableTag(tag), (err) => err instanceof ReleaseValidationError && err.code === 'TAG_INVALID', String(tag));
  }
  assert.ok(STRICT_STABLE_TAG_RE.test('v0.1.7'));
})

test('isRealCalendarDate: 拒绝非法日期格式与不存在的日期', () => {
  assert.equal(isRealCalendarDate('2026-12-23'), true);
  assert.equal(isRealCalendarDate('2024-02-29'), true);
  for (const bad of ['2026-02-29', '2026-13-01', '2026-00-10', '2026-1-1', '2026/12/23', '20261223', '2026-12-3', '2026-12-32', '']) {
    assert.equal(isRealCalendarDate(bad), false, bad);
  }
})

test('parseCargoPackageVersion: 只读 [package] 版本，忽略依赖表里的 version 字段', () => {
  const parsed = parseCargoPackageVersion(BASE_FILES['Cargo.toml']);
  assert.deepEqual(parsed, { name: 'dsh-web-launcher', version: VERSION });
  assert.throws(() => parseCargoPackageVersion('[package]\nname = "dsh-web-launcher"'), (e) => e.code === 'CARGO_TOML_INVALID');
  assert.throws(() => parseCargoPackageVersion('[package]\nname = "other"\nversion = "0.4.0"'), (e) => e.code === 'CARGO_TOML_INVALID');
})

test('extractChangelogSection: 原样提取唯一小节正文（去掉首尾空白），不含下一版本', () => {
  const section = extractChangelogSection(BASE_FILES['CHANGELOG.md'], VERSION);
  assert.equal(section.date, DATE);
  assert.equal(section.body, BODY);
  assert.ok(!section.body.includes('下一版本正文'));
  assert.ok(section.rawBody.includes(BODY));
  assert.equal(extractReleaseNotes(BASE_FILES['CHANGELOG.md'], VERSION), BODY);
})

test('extractChangelogSection: 缺小节、重复、空白正文、标题/日期格式错误都失败', () => {
  const cases = [
    [`## [v0.3.0] - 2026-01-01\n\n旧版本。\n`, 'CHANGELOG_SECTION_MISSING'],
    [`## [v0.4.0] - 2026-12-23\n\n正文 A\n\n## [v0.4.0] - 2026-12-24\n\n正文 B\n`, 'CHANGELOG_SECTION_DUPLICATE'],
    [`## [v0.4.0] - 2026-12-23\n\n   \t\n\n## [v0.5.0] - 2027-01-01\n\n下一版本\n`, 'CHANGELOG_BODY_EMPTY'],
    [`## [v0.4.0] - 2026-12-23\n\n## [v0.5.0] - 2027-01-01\n\n下一版本\n`, 'CHANGELOG_BODY_EMPTY'],
    [`## [v0.4.0] - 2026/12/23\n\n正文\n`, 'CHANGELOG_DATE_INVALID'],
    [`## [v0.4.0] - 2026-02-30\n\n正文\n`, 'CHANGELOG_DATE_INVALID'],
    [`## [v0.4.0] - 2026-1-1\n\n正文\n`, 'CHANGELOG_DATE_INVALID'],
    [`## [v0.4.0]-2026-12-23\n\n正文\n`, 'CHANGELOG_HEADING_INVALID'],
    [`## [v0.4.0] 2026-12-23\n\n正文\n`, 'CHANGELOG_HEADING_INVALID'],
  ];
  for (const [changelog, code] of cases) {
    assert.throws(() => extractChangelogSection(changelog, VERSION), (err) => err instanceof ReleaseValidationError && err.code === code, changelog);
  }
})

test('CLI: 正常夹具（annotated tag）通过并输出版本/提交/日期/正文长度，--notes-out 原样写出正文', () => {
  const fx = makeFixture();
  try {
    const notesOut = path.join(fx.dir, 'notes.out');
    const result = runValidate(['--tag', TAG, '--repo', fx.dir, '--notes-out', notesOut]);
    assert.equal(result.status, 0, result.stderr);
    assert.match(result.stdout, /OK: 发布前置校验通过/);
    assert.match(result.stdout, new RegExp(`TAG: ${TAG}`));
    assert.match(result.stdout, /VERSION: 0\.4\.0/);
    assert.match(result.stdout, new RegExp(`COMMIT: ${fx.commit}`));
    assert.match(result.stdout, new RegExp(`DATE: ${DATE}`));
    assert.match(result.stdout, /SOURCE_VERSIONS: .*Cargo\.lock/);
    assert.equal(fs.readFileSync(notesOut, 'utf8'), BODY);
  } finally {
    fx.cleanup();
  }
})

test('CLI: --expected-body-file 与提交正文逐字相等时通过、不同字符/空白时失败', () => {
  const fx = makeFixture();
  try {
    const same = path.join(fx.dir, 'same.txt');
    const diff = path.join(fx.dir, 'diff.txt');
    fs.writeFileSync(same, BODY, 'utf8');
    fs.writeFileSync(diff, BODY + ' ', 'utf8');
    const ok = runValidate(['--tag', TAG, '--repo', fx.dir, '--expected-body-file', same]);
    assert.equal(ok.status, 0, ok.stderr);
    const bad = runValidate(['--tag', TAG, '--repo', fx.dir, '--expected-body-file', diff]);
    expectFailure(bad, 'CHANGELOG_BODY_MISMATCH', /不逐字相等/);
  } finally {
    fx.cleanup();
  }
})

test('CLI: 未显式给 tag 时使用 HEAD 上唯一 tag；无 tag 或多 tag 明确失败', () => {
  const fx = makeFixture();
  try {
    const ok = runValidate(['--repo', fx.dir]);
    assert.equal(ok.status, 0, ok.stderr);
    assert.match(ok.stdout, new RegExp(`TAG: ${TAG}`));
    // 环境变量 GITHUB_REF_NAME 也能提供 tag
    const viaEnv = runValidate(['--repo', fx.dir], { GITHUB_REF_NAME: TAG });
    assert.equal(viaEnv.status, 0, viaEnv.stderr);
    // 多 tag 指向同一个 HEAD 时不猜测
    git(fx.dir, ['tag', 'v0.4.1', fx.commit]);
    const ambiguous = runValidate(['--repo', fx.dir]);
    expectFailure(ambiguous, 'HEAD_TAG_AMBIGUOUS', /多个 tag/);
  } finally {
    fx.cleanup();
  }
  const noTag = makeFixture({ createTag: false });
  try {
    const r = runValidate(['--repo', noTag.dir]);
    expectFailure(r, 'HEAD_TAG_MISSING', /未打 tag/);
  } finally {
    noTag.cleanup();
  }
})

test('CLI: 拒绝非严格稳定 tag（预发布/构建元数据/前导零等）', () => {
  const fx = makeFixture();
  try {
    for (const badTag of ['v0.4.0-rc.1', 'v0.4.0-beta', 'v0.4.0+build', 'v0.4', '0.4.0', 'v04.0.0']) {
      const r = runValidate(['--tag', badTag, '--repo', fx.dir]);
      expectFailure(r, 'TAG_INVALID', badTag.includes('-') ? /预发布|严格稳定/ : badTag.includes('+') ? /构建元数据|严格稳定/ : /严格稳定/);
    }
  } finally {
    fx.cleanup();
  }
})

test('CLI: 不存在 tag、非提交对象（树/blob）与不可解析提交都拒绝', () => {
  const fx = makeFixture();
  try {
    const missing = runValidate(['--tag', 'v9.9.9', '--repo', fx.dir]);
    expectFailure(missing, 'TAG_NOT_FOUND', /标签不存在|不是 tag 引用/);
    const tree = git(fx.dir, ['rev-parse', 'HEAD^{tree}']);
    git(fx.dir, ['update-ref', 'refs/tags/v0.4.1', tree]);
    const treeTag = runValidate(['--tag', 'v0.4.1', '--repo', fx.dir]);
    expectFailure(treeTag, 'TAG_UNRESOLVABLE_COMMIT', /非提交对象|无法解析为提交/);
    // annotated tag 指向树对象（非提交）同样不可解析为提交
    git(fx.dir, ['tag', '-a', 'v0.4.2', '-m', 'tree tag', tree]);
    const annotatedTree = runValidate(['--tag', 'v0.4.2', '--repo', fx.dir]);
    expectFailure(annotatedTree, 'TAG_UNRESOLVABLE_COMMIT', /无法解析为提交/);
  } finally {
    fx.cleanup();
  }
})

test('CLI: 拒绝 tag 与 Cargo.toml / 源码跟随版本不一致', () => {
  const cargoMismatch = makeFixture({ files: withFiles({ 'Cargo.toml': '[package]\nname = "dsh-web-launcher"\nversion = "0.4.1"\nedition = "2024"\n' }) });
  try {
    expectFailure(runValidate(['--tag', TAG, '--repo', cargoMismatch.dir]), 'CARGO_VERSION_MISMATCH', /Cargo\.toml 的 package\.version 为 0\.4\.1/);
  } finally {
    cargoMismatch.cleanup();
  }
  const lockMismatch = makeFixture({ files: withFiles({ 'Cargo.lock': 'version = 4\n\n[[package]]\nname = "dsh-web-launcher"\nversion = "0.4.9"\n' }) });
  try {
    expectFailure(runValidate(['--tag', TAG, '--repo', lockMismatch.dir]), 'SOURCE_VERSION_MISMATCH', /Cargo\.lock/);
  } finally {
    lockMismatch.cleanup();
  }
  const webMismatch = makeFixture({ files: withFiles({ 'web/package-lock.json': JSON.stringify({ name: 'web', version: VERSION, packages: { '': { version: '0.4.5' } } }) }) });
  try {
    expectFailure(runValidate(['--tag', TAG, '--repo', webMismatch.dir]), 'SOURCE_VERSION_MISMATCH', /packages/);
  } finally {
    webMismatch.cleanup();
  }
  const missingLock = makeFixture({ files: withFiles({ 'Cargo.lock': null }) });
  try {
    expectFailure(runValidate(['--tag', TAG, '--repo', missingLock.dir]), 'SOURCE_VERSION_MISSING', /Cargo\.lock/);
  } finally {
    missingLock.cleanup();
  }
})

test('CLI: 拒绝缺失 CHANGELOG、缺小节、重复小节、空白小节、非法日期与错误标题', () => {
  const cases = [
    [withFiles({ 'CHANGELOG.md': null }), 'CHANGELOG_MISSING'],
    [withFiles({ 'CHANGELOG.md': '# 更新日志\n\n## [v0.3.0] - 2026-01-01\n\n旧版本。\n' }), 'CHANGELOG_SECTION_MISSING'],
    [withFiles({ 'CHANGELOG.md': `## [${TAG}] - ${DATE}\n\n第一次。\n\n## [${TAG}] - 2026-12-24\n\n第二次。\n` }), 'CHANGELOG_SECTION_DUPLICATE'],
    [withFiles({ 'CHANGELOG.md': `## [${TAG}] - ${DATE}\n\n   \n\n## [v0.5.0] - 2027-01-01\n\n下一版本\n` }), 'CHANGELOG_BODY_EMPTY'],
    [withFiles({ 'CHANGELOG.md': `## [${TAG}] - 2026-02-30\n\n正文。\n` }), 'CHANGELOG_DATE_INVALID'],
    [withFiles({ 'CHANGELOG.md': `## [${TAG}] - 2026/12/23\n\n正文。\n` }), 'CHANGELOG_DATE_INVALID'],
    [withFiles({ 'CHANGELOG.md': `## [${TAG}]-${DATE}\n\n正文。\n` }), 'CHANGELOG_HEADING_INVALID'],
  ];
  for (const [files, code] of cases) {
    const fx = makeFixture({ files });
    try {
      expectFailure(runValidate(['--tag', TAG, '--repo', fx.dir]), code);
    } finally {
      fx.cleanup();
    }
  }
})

test('CLI: 用法错误退出 2，--help 退出 0', () => {
  const help = runValidate(['--help']);
  assert.equal(help.status, 0, help.stderr);
  assert.match(help.stdout, /用法：node scripts\/release\/validate\.mjs/);
  assert.match(help.stdout, /--tag/);
  const unknown = runValidate(['--nope']);
  assert.equal(unknown.status, 2, unknown.stderr);
  assert.match(unknown.stderr, /用法错误/);
})

test('可调用函数：validateRelease 支持注入 git 读取器，不启动 git 进程', () => {
  const files = new Map(Object.entries(BASE_FILES));
  const fakeGit = {
    resolveTag(tag) {
      if (tag === TAG) return { exists: true, commit: 'abc123', objectType: 'tag' };
      return { exists: false, commit: null, objectType: null };
    },
    readFile(commit, filePath) {
      assert.equal(commit, 'abc123');
      return files.has(filePath) ? { exists: true, content: files.get(filePath) } : { exists: false, content: null };
    },
    headTags() {
      return [TAG];
    },
  };
  const result = validateRelease({ git: fakeGit, expectedBody: BODY });
  assert.equal(result.tag, TAG);
  assert.equal(result.version, VERSION);
  assert.equal(result.commit, 'abc123');
  assert.equal(result.date, DATE);
  assert.equal(result.body, BODY);
  assert.equal(result.sourceVersions.length, 4);
  const sources = validateSourceVersions({ git: fakeGit, commit: 'abc123', version: VERSION });
  assert.equal(sources.length, 4);
  // 缺文件时抛带 code 的错误
  files.delete('CHANGELOG.md');
  assert.throws(() => validateRelease({ git: fakeGit }), (e) => e instanceof ReleaseValidationError && e.code === 'CHANGELOG_MISSING');
})

test('可调用函数：runCli 返回退出码并写入自定义输出流', () => {
  const fx = makeFixture();
  try {
    const out = [];
    const err = [];
    const code = runCli(['--tag', TAG, '--repo', fx.dir], {
      env: {},
      stdout: (line) => out.push(line),
      stderr: (line) => err.push(line),
    });
    assert.equal(code, 0);
    assert.ok(out.some((line) => line.startsWith('OK:')));
    assert.equal(err.length, 0);
    const badOut = [];
    const badErr = [];
    const badCode = runCli(['--tag', 'v0.4.0-rc.1', '--repo', fx.dir], {
      env: {},
      stdout: (line) => badOut.push(line),
      stderr: (line) => badErr.push(line),
    });
    assert.equal(badCode, 1);
    assert.ok(badErr.some((line) => line.includes('TAG_INVALID')));
  } finally {
    fx.cleanup();
  }
})

test('可调用函数：createGitReader 在临时仓库中解析 tag 并读取提交文件', () => {
  const fx = makeFixture();
  try {
    const reader = createGitReader({ repo: fx.dir });
    const info = reader.resolveTag(TAG);
    assert.equal(info.exists, true);
    assert.equal(info.commit, fx.commit);
    assert.equal(info.objectType, 'tag');
    const cargo = reader.readFile(fx.commit, 'Cargo.toml');
    assert.equal(cargo.exists, true);
    assert.match(cargo.content, /version = "0\.4\.0"/);
    const missing = reader.readFile(fx.commit, 'does-not-exist.txt');
    assert.equal(missing.exists, false);
    assert.deepEqual(reader.headTags(), [TAG]);
    const missingTag = reader.resolveTag('v9.9.9');
    assert.equal(missingTag.exists, false);
  } finally {
    fx.cleanup();
  }
})
