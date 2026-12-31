// tests/release-gates.test.mjs — CR-33 发布门禁接线回归（零第三方依赖）。
// 既有 release-workflow.test.mjs 约束通用发布安全；这里补充「自更新门禁必须真的在发布前运行」的锁。
import test from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { spawnSync } from 'node:child_process';
import { fileURLToPath } from 'node:url';
import { parseWorkflowYaml, validateReleaseWorkflow, runCli } from '../scripts/release/check-workflow.mjs';

const ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');
const WORKFLOW_PATH = path.join(ROOT, '.github', 'workflows', 'release.yml');
const RUNNER_PATH = path.join(ROOT, 'scripts', 'run-update-tests.mjs');
const BASELINE = fs.readFileSync(WORKFLOW_PATH, 'utf8');
const MAC_STEP = 'Update gates (full offline suite)';
const WIN_STEP = 'Run Windows native update gates';

function replaceOnce(source, search, replacement) {
  const first = source.indexOf(search);
  assert.notEqual(first, -1, '测试夹具未找到片段：' + search.slice(0, 100));
  assert.equal(source.indexOf(search, first + search.length), -1, '测试夹具片段不唯一：' + search.slice(0, 100));
  return source.slice(0, first) + replacement + source.slice(first + search.length);
}
function stepRun(step) { return typeof step.run === 'string' ? step.run : ''; }
function stepCondition(step) { return typeof step.if === 'string' ? step.if.trim() : ''; }

// CR-33 专用接线约束：通用 check-workflow.mjs 不认识这些步骤，因此单独守门。
function gateProblems(yamlText) {
  const doc = parseWorkflowYaml(yamlText, 'release-wiring-fixture.yml');
  const problems = [];
  const testSteps = doc.jobs?.test?.steps || [];
  const buildSteps = doc.jobs?.build?.steps || [];
  const libIdx = testSteps.findIndex((s) => stepRun(s).includes('cargo test --lib'));
  const macIdx = testSteps.findIndex((s) => stepRun(s).includes('scripts/run-update-tests.mjs'));
  if (macIdx === -1) problems.push('macOS test job 未运行统一自更新门禁 scripts/run-update-tests.mjs');
  else {
    const step = testSteps[macIdx]; const run = stepRun(step);
    if (!/(?:^|\s)node scripts\/run-update-tests\.mjs(?:\s|$)/.test(run)) problems.push('macOS 门禁必须直接调用 node scripts/run-update-tests.mjs');
    if (/--(?:groups|rust-targets|list|help)\b/.test(run)) problems.push('macOS CI 不得传局部筛选参数冒充完整门禁');
    if (!run.includes('set -euo pipefail')) problems.push('macOS 自更新门禁步骤缺少 set -euo pipefail');
    if (libIdx === -1 || macIdx <= libIdx) problems.push('完整自更新门禁必须位于现有 Rust library tests 之后');
  }
  const macAssertIdx = buildSteps.findIndex((s) => stepCondition(s) === "runner.os == 'macOS'" && stepRun(s).includes('package-contract.mjs'));
  const winAssertIdx = buildSteps.findIndex((s) => stepCondition(s) === "runner.os == 'Windows'" && stepRun(s).includes('package-contract.mjs'));
  const buildIdx = buildSteps.findIndex((s) => stepRun(s).includes('scripts/build-release.mjs'));
  const winIdx = buildSteps.findIndex((s) => stepRun(s).includes('scripts/run-update-tests.mjs'));
  if (winIdx === -1) problems.push('Windows 原生构建 job 未运行更新门禁（无法覆盖 Windows 进程/替换测试）');
  else {
    const step = buildSteps[winIdx]; const run = stepRun(step);
    if (stepCondition(step) !== "matrix.platform == 'windows-x64' && runner.os == 'Windows'") problems.push('Windows 更新门禁只能运行在 windows-x64 runner');
    if (!/(?:^|\s)node scripts\/run-update-tests\.mjs --groups=rust(?:\s|$)/.test(run)) problems.push('Windows job 必须以 --groups=rust 执行 Rust 原生更新门禁');
    if (!run.includes('set -euo pipefail')) problems.push('Windows 自更新门禁步骤缺少 set -euo pipefail');
    if (winAssertIdx === -1 || winIdx <= winAssertIdx) problems.push('Windows 更新门禁必须位于 Windows 架构断言之后');
    if (buildIdx === -1 || winIdx >= buildIdx) problems.push('Windows 更新门禁必须位于构建/打包之前，失败时不得产出发布包');
  }
  if (macAssertIdx === -1 || buildIdx === -1) problems.push('既有 build 架构断言/打包步骤缺失，无法确认门禁顺序');
  if (buildIdx !== -1 && String(buildSteps[buildIdx].shell ?? '').trim() !== 'bash') {
    problems.push('Windows 打包步骤必须显式使用 shell: bash（默认 pwsh 无法执行 set -euo pipefail）');
  }
  return problems;
}
function removeNamedStep(yamlText, name) {
  const marker = '      - name: ' + name + '\n';
  const start = yamlText.indexOf(marker);
  assert.notEqual(start, -1, '测试夹具未找到步骤：' + name);
  assert.equal(yamlText.indexOf(marker, start + marker.length), -1, '步骤名必须唯一：' + name);
  const rest = yamlText.slice(start + marker.length);
  const nextStep = rest.indexOf('\n      - name: ');
  const nextJobMatch = /\n  [A-Za-z0-9_-]+:\n/.exec(rest);
  const nextJob = nextJobMatch ? nextJobMatch.index : -1;
  let end;
  if (nextStep !== -1 && (nextJob === -1 || nextStep < nextJob)) end = nextStep;
  else end = nextJob;
  if (end === -1) end = rest.length;
  return yamlText.slice(0, start) + rest.slice(end);
}

test('真实 release.yml：通用发布门禁通过，且 macOS 全量入口与 Windows 原生 rust 门禁都在 publish 的依赖链上', () => {
  const summary = validateReleaseWorkflow(BASELINE, { sourceName: WORKFLOW_PATH });
  assert.equal(summary.ok, true);
  assert.deepEqual(gateProblems(BASELINE), []);
  assert.deepEqual(summary.publishNeeds, ['validate', 'test', 'build']);
  const lines = []; assert.equal(runCli(['--repo', ROOT], { stdout: (l) => lines.push(l), stderr: (l) => lines.push(l) }), 0);
  assert.ok(lines.some((l) => l.includes('OK')), '真实 workflow 的发布静态门禁 CLI 必须通过');
  const doc = parseWorkflowYaml(BASELINE, 'release.yml');
  const mac = doc.jobs.test.steps.find((s) => stepRun(s).includes('scripts/run-update-tests.mjs'));
  assert.ok(mac && mac['run'].includes('node scripts/run-update-tests.mjs'));
  const win = doc.jobs.build.steps.find((s) => stepRun(s).includes('scripts/run-update-tests.mjs'));
  assert.ok(win && win['run'].includes('--groups=rust'));
  for (const job of ['validate', 'test', 'build', 'publish']) {
    const text = JSON.stringify(doc.jobs[job]);
    if (job === 'publish') assert.ok(text.includes('secrets.GITHUB_TOKEN'));
    else assert.equal(text.includes('secrets.'), false, '非 publish job 不得引用 secrets: ' + job);
  }
});

test('负例：删除 macOS 全量门禁、改成局部 groups、删除 Windows 门禁或挪到打包后都必须被接线检查抓住', () => {
  const missingMac = removeNamedStep(BASELINE, MAC_STEP);
  assert.equal(validateReleaseWorkflow(missingMac, { sourceName: 'missing-mac.yml' }).ok, true, '既有通用校验不负责新增门禁，因此需要 CR-33 专用接线层');
  assert.ok(gateProblems(missingMac).some((p) => p.includes('macOS test job 未运行统一自更新门禁')));

  const partial = replaceOnce(BASELINE, '          node scripts/run-update-tests.mjs\n', '          node scripts/run-update-tests.mjs --groups=docs\n');
  assert.equal(validateReleaseWorkflow(partial, { sourceName: 'partial.yml' }).ok, true);
  assert.ok(gateProblems(partial).some((p) => p.includes('不得传局部筛选参数')));

  const missingBash = replaceOnce(BASELINE, '      - name: Build and package release zip\n        shell: bash\n', '      - name: Build and package release zip\n');
  assert.ok(gateProblems(missingBash).some((p) => p.includes('shell: bash')), '打包步骤缺少 shell: bash 必须被接线检查拒绝');

  const missingWin = removeNamedStep(BASELINE, WIN_STEP);
  assert.equal(validateReleaseWorkflow(missingWin, { sourceName: 'missing-win.yml' }).ok, true);
  assert.ok(gateProblems(missingWin).some((p) => p.includes('Windows 原生构建 job 未运行更新门禁')));

  const winStart = BASELINE.indexOf('      - name: ' + WIN_STEP + '\n');
  const nextBuildStep = BASELINE.indexOf('      - name: Build and package release zip\n', winStart);
  assert.ok(winStart > 0 && nextBuildStep > winStart);
  const winBlock = BASELINE.slice(winStart, nextBuildStep);
  assert.ok(winBlock.includes('--groups=rust'));
  const afterBuild = '      - name: After build misplaced gate\n        if: false\n        run: echo noop\n';
  const moved = BASELINE.slice(0, winStart) + BASELINE.slice(nextBuildStep);
  const uploadAt = moved.indexOf('      - name: Upload package artifact\n');
  assert.ok(uploadAt > 0);
  const movedGateAfterBuild = moved.slice(0, uploadAt) + winBlock + moved.slice(uploadAt);
  assert.ok(movedGateAfterBuild.indexOf(winBlock) > movedGateAfterBuild.indexOf('      - name: Build and package release zip\n'));
  const movedProblems = gateProblems(movedGateAfterBuild);
  assert.ok(movedProblems.some((p) => p.includes('位于构建/打包之前')), '挪到打包之后必须被拒绝：' + movedProblems.join('; '));
  assert.ok(validateReleaseWorkflow(movedGateAfterBuild, { sourceName: 'moved-win.yml' }).ok, '通用校验不会替 CR-33 检查新步骤顺序');
  assert.ok(afterBuild.length > 0);
});

function runRunner(args) {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'dsh-gate-list-'));
  try {
    const out = path.join(dir, 'out.log');
    const fd = fs.openSync(out, 'w');
    let res;
    try { res = spawnSync(process.execPath, [RUNNER_PATH, ...args], { cwd: ROOT, stdio: ['ignore', fd, fd], encoding: 'utf8', timeout: 30000, windowsHide: true }); } finally { fs.closeSync(fd); }
    return { status: res.status, error: res.error, output: fs.readFileSync(out, 'utf8').replace(/\x1b\[[0-9;]*m/g, '') };
  } finally { fs.rmSync(dir, { recursive: true, force: true }); }
}

test('统一入口自动发现：Rust update_* 与全部纯 Node 测试（含发布脚本与本文件）进入列表，UI 浏览器测试独立分组', () => {
  const listed = runRunner(['--list']);
  assert.equal(listed.error, undefined); assert.equal(listed.status, 0, listed.output);
  const nodeLine = listed.output.split(/\r?\n/).find((l) => l.startsWith('nodeTests='));
  assert.ok(nodeLine, '缺少 nodeTests 发现输出');
  const nodeFiles = nodeLine.slice('nodeTests='.length).split(',');
  for (const required of [
    'tests/release-validate.test.mjs', 'tests/release-packaging.test.mjs', 'tests/release-notes.test.mjs', 'tests/release-publish.test.mjs',
    'tests/release-workflow.test.mjs', 'tests/release-gates.test.mjs', 'tests/build-release-preflight.test.mjs',
    'tests/launcher-update-client.test.mjs', 'tests/launcher-update-settings.test.mjs', 'tests/launcher-update-view.test.mjs',
  ]) assert.ok(nodeFiles.includes(required), '统一入口缺少 Node 测试：' + required);
  assert.equal(nodeFiles.includes('tests/update-ui-integration.test.mjs'), false, 'UI 浏览器测试不得混入纯 Node 列表以免被当作已跑');
  assert.ok(listed.output.includes('rustTarget=update_commit platform=any applies=true'));
  const windowsApplies = process.platform === 'win32';
  assert.ok(listed.output.includes(`rustTarget=update_recovery_supervisor_windows platform=windows applies=${windowsApplies}`), 'Windows 目标适用性必须与当前主机平台一致');
  assert.ok(listed.output.includes(`rustTarget=update_transaction platform=unix applies=${!windowsApplies}`), 'Unix 目标适用性必须与当前主机平台一致');
  // 当前 CR-26/27 的真实 dsh/矩阵测试尚未实现：发现器只能列出现有 update_*，不能谎报两项已存在。
  if (!fs.existsSync(path.join(ROOT, 'tests', 'update_dsh_integration.rs'))) assert.equal(listed.output.includes('rustTarget=update_dsh_integration'), false);
  if (!fs.existsSync(path.join(ROOT, 'tests', 'update_config_matrix.rs'))) assert.equal(listed.output.includes('rustTarget=update_config_matrix'), false);
  const help = runRunner(['--help']);
  assert.equal(help.status, 0, help.output); assert.match(help.output, /--groups=rust,node,browser,docs/);
});
