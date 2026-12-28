#!/usr/bin/env node
// scripts/run-update-tests.mjs — CR-33 启动器自更新统一验证入口（零第三方依赖）。
// 默认完整运行 rust / node / browser / docs 四组；--groups 或 --rust-targets 仅用于局部迭代，输出会明确标为部分运行。
// 不联网安装工具、不忽略失败、不把平台不适用或环境缺失计为通过。
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { spawnSync } from 'node:child_process';
import { fileURLToPath } from 'node:url';

const ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');
const ALL_GROUPS = ['rust', 'node', 'browser', 'docs'];
const UI_TEST = 'tests/update-ui-integration.test.mjs';
const USAGE = [
  '用法：node scripts/run-update-tests.mjs [--groups=rust,node,browser,docs] [--rust-targets=update_api,update_links] [--list] [--help]',
  '  （无参数）          运行全部组：Rust fmt/clippy/库单测/自动发现的 tests/update_*.rs、全部 Node 测试（除 UI 集成）、无头 Chrome UI 集成、文档检查。',
  '  --groups=<列表>     仅运行指定组。局部运行不代表完整门禁通过。',
  '  --rust-targets=...  仅运行指定 Rust 更新集成目标（逗号分隔、不带 .rs）；仍执行 rust 的 fmt/clippy/lib。',
  '  --list              只列出发现的目标与组，不执行测试。',
  '  --help              显示帮助。',
  '环境：CHROME_PATH 可覆盖浏览器发现；本脚本不执行 npm ci、不下载任何工具。',
  '完整运行需要 Node >=24、cargo/rustc、rustfmt、clippy、web/node_modules 与可启动的 Chrome/Chromium/Edge。',
].join('\n');

function parseArgs(argv) {
  const opts = { groups: [...ALL_GROUPS], partial: false, rustTargets: null, list: false, help: false };
  for (const arg of argv) {
    if (arg === '--help' || arg === '-h') { opts.help = true; continue; }
    if (arg === '--list') { opts.list = true; continue; }
    if (arg.startsWith('--groups=')) {
      const groups = arg.slice('--groups='.length).split(',').map((s) => s.trim()).filter(Boolean);
      if (groups.length === 0 || groups.some((g) => !ALL_GROUPS.includes(g))) throw new Error('未知或空的 --groups：' + arg + '；可选 ' + ALL_GROUPS.join(','));
      opts.groups = [...new Set(groups)]; opts.partial = true; continue;
    }
    if (arg.startsWith('--rust-targets=')) {
      const targets = arg.slice('--rust-targets='.length).split(',').map((s) => s.trim()).filter(Boolean);
      if (targets.length === 0) throw new Error('--rust-targets 不能为空');
      opts.rustTargets = [...new Set(targets)]; opts.partial = true; continue;
    }
    throw new Error('未知参数：' + arg);
  }
  if (opts.partial && !opts.list) opts.partial = true;
  return opts;
}

function discoverUpdateTargets() {
  const dir = path.join(ROOT, 'tests');
  return fs.readdirSync(dir).filter((name) => /^update_.*\.rs$/.test(name)).sort().map((name) => {
    const source = fs.readFileSync(path.join(dir, name), 'utf8');
    const head = source.split(/\r?\n/).slice(0, 8).join('\n');
    let platform = 'any';
    if (/^#!\[cfg\(unix\)\]/m.test(head)) platform = 'unix';
    if (/^#!\[cfg\(windows\)\]/m.test(head)) platform = 'windows';
    return { target: name.replace(/\.rs$/, ''), file: 'tests/' + name, platform };
  });
}
function platformApplies(platform) { return platform === 'any' || (platform === 'windows' && process.platform === 'win32') || (platform === 'unix' && process.platform !== 'win32'); }
function discoverNodeTests() {
  return fs.readdirSync(path.join(ROOT, 'tests')).filter((name) => name.endsWith('.test.mjs') && name !== 'update-ui-integration.test.mjs').sort().map((name) => 'tests/' + name);
}

const tmpRoot = fs.mkdtempSync(path.join(os.tmpdir(), 'dsh-update-gates-'));
let logIndex = 0;
const results = [];
const record = (group, name, status, extra = {}) => { results.push({ group, name, status, ...extra }); const tag = status.padEnd(14); console.log('[' + tag + '] ' + group + ' / ' + name + (extra.summary ? ' — ' + extra.summary : '') + (extra.exitCode !== undefined && extra.exitCode !== null && status !== 'NOT_APPLICABLE' ? ' (exit ' + extra.exitCode + ')' : '')); };

// 子进程输出写临时文件而非匿名管道：受限 Windows 会话里 Node 创建 pipes 会被拒绝；文件 stdio 在普通本机/CI 同样可用。
function run(command, args, options = {}) {
  const logFile = path.join(tmpRoot, String(++logIndex).padStart(3, '0') + '-' + command.replace(/[^a-zA-Z0-9_.-]/g, '_') + '.log');
  const fd = fs.openSync(logFile, 'w');
  let res;
  try {
    // Windows 上 npm 是 .cmd，只能经 shell；整条命令作为字符串传给 shell，避免 Node 对 shell+args 的弃用告警。
    res = options.shellLine
      ? spawnSync(options.shellLine, { cwd: ROOT, env: { ...process.env }, encoding: 'utf8', stdio: ['ignore', fd, fd], windowsHide: true, shell: true })
      : spawnSync(command, args, { cwd: ROOT, env: { ...process.env }, encoding: 'utf8', stdio: ['ignore', fd, fd], windowsHide: true });
  } finally { fs.closeSync(fd); }
  let output = '';
  try { output = fs.readFileSync(logFile, 'utf8').replace(/\x1b\[[0-9;]*m/g, ''); } catch {}
  return { status: res.status, signal: res.signal, error: res.error, output, label: command + ' ' + args.join(' ') };
}
function tail(text, max = 7000) { return text.length > max ? '…（仅显示末尾）\n' + text.slice(-max) : text; }
function failureDetail(r) { return r.error ? 'spawn error: ' + r.error.message : 'signal=' + String(r.signal); }
function printFailure(r) {
  console.log('  命令：' + r.label);
  if (r.error) console.log('  子进程错误：' + r.error.message);
  if (r.signal) console.log('  信号：' + r.signal);
  if (r.output && r.output.trim()) console.log(tail(r.output).split(/\r?\n/).map((l) => '  | ' + l).join('\n'));
}
function parseCargo(output) {
  const matches = [...output.matchAll(/test result: (?:ok|FAILED)\. (\d+) passed; (\d+) failed; (\d+) ignored; (\d+) measured; (\d+) filtered out/g)];
  if (matches.length === 0) return null;
  const m = matches[matches.length - 1];
  return { passed: Number(m[1]), failed: Number(m[2]), ignored: Number(m[3]), filteredOut: Number(m[5]) };
}
function parseNodeSummary(output) {
  const read = (label) => { const m = output.match(new RegExp('ℹ ' + label + ' (\\d+)')); return m ? Number(m[1]) : null; };
  return { tests: read('tests'), pass: read('pass'), fail: read('fail'), skipped: read('skipped'), cancelled: read('cancelled') };
}

function runRust(opts) {
  const discovered = discoverUpdateTargets();
  let targets = discovered;
  if (opts.rustTargets) {
    const names = new Set(discovered.map((t) => t.target));
    const unknown = opts.rustTargets.filter((t) => !names.has(t));
    if (unknown.length) throw new Error('未知 Rust 更新集成目标：' + unknown.join(', ') + '；已发现 ' + [...names].join(', '));
    const wanted = new Set(opts.rustTargets);
    targets = discovered.filter((t) => wanted.has(t.target));
  }

  const fmtProbe = run('cargo', ['fmt', '--version']);
  if (fmtProbe.error || fmtProbe.status !== 0) {
    record('rust', 'rustfmt --check', 'ENV_GAP', { exitCode: fmtProbe.status, detail: failureDetail(fmtProbe) + '；当前工具链缺 rustfmt（脚本不联网安装，不声称已格式化检查）' });
    printFailure(fmtProbe);
  } else {
    const r = run('cargo', ['fmt', '--all', '--', '--check']);
    if (!r.error && r.status === 0) record('rust', 'rustfmt --check', 'PASS', { exitCode: 0 });
    else { record('rust', 'rustfmt --check', 'FAIL', { exitCode: r.status, detail: failureDetail(r) }); printFailure(r); }
  }
  const clippyProbe = run('cargo', ['clippy', '--version']);
  if (clippyProbe.error || clippyProbe.status !== 0) {
    record('rust', 'cargo clippy --offline --all-targets -- -D warnings', 'ENV_GAP', { exitCode: clippyProbe.status, detail: failureDetail(clippyProbe) + '；当前工具链缺 clippy（脚本不联网安装，不声称已通过）' });
    printFailure(clippyProbe);
  } else {
    console.log('[RUN           ] rust / cargo clippy --offline --all-targets -- -D warnings');
    const r = run('cargo', ['clippy', '--offline', '--all-targets', '--', '-D', 'warnings']);
    if (!r.error && r.status === 0) record('rust', 'cargo clippy --offline --all-targets -- -D warnings', 'PASS', { exitCode: 0 });
    else { record('rust', 'cargo clippy --offline --all-targets -- -D warnings', 'FAIL', { exitCode: r.status, detail: failureDetail(r) }); printFailure(r); }
  }

  console.log('[RUN           ] rust / cargo test --offline --lib');
  let lib = run('cargo', ['test', '--offline', '--lib', '--', '--test-threads=1']);
  let counts = parseCargo(lib.output);
  if (!lib.error && lib.status === 0 && counts && counts.passed > 0 && counts.failed === 0) record('rust', 'cargo test --offline --lib', 'PASS', { exitCode: 0, summary: 'passed=' + counts.passed + ' failed=' + counts.failed + ' ignored=' + counts.ignored, counts });
  else { record('rust', 'cargo test --offline --lib', 'FAIL', { exitCode: lib.status, detail: counts ? 'no tests executed or failures' : failureDetail(lib) }); printFailure(lib); }

  for (const t of targets) {
    if (!platformApplies(t.platform)) {
      record('rust', t.target, 'NOT_APPLICABLE', { summary: t.file + ' 顶层 #![cfg(' + t.platform + ')]，当前 ' + process.platform + ' 不运行；计入平台限制，不计通过' });
      continue;
    }
    console.log('[RUN           ] rust / cargo test --offline --test ' + t.target);
    const r = run('cargo', ['test', '--offline', '--test', t.target, '--', '--test-threads=1']);
    const c = parseCargo(r.output);
    if (!r.error && r.status === 0 && c && c.passed > 0 && c.failed === 0) {
      record('rust', t.target, 'PASS', { exitCode: 0, summary: 'passed=' + c.passed + ' failed=' + c.failed + ' ignored=' + c.ignored + (c.ignored > 0 ? '（ignored 为源码中既有的 #[ignore]，未执行，不计通过）' : ''), counts: c });
    } else {
      record('rust', t.target, 'FAIL', { exitCode: r.status, detail: c ? '0 个测试执行或存在失败' : failureDetail(r) });
      printFailure(r);
    }
  }
}

function runNodeGroup() {
  const files = discoverNodeTests();
  if (!files.includes(UI_TEST)) { /* UI 由 browser 组独立执行，避免 Node 单测替身冒充浏览器 */ }
  console.log('[RUN           ] node / node:test（' + files.length + ' 个文件，含发布门禁）');
  const r = run(process.execPath, ['--test', '--test-isolation=none', '--test-concurrency=1', ...files]);
  const s = parseNodeSummary(r.output);
  if (!r.error && r.status === 0 && s.tests > 0 && s.fail === 0 && s.pass > 0 && s.cancelled === 0) record('node', 'node:test 全部纯 Node 测试（含发布脚本/门禁）', 'PASS', { exitCode: 0, summary: 'tests=' + s.tests + ' pass=' + s.pass + ' skipped=' + s.skipped + ' cancelled=' + s.cancelled, counts: s });
  else {
    // 既有发布测试会自行 spawnSync git / node CLI；受限 Windows 沙箱拒绝匿名管道时是环境缺口，不是断言失败或通过。
    const envDenied = /(?:spawnSync|spawn)[^\r\n]*EPERM/.test(r.output);
    record('node', 'node:test 全部纯 Node 测试（含发布脚本/门禁）', envDenied ? 'ENV_GAP' : 'FAIL', { exitCode: r.status, detail: envDenied ? '既有测试的子进程管道被当前主机会话拒绝（EPERM）；需在普通终端或 CI 重跑，不能记为通过' : failureDetail(r), counts: s });
    printFailure(r);
  }
}

function runBrowserGroup() {
  if (!fs.existsSync(path.join(ROOT, 'web', 'node_modules'))) {
    record('browser', '构建当前前端并运行无头 Chrome CDP UI 集成', 'ENV_GAP', { detail: '缺少 web/node_modules；先在正常网络环境执行 npm --prefix web ci（本脚本不联网安装）' });
    return;
  }
  const npm = process.platform === 'win32' ? 'npm.cmd' : 'npm';
  console.log('[RUN           ] browser / npm --prefix web run build');
  const build = process.platform === 'win32' ? run(npm, ['--prefix', 'web', 'run', 'build'], { shellLine: 'npm --prefix web run build' }) : run(npm, ['--prefix', 'web', 'run', 'build']);
  if (build.error || build.status !== 0) {
    record('browser', 'npm --prefix web run build', 'FAIL', { exitCode: build.status, detail: failureDetail(build) }); printFailure(build);
    record('browser', 'Chrome CDP UI 集成（tests/update-ui-integration.test.mjs）', 'FAIL', { detail: '当前前端构建失败，未执行浏览器测试（非通过、不忽略）' });
    return;
  }
  record('browser', 'npm --prefix web run build', 'PASS', { exitCode: 0, summary: '当前源码已重建 web/dist' });
  console.log('[RUN           ] browser / Chrome headless CDP tests/update-ui-integration.test.mjs');
  const r = run(process.execPath, ['--test', '--test-isolation=none', '--test-concurrency=1', UI_TEST]);
  const s = parseNodeSummary(r.output);
  if (!r.error && r.status === 0 && s.tests >= 6 && s.fail === 0 && s.cancelled === 0) record('browser', 'Chrome CDP UI 集成（tests/update-ui-integration.test.mjs）', 'PASS', { exitCode: 0, summary: 'tests=' + s.tests + ' pass=' + s.pass + ' skipped=' + s.skipped, counts: s });
  else {
    const envMissing = /UI_BROWSER_UNAVAILABLE|spawn EPERM|OpenProcess: 拒绝访问|platform_channel\.cc.*拒绝访问|EPERM/.test(r.output);
    const status = envMissing ? 'ENV_GAP' : 'FAIL';
    record('browser', 'Chrome CDP UI 集成（tests/update-ui-integration.test.mjs）', status, { exitCode: r.status, detail: status === 'ENV_GAP' ? '浏览器不可启动或受环境限制；不计通过' : '浏览器集成断言失败' });
    printFailure(r);
  }
}

function checkDocsFile(relFile) {
  const full = path.join(ROOT, relFile);
  const errors = [];
  if (!fs.existsSync(full)) return ['文件不存在'];
  const lines = fs.readFileSync(full, 'utf8').split(/\r?\n/);
  let fence = false; let fenceStart = -1;
  for (let i = 0; i < lines.length; i++) {
    const line = lines[i];
    if (/^\s*(```|~~~)/.test(line)) {
      if (!fence) { fence = true; fenceStart = i + 1; } else { fence = false; fenceStart = -1; }
      continue;
    }
    if (fence) continue;
    // 去掉行内代码，避免把示例字符串当作真实链接。
    const prose = line.replace(/`[^`]*`/g, '');
    const targets = [];
    for (const m of prose.matchAll(/!?\[[^\]]*\]\(([^)]+)\)/g)) {
      let target = m[1].trim();
      if (target.startsWith('<') && target.includes('>')) target = target.slice(1, target.indexOf('>'));
      else target = target.split(/\s+/)[0];
      targets.push(target);
    }
    for (const target of targets) {
      if (!target || target.startsWith('#') || /^[a-zA-Z][a-zA-Z0-9+.-]*:/.test(target) || target.startsWith('//')) continue;
      const clean = target.split('#')[0].split('?')[0];
      if (!clean) continue;
      let decoded; try { decoded = decodeURIComponent(clean); } catch { decoded = clean; }
      const resolved = decoded.startsWith('/') ? path.join(ROOT, decoded) : path.resolve(path.dirname(full), decoded);
      if (!fs.existsSync(resolved)) errors.push((i + 1) + ' 行链接目标不存在：' + target);
    }
  }
  if (fence) errors.push(fenceStart + ' 行开始的代码围栏未闭合');
  return errors;
}
function runDocsGroup() {
  const files = ['README.md', 'docs/TESTING.md', 'docs/SELF_UPDATE.md', 'docs/UPDATE_PROGRESS.md', 'docs/RELEASING.md', 'docs/close-behavior-acceptance.md'].filter((f) => fs.existsSync(path.join(ROOT, f)));
  const errors = [];
  for (const file of files) for (const e of checkDocsFile(file)) errors.push(file + ': ' + e);
  const required = ['docs/TESTING.md', 'scripts/run-update-tests.mjs', 'tests/update-ui-integration.test.mjs', 'tests/release-gates.test.mjs', 'web/package.json', '.github/workflows/release.yml'];
  for (const f of required) if (!fs.existsSync(path.join(ROOT, f))) errors.push('缺少约定产物：' + f);
  if (errors.length) { record('docs', '文档本地链接/代码围栏与约定产物', 'FAIL', { detail: errors.join('; ') }); for (const e of errors) console.log('  | ' + e); }
  else record('docs', '文档本地链接/代码围栏与约定产物', 'PASS', { summary: '扫描 ' + files.length + ' 个文档，全部本地链接存在、围栏闭合' });
}

function printToolVersions() {
  console.log('环境：' + process.platform + ' ' + process.arch + ' · Node ' + process.version + ' · ' + ROOT);
  for (const [cmd, args] of [['cargo', ['--version']], ['rustc', ['--version']], ['cargo', ['fmt', '--version']], ['cargo', ['clippy', '--version']], ['npm', ['--version']]]) {
    const r = process.platform === 'win32' && cmd === 'npm' ? run(cmd, args, { shellLine: 'npm --version' }) : run(cmd, args);
    const line = r.output.split(/\r?\n/).find((l) => l.trim()) || (r.error ? '不可用：' + r.error.code : '不可用（exit ' + r.status + '）');
    console.log('  ' + cmd + ' ' + args.join(' ') + ' → ' + line.trim());
  }
  if (process.env.CHROME_PATH) console.log('  CHROME_PATH=' + process.env.CHROME_PATH);
}

function main() {
  let opts;
  try { opts = parseArgs(process.argv.slice(2)); } catch (err) { console.error('[用法错误] ' + err.message + '\n' + USAGE); return 2; }
  if (opts.help) { console.log(USAGE); return 0; }
  const targetDiscovery = discoverUpdateTargets();
  if (opts.list) {
    console.log('groups=' + ALL_GROUPS.join(','));
    console.log('nodeTests=' + discoverNodeTests().join(','));
    for (const t of targetDiscovery) console.log('rustTarget=' + t.target + ' platform=' + t.platform + ' applies=' + platformApplies(t.platform));
    return 0;
  }
  if (opts.rustTargets) { const names = new Set(targetDiscovery.map((t) => t.target)); const unknown = opts.rustTargets.filter((t) => !names.has(t)); if (unknown.length) { console.error('未知 Rust 目标：' + unknown.join(', ')); return 2; } }
  try {
    printToolVersions();
    console.log('执行组：' + opts.groups.join(',') + (opts.partial ? '（局部/筛选运行：仅作迭代，不代表完整门禁通过）' : '（完整门禁）'));
    if (opts.groups.includes('rust')) runRust(opts);
    if (opts.groups.includes('node')) runNodeGroup();
    if (opts.groups.includes('browser')) runBrowserGroup();
    if (opts.groups.includes('docs')) runDocsGroup();
  } catch (err) {
    console.error('[运行器错误] ' + (err && err.stack || err));
    return 1;
  } finally {
    try { fs.rmSync(tmpRoot, { recursive: true, force: true }); } catch {}
  }
  const count = (s) => results.filter((r) => r.status === s).length;
  const pass = count('PASS'), fail = count('FAIL'), envGap = count('ENV_GAP'), notApplicable = count('NOT_APPLICABLE');
  const cargoCounts = results.filter((r) => r.counts && r.group === 'rust').reduce((a, r) => ({ passed: a.passed + r.counts.passed, failed: a.failed + r.counts.failed, ignored: a.ignored + r.counts.ignored }), { passed: 0, failed: 0, ignored: 0 });
  console.log('\n=== 更新验证汇总 ===');
  console.log('PASS=' + pass + ' FAIL=' + fail + ' ENV_GAP=' + envGap + ' NOT_APPLICABLE=' + notApplicable + ' · Rust tests: passed=' + cargoCounts.passed + ' failed=' + cargoCounts.failed + ' ignored=' + cargoCounts.ignored);
  if (notApplicable > 0) console.log('平台限制：有 ' + notApplicable + ' 个目标不在当前平台运行，未计通过；需在对应平台 CI/真机补验。');
  const ignored = results.filter((r) => r.counts && r.counts.ignored > 0).map((r) => r.name + ' ignored=' + r.counts.ignored);
  if (ignored.length) console.log('既有源码忽略测试（未执行、不计通过）：' + ignored.join('；'));
  if (opts.partial) console.log('注意：本次为局部/筛选运行（groups=' + opts.groups.join(',') + (opts.rustTargets ? '; rustTargets=' + opts.rustTargets.join(',') : '') + '），不能作为完整门禁通过记录。');
  console.log(fail === 0 && envGap === 0 ? '结果：' + (opts.partial ? '所选范围通过（完整门禁未运行）' : '本次完整入口通过') : '结果：未通过（FAIL=' + fail + ' ENV_GAP=' + envGap + '），失败/缺口未忽略');
  return fail === 0 && envGap === 0 ? 0 : 1;
}

process.exitCode = main();
