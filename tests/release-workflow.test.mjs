// tests/release-workflow.test.mjs — 发布 workflow（.github/workflows/release.yml）静态门禁测试（CR-05，node:test，零第三方依赖）。
//
// 基线取仓库真实 release.yml；每个坏夹具都先断言目标片段确实被替换，再断言 check-workflow 抛出对应错误码，
// 避免基线漂移后出现“空跑通过”。
import test from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { spawnSync } from 'node:child_process';
import { fileURLToPath } from 'node:url';
import {
  WorkflowCheckError,
  WorkflowCheckUsageError,
  WORKFLOW_ERROR_CODES,
  REQUIRED_JOBS,
  REQUIRED_PLATFORMS,
  WORKFLOW_TAG_FILTER,
  PINNED_ACTION_COMMITS,
  parseWorkflowYaml,
  validateWorkflowObject,
  validateReleaseWorkflow,
  parseCliArgs,
  runCli,
} from '../scripts/release/check-workflow.mjs';

const ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');
const WORKFLOW_PATH = path.join(ROOT, '.github', 'workflows', 'release.yml');
const SCRIPT_PATH = path.join(ROOT, 'scripts', 'release', 'check-workflow.mjs');
const BASELINE = fs.readFileSync(WORKFLOW_PATH, 'utf8');

function replaceOnce(source, search, replacement) {
  const first = source.indexOf(search);
  assert.notEqual(first, -1, `夹具替换失败：未找到片段 ${JSON.stringify(search.slice(0, 80))}`);
  assert.equal(source.indexOf(search, first + search.length), -1, `夹具替换片段不唯一：${JSON.stringify(search.slice(0, 80))}`);
  return source.slice(0, first) + replacement + source.slice(first + search.length);
}

function removeOnce(source, search) {
  return replaceOnce(source, search, '');
}

function replaceAllOrFail(source, search, replacement) {
  const first = source.indexOf(search);
  assert.notEqual(first, -1, `夹具替换失败：未找到片段 ${JSON.stringify(search.slice(0, 80))}`);
  return source.split(search).join(replacement);
}

function expectError(fn, expectedCode, messagePattern = null) {
  assert.throws(fn, (err) => {
    assert.ok(err instanceof WorkflowCheckError, `期望 WorkflowCheckError，实际：${err && err.stack}`);
    assert.equal(err.code, expectedCode, `错误码不符：${err.code}（${err.message}）`);
    if (messagePattern) assert.match(err.message, messagePattern);
    return true;
  });
}

function expectWorkflowError(mutated, expectedCode, messagePattern = null) {
  expectError(() => validateReleaseWorkflow(mutated, { sourceName: 'fixture.yml' }), expectedCode, messagePattern);
}

function validateReal() {
  return validateReleaseWorkflow(BASELINE, { sourceName: WORKFLOW_PATH });
}

// ============================ 基线与解析 ============================

test('真实 .github/workflows/release.yml 通过全部门禁并返回预期结构', () => {
  const summary = validateReal();
  assert.equal(summary.ok, true);
  assert.equal(summary.workflowName, 'Release');
  assert.deepEqual(summary.jobNames, ['validate', 'test', 'build', 'publish']);
  assert.deepEqual(summary.platforms, [
    'windows-x64=windows-latest',
    'macos-x64=macos-15-intel',
    'macos-arm64=macos-15',
  ]);
  assert.deepEqual(summary.publishNeeds, ['validate', 'test', 'build']);
  assert.deepEqual(summary.actions, [
    `actions/checkout@${PINNED_ACTION_COMMITS['actions/checkout']}`,
    `actions/setup-node@${PINNED_ACTION_COMMITS['actions/setup-node']}`,
    `actions/upload-artifact@${PINNED_ACTION_COMMITS['actions/upload-artifact']}`,
    `actions/download-artifact@${PINNED_ACTION_COMMITS['actions/download-artifact']}`,
  ]);
});

test('常量与固定 SHA：必需 job/平台/标签过滤与四类 action 均为完整 40 位 SHA', () => {
  assert.deepEqual([...REQUIRED_JOBS], ['validate', 'test', 'build', 'publish']);
  assert.deepEqual([...REQUIRED_PLATFORMS], ['windows-x64', 'macos-x64', 'macos-arm64']);
  assert.equal(WORKFLOW_TAG_FILTER, 'v*');
  for (const repo of ['actions/checkout', 'actions/setup-node', 'actions/upload-artifact', 'actions/download-artifact']) {
    assert.match(PINNED_ACTION_COMMITS[repo], /^[0-9a-f]{40}$/, repo);
  }
});

test('mini YAML 解析：真实 workflow 的 on/permissions/jobs/矩阵/多行 run 与布尔值', () => {
  const doc = parseWorkflowYaml(BASELINE, 'release.yml');
  assert.equal(doc.name, 'Release');
  assert.deepEqual(doc.on, { push: { tags: ['v*'] } });
  assert.deepEqual(doc.permissions, { contents: 'read' });
  assert.deepEqual(Object.keys(doc.jobs), ['validate', 'test', 'build', 'publish']);
  const build = doc.jobs.build;
  assert.equal(build.strategy['fail-fast'], false);
  assert.equal(build['runs-on'], '${{ matrix.runner }}');
  const platforms = build.strategy.matrix.include.map((entry) => entry.platform);
  assert.deepEqual(platforms, ['windows-x64', 'macos-x64', 'macos-arm64']);
  assert.ok(Array.isArray(build.steps) && build.steps.length >= 5);
  const validateStep = doc.jobs.validate.steps.find((s) => String(s.run || '').includes('validate.mjs'));
  assert.ok(validateStep && validateStep.run.includes('set -euo pipefail'));
  const pub = doc.jobs.publish.steps.find((s) => String(s.uses || '').startsWith('actions/download-artifact@'));
  assert.equal(pub.with['merge-multiple'], true);
  assert.equal(pub.with.pattern, 'package-*');
});

test('runCli/parseCliArgs/validateWorkflowObject：用法帮助、未知参数与基本类型校验', () => {
  assert.equal(parseCliArgs(['--workflow', 'a.yml', '--repo', 'repo']).workflow, 'a.yml');
  assert.equal(parseCliArgs(['--help']).help, true);
  assert.throws(() => parseCliArgs(['--nope']), WorkflowCheckUsageError);
  assert.throws(() => parseCliArgs(['--workflow']), WorkflowCheckUsageError);
  assert.throws(() => parseCliArgs(['positional']), WorkflowCheckUsageError);
  expectError(() => validateWorkflowObject([]), WORKFLOW_ERROR_CODES.YAML_PARSE);
  expectError(() => validateReleaseWorkflow('jobs: [', { sourceName: 'bad.yml' }), WORKFLOW_ERROR_CODES.YAML_PARSE);
  expectError(() => validateReleaseWorkflow('', { sourceName: 'bad.yml' }), WORKFLOW_ERROR_CODES.YAML_PARSE);
  const helpLines = [];
  assert.equal(runCli(['--help'], { stdout: (line) => helpLines.push(line) }), 0);
  assert.ok(helpLines.join('\n').includes('check-workflow.mjs'));
  const usageErrors = [];
  assert.equal(runCli(['--bogus'], { stderr: (line) => usageErrors.push(line) }), 2);
  assert.ok(usageErrors[0].includes('用法错误'));
  const okLines = [];
  const errLines = [];
  assert.equal(runCli(['--repo', ROOT], { stdout: (line) => okLines.push(line), stderr: (line) => errLines.push(line) }), 0);
  assert.equal(errLines.length, 0);
  assert.ok(okLines.some((line) => line.includes('OK')));
  assert.ok(okLines.some((line) => line.includes('PLATFORMS: windows-x64=windows-latest')));
  const missingErr = [];
  assert.equal(runCli(['--workflow', path.join(os.tmpdir(), 'no-such-release-workflow.yml')], { stderr: (line) => missingErr.push(line) }), 1);
  assert.ok(missingErr.join('\n').includes(WORKFLOW_ERROR_CODES.WORKFLOW_READ_FAILED));
});

test('CLI 子进程：真实 workflow 退出 0，坏夹具退出 1 并打印错误码，用法错误退出 2', () => {
  const ok = spawnSync(process.execPath, [SCRIPT_PATH], { encoding: 'utf8' });
  assert.equal(ok.status, 0, ok.stderr);
  assert.ok(ok.stdout.includes('[check-workflow] OK'));
  const usage = spawnSync(process.execPath, [SCRIPT_PATH, '--help'], { encoding: 'utf8' });
  assert.equal(usage.status, 0, usage.stderr);
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'dsh-release-workflow-'));
  try {
    const bad = replaceAllOrFail(BASELINE, 'actions/checkout@11bd71901bbe5b1630ceea73d27597364c9af683', 'actions/checkout@v4.2.2');
    const badPath = path.join(dir, 'release-bad.yml');
    fs.writeFileSync(badPath, bad);
    const failed = spawnSync(process.execPath, [SCRIPT_PATH, '--workflow', badPath], { encoding: 'utf8' });
    assert.equal(failed.status, 1);
    assert.ok(failed.stderr.includes(WORKFLOW_ERROR_CODES.ACTION_NOT_PINNED), failed.stderr);
    const easy = spawnSync(process.execPath, [SCRIPT_PATH, '--nope'], { encoding: 'utf8' });
    assert.equal(easy.status, 2);
  } finally {
    fs.rmSync(dir, { recursive: true, force: true });
  }
});

// ============================ 触发与权限 ============================

test('触发门禁：只允许 push.tags ["v*"]，拒绝 pull_request/分支/宽泛 tag/额外事件键', () => {
  expectWorkflowError(
    replaceOnce(BASELINE, 'on:\n  push:', 'on:\n  pull_request:\n  push:'),
    WORKFLOW_ERROR_CODES.TRIGGER_INVALID,
  );
  expectWorkflowError(
    replaceOnce(BASELINE, 'on:\n  push:\n    tags:', 'on:\n  push:\n    branches: [main]\n    tags:'),
    WORKFLOW_ERROR_CODES.TRIGGER_INVALID,
  );
  expectWorkflowError(
    replaceOnce(BASELINE, '      - "v*"', '      - "*"'),
    WORKFLOW_ERROR_CODES.TRIGGER_INVALID,
  );
  expectWorkflowError(
    replaceOnce(BASELINE, 'on:\n  push:', 'on:\n  workflow_dispatch:\n  push:'),
    WORKFLOW_ERROR_CODES.TRIGGER_INVALID,
  );
  // 无 tags 过滤
  expectWorkflowError(
    replaceOnce(BASELINE, 'on:\n  push:\n    tags:\n      - "v*"', 'on:\n  push:'),
    WORKFLOW_ERROR_CODES.TRIGGER_INVALID,
  );
});

test('权限门禁：顶层必须显式只读；非 publish job 不得写；publish 必须 contents: write 且不越权', () => {
  expectWorkflowError(
    replaceOnce(BASELINE, 'permissions:\n  contents: read\n\njobs:', 'jobs:'),
    WORKFLOW_ERROR_CODES.PERMISSIONS_MISSING,
  );
  expectWorkflowError(
    replaceOnce(BASELINE, 'permissions:\n  contents: read\n\njobs:', 'permissions:\n  contents: write\n\njobs:'),
    WORKFLOW_ERROR_CODES.PERMISSIONS_UNSAFE,
  );
  expectWorkflowError(
    replaceOnce(BASELINE, 'permissions:\n  contents: read\n\njobs:', 'permissions:\n  pull-requests: write\n  contents: read\n\njobs:'),
    WORKFLOW_ERROR_CODES.PERMISSIONS_UNSAFE,
  );
  expectWorkflowError(
    replaceOnce(
      BASELINE,
      '  test:\n    name: Automated tests\n    needs: [validate]\n    runs-on: macos-15\n    permissions:\n      contents: read\n',
      '  test:\n    name: Automated tests\n    needs: [validate]\n    runs-on: macos-15\n    permissions:\n      contents: write\n',
    ),
    WORKFLOW_ERROR_CODES.PERMISSIONS_UNSAFE,
  );
  expectWorkflowError(
    replaceOnce(
      BASELINE,
      '  build:\n    name: Build ${{ matrix.platform }}\n    needs: [validate]\n    runs-on: ${{ matrix.runner }}\n    permissions:\n      contents: read\n',
      '  build:\n    name: Build ${{ matrix.platform }}\n    needs: [validate]\n    runs-on: ${{ matrix.runner }}\n    permissions:\n      contents: write\n',
    ),
    WORKFLOW_ERROR_CODES.PERMISSIONS_UNSAFE,
  );
  // publish 缺少显式 permissions（不得继承顶层只读）
  expectWorkflowError(
    replaceOnce(BASELINE, '    permissions:\n      actions: read\n      contents: write\n', ''),
    WORKFLOW_ERROR_CODES.PUBLISH_PERMISSIONS_INVALID,
  );
  // publish 的 contents 不是 write
  expectWorkflowError(
    replaceOnce(BASELINE, '    permissions:\n      actions: read\n      contents: write\n', '    permissions:\n      actions: read\n      contents: read\n'),
    WORKFLOW_ERROR_CODES.PUBLISH_PERMISSIONS_INVALID,
  );
  // publish 申请额外写权限
  expectWorkflowError(
    replaceOnce(BASELINE, '    permissions:\n      actions: read\n      contents: write\n', '    permissions:\n      actions: read\n      contents: write\n      packages: write\n'),
    WORKFLOW_ERROR_CODES.PUBLISH_PERMISSIONS_INVALID,
  );
});

test('发布 token 最小暴露：只允许 publish job 使用 secrets.GITHUB_TOKEN', () => {
  // validate 泄漏 token
  expectWorkflowError(
    replaceOnce(
      BASELINE,
      '    env:\n      RELEASE_TAG: ${{ github.ref_name }}\n',
      '    env:\n      RELEASE_TAG: ${{ github.ref_name }}\n      GITHUB_TOKEN: ${{ secrets.GITHUB_TOKEN }}\n',
    ),
    WORKFLOW_ERROR_CODES.PUBLISH_TOKEN_LEAK,
  );
  // build 矩阵/步骤里引用 token
  expectWorkflowError(
    replaceOnce(BASELINE, '          node scripts/build-release.mjs', '          node scripts/build-release.mjs # ${{ secrets.GITHUB_TOKEN }}'),
    WORKFLOW_ERROR_CODES.PUBLISH_TOKEN_LEAK,
  );
  // publish 使用非 GITHUB_TOKEN 的 secret
  expectWorkflowError(
    replaceOnce(BASELINE, '          GITHUB_TOKEN: ${{ secrets.GITHUB_TOKEN }}', '          GITHUB_TOKEN: ${{ secrets.RELEASE_TOKEN }}'),
    WORKFLOW_ERROR_CODES.PUBLISH_TOKEN_LEAK,
  );
  // publish 同时引用两个 secret
  expectWorkflowError(
    replaceOnce(
      BASELINE,
      '          GITHUB_TOKEN: ${{ secrets.GITHUB_TOKEN }}',
      '          GITHUB_TOKEN: ${{ secrets.GITHUB_TOKEN }}\n          EXTRA: ${{ secrets.OTHER_SECRET }}',
    ),
    WORKFLOW_ERROR_CODES.PUBLISH_TOKEN_LEAK,
  );
  // publish 完全没有 token
  expectWorkflowError(
    replaceOnce(BASELINE, '        env:\n          GITHUB_TOKEN: ${{ secrets.GITHUB_TOKEN }}\n', ''),
    WORKFLOW_ERROR_CODES.PUBLISH_TOKEN_MISSING,
  );
});

// ============================ actions 固定 SHA ============================

test('actions 固定门禁：禁止 tag 引用、短 SHA、空 SHA 与已知仓库的错误 SHA', () => {
  expectWorkflowError(
    replaceAllOrFail(BASELINE, 'actions/checkout@11bd71901bbe5b1630ceea73d27597364c9af683', 'actions/checkout@v4.2.2'),
    WORKFLOW_ERROR_CODES.ACTION_NOT_PINNED,
  );
  expectWorkflowError(
    replaceAllOrFail(BASELINE, 'actions/setup-node@49933ea5288caeca8642d1e84afbd3f7d6820020', 'actions/setup-node@49933ea5288caeca8642d1e84afbd3f7d68200'),
    WORKFLOW_ERROR_CODES.ACTION_NOT_PINNED,
  );
  expectWorkflowError(
    replaceAllOrFail(BASELINE, 'actions/download-artifact@d3f86a106a0bac45b974a628896c90dbdf5c8093', 'actions/download-artifact@d3f86a106a0bac45b974a628896c90dbdf5c809'),
    WORKFLOW_ERROR_CODES.ACTION_NOT_PINNED,
  );
  expectWorkflowError(
    replaceAllOrFail(BASELINE, 'actions/upload-artifact@ea165f8d65b6e75b540449e92b4886f43607fa02', 'actions/upload-artifact@' + '0'.repeat(40)),
    WORKFLOW_ERROR_CODES.ACTION_NOT_PINNED,
  );
  expectWorkflowError(
    replaceAllOrFail(BASELINE, 'actions/checkout@11bd71901bbe5b1630ceea73d27597364c9af683', 'actions/checkout@' + 'a'.repeat(40)),
    WORKFLOW_ERROR_CODES.ACTION_NOT_PINNED,
  );
  // action 名带子路径但 SHA 仍是合法固定值：解析通过（子路径不破坏 SHA 校验）
  const subpath = replaceAllOrFail(
    BASELINE,
    'actions/setup-node@49933ea5288caeca8642d1e84afbd3f7d6820020',
    'actions/setup-node/foo@49933ea5288caeca8642d1e84afbd3f7d6820020',
  );
  assert.equal(validateReleaseWorkflow(subpath).ok, true);
  // 行内注释噪声（trailing comment）不应破坏 SHA 校验
  const noisy = replaceAllOrFail(
    BASELINE,
    'actions/setup-node@49933ea5288caeca8642d1e84afbd3f7d6820020',
    'actions/setup-node@49933ea5288caeca8642d1e84afbd3f7d6820020  # trailing noise',
  );
  assert.equal(validateReleaseWorkflow(noisy).ok, true);
});

// ============================ 必需 job、依赖顺序 ============================

test('job 结构门禁：缺 validate/test/build/publish 任一即失败', () => {
  expectWorkflowError(
    replaceOnce(BASELINE, '  validate:\n    name: Validate stable tag, versions and CHANGELOG\n', '  validate-renamed:\n    name: Validate stable tag, versions and CHANGELOG\n'),
    WORKFLOW_ERROR_CODES.JOB_MISSING,
  );
  expectWorkflowError(
    replaceOnce(BASELINE, '  test:\n    name: Automated tests\n', '  tests-renamed:\n    name: Automated tests\n'),
    WORKFLOW_ERROR_CODES.JOB_MISSING,
  );
  expectWorkflowError(
    replaceOnce(BASELINE, '  build:\n    name: Build ${{ matrix.platform }}\n', '  builds:\n    name: Build ${{ matrix.platform }}\n'),
    WORKFLOW_ERROR_CODES.JOB_MISSING,
  );
  expectWorkflowError(
    replaceOnce(BASELINE, '  publish:\n    name: Publish release once all gates pass\n', '  publisher:\n    name: Publish release once all gates pass\n'),
    WORKFLOW_ERROR_CODES.JOB_MISSING,
  );
  // validate job 缺 runs-on → JOB_INVALID
  expectWorkflowError(
    replaceOnce(
      BASELINE,
      '  validate:\n    name: Validate stable tag, versions and CHANGELOG\n    runs-on: ubuntu-latest\n',
      '  validate:\n    name: Validate stable tag, versions and CHANGELOG\n',
    ),
    WORKFLOW_ERROR_CODES.JOB_INVALID,
  );
});

test('依赖门禁：validate 无前置；test/build/publish 必经 validate；publish needs 必须含三者；不得成环', () => {
  expectWorkflowError(
    replaceOnce(BASELINE, '  validate:\n    name: Validate stable tag, versions and CHANGELOG\n    runs-on: ubuntu-latest\n', '  validate:\n    name: Validate stable tag, versions and CHANGELOG\n    needs: [test]\n    runs-on: ubuntu-latest\n'),
    WORKFLOW_ERROR_CODES.JOB_ORDER_INVALID,
  );
  expectWorkflowError(
    replaceOnce(
      BASELINE,
      '    name: Build ${{ matrix.platform }}\n    needs: [validate]\n',
      '    name: Build ${{ matrix.platform }}\n    needs: []\n',
    ),
    WORKFLOW_ERROR_CODES.JOB_ORDER_INVALID,
  );
  expectWorkflowError(
    replaceOnce(BASELINE, '    name: Automated tests\n    needs: [validate]\n', '    name: Automated tests\n    needs: []\n'),
    WORKFLOW_ERROR_CODES.JOB_ORDER_INVALID,
  );
  expectWorkflowError(
    replaceOnce(BASELINE, '    needs: [validate, test, build]', '    needs: [validate, build]'),
    WORKFLOW_ERROR_CODES.PUBLISH_NEEDS_INVALID,
  );
  expectWorkflowError(
    replaceOnce(BASELINE, '    needs: [validate, test, build]', '    needs: [validate, test]'),
    WORKFLOW_ERROR_CODES.PUBLISH_NEEDS_INVALID,
  );
  expectWorkflowError(
    replaceOnce(BASELINE, '    needs: [validate, test, build]', '    needs: [validate, test, build, ghost]'),
    WORKFLOW_ERROR_CODES.JOB_NEEDS_INVALID,
  );
  expectWorkflowError(
    replaceOnce(BASELINE, '    name: Validate stable tag, versions and CHANGELOG\n    runs-on: ubuntu-latest\n', '    name: Validate stable tag, versions and CHANGELOG\n    needs: [test]\n    runs-on: ubuntu-latest\n'),
    WORKFLOW_ERROR_CODES.JOB_ORDER_INVALID,
  );
  // 让 test 依赖 publish，构成环且违背 publish 必须独立最后
  expectWorkflowError(
    replaceOnce(BASELINE, '    name: Automated tests\n    needs: [validate]\n', '    name: Automated tests\n    needs: [validate, publish]\n'),
    WORKFLOW_ERROR_CODES.JOB_ORDER_INVALID,
  );
});

// ============================ validate job ============================

test('validate job：必须调用 validate.mjs、传 --tag/--notes-out、取 github.ref_name 并在之后上传 release-notes', () => {
  expectWorkflowError(
    replaceOnce(BASELINE, 'node scripts/release/validate.mjs', 'node scripts/release/validate-broken.mjs'),
    WORKFLOW_ERROR_CODES.VALIDATE_STEP_MISSING,
  );
  expectWorkflowError(
    removeOnce(BASELINE, ' --notes-out release-notes.md'),
    WORKFLOW_ERROR_CODES.VALIDATE_STEP_INVALID,
  );
  expectWorkflowError(
    replaceOnce(BASELINE, 'node scripts/release/validate.mjs --tag "$RELEASE_TAG"', 'node scripts/release/validate.mjs --notes-out release-notes.md --tag v0.0.1'),
    WORKFLOW_ERROR_CODES.VALIDATE_TAG_INVALID,
  );
  // 即使 --tag 写死、env 仍引用 github.ref_name 也应拒绝
  expectWorkflowError(
    replaceOnce(BASELINE, 'node scripts/release/validate.mjs --tag "$RELEASE_TAG"', 'node scripts/release/validate.mjs --tag v0.0.1'),
    WORKFLOW_ERROR_CODES.VALIDATE_TAG_INVALID,
  );
  expectWorkflowError(
    replaceOnce(
      BASELINE,
      '          name: release-notes\n          path: release-notes.md\n',
      '          name: notes-other\n          path: release-notes.md\n',
    ),
    WORKFLOW_ERROR_CODES.VALIDATE_NOTES_ARTIFACT_MISSING,
  );
  expectWorkflowError(
    replaceOnce(
      BASELINE,
      '          name: release-notes\n          path: release-notes.md\n',
      '          name: release-notes\n          path: other-notes.md\n',
    ),
    WORKFLOW_ERROR_CODES.VALIDATE_NOTES_ARTIFACT_MISSING,
  );
  // release-notes 上传若出现在 validate.mjs 调用之前（把上传步骤挪到前面）
  const validateCallBlock = '      - name: Validate stable tag, versions and CHANGELOG\n        run: |\n          set -euo pipefail\n          node scripts/release/validate.mjs --tag "$RELEASE_TAG" --repo "$GITHUB_WORKSPACE" --notes-out release-notes.md\n';
  const uploadBlock = '      - name: Upload extracted release notes\n        uses: actions/upload-artifact@ea165f8d65b6e75b540449e92b4886f43607fa02\n        with:\n          name: release-notes\n          path: release-notes.md\n          if-no-files-found: error\n          retention-days: 7\n';
  assert.ok(BASELINE.includes(validateCallBlock) && BASELINE.includes(uploadBlock));
  const swapped = replaceOnce(BASELINE, validateCallBlock + uploadBlock, uploadBlock + validateCallBlock);
  expectWorkflowError(swapped, WORKFLOW_ERROR_CODES.VALIDATE_NOTES_ARTIFACT_MISSING);
});

// ============================ test job ============================

test('test job：必须运行 cargo test 与 node --test 发布/启动器测试', () => {
  expectWorkflowError(
    replaceOnce(BASELINE, 'cargo test --lib', 'echo skipped-rust-tests'),
    WORKFLOW_ERROR_CODES.TEST_STEP_MISSING,
  );
  expectWorkflowError(
    replaceOnce(BASELINE, 'node --test tests/release-validate.test.mjs', 'echo tests/release-validate.test.mjs'),
    WORKFLOW_ERROR_CODES.TEST_STEP_MISSING,
  );
  // 移除整个 test job 的测试命令步骤不应通过
  expectWorkflowError(
    replaceOnce(BASELINE, 'node --test tests/release-validate.test.mjs tests/release-packaging.test.mjs tests/release-notes.test.mjs tests/release-publish.test.mjs tests/release-workflow.test.mjs tests/launcher-update-client.test.mjs tests/launcher-update-settings.test.mjs tests/launcher-update-view.test.mjs tests/window-state.test.mjs tests/plugin-import.test.mjs tests/version-list.test.mjs', 'cargo test --lib'),
    WORKFLOW_ERROR_CODES.TEST_STEP_MISSING,
  );
});

// ============================ build job：矩阵、runner、架构断言 ============================

test('build 矩阵：三平台齐全、无未知/重复平台、禁止 win-x64 旧命名', () => {
  const winEntry = '          - platform: windows-x64\n            runner: windows-latest\n';
  const macX64Entry = '          - platform: macos-x64\n            runner: macos-15-intel\n';
  const macArmEntry = '          - platform: macos-arm64\n            runner: macos-15\n';
  assert.ok(BASELINE.includes(winEntry) && BASELINE.includes(macX64Entry) && BASELINE.includes(macArmEntry));
  // 缺 macos-arm64
  expectWorkflowError(replaceOnce(BASELINE, macArmEntry, ''), WORKFLOW_ERROR_CODES.BUILD_PLATFORM_MISSING);
  // 缺 windows-x64
  expectWorkflowError(replaceOnce(BASELINE, winEntry, ''), WORKFLOW_ERROR_CODES.BUILD_PLATFORM_MISSING);
  // 旧平台名 win-x64
  expectWorkflowError(
    replaceOnce(BASELINE, '          - platform: windows-x64', '          - platform: win-x64'),
    WORKFLOW_ERROR_CODES.BUILD_PLATFORM_UNKNOWN,
  );
  // 未知平台 linux-x64
  expectWorkflowError(
    replaceOnce(BASELINE, '          - platform: windows-x64', '          - platform: linux-x64'),
    WORKFLOW_ERROR_CODES.BUILD_PLATFORM_UNKNOWN,
  );
  // 重复平台
  expectWorkflowError(
    replaceOnce(BASELINE, macArmEntry, macX64Entry),
    WORKFLOW_ERROR_CODES.BUILD_MATRIX_INVALID,
  );
  // 多出第四平台
  expectWorkflowError(
    replaceOnce(BASELINE, macArmEntry, macArmEntry + '          - platform: macos-arm64\n            runner: macos-15\n'),
    WORKFLOW_ERROR_CODES.BUILD_MATRIX_INVALID,
  );
  // 没有 matrix.include
  expectWorkflowError(
    replaceOnce(BASELINE, '    strategy:\n      fail-fast: false\n      matrix:\n        include:\n', '    strategy:\n      matrix:\n'),
    WORKFLOW_ERROR_CODES.BUILD_MATRIX_INVALID,
  );
});

test('build runner 标签：Intel 使用显式 macos-*-intel，arm64 用 macos-15/latest，Windows 用 windows-*', () => {
  // macos-x64 用 macos-latest（已指向 arm64）→ 拒绝
  expectWorkflowError(
    replaceOnce(BASELINE, '          - platform: macos-x64\n            runner: macos-15-intel', '          - platform: macos-x64\n            runner: macos-latest'),
    WORKFLOW_ERROR_CODES.BUILD_RUNNER_INVALID,
  );
  // macos-x64 用已退役的 macos-13
  expectWorkflowError(
    replaceOnce(BASELINE, '          - platform: macos-x64\n            runner: macos-15-intel', '          - platform: macos-x64\n            runner: macos-13'),
    WORKFLOW_ERROR_CODES.BUILD_RUNNER_INVALID,
  );
  // macos-arm64 用 Intel runner
  expectWorkflowError(
    replaceOnce(BASELINE, '          - platform: macos-arm64\n            runner: macos-15', '          - platform: macos-arm64\n            runner: macos-15-intel'),
    WORKFLOW_ERROR_CODES.BUILD_RUNNER_INVALID,
  );
  // macos-arm64 用 macos-13（Intel 专属）
  expectWorkflowError(
    replaceOnce(BASELINE, '          - platform: macos-arm64\n            runner: macos-15', '          - platform: macos-arm64\n            runner: macos-13'),
    WORKFLOW_ERROR_CODES.BUILD_RUNNER_INVALID,
  );
  // windows-x64 用 ubuntu
  expectWorkflowError(
    replaceOnce(BASELINE, '            runner: windows-latest', '            runner: ubuntu-latest'),
    WORKFLOW_ERROR_CODES.BUILD_RUNNER_INVALID,
  );
  // 空 runner
  expectWorkflowError(
    replaceOnce(BASELINE, '            runner: windows-latest', '            runner: ""'),
    WORKFLOW_ERROR_CODES.BUILD_RUNNER_INVALID,
  );
  // macos-arm64 使用 macos-latest 允许
  const okArm = replaceOnce(BASELINE, '          - platform: macos-arm64\n            runner: macos-15', '          - platform: macos-arm64\n            runner: macos-latest');
  assert.equal(validateReleaseWorkflow(okArm).ok, true);
});

test('build 架构断言：启动时按 OS/架构断言且位于打包前，缺任一平台断言即失败', () => {
  // 缺 macOS 断言步骤
  expectWorkflowError(
    replaceOnce(BASELINE, "        if: runner.os == 'macOS'", "        if: false"),
    WORKFLOW_ERROR_CODES.BUILD_ARCH_ASSERT_MISSING,
  );
  // 缺 Windows 断言步骤
  expectWorkflowError(
    replaceOnce(BASELINE, "        if: runner.os == 'Windows'", "        if: runner.os == 'Linux'"),
    WORKFLOW_ERROR_CODES.BUILD_ARCH_ASSERT_MISSING,
  );
  // macOS 断言未实际读取 uname -m
  expectWorkflowError(
    replaceOnce(BASELINE, '          ARCH="$(uname -m)"', '          ARCH="x86_64"'),
    WORKFLOW_ERROR_CODES.BUILD_ARCH_ASSERT_MISSING,
  );
  // macOS 断言未校验 uname -s
  expectWorkflowError(
    replaceOnce(BASELINE, '          OS="$(uname -s)"', '          OS="Darwin"'),
    WORKFLOW_ERROR_CODES.BUILD_ARCH_ASSERT_MISSING,
  );
  // 断言不比较实际值与期望平台
  expectWorkflowError(
    replaceOnce(BASELINE, '          if [ "$ACTUAL" != "$EXPECTED_PLATFORM" ]; then', '          if false; then'),
    WORKFLOW_ERROR_CODES.BUILD_ARCH_ASSERT_MISSING,
  );
  // 未通过 package-contract 计算平台
  expectWorkflowError(
    replaceOnce(BASELINE, '          ACTUAL="$(node scripts/release/package-contract.mjs platform --os macos --arch "$ARCH")"', '          ACTUAL="$ARCH"'),
    WORKFLOW_ERROR_CODES.BUILD_ARCH_ASSERT_MISSING,
  );
  // 断言不读取矩阵平台
  expectWorkflowError(
    replaceOnce(BASELINE, '          EXPECTED_PLATFORM: ${{ matrix.platform }}\n        run: |\n          set -euo pipefail\n          OS="$(uname -s)"', '          EXPECTED_PLATFORM: macos-x64\n        run: |\n          set -euo pipefail\n          OS="$(uname -s)"'),
    WORKFLOW_ERROR_CODES.BUILD_ARCH_ASSERT_MISSING,
  );
  // Windows 断言未读取 PROCESSOR_ARCHITECTURE
  expectWorkflowError(
    replaceOnce(BASELINE, '          $actual = node scripts/release/package-contract.mjs platform --os windows --arch "$env:PROCESSOR_ARCHITECTURE"', '          $actual = node scripts/release/package-contract.mjs platform --os windows --arch x64'),
    WORKFLOW_ERROR_CODES.BUILD_ARCH_ASSERT_MISSING,
  );
  // 断言被放到打包步骤之后
  const macAssertStart = BASELINE.indexOf('      - name: Assert macOS runner architecture matches matrix platform\n');
  const macAssertEnd = BASELINE.indexOf('      - name: Assert Windows runner architecture matches matrix platform\n');
  const winAssertEnd = BASELINE.indexOf('      - name: Build and package release zip\n');
  assert.ok(macAssertStart !== -1 && macAssertEnd > macAssertStart && winAssertEnd > macAssertEnd);
  const assertsBlock = BASELINE.slice(macAssertStart, winAssertEnd);
  const withoutAsserts = BASELINE.slice(0, macAssertStart) + BASELINE.slice(winAssertEnd);
  const uploadStart = withoutAsserts.indexOf('      - name: Upload package artifact\n');
  assert.notEqual(uploadStart, -1);
  const moved = withoutAsserts.slice(0, uploadStart) + assertsBlock + withoutAsserts.slice(uploadStart);
  expectWorkflowError(moved, WORKFLOW_ERROR_CODES.BUILD_ARCH_ASSERT_MISSING);
});

test('build 打包与上传：必须调用 build-release.mjs，上传 package-${{ matrix.platform }} 的 zip，且不调用 publish.mjs', () => {
  expectWorkflowError(
    replaceOnce(BASELINE, '          node scripts/build-release.mjs', '          echo skipped-build'),
    WORKFLOW_ERROR_CODES.BUILD_SCRIPT_MISSING,
  );
  expectWorkflowError(
    replaceOnce(
      BASELINE,
      '          name: package-${{ matrix.platform }}\n          path: release/dsh-web-launcher-*-${{ matrix.platform }}.zip\n',
      '          name: package-all\n          path: release/dsh-web-launcher-*-${{ matrix.platform }}.zip\n',
    ),
    WORKFLOW_ERROR_CODES.BUILD_ARTIFACT_INVALID,
  );
  expectWorkflowError(
    replaceOnce(
      BASELINE,
      '          name: package-${{ matrix.platform }}\n          path: release/dsh-web-launcher-*-${{ matrix.platform }}.zip\n',
      '          name: package-${{ matrix.platform }}\n          path: release/*.zip\n',
    ),
    WORKFLOW_ERROR_CODES.BUILD_ARTIFACT_INVALID,
  );
  // 上传步骤被挪到打包之前 → BUILD_ARTIFACT_INVALID
  const buildBlock = '      - name: Build and package release zip\n        shell: bash\n        run: |\n          set -euo pipefail\n          node scripts/build-release.mjs\n';
  const uploadBlock =
    '      - name: Upload package artifact\n        uses: actions/upload-artifact@ea165f8d65b6e75b540449e92b4886f43607fa02\n        with:\n          name: package-${{ matrix.platform }}\n          path: release/dsh-web-launcher-*-${{ matrix.platform }}.zip\n          if-no-files-found: error\n          retention-days: 7\n';
  assert.ok(BASELINE.includes(buildBlock + uploadBlock));
  expectWorkflowError(
    replaceOnce(BASELINE, buildBlock + uploadBlock, uploadBlock + buildBlock),
    WORKFLOW_ERROR_CODES.BUILD_ARTIFACT_INVALID,
  );
});

// ============================ publish job ============================

test('publish job：先下载三平台 package-* 与 release-notes，再经 publish.mjs 传递正确参数', () => {
  expectWorkflowError(
    replaceOnce(BASELINE, '          pattern: package-*', '          pattern: other-*'),
    WORKFLOW_ERROR_CODES.PUBLISH_ARTIFACT_MISSING,
  );
  expectWorkflowError(
    replaceOnce(BASELINE, '          merge-multiple: true\n', '          merge-multiple: false\n'),
    WORKFLOW_ERROR_CODES.PUBLISH_ARTIFACT_MISSING,
  );
  expectWorkflowError(
    replaceOnce(BASELINE, '          pattern: package-*\n          merge-multiple: true\n          path: release\n', '          pattern: package-*\n          merge-multiple: true\n          path: dist\n'),
    WORKFLOW_ERROR_CODES.PUBLISH_ARTIFACT_MISSING,
  );
  expectWorkflowError(
    replaceOnce(BASELINE, '          name: release-notes\n          path: notes\n', '          name: release-notes\n          path: wrong-notes\n'),
    WORKFLOW_ERROR_CODES.PUBLISH_ARTIFACT_MISSING,
  );
  expectWorkflowError(
    replaceOnce(BASELINE, '          node scripts/release/publish.mjs', '          echo publish'),
    WORKFLOW_ERROR_CODES.PUBLISH_STEP_MISSING,
  );
  expectWorkflowError(
    removeOnce(BASELINE, ' --notes-file notes/release-notes.md'),
    WORKFLOW_ERROR_CODES.PUBLISH_STEP_INVALID,
  );
  expectWorkflowError(
    replaceOnce(BASELINE, 'node scripts/release/publish.mjs --version "$VERSION" --release-dir release', 'node scripts/release/publish.mjs --version "$VERSION" --release-dir dist'),
    WORKFLOW_ERROR_CODES.PUBLISH_STEP_INVALID,
  );
  // VERSION 必须从触发 tag 去掉 v 前缀，不能硬编码
  expectWorkflowError(
    replaceOnce(BASELINE, '          VERSION="${GITHUB_REF_NAME#v}"', '          VERSION="0.1.7"'),
    WORKFLOW_ERROR_CODES.PUBLISH_STEP_INVALID,
  );
});

test('publish job：禁止绕过 publish.mjs 直连 GitHub API、禁止重新构建、必须在下载之后执行', () => {
  // 追加 gh release 直连
  const publishRunLine = '          node scripts/release/publish.mjs --version "$VERSION" --release-dir release --notes-file notes/release-notes.md\n';
  expectWorkflowError(
    replaceOnce(BASELINE, publishRunLine, publishRunLine + '          gh release view "$VERSION"\n'),
    WORKFLOW_ERROR_CODES.PUBLISH_DIRECT_API,
  );
  expectWorkflowError(
    replaceOnce(BASELINE, publishRunLine, publishRunLine + '          curl -H "Authorization: Bearer $GITHUB_TOKEN" https://api.github.com/repos/x/y\n'),
    WORKFLOW_ERROR_CODES.PUBLISH_DIRECT_API,
  );
  // publish 重跑构建
  expectWorkflowError(
    replaceOnce(BASELINE, publishRunLine, publishRunLine + '          node scripts/build-release.mjs\n'),
    WORKFLOW_ERROR_CODES.PUBLISH_STEP_INVALID,
  );
  // 下载步骤挪到 publish 步骤之后
  const dlStart = BASELINE.indexOf('      - name: Download all platform packages\n');
  const pubStart = BASELINE.indexOf('      - name: Create draft, verify remote assets, and publish release\n');
  assert.ok(dlStart !== -1 && pubStart > dlStart);
  const downloads = BASELINE.slice(dlStart, pubStart);
  const reordered = BASELINE.slice(0, dlStart) + BASELINE.slice(pubStart) + '\n' + downloads;
  expectWorkflowError(reordered, WORKFLOW_ERROR_CODES.PUBLISH_STEP_ORDER_INVALID);
  // publish 缺 build 前置 → PUBLISH_NEEDS_INVALID
  expectWorkflowError(
    replaceOnce(BASELINE, '    needs: [validate, test, build]', '    needs: [validate, test]'),
    WORKFLOW_ERROR_CODES.PUBLISH_NEEDS_INVALID,
  );
});

// ============================ YAML 解析边界 ============================

test('YAML 解析：缩进异常/顶层非映射/悬挂缩进都报 YAML_PARSE 而非静默通过', () => {
  expectWorkflowError(
    replaceOnce(BASELINE, '  validate:\n    name: Validate stable tag', '    validate:\n    name: Validate stable tag'),
    WORKFLOW_ERROR_CODES.YAML_PARSE,
  );
  expectWorkflowError(
    replaceOnce(
      BASELINE,
      '  test:\n    name: Automated tests\n    needs: [validate]\n    runs-on: macos-15\n    permissions:\n      contents: read\n    steps:\n      - name: Checkout tag commit',
      '  test:\n    name: Automated tests\n    needs: [validate]\n    runs-on: macos-15\n    permissions:\n      contents: read\n    steps:\n        - name: Checkout tag commit',
    ),
    WORKFLOW_ERROR_CODES.YAML_PARSE,
  );
  expectWorkflowError('- just-a-list\n', WORKFLOW_ERROR_CODES.YAML_PARSE);
  expectWorkflowError('name: x\nunknown_indent: 1\n   deeper: 2\n', WORKFLOW_ERROR_CODES.YAML_PARSE);
});

// ============================ 合法变体 ============================

test('合法变体：publish token 环境变量大小写/needs 顺序/额外只读 job 均可接受', () => {
  // needs 顺序不同但包含三者
  assert.equal(validateReleaseWorkflow(replaceOnce(BASELINE, '    needs: [validate, test, build]', '    needs: [build, test, validate]')).ok, true);
  // 额外只读 job（依赖 validate）可以存在
  const extraJob = '\n  lint-name:\n    runs-on: ubuntu-latest\n    needs: [validate]\n    permissions:\n      contents: read\n    steps:\n      - name: echo\n        run: echo ok\n';
  const withExtra = replaceOnce(BASELINE, '  publish:\n    name: Publish release once all gates pass\n', extraJob + '\n  publish:\n    name: Publish release once all gates pass\n');
  assert.equal(validateReleaseWorkflow(withExtra).ok, true);
  // 但额外 job 若引用 token 仍被拒
  const leakyJob = extraJob.replace('        run: echo ok', '        env:\n          TOKEN: ${{ secrets.GITHUB_TOKEN }}\n        run: echo ok');
  expectWorkflowError(
    replaceOnce(BASELINE, '  publish:\n    name: Publish release once all gates pass\n', leakyJob + '\n  publish:\n    name: Publish release once all gates pass\n'),
    WORKFLOW_ERROR_CODES.PUBLISH_TOKEN_LEAK,
  );
  // 额外 job 若依赖 publish 被拒（publish 必须最后独立）
  const afterJob = '\n  after-publish:\n    runs-on: ubuntu-latest\n    needs: [publish]\n    permissions:\n      contents: read\n    steps:\n      - name: echo\n        run: echo ok\n';
  expectWorkflowError(
    replaceOnce(BASELINE, '  publish:\n    name: Publish release once all gates pass\n', afterJob + '\n  publish:\n    name: Publish release once all gates pass\n'),
    WORKFLOW_ERROR_CODES.JOB_ORDER_INVALID,
  );
});
