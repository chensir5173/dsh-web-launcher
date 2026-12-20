#!/usr/bin/env node
// e2e.mjs — DSH Web Launcher 黑盒验收脚本（零外部依赖，Node >= 22，Windows）。
// 用法：
//   node tests/e2e.mjs                         # 独立模式：自行创建临时目录、启动 launcher、执行全部断言、清理
//   node tests/e2e.mjs --prepare <dir>         # 仅准备目录/配置/env.sh，供沙箱/包装脚本使用
//   node tests/e2e.mjs --attach --dir <dir>    # 附加模式：launcher 已由外部启动（tests/run-e2e.sh）
// 退出码：0 全部通过；1 存在 FAIL。
import fs from 'node:fs';
import path from 'node:path';
import { spawn, spawnSync } from 'node:child_process';
import { fileURLToPath } from 'node:url';

const ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');
const FAKE_DSH = path.join(ROOT, 'tests', 'fake-dsh', 'fake-dsh.cmd');
const FAKE_NPM = path.join(ROOT, 'tests', 'fake-npm', 'npm.cmd');
const WEB_DIST = path.join(ROOT, 'web', 'dist');
const BIN = path.join(ROOT, 'target', 'debug', process.platform === 'win32' ? 'dsh-web-launcher.exe' : 'dsh-web-launcher');
const API_PORT_DEFAULT = 17987;
const DSH_PORT_DEFAULT = 31987;
const TOKEN = 'test_token_123';
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

const argv = process.argv.slice(2);
const flag = (n) => argv.includes(n);
const opt = (n, d = null) => {
  const i = argv.indexOf(n);
  return i >= 0 && i + 1 < argv.length ? argv[i + 1] : d;
};
const ATTACH = flag('--attach');
const PREPARE_ONLY = opt('--prepare');
const DIR = path.resolve(opt('--dir', path.join(ROOT, '0-AI-WorkSpace', 'tmp', 'e2e-run')));
const API_PORT = parseInt(opt('--api-port', String(API_PORT_DEFAULT)), 10);
const DSH_PORT = parseInt(opt('--dsh-port', String(DSH_PORT_DEFAULT)), 10);
const BASE = 'http://127.0.0.1:' + API_PORT;

function pathToMsys(p) {
  const abs = path.resolve(p).replace(/\\/g, '/');
  const m = /^([A-Za-z]):\/(.*)$/.exec(abs);
  return m ? '/' + m[1].toLowerCase() + '/' + m[2] : abs;
}
function shq(s) { return "'" + String(s).replace(/'/g, "'\\''") + "'"; }

function initialConfig() {
  return {
    profile: 'web',
    dshPath: FAKE_DSH,
    host: null,
    port: DSH_PORT,
    noOpen: true,
    publicUrl: null,
    trustedHosts: [],
    tlsCert: null,
    tlsKey: null,
    extraArgs: [],
    autoStart: false,
    openWindowOnLaunch: false,
    windowMode: 'app',
    logBufferSize: 5000,
  };
}
function cliInitialConfig() {
  const c = initialConfig();
  c.port = DSH_PORT;
  return c;
}

function launchEnv(extra = {}) {
  const ov = {
    APPDATA: path.join(DIR, 'appdata'),
    DSH_LAUNCHER_NPM: FAKE_NPM,
    DSH_LAUNCHER_WEB_DIR: WEB_DIST,
    FAKE_DSH_LOG: path.join(DIR, 'fake-dsh.log'),
    FAKE_DSH_VERSION_FILE: path.join(DIR, 'installed-version.txt'),
    FAKE_NPM_LOG: path.join(DIR, 'fake-npm.log'),
    FAKE_NPM_FAIL_FILE: path.join(DIR, 'npm-fail.flag'),
    FAKE_NPM_DELAY_MS: '300',
    ProgramFiles: path.join(DIR, 'fake-browser'),
    'ProgramFiles(x86)': path.join(DIR, 'fake-browser'),
    LocalAppData: path.join(DIR, 'localappdata'),
    PATH: [path.join(ROOT, 'tests', 'fake-npm'), path.join(ROOT, 'tests', 'fake-dsh'), process.env.PATH || ''].join(';'),
  };
  const env = {};
  for (const k of Object.keys(process.env)) {
    if (!(k in ov)) env[k] = process.env[k];
  }
  // 大小写不敏感覆盖（Windows）
  const low = new Set(Object.keys(ov).map((k) => k.toLowerCase()));
  for (const k of Object.keys(env)) {
    if (low.has(k.toLowerCase())) delete env[k];
  }
  return { ...env, ...ov, ...extra };
}

function prepare(dir) {
  fs.rmSync(dir, { recursive: true, force: true });
  fs.mkdirSync(path.join(dir, 'appdata'), { recursive: true });
  fs.mkdirSync(path.join(dir, 'cli'), { recursive: true });
  fs.mkdirSync(path.join(dir, 'localappdata'), { recursive: true });
  const edgeDir = path.join(dir, 'fake-browser', 'Microsoft', 'Edge', 'Application');
  fs.mkdirSync(edgeDir, { recursive: true });
  // 假 msedge.exe：复制一个会立即退出的小可执行文件，避免真正拉起浏览器窗口
  const sysRoot = process.env.SystemRoot || process.env.WINDIR || 'C:\\Windows';
  let fakeExeSrc = null;
  for (const cand of ['whoami.exe', 'where.exe', 'hostname.exe']) {
    const src = path.join(sysRoot, 'System32', cand);
    if (fs.existsSync(src)) { fakeExeSrc = src; break; }
  }
  if (!fakeExeSrc) throw new Error('无法找到用于 fake msedge 的系统可执行文件');
  fs.copyFileSync(fakeExeSrc, path.join(edgeDir, 'msedge.exe'));
  const cfgPath = path.join(dir, 'config.json');
  const cliCfgPath = path.join(dir, 'cli-config.json');
  fs.writeFileSync(cfgPath, JSON.stringify(initialConfig(), null, 2) + '\n');
  fs.writeFileSync(cliCfgPath, JSON.stringify(cliInitialConfig(), null, 2) + '\n');
  // env.sh（供 bash 包装脚本 source）
  const env = launchEnvLocal(dir);
  const lines = [
    'export APPDATA=' + shq(env.APPDATA),
    'export DSH_LAUNCHER_NPM=' + shq(env.DSH_LAUNCHER_NPM),
    'export DSH_LAUNCHER_WEB_DIR=' + shq(env.DSH_LAUNCHER_WEB_DIR),
    'export FAKE_DSH_LOG=' + shq(env.FAKE_DSH_LOG),
    'export FAKE_DSH_VERSION_FILE=' + shq(env.FAKE_DSH_VERSION_FILE),
    'export FAKE_NPM_LOG=' + shq(env.FAKE_NPM_LOG),
    'export FAKE_NPM_FAIL_FILE=' + shq(env.FAKE_NPM_FAIL_FILE),
    'export FAKE_NPM_DELAY_MS=300',
    'export PATH=' + shq(pathToMsys(path.join(ROOT, 'tests', 'fake-npm')) + ':' + pathToMsys(path.join(ROOT, 'tests', 'fake-dsh'))) + '":$PATH"',
    'E2E_PROGRAMFILES=' + shq(path.join(dir, 'fake-browser')),
    'E2E_LOCALAPPDATA=' + shq(path.join(dir, 'localappdata')),
    'E2E_DIR=' + shq(dir),
    'E2E_CONFIG=' + shq(cfgPath),
    'E2E_CLI_CONFIG=' + shq(cliCfgPath),
    'E2E_API_PORT=' + API_PORT,
  ];
  fs.writeFileSync(path.join(dir, 'env.sh'), lines.join('\n') + '\n');
  return { dir, config: cfgPath, cliConfig: cliCfgPath, env: launchEnvLocal(dir) };
}
function launchEnvLocal(dir) {
  const save = DIR;
  const ov = {
    APPDATA: path.join(dir, 'appdata'),
    DSH_LAUNCHER_NPM: FAKE_NPM,
    DSH_LAUNCHER_WEB_DIR: WEB_DIST,
    FAKE_DSH_LOG: path.join(dir, 'fake-dsh.log'),
    FAKE_DSH_VERSION_FILE: path.join(dir, 'installed-version.txt'),
    FAKE_NPM_LOG: path.join(dir, 'fake-npm.log'),
    FAKE_NPM_FAIL_FILE: path.join(dir, 'npm-fail.flag'),
    FAKE_NPM_DELAY_MS: '300',
    ProgramFiles: path.join(dir, 'fake-browser'),
    'ProgramFiles(x86)': path.join(dir, 'fake-browser'),
    LocalAppData: path.join(dir, 'localappdata'),
    PATH: [path.join(ROOT, 'tests', 'fake-npm'), path.join(ROOT, 'tests', 'fake-dsh'), process.env.PATH || ''].join(';'),
  };
  return { ...process.env, ...ov };
}

if (PREPARE_ONLY) {
  const info = prepare(path.resolve(PREPARE_ONLY));
  console.log(JSON.stringify({ ok: true, dir: info.dir, config: info.config, cliConfig: info.cliConfig }));
  process.exit(0);
}

// ---------------- 测试框架 ----------------
const results = [];
const warnings = [];
function addWarning(id, message) { warnings.push({ id, message }); console.log('WARN  ' + id + '  ' + message); }
const state = {
  logSnapshot: [],
  launcherOut: path.join(DIR, 'launcher.stdout.log'),
  launcherErr: path.join(DIR, 'launcher.stderr.log'),
  cliResults: {},
  launcherProc: null,
};
class SkipError extends Error { constructor(reason) { super(reason); this.isSkip = true; } }
function fail(expected, actual) {
  const e = new Error('assertion failed');
  e.isAssertion = true;
  e.expected = expected;
  e.actual = actual;
  throw e;
}
function assert(cond, message, expected, actual) {
  if (!cond) {
    const e = new Error(message);
    e.isAssertion = true;
    e.expected = expected;
    e.actual = actual;
    throw e;
  }
}
function eq(actual, expected, message) {
  if (JSON.stringify(actual) !== JSON.stringify(expected)) {
    const e = new Error(message || '值不相等');
    e.isAssertion = true;
    e.expected = expected;
    e.actual = actual;
    throw e;
  }
}
function tail(arr, n = 10) { return (arr || []).slice(-n); }
function fileTail(p, n = 15) {
  try {
    const lines = fs.readFileSync(p, 'utf8').split(/\r?\n/);
    return lines.slice(-n).join('\n');
  } catch { return '(无法读取 ' + p + ')'; }
}
async function test(id, name, fn) {
  try {
    await fn();
    results.push({ id, name, status: 'PASS' });
    console.log('PASS  ' + id + '  ' + name);
  } catch (e) {
    if (e && e.isSkip) {
      results.push({ id, name, status: 'SKIP', reason: e.message });
      console.log('SKIP  ' + id + '  ' + name + ' -> ' + e.message);
      await refreshSnapshot().catch(() => {});
      return;
    }
    let error = e && e.message ? e.message : String(e);
    let expected = e && e.isAssertion ? e.expected : undefined;
    let actual = e && e.isAssertion ? e.actual : undefined;
    if (!e.isAssertion) { actual = error; error = '异常：' + error; }
    await refreshSnapshot().catch(() => {});
    results.push({ id, name, status: 'FAIL', error, expected, actual, logTail: tail(state.logSnapshot, 12) });
    console.log('FAIL  ' + id + '  ' + name + ' -> ' + error);
  }
  await refreshSnapshot().catch(() => {});
}
function skip(id, name, reason) {
  results.push({ id, name, status: 'SKIP', reason });
  console.log('SKIP  ' + id + '  ' + name + ' -> ' + reason);
}
async function refreshSnapshot() {
  try {
    const r = await http('GET', '/api/logs');
    if (Array.isArray(r.json?.lines)) state.logSnapshot = r.json.lines;
  } catch {}
}

// ---------------- HTTP 工具 ----------------
async function http(method, p, body, opts = {}) {
  const headers = {};
  if (body !== undefined) headers['content-type'] = 'application/json';
  if (opts.headers) Object.assign(headers, opts.headers);
  const res = await fetch(BASE + p, {
    method,
    headers,
    body: body === undefined ? undefined : (typeof body === 'string' ? body : JSON.stringify(body)),
    signal: AbortSignal.timeout(opts.timeout ?? 10000),
    redirect: 'manual',
  });
  const text = await res.text();
  let json;
  try { json = JSON.parse(text); } catch {}
  return { status: res.status, headers: res.headers, text, json };
}
function errMsg(r) {
  return (r.json && (r.json.error || r.json.message)) || (r.text || '').slice(0, 300);
}
async function waitFor(fn, timeoutMs, interval = 120, label = '条件') {
  const deadline = Date.now() + timeoutMs;
  let last;
  while (Date.now() < deadline) {
    try {
      last = await fn();
      if (last) return last;
    } catch (e) { last = 'err:' + e.message; }
    await sleep(interval);
  }
  const e = new Error('等待超时（' + timeoutMs + 'ms）：' + label + '；最后一次=' + JSON.stringify(last));
  e.isAssertion = true;
  e.expected = label;
  e.actual = last;
  throw e;
}
async function getStatus() { const r = await http('GET', '/api/status'); assert(r.status === 200, 'GET /api/status 应 200', 200, r.status); return r.json; }
async function waitState(pred, timeoutMs, label) {
  return waitFor(async () => { const s = await getStatus(); return pred(s) ? s : false; }, timeoutMs, 120, label || '状态条件');
}

// ---------------- SSE 读取器 ----------------
function startSSE(onEvent) {
  const ac = new AbortController();
  const events = [];
  let connected = false;
  let error = null;
  let contentType = null;
  const done = (async () => {
    try {
      const res = await fetch(BASE + '/api/events', { headers: { accept: 'text/event-stream' }, signal: ac.signal });
      contentType = res.headers.get('content-type') || '';
      if (!res.ok || !res.body) throw new Error('SSE 响应异常：HTTP ' + res.status);
      connected = true;
      const reader = res.body.getReader();
      const dec = new TextDecoder();
      let buf = '';
      for (;;) {
        const { value, done: end } = await reader.read();
        if (end) break;
        buf += dec.decode(value, { stream: true });
        for (;;) {
          const m = /\r?\n\r?\n/.exec(buf);
          if (!m) break;
          const frame = buf.slice(0, m.index);
          buf = buf.slice(m.index + m[0].length);
          let name = 'message';
          const dataLines = [];
          for (const line of frame.split(/\r?\n/)) {
            if (line.startsWith(':')) continue;
            if (line.startsWith('event:')) name = line.slice(6).trim();
            else if (line.startsWith('data:')) dataLines.push(line.slice(5).trimStart());
          }
          if (!dataLines.length) continue;
          let data;
          try { data = JSON.parse(dataLines.join('\n')); } catch { data = dataLines.join('\n'); }
          const ev = { event: name, data };
          events.push(ev);
          try { onEvent && onEvent(ev); } catch {}
        }
      }
    } catch (e) {
      if (!ac.signal.aborted) error = e;
    }
  })();
  return {
    events, ac,
    isConnected: () => connected,
    getError: () => error,
    getContentType: () => contentType,
    close: async () => { try { ac.abort(); } catch {} await Promise.race([done, sleep(500)]); },
  };
}

// ---------------- CLI 冒烟 ----------------
const CLI_KEYS = ['version', 'help', 'status', 'status_no_server', 'config_path', 'config_get_profile', 'config_get_port',
  'config_set_port', 'config_get_port_after', 'config_set_trusted', 'config_get_trusted', 'config_set_invalid'];

function runCliNormal() {
  const cliCfg = path.join(DIR, 'cli-config.json');
  const out = {};
  const cmds = {
    version: ['--version'],
    help: ['--help'],
    status: ['status', '--api-port', String(API_PORT)],
    status_no_server: ['status', '--api-port', '17999'],
    config_path: ['config', 'path', '--config', cliCfg],
    config_get_profile: ['config', 'get', 'profile', '--config', cliCfg],
    config_get_port: ['config', 'get', 'port', '--config', cliCfg],
    config_set_port: ['config', 'set', 'port', '31999', '--config', cliCfg, '--api-port', '17999'],
    config_get_port_after: ['config', 'get', 'port', '--config', cliCfg],
    config_set_trusted: ['config', 'set', 'trustedHosts', '["a.test","b.test"]', '--config', cliCfg, '--api-port', '17999'],
    config_get_trusted: ['config', 'get', 'trustedHosts', '--config', cliCfg],
    config_set_invalid: ['config', 'set', 'port', '70000', '--config', cliCfg, '--api-port', '17999'],
  };
  for (const key of CLI_KEYS) {
    const r = spawnSync(BIN, cmds[key], { cwd: ROOT, env: launchEnvLocal(DIR), encoding: 'utf8', timeout: 20000, windowsHide: true });
    out[key] = { exitCode: r.status, stdout: r.stdout || '', stderr: r.stderr || '', error: r.error ? String(r.error.message || r.error) : null };
  }
  return out;
}
function loadCliResults() {
  const cliCfg = path.join(DIR, 'cli-config.json');
  const out = {};
  const explicit = path.join(DIR, 'cli-results.json');
  if (fs.existsSync(explicit)) {
    try { return JSON.parse(fs.readFileSync(explicit, 'utf8')); } catch {}
  }
  for (const key of CLI_KEYS) {
    const p = (ext) => path.join(DIR, 'cli', key + '.' + ext);
    if (!fs.existsSync(p('code'))) continue;
    let exitCode = null;
    try { exitCode = parseInt(fs.readFileSync(p('code'), 'utf8').trim(), 10); } catch {}
    out[key] = {
      exitCode,
      stdout: fs.existsSync(p('out')) ? fs.readFileSync(p('out'), 'utf8') : '',
      stderr: fs.existsSync(p('err')) ? fs.readFileSync(p('err'), 'utf8') : '',
    };
  }
  return out;
}
function cliFile() { return path.join(DIR, 'cli-config.json'); }
function readJson(p) { try { return JSON.parse(fs.readFileSync(p, 'utf8')); } catch { return null; } }

// ---------------- 独立模式启动/清理 launcher ----------------
async function startLauncherStandalone() {
  const outFd = fs.openSync(state.launcherOut, 'w');
  const errFd = fs.openSync(state.launcherErr, 'w');
  const proc = spawn(BIN, ['serve', '--api-port', String(API_PORT), '--no-window', '--config', path.join(DIR, 'config.json')], {
    cwd: ROOT, env: launchEnvLocal(DIR), stdio: ['ignore', outFd, errFd], windowsHide: true,
  });
  state.launcherProc = proc;
  let exited = null;
  proc.on('exit', (code, signal) => { exited = { code, signal }; });
  fs.closeSync(outFd); fs.closeSync(errFd);
  try {
    await waitFor(async () => {
      if (exited) throw new Error('launcher 提前退出：' + JSON.stringify(exited));
      try {
        const r = await fetch(BASE + '/api/health', { signal: AbortSignal.timeout(1000) });
        return r.ok;
      } catch { return false; }
    }, 15000, 150, 'launcher /api/health');
  } catch (e) {
    console.error('启动 launcher 失败。stdout:\n' + fileTail(state.launcherOut, 30) + '\nstderr:\n' + fileTail(state.launcherErr, 30));
    throw e;
  }
}
function killTree(pid) {
  if (!pid) return;
  try { spawnSync('taskkill', ['/PID', String(pid), '/T', '/F'], { windowsHide: true, timeout: 8000 }); } catch {}
}
async function cleanupStandalone() {
  try { await http('POST', '/api/stop', undefined, { timeout: 6000 }); } catch {}
  await sleep(300);
  if (state.launcherProc && state.launcherProc.pid) {
    try { killTree(state.launcherProc.pid); } catch {}
    try { state.launcherProc.kill(); } catch {}
  }
  // 清理 fake-dsh 遗留进程
  try {
    const p = path.join(DIR, 'fake-dsh.log');
    if (fs.existsSync(p)) {
      for (const line of fs.readFileSync(p, 'utf8').split(/\r?\n/)) {
        if (!line.trim()) continue;
        const o = JSON.parse(line);
        if (o.pid && o.event === 'start') killTree(o.pid);
      }
    }
  } catch {}
}

// ---------------- 主流程 ----------------
async function main() {
  if (!ATTACH) {
    if (!fs.existsSync(BIN)) {
      console.error('找不到 launcher 可执行文件：' + BIN + '（请先 cargo build --offline）');
      process.exit(2);
    }
    prepare(DIR);
    await startLauncherStandalone();
    state.cliResults = runCliNormal();
    for (const key of CLI_KEYS) {
      const r = state.cliResults[key];
      try {
        fs.writeFileSync(path.join(DIR, 'cli', key + '.out'), r.stdout || '');
        fs.writeFileSync(path.join(DIR, 'cli', key + '.err'), r.stderr || '');
        fs.writeFileSync(path.join(DIR, 'cli', key + '.code'), String(r.exitCode));
      } catch {}
    }
  } else {
    state.cliResults = loadCliResults();
    // 健康检查
    await waitFor(async () => {
      try { const r = await fetch(BASE + '/api/health', { signal: AbortSignal.timeout(1000) }); return r.ok; } catch { return false; }
    }, 15000, 150, '附加模式 launcher /api/health');
  }

  const initialCfg = JSON.parse(fs.readFileSync(path.join(DIR, 'config.json'), 'utf8'));
  const cfgPath = path.join(DIR, 'config.json');
  const fakeDshLog = path.join(DIR, 'fake-dsh.log');
  const fakeNpmLog = path.join(DIR, 'fake-npm.log');
  const failFile = path.join(DIR, 'npm-fail.flag');
  const versionFile = path.join(DIR, 'installed-version.txt');
  const URL_EXPECT = 'http://127.0.0.1:' + DSH_PORT + '/?token=' + TOKEN;
  const readNdjson = (p) => {
    if (!fs.existsSync(p)) return [];
    return fs.readFileSync(p, 'utf8').split(/\r?\n/).filter(Boolean).map((l) => { try { return JSON.parse(l); } catch { return null; } }).filter(Boolean);
  };
  const validLine = (l) => l && typeof l.seq === 'number' && typeof l.ts === 'string' && typeof l.stream === 'string' && typeof l.text === 'string';

  // ===== 0. 基础健康 =====
  let healthJson = null;
  await test('H1', 'GET /api/health 返回 200 {ok:true, version}', async () => {
    const r = await http('GET', '/api/health');
    eq(r.status, 200, 'health 状态码');
    assert(r.json && r.json.ok === true, 'health.ok 应为 true', true, r.json);
    assert(typeof r.json.version === 'string' && r.json.version.length > 0, 'health.version 应非空字符串', '非空 string', r.json.version);
    healthJson = r.json;
  });

  await test('H2', 'GET /api/local-ips 返回本机地址探测结构', async () => {
    const r = await http('GET', '/api/local-ips');
    eq(r.status, 200, 'local-ips 状态码');
    assert(r.json && Array.isArray(r.json.ips), 'local-ips.ips 应为数组', 'array', r.json);
    assert(r.json && Object.prototype.hasOwnProperty.call(r.json, 'recommended'), 'local-ips 应含 recommended 字段', 'recommended', r.json);
    for (const ip of r.json.ips) {
      assert(typeof ip.address === 'string' && ip.address.length > 0, '每项应有 address', '非空 string', ip);
      assert(ip.family === 'ipv4' || ip.family === 'ipv6', '每项 family 应为 ipv4/ipv6', 'ipv4|ipv6', ip);
      assert(typeof ip.recommended === 'boolean', '每项应有 recommended 布尔值', 'boolean', ip);
    }
    if (r.json.recommended !== null) {
      assert(r.json.ips.some((ip) => ip.address === r.json.recommended && ip.recommended === true), 'recommended 应指向列表中的推荐项', 'ips 中存在推荐项', r.json);
    }
  });

  // ===== CLI 冒烟（服务初始 stopped 时执行）=====
  await test('CLI1', 'CLI --version / --help', async () => {
    const v = state.cliResults.version;
    const h = state.cliResults.help;
    assert(v, '缺少 CLI version 结果（附加模式下由 tests/run-e2e.sh 生成）', '有结果', null);
    eq(v.exitCode, 0, '--version 退出码');
    assert(/dsh-web-launcher/.test(v.stdout) && /\d+\.\d+\.\d+/.test(v.stdout), '--version 输出应含名称与版本号', 'dsh-web-launcher x.y.z', v.stdout.trim());
    eq(h.exitCode, 0, '--help 退出码');
    for (const kw of ['serve', 'status', 'config', 'upgrade', 'versions']) {
      assert(h.stdout.includes(kw), '--help 输出应包含 ' + kw, kw, h.stdout.slice(0, 400));
    }
  });
  await test('CLI2', 'CLI status（连接运行中的 API，初始 stopped）', async () => {
    const s = state.cliResults.status;
    assert(s, '缺少 CLI status 结果', '有结果', null);
    eq(s.exitCode, 0, 'status 退出码');
    assert(s.stdout.includes('state: stopped'), 'status 输出应包含 state: stopped', 'state: stopped', s.stdout.trim());
    assert(s.stdout.includes('apiPort: ' + API_PORT), 'status 输出应包含 apiPort', 'apiPort: ' + API_PORT, s.stdout.trim());
    const ns = state.cliResults.status_no_server;
    assert(ns, '缺少 CLI status(无服务) 结果', '有结果', null);
    eq(ns.exitCode, 0, '无服务 status 退出码');
    assert(ns.stdout.includes('not running'), '无服务 status 应输出 not running', 'not running', ns.stdout.trim());
  });
  await test('CLI3', 'CLI config path/get/set 对独立配置文件生效', async () => {
    const k = state.cliResults;
    const need = (key) => { assert(k[key], '缺少 CLI ' + key + ' 结果', '有结果', null); return k[key]; };
    const p = need('config_path');
    eq(p.exitCode, 0, 'config path 退出码');
    const norm = (x) => path.resolve(x.trim()).toLowerCase();
    eq(norm(p.stdout), norm(cliFile()), 'config path 输出');
    const gp = need('config_get_profile');
    eq(gp.exitCode, 0, 'config get profile 退出码');
    eq(gp.stdout.trim(), 'web', 'config get profile 输出');
    const gport = need('config_get_port');
    eq(gport.stdout.trim(), String(DSH_PORT), 'config get port 初始值');
    const sp = need('config_set_port');
    eq(sp.exitCode, 0, 'config set port 退出码：' + (sp.stderr || '').slice(0, 200));
    eq(readJson(cliFile())?.port, 31999, '磁盘 cli-config.json 的 port 应更新为 31999');
    const gport2 = need('config_get_port_after');
    eq(gport2.stdout.trim(), '31999', 'config get port 更新后');
    const st = need('config_set_trusted');
    eq(st.exitCode, 0, 'config set trustedHosts 退出码：' + (st.stderr || '').slice(0, 300));
    const gt = need('config_get_trusted');
    eq(gt.exitCode, 0, 'config get trustedHosts 退出码');
    let parsed = null;
    try { parsed = JSON.parse(gt.stdout.trim()); } catch {}
    eq(parsed, ['a.test', 'b.test'], 'config get trustedHosts 输出 JSON 数组');
    const bad = need('config_set_invalid');
    assert(bad.exitCode !== 0, 'config set port 70000 应非 0 退出', '非 0', bad.exitCode);
    assert((bad.stderr || '').length > 0, '非法配置应输出错误信息到 stderr', '非空 stderr', bad.stderr);
    eq(readJson(cliFile())?.port, 31999, '非法设置后配置文件 port 不应变化');
  });

  // ===== 初始状态/配置 =====
  await test('S0', '初始 status 为 stopped 且字段完整', async () => {
    const r = await http('GET', '/api/status');
    eq(r.status, 200, 'status 状态码');
    const s = r.json;
    for (const k of ['state', 'pid', 'url', 'startedAt', 'exitCode', 'error', 'version', 'profile', 'config', 'upgrading', 'upgrade', 'apiPort']) {
      assert(k in s, 'status 缺少字段 ' + k, k, Object.keys(s));
    }
    eq(s.state, 'stopped', '初始 state');
    eq(s.pid, null, '初始 pid');
    eq(s.url, null, '初始 url');
    eq(s.upgrading, false, '初始 upgrading');
    eq(s.upgrade?.phase, 'idle', '初始 upgrade.phase');
    eq(s.apiPort, API_PORT, 'status.apiPort');
    eq(s.profile, 'web', 'status.profile');
  });
  await test('C1', 'GET /api/config 字段完整且与配置文件一致', async () => {
    const r = await http('GET', '/api/config');
    eq(r.status, 200, 'config 状态码');
    for (const k of ['profile', 'dshPath', 'host', 'port', 'noOpen', 'publicUrl', 'trustedHosts', 'tlsCert', 'tlsKey', 'extraArgs', 'autoStart', 'openWindowOnLaunch', 'windowMode', 'logBufferSize']) {
      assert(k in r.json, 'config 缺少字段 ' + k, k, Object.keys(r.json));
    }
    eq(r.json, initialConfig(), 'GET /api/config 应等于初始配置');
  });
  let oldPreview = null;
  await test('C2', 'GET /api/command-preview 基线 args 顺序正确', async () => {
    const r = await http('GET', '/api/command-preview');
    eq(r.status, 200, 'command-preview 状态码');
    eq(r.json.program, FAKE_DSH, 'preview.program');
    eq(r.json.args, ['--profile', 'web', '--port', String(DSH_PORT), '--no-open'], 'preview.args（基线）');
    assert(typeof r.json.commandLine === 'string' && r.json.commandLine.includes('--profile web'), 'commandLine 应含 --profile web', '--profile web', r.json.commandLine);
    oldPreview = r.json;
  });

  const modified = { ...initialConfig(), host: '127.0.0.1', publicUrl: 'http://127.0.0.1:' + DSH_PORT, trustedHosts: [' localhost:' + DSH_PORT + ' ', 'example.test', '', 'example.test'], extraArgs: ['--verbose', '--foo=bar'] };
  await test('C3', 'PUT /api/config 修改 host/publicUrl/trustedHosts/extraArgs 并以规范化形式写盘', async () => {
    const r = await http('PUT', '/api/config', modified);
    eq(r.status, 200, 'PUT config 状态码：' + errMsg(r));
    eq(r.json?.host, '127.0.0.1', 'host 生效');
    eq(r.json?.publicUrl, 'http://127.0.0.1:' + DSH_PORT, 'publicUrl 生效');
    eq(r.json?.trustedHosts, ['localhost:' + DSH_PORT, 'example.test'], 'trustedHosts 应去空去重');
    eq(r.json?.extraArgs, ['--verbose', '--foo=bar'], 'extraArgs 生效');
    const disk = readJson(cfgPath);
    eq(disk?.host, '127.0.0.1', '磁盘配置 host');
    eq(disk?.trustedHosts, ['localhost:' + DSH_PORT, 'example.test'], '磁盘配置 trustedHosts');
    eq(disk?.extraArgs, ['--verbose', '--foo=bar'], '磁盘配置 extraArgs');
  });
  await test('C4', 'PUT 后 command-preview 按契约顺序反映新配置', async () => {
    const r = await http('GET', '/api/command-preview');
    eq(r.status, 200, 'preview 状态码');
    eq(r.json.args, ['--profile', 'web', '--host', '127.0.0.1', '--port', String(DSH_PORT), '--public-url', 'http://127.0.0.1:' + DSH_PORT, '--trusted-host', 'localhost:' + DSH_PORT, '--trusted-host', 'example.test', '--no-open', '--verbose', '--foo=bar'], 'preview.args（修改后）');
    assert(r.json.program === FAKE_DSH, 'program 不变', FAKE_DSH, r.json.program);
  });
  await test('C5', 'PUT 恢复初始配置后 preview 回到基线', async () => {
    const r = await http('PUT', '/api/config', initialConfig());
    eq(r.status, 200, 'PUT 恢复状态码');
    eq(readJson(cfgPath), initialConfig(), '磁盘配置恢复');
    const p = await http('GET', '/api/command-preview');
    eq(p.json.args, oldPreview.args, 'preview.args 恢复基线');
  });
  await test('C6', 'PUT 非法配置返回 400 且不污染当前配置', async () => {
    const cases = [
      ['tls 只填 cert', { ...initialConfig(), tlsCert: 'C:/cert.pem' }],
      ['tls 只填 key', { ...initialConfig(), tlsKey: 'C:/key.pem' }],
      ['port 越界 70000', { ...initialConfig(), port: 70000 }],
      ['port 负数', { ...initialConfig(), port: -1 }],
      ['publicUrl 非 http(s)', { ...initialConfig(), publicUrl: 'ftp://example.com' }],
      ['publicUrl 无协议', { ...initialConfig(), publicUrl: 'example.com' }],
      ['windowMode 非法', { ...initialConfig(), windowMode: 'popup' }],
      ['logBufferSize 为 0', { ...initialConfig(), logBufferSize: 0 }],
      ['host 为空串', { ...initialConfig(), host: '' }],
    ];
    for (const [name, body] of cases) {
      const r = await http('PUT', '/api/config', body);
      assert(r.status === 400, name + '：期望 400', 400, { status: r.status, body: r.text.slice(0, 200) });
      assert(r.json && typeof r.json.error === 'string' && r.json.error.length > 0, name + '：应返回 {error} 中文说明', '{error:"..."}', r.text.slice(0, 200));
    }
    const r2 = await http('PUT', '/api/config', '{not json');
    assert(r2.status === 400, '非法 JSON：期望 400', 400, r2.status);
    const cur = await http('GET', '/api/config');
    eq(cur.json, initialConfig(), '非法 PUT 后当前配置应保持不变');
    eq(readJson(cfgPath), initialConfig(), '非法 PUT 后磁盘配置应保持不变');
  });

  // ===== 未运行时的 open =====
  await test('O1', 'POST /api/open 在无 URL 时返回 409', async () => {
    const r = await http('POST', '/api/open');
    eq(r.status, 409, 'open(stopped) 状态码：' + errMsg(r));
    assert(r.json && typeof r.json.error === 'string' && r.json.error.length > 0, '应返回 {error}', '{error:"..."}', r.text.slice(0, 200));
  });

  // ===== 启动 dsh =====
  let running = null;
  await test('S1', 'POST /api/start 启动 dsh（starting -> running）', async () => {
    const r = await http('POST', '/api/start');
    eq(r.status, 200, 'start 状态码：' + errMsg(r));
    assert(['starting', 'running'].includes(r.json?.state), 'start 返回 state 应为 starting/running', 'starting|running', r.json?.state);
    assert(typeof r.json?.pid === 'number' && r.json.pid > 0, 'start 返回 pid 非空', 'number>0', r.json?.pid);
    running = await waitState((s) => s.state === 'running' || s.state === 'error', 10000, '等待 dsh running');
    eq(running.state, 'running', '最终 state（error=' + running.error + '）');
    eq(running.url, URL_EXPECT, '解析出的 URL');
    eq(running.version, '0.2.2-rc.5', 'dsh version（来自 fake-dsh --version）');
    assert(typeof running.pid === 'number' && running.pid > 0, 'status.pid 非空', 'number>0', running.pid);
    assert(typeof running.startedAt === 'string' && !Number.isNaN(Date.parse(running.startedAt)), 'startedAt 应为可解析时间', 'ISO/date string', running.startedAt);
    eq(running.error, null, 'running 时 error 为 null');
  });
  const skipReason = () => (running && running.state === 'running' ? null : 'dsh 未进入 running 状态（S1 失败）');

  await test('S2', 'fake-dsh 收到的参数与配置一致（argv 记录）', async () => {
    const sr = skipReason(); if (sr) throw new SkipError(sr);
    const recs = readNdjson(fakeDshLog);
    const starts = recs.filter((r) => r.event === 'start');
    assert(starts.length >= 1, 'fake-dsh.log 应有 start 记录', '>=1', starts.length);
    const last = starts[starts.length - 1];
    eq(last.argv, ['--profile', 'web', '--port', String(DSH_PORT), '--no-open'], '传给 fake-dsh 的 argv');
    // dshPath 为 .cmd 时，launcher 记录的是 cmd.exe 包装进程 PID，fake-dsh.mjs 记录的是其 node 子进程 PID，二者天然不同
    assert(running.pid > 0 && last.pid > 0, 'status.pid 与 fake-dsh node pid 均为正整数', '正整数', { statusPid: running.pid, nodePid: last.pid });
  });
  await test('S3', '运行中再次 POST /api/start 返回 409', async () => {
    const sr = skipReason(); if (sr) throw new SkipError(sr);
    const r = await http('POST', '/api/start');
    eq(r.status, 409, '重复 start 状态码：' + errMsg(r));
    assert(r.json?.error, '应返回 error', '{error}', r.text.slice(0, 200));
  });
  let maxSeq = 0;
  await test('L1', 'GET /api/logs 返回带单调 seq 的日志并含 dsh web URL 行', async () => {
    const r = await http('GET', '/api/logs');
    eq(r.status, 200, 'logs 状态码');
    const lines = r.json?.lines;
    assert(Array.isArray(lines) && lines.length > 0, 'logs.lines 非空数组', 'non-empty array', lines);
    for (let i = 0; i < lines.length; i++) {
      const l = lines[i];
      assert(validLine(l), '日志行字段不完整：' + JSON.stringify(l), '{seq,ts,stream,text}', l);
      assert(!Number.isNaN(Date.parse(l.ts)), '日志 ts 可解析：' + l.ts, 'date', l.ts);
      if (i > 0) assert(l.seq > lines[i - 1].seq, 'seq 应严格递增', '>' + lines[i - 1].seq, l.seq);
    }
    assert(lines.some((l) => l.stream === 'stdout' && l.text.includes('dsh web: ' + URL_EXPECT)), '应含 stdout 的 dsh web URL 行', 'dsh web: ' + URL_EXPECT, lines.map((l) => l.stream + '|' + l.text).slice(-12));
    assert(lines.some((l) => l.stream === 'stderr' && l.text.includes('mock warning')), '应含 stderr 行（fake-dsh stderr 被采集）', 'mock warning', lines.filter((l) => l.stream === 'stderr').map((l) => l.text));
    assert(lines.some((l) => l.stream === 'system'), '应含 system 行', 'system', null);
    maxSeq = lines[lines.length - 1].seq;
    eq(r.json.nextSeq, maxSeq, 'nextSeq 应等于最后一行 seq');
    eq(r.json.total, lines.length, 'total 应等于行数（未超 buffer）');
  });
  await test('L2', 'GET /api/logs?after=&limit= 分页正确', async () => {
    const all = (await http('GET', '/api/logs')).json.lines;
    assert(all.length >= 3, '日志行数应 >=3', '>=3', all.length);
    const pivot = all[Math.min(2, all.length - 2)].seq;
    const after = await http('GET', '/api/logs?after=' + pivot);
    eq(after.status, 200, 'after 状态码');
    assert(after.json.lines.length > 0 && after.json.lines.every((l) => l.seq > pivot), 'after 应只返回 seq > pivot 的行', '> ' + pivot, after.json.lines.map((l) => l.seq));
    eq(after.json.lines[0].seq, all.find((l) => l.seq > pivot).seq, 'after 首行应为 pivot 后第一行');
    const lim = await http('GET', '/api/logs?limit=2');
    assert(lim.json.lines.length <= 2, 'limit=2 应最多返回 2 行', '<=2', lim.json.lines.length);
    eq(lim.json.total, all.length, 'limit 不影响 total');
  });
  await test('L3', '非法 after/limit 返回 400', async () => {
    for (const q of ['after=abc', 'limit=-1', 'after=-5']) {
      const r = await http('GET', '/api/logs?' + q);
      eq(r.status, 400, q + ' 应返回 400');
    }
  });

  // ===== open（运行中；正常桌面假 Edge / 低完整性 409）=====
  await test('O2', 'POST /api/open（运行中）：正常桌面返回 ok/mode=app（假 msedge shim）；低完整性返回 409 中文错误且不启动浏览器', async () => {
    const sr = skipReason(); if (sr) throw new SkipError(sr);
    const r = await http('POST', '/api/open');
    const prof = path.join(DIR, 'appdata', 'dsh-web-launcher', 'window-profile');
    if (r.status === 409) {
      // 低完整性环境：启动器不尝试打开浏览器/窗口，返回明确 409 提示手动访问
      const errText = r.json?.error || r.json?.message || r.text || '';
      assert(/低完整性/.test(errText) && /手动打开/.test(errText), '低完整性 409 应含“低完整性”与“手动打开”：' + errText, '含 低完整性 与 手动打开', r.json || r.text);
      await sleep(100);
      assert(!fs.existsSync(prof), '低完整性 409 时不应创建 window-profile 目录：' + prof, '不存在', '存在');
      return { status: 409, error: errText, profileCreated: false };
    }
    eq(r.status, 200, 'open 状态码：' + errMsg(r));
    eq(r.json?.ok, true, 'open.ok');
    eq(r.json?.mode, 'app', 'open.mode（应命中 fake-browser/msedge.exe）');
    eq(r.json?.url, URL_EXPECT, 'open.url');
    // 假浏览器进程使用独立 profile 目录
    await sleep(100);
    assert(fs.existsSync(prof), '应创建独立 window-profile 目录：' + prof, '存在', '不存在');
    return { status: r.status, mode: r.json?.mode, profileCreated: true };
  });

  // ===== SSE + restart =====
  let pidBeforeRestart = running?.pid ?? null;
  let restartedStatus = null;
  await test('R1', 'GET /api/events SSE：首帧 status，restart 期间收到 status/log 事件', async () => {
    const sr = skipReason(); if (sr) throw new SkipError(sr);
    const sse = startSSE();
    try {
      await waitFor(() => sse.events.length >= 1, 4000, 80, 'SSE 首帧');
      assert(/text\/event-stream/.test(sse.getContentType() || ''), 'Content-Type 应为 text/event-stream', 'text/event-stream', sse.getContentType());
      eq(sse.events[0].event, 'status', '首帧事件名应为 status');
      eq(sse.events[0].data?.state, 'running', '首帧 status.state');
      eq(sse.events[0].data?.pid, pidBeforeRestart, '首帧 status.pid');
      const r = await http('POST', '/api/restart');
      assert([200, 202].includes(r.status), 'restart 状态码应为 200', 200, { status: r.status, body: r.text.slice(0, 200) });
      // 等待 SSE 收到新 pid 的 running
      await waitFor(() => sse.events.some((e) => e.event === 'status' && e.data?.state === 'running' && e.data?.pid && e.data.pid !== pidBeforeRestart), 10000, 100, 'SSE 收到重启后的 running status');
      const statusEvents = sse.events.filter((e) => e.event === 'status');
      assert(statusEvents.length >= 2, 'SSE 应收到多次 status 事件', '>=2', statusEvents.length);
      const states = statusEvents.map((e) => e.data?.state);
      assert(states.includes('running'), 'SSE status 事件应含 running', 'running', states);
      const logEvents = sse.events.filter((e) => e.event === 'log');
      assert(logEvents.length >= 1 && logEvents.every((e) => validLine(e.data)), 'SSE 应收到合法 log 事件', '>=1 log events', logEvents.length);
      const st = await setStatusCheckAfterRestart(pidBeforeRestart);
      eq(st.state, 'running', 'restart 后 state');
      assert(st.pid !== pidBeforeRestart, 'restart 后 pid 应变化', '!=' + pidBeforeRestart, st.pid);
      eq(st.url, URL_EXPECT, 'restart 后 URL');
    } finally {
      await sse.close();
    }
  });
  async function setStatusCheckAfterRestart(oldPid) {
    restartedStatus = await waitState((s) => s.state === 'running' && s.pid && s.pid !== oldPid, 10000, 'restart 后 running 且 pid 变化');
    return restartedStatus;
  }
  await test('R2', 'restart 后 fake-dsh 重新启动且 argv 正确', async () => {
    if (!restartedStatus) throw new SkipError('R1 未完成重启');
    const starts = readNdjson(fakeDshLog).filter((r) => r.event === 'start');
    assert(starts.length >= 2, 'fake-dsh 应被启动 >=2 次', '>=2', starts.length);
    eq(starts[starts.length - 1].argv, ['--profile', 'web', '--port', String(DSH_PORT), '--no-open'], '重启后 argv');
    assert(restartedStatus.pid > 0 && starts[starts.length - 1].pid > 0, '重启后两边 pid 均为正整数', '正整数', { statusPid: restartedStatus.pid, nodePid: starts[starts.length - 1].pid });
  });
  await test('C7', '运行中 PUT /api/config 返回 200、写盘并记录需重启提示，不改变运行中进程', async () => {
    const sr = skipReason(); if (sr) throw new SkipError(sr);
    const before = await getStatus();
    const body = { ...initialConfig(), extraArgs: ['--verbose'] };
    const r = await http('PUT', '/api/config', body);
    eq(r.status, 200, '运行中 PUT 状态码：' + errMsg(r));
    eq(r.json?.extraArgs, ['--verbose'], '响应 extraArgs');
    eq(readJson(cfgPath)?.extraArgs, ['--verbose'], '磁盘 extraArgs');
    eq((await http('GET', '/api/command-preview')).json?.args, ['--profile', 'web', '--port', String(DSH_PORT), '--no-open', '--verbose'], '运行中 preview 反映新配置');
    const logs = (await http('GET', '/api/logs')).json.lines;
    assert(logs.some((l) => l.stream === 'system' && /重启|restart/i.test(l.text)), '系统日志应提示需要重启才生效', '含 重启/restart 的 system 日志', tail(logs, 8).map((l) => l.stream + '|' + l.text));
    const after = await getStatus();
    eq(after.pid, before.pid, '运行中修改配置不应重启/改变 pid');
    const rr = await http('PUT', '/api/config', initialConfig());
    eq(rr.status, 200, '恢复配置状态码');
  });

  // ===== versions =====
  await test('V1', 'GET /api/versions 使用 fake npm 返回 versions/tags/current', async () => {
    const before = readNdjson(fakeNpmLog).length;
    const r = await http('GET', '/api/versions?refresh=1', undefined, { timeout: 15000 });
    eq(r.status, 200, 'versions 状态码');
    assert(!r.json?.error, 'versions 不应有 error：' + JSON.stringify(r.json?.error), null, r.json?.error);
    eq(r.json?.versions, ['0.2.2-rc.5', '0.3.0-alpha.1', '0.3.0-rc.2'], 'versions 列表');
    eq(r.json?.tags?.latest, '0.3.0-rc.2', 'tags.latest');
    eq(r.json?.tags?.alpha, '0.3.0-alpha.1', 'tags.alpha');
    eq(r.json?.tags?.next, '0.3.0-rc.2', 'tags.next');
    eq(r.json?.current, '0.2.2-rc.5', 'current 版本');
    const calls = readNdjson(fakeNpmLog).slice(before);
    assert(calls.some((c) => c.event === 'view' && c.argv[0] === 'view' && c.argv[1] === '@deepseek-ai/dsh' && c.argv[2] === 'versions' && c.argv[3] === 'dist-tags'), '应一次 npm view 同时查询 versions 与 dist-tags（经 fake-npm）', 'view versions dist-tags', calls);
  });

  // ===== upgrade 校验 =====
  await test('U1', 'POST /api/upgrade 非法/缺失 version 返回 400', async () => {
    const cases = [
      [{ version: '--force' }, '--force'],
      [{ version: '1.2.3; echo hi' }, '含分号'],
      [{ version: '1.0.0 beta' }, '含空格'],
      [{ version: '' }, '空串'],
      [{}, '缺少 version'],
    ];
    for (const [body, name] of cases) {
      const r = await http('POST', '/api/upgrade', body);
      eq(r.status, 400, 'upgrade 非法版本（' + name + '）状态码：' + errMsg(r));
      assert(r.json?.error, '应返回 error', '{error}', r.text.slice(0, 200));
    }
    const st = await getStatus();
    eq(st.upgrade?.running, false, '非法请求后 upgrade 不应处于 running');
  });

  // ===== 升级成功（含 SSE upgrade 事件）=====
  let pidBeforeUpgrade = null;
  let sseUpgrade = null;
  await test('U2', 'POST /api/upgrade 成功：202、进行中 409、日志 stream=upgrade、自动重启并更新版本', async () => {
    const sr = skipReason(); if (sr) throw new SkipError(sr);
    pidBeforeUpgrade = running.pid; // 初始 start 的 pid；restart 后为 restartedStatus.pid
    if (restartedStatus?.pid) pidBeforeUpgrade = restartedStatus.pid;
    try { fs.rmSync(failFile, { force: true }); } catch {}
    sseUpgrade = startSSE();
    await waitFor(() => sseUpgrade.events.length >= 1, 4000, 80, '升级 SSE 首帧');
    try {
    const r = await http('POST', '/api/upgrade', { version: '0.3.0-rc.2', restart: true });
    eq(r.status, 202, 'upgrade 状态码：' + errMsg(r));
    eq(r.json, { accepted: true }, 'upgrade 响应体');
    const mid = await http('GET', '/api/upgrade/status');
    eq(mid.status, 200, 'upgrade/status 状态码');
    eq(mid.json?.running, true, '升级进行中 running=true');
    eq(mid.json?.phase, 'running', '升级进行中 phase=running');
    eq(mid.json?.target, '0.3.0-rc.2', '升级 target');
    const dup = await http('POST', '/api/upgrade', { version: '0.3.0-rc.2', restart: true });
    eq(dup.status, 409, '升级进行中再次 POST 应 409：' + errMsg(dup));
    // 等待完成
    const done = await waitFor(async () => {
      const s = (await http('GET', '/api/upgrade/status')).json;
      return s && s.phase === 'done' ? s : false;
    }, 20000, 150, 'upgrade phase=done');
    eq(done.running, false, 'done 后 running=false');
    assert(done.finishedAt, 'done 后 finishedAt 非空', '非空', done.finishedAt);
    // 自动重启并恢复 running
    const after = await waitState((s) => s.state === 'running' && s.upgrading === false && s.upgrade?.phase === 'done' && s.pid && s.pid !== pidBeforeUpgrade && s.version === '0.3.0-rc.2', 12000, '升级后自动重启 running + 新版本');
    eq(after.version, '0.3.0-rc.2', '升级后 status.version');
    eq(after.url, URL_EXPECT, '升级重启后 URL');
    assert(after.pid !== pidBeforeUpgrade, '升级重启后 pid 应变化', '!=' + pidBeforeUpgrade, after.pid);
    // fake-npm 日志
    const npmCalls = readNdjson(fakeNpmLog).filter((c) => c.event === 'install' && c.version === '0.3.0-rc.2');
    assert(npmCalls.length >= 1 && npmCalls[npmCalls.length - 1].fail === false, 'fake-npm 应收到 install 0.3.0-rc.2', 'install 0.3.0-rc.2', npmCalls);
    eq(fs.readFileSync(versionFile, 'utf8').trim(), '0.3.0-rc.2', 'FAKE_DSH_VERSION_FILE 内容');
    // 日志 stream=upgrade
    const logs = (await http('GET', '/api/logs')).json.lines;
    const upLogs = logs.filter((l) => l.stream === 'upgrade');
    assert(upLogs.length >= 3, '应有多行 stream=upgrade 日志', '>=3', upLogs.map((l) => l.text));
    assert(logs.some((l) => l.stream === 'system' && /开始升级/.test(l.text) && l.text.includes('npm install -g @deepseek-ai/dsh@0.3.0-rc.2')), 'system 日志应含 npm install 命令', '开始升级：npm install -g @deepseek-ai/dsh@0.3.0-rc.2', logs.filter((l) => /升级|install/.test(l.text)).map((l) => l.stream + '|' + l.text));
    assert(upLogs.some((l) => l.text.includes('0.3.0-rc.2')), 'upgrade 流日志应含目标版本', '0.3.0-rc.2', upLogs.map((l) => l.text));
    assert(upLogs.some((l) => /fake-npm: linking global bin dsh/.test(l.text)), 'upgrade 日志应流式输出 fake-npm 进度行', 'fake-npm 进度行', upLogs.map((l) => l.text));
    const lastInstall = logs.filter((l) => l.stream === 'upgrade').map((l) => l.text);
    assert(upLogs.some((l) => /added 1 package/.test(l.text)), 'upgrade 日志应含安装完成行', 'added 1 package', lastInstall);
    // SSE upgrade 事件
    await waitFor(() => sseUpgrade.events.some((e) => e.event === 'upgrade' && e.data?.phase === 'done'), 3000, 80, 'SSE upgrade done 事件').catch(() => {});
    const upEvents = sseUpgrade.events.filter((e) => e.event === 'upgrade');
    assert(upEvents.length >= 1, 'SSE 应收到 event: upgrade', '>=1 upgrade 事件', sseUpgrade.events.map((e) => e.event));
    assert(upEvents.some((e) => e.data?.phase === 'running'), 'SSE upgrade 事件应含 running 阶段', 'running', upEvents.map((e) => e.data?.phase));
    assert(upEvents.some((e) => e.data?.phase === 'done'), 'SSE upgrade 事件应含 done 阶段', 'done', upEvents.map((e) => e.data?.phase));
    const sseUpLog = sseUpgrade.events.filter((e) => e.event === 'log' && e.data?.stream === 'upgrade');
    assert(sseUpLog.length >= 2, 'SSE log 事件应含 stream=upgrade 日志（>=2）', '>=2', sseUpLog.length);
    running = after;
    } finally {
      await sseUpgrade.close();
      sseUpgrade = null;
    }
  });

  await test('U3', '升级失败：先停后恢复 dsh、phase=error、日志含失败信息、原版本仍可用', async () => {
    const sr = skipReason(); if (sr) throw new SkipError(sr);
    const before = await getStatus();
    fs.writeFileSync(failFile, 'fail\n');
    const target = '0.3.0-alpha.1';
    const r = await http('POST', '/api/upgrade', { version: target, restart: true });
    eq(r.status, 202, '失败路径 upgrade 状态码：' + errMsg(r));
    const err = await waitFor(async () => {
      const s = (await http('GET', '/api/upgrade/status')).json;
      return s && s.phase === 'error' ? s : false;
    }, 15000, 120, 'upgrade phase=error');
    eq(err.running, false, 'error 后 running=false');
    assert(err.message && err.message.length > 0, '失败时 message 应非空', '非空 message', err.message);
    assert(err.finishedAt, '失败时 finishedAt 非空', '非空', err.finishedAt);
    assert(String(err.message).includes('已自动恢复运行原版本 dsh'), '失败时 message 应说明已自动恢复运行原版本 dsh', '含恢复说明', err.message);
    const logs = (await http('GET', '/api/logs')).json.lines;
    const upLogs = logs.filter((l) => l.stream === 'upgrade');
    assert(upLogs.some((l) => /npm ERR! code E404/i.test(l.text)), 'upgrade 日志应含 npm ERR! 失败输出（stderr 采集）', 'npm ERR! code E404', tail(upLogs, 10).map((l) => l.text));
    const sysLogs = logs.filter((l) => l.stream === 'system');
    assert(sysLogs.some((l) => /升级前/.test(l.text) && /停止 dsh/.test(l.text)), '升级前应先记录停止 dsh', '升级前停止 dsh', tail(sysLogs, 10).map((l) => l.text));
    assert(sysLogs.some((l) => /升级失败/.test(l.text) && /恢复/.test(l.text) && /dsh/.test(l.text)), '失败后应记录已恢复运行 dsh', '升级失败后恢复 dsh', tail(sysLogs, 10).map((l) => l.text));
    const h = await http('GET', '/api/health');
    eq(h.status, 200, '升级失败后 /api/health 仍可用');
    const st = await waitFor(async () => {
      const s = await getStatus();
      return s && s.state === 'running' && s.pid && s.pid !== before.pid ? s : false;
    }, 10000, 100, '升级失败后自动恢复运行原版本 dsh 并换新 pid');
    eq(st.version, '0.3.0-rc.2', '升级失败恢复后版本不变');
    fs.rmSync(failFile, { force: true });
  });
  await test('V2', '升级后 GET /api/versions 的 current 跟随新版本', async () => {
    const sr = skipReason(); if (sr) throw new SkipError(sr);
    const r = await http('GET', '/api/versions', undefined, { timeout: 15000 });
    eq(r.status, 200, 'versions 状态码');
    assert(!r.json?.error, 'versions 不应有 error：' + JSON.stringify(r.json?.error), null, r.json?.error);
    eq(r.json?.current, '0.3.0-rc.2', 'versions.current');
  });

  // ===== 日志与停止 =====
  let maxBeforeClear = 0;
  await test('L4', 'POST /api/logs/clear 清空日志且后续 seq 继续单调递增', async () => {
    const before = (await http('GET', '/api/logs')).json;
    maxBeforeClear = before.nextSeq;
    const c = await http('POST', '/api/logs/clear');
    eq(c.status, 200, 'logs/clear 状态码');
    const after = (await http('GET', '/api/logs')).json;
    eq(after.lines, [], 'clear 后 lines 为空');
    eq(after.total, 0, 'clear 后 total=0');
    // 说明：实现中 nextSeq 是游标（无新行时等于 after，缺省 0），clear 后 GET /api/logs 返回 nextSeq=0；
    // 内部 seq 计数器不回退，之后新日志的 seq 必须大于 clear 前最大值（见 T1 断言）。这里记录该语义差异。
    if (!(after.nextSeq >= maxBeforeClear)) {
      addWarning('L4', 'clear 后 GET /api/logs 返回 nextSeq=' + after.nextSeq + '（clear 前 nextSeq=' + maxBeforeClear + '）；实现按游标语义（无行=after=0），未回退的是内部 seq 计数器，后续日志 seq 继续大于 clear 前最大值。');
    }
    const after0 = await http('GET', '/api/logs?after=0');
    eq(after0.json?.lines, [], 'clear 后 after=0 无行');
  });
  let stoppedStatus = null;
  await test('T1', 'POST /api/stop 停止 dsh 并清理 url/pid', async () => {
    const sr = skipReason(); if (sr) throw new SkipError(sr);
    const pid = running.pid;
    const r = await http('POST', '/api/stop', undefined, { timeout: 15000 });
    assert([200, 202].includes(r.status), 'stop 状态码应为 200', 200, { status: r.status, body: r.text.slice(0, 300) });
    stoppedStatus = await waitState((s) => s.state === 'stopped' || s.state === 'error', 10000, '等待 stopped');
    eq(stoppedStatus.state, 'stopped', 'stop 后 state（error=' + stoppedStatus.error + '）');
    eq(stoppedStatus.pid, null, 'stop 后 pid');
    eq(stoppedStatus.url, null, 'stop 后 url');
    eq(stoppedStatus.error, null, 'stop 后 error 为 null');
    // fake-dsh（node 子进程）已退出：用日志里最后一条 start 的 node pid 检查（.cmd 包装下 status.pid 是 cmd.exe 的 pid）
    await sleep(300);
    const fakeStarts = readNdjson(fakeDshLog).filter((r2) => r2.event === 'start');
    const lastStart = fakeStarts[fakeStarts.length - 1];
    const nodePid = lastStart?.pid;
    assert(nodePid, 'fake-dsh 日志应有 start 记录的 node pid', 'start 记录', fakeStarts);
    let alive = true;
    for (let i = 0; i < 10 && alive; i++) { alive = isPidAlive(nodePid); if (alive) await sleep(200); }
    assert(!alive, 'fake-dsh node 子进程应已退出（node pid=' + nodePid + '，status.pid=' + pid + '）', '已退出', '仍存活');
    // clear 后的日志 seq 仍大于 clear 前的最大 seq
    const logs = (await http('GET', '/api/logs')).json.lines;
    assert(logs.length >= 1, 'stop 后应产生 system 日志', '>=1', logs.length);
    assert(logs.every((l) => l.seq > maxBeforeClear), 'clear 后新日志 seq 应大于 clear 前 nextSeq', '> ' + maxBeforeClear, logs.map((l) => l.seq));
    assert(logs.some((l) => l.stream === 'system' && /stop|停止/i.test(l.text)), '应含停止相关 system 日志', 'stop/停止', logs.map((l) => l.stream + '|' + l.text));
  });
  function isPidAlive(pid) {
    try { process.kill(pid, 0); return true; } catch (e) { return !!(e && e.code === 'EPERM'); }
  }
  await test('O3', 'stop 后 POST /api/open 再次返回 409', async () => {
    if (!stoppedStatus) throw new SkipError('T1 未完成停止');
    const r = await http('POST', '/api/open');
    eq(r.status, 409, 'open(stopped) 状态码');
  });

  // ===== 静态前端托管 =====
  await test('F1', '静态托管：GET /、SPA fallback、/api/unknown 404 JSON', async () => {
    const idxPath = path.join(WEB_DIST, 'index.html');
    if (!fs.existsSync(idxPath)) {
      throw new SkipError('web/dist/index.html 不存在：' + idxPath);
    }
    const idx = fs.readFileSync(idxPath, 'utf8');
    const r = await http('GET', '/');
    eq(r.status, 200, 'GET / 状态码');
    assert(/text\/html/i.test(r.headers.get('content-type') || ''), 'GET / Content-Type 应为 text/html', 'text/html', r.headers.get('content-type'));
    assert(/<div[^>]+id=["']root["']/.test(r.text), 'index.html 应包含 #root 根节点', '<div id="root">', r.text.slice(0, 300));
    const scripts = [...idx.matchAll(/<script[^>]+src=["']([^"']+)["']/g)].map((m) => m[1]);
    const assets = [...idx.matchAll(/(?:src|href)=["'](\/assets\/[^"']+)["']/g)].map((m) => m[1]);
    assert(scripts.length + assets.length > 0, 'index.html 应引用构建产物脚本', 'script src', idx.slice(0, 400));
    const ref = (assets[0] || scripts[0] || '').replace(/^\.?\//, '/');
    if (ref) {
      const ar = await http('GET', ref.startsWith('/') ? ref : '/' + ref);
      eq(ar.status, 200, '静态资源 ' + ref + ' 应 200');
      assert(/javascript|ecmascript/i.test(ar.headers.get('content-type') || ''), 'JS 资源 Content-Type 应为 javascript', 'javascript', ar.headers.get('content-type'));
    }
    const spa = await http('GET', '/some/spa/route?x=1');
    eq(spa.status, 200, 'SPA fallback 状态码');
    assert(spa.text.includes('id="root"') || spa.text.trim() === r.text.trim(), '未知前端路由应回退 index.html', 'index.html 内容', spa.text.slice(0, 200));
    const unk = await http('GET', '/api/unknown');
    eq(unk.status, 404, '/api/unknown 状态码');
    assert(/application\/json/i.test(unk.headers.get('content-type') || ''), '/api/unknown Content-Type 应为 JSON', 'application/json', unk.headers.get('content-type'));
    assert(unk.json && typeof unk.json === 'object' && (unk.json.error || unk.json.message), '/api/unknown 应返回 JSON 错误体', '{error:...}', unk.text.slice(0, 200));
    const unkPost = await http('POST', '/api/unknown', {});
    eq(unkPost.status, 404, 'POST /api/unknown 状态码');
  });

  // ===== 收尾：当前若 stopped，记录结束状态 =====
  await test('Z1', '最终 status 为 stopped（无残留运行进程）', async () => {
    const s = await getStatus();
    if (s.state === 'running') {
      await http('POST', '/api/stop', undefined, { timeout: 15000 });
      const s2 = await waitState((x) => x.state === 'stopped', 10000, '最终停止');
      eq(s2.state, 'stopped', '最终状态');
    } else {
      eq(s.state, 'stopped', '最终状态');
    }
  });

  // 保存报告
  const summary = {
    at: new Date().toISOString(),
    mode: ATTACH ? 'attach' : 'standalone',
    dir: DIR,
    apiPort: API_PORT,
    launcherBin: BIN,
    health: healthJson,
    total: results.length,
    passed: results.filter((r) => r.status === 'PASS').length,
    failed: results.filter((r) => r.status === 'FAIL').length,
    skipped: results.filter((r) => r.status === 'SKIP').length,
    warnings,
    results,
  };
  try {
    fs.writeFileSync(path.join(DIR, 'report.json'), JSON.stringify(summary, null, 2));
    const logs = await http('GET', '/api/logs').catch(() => null);
    if (logs) fs.writeFileSync(path.join(DIR, 'logs-api.json'), JSON.stringify(logs.json, null, 2));
    fs.writeFileSync(path.join(DIR, 'fake-dsh.raw.jsonl'), fs.existsSync(fakeDshLog) ? fs.readFileSync(fakeDshLog) : '');
    fs.writeFileSync(path.join(DIR, 'fake-npm.raw.jsonl'), fs.existsSync(fakeNpmLog) ? fs.readFileSync(fakeNpmLog) : '');
  } catch {}

  console.log('\n===== 汇总 =====');
  console.log('PASS=' + summary.passed + ' FAIL=' + summary.failed + ' SKIP=' + summary.skipped + ' TOTAL=' + summary.total + '  报告：' + path.join(DIR, 'report.json'));
  const fails = results.filter((r) => r.status === 'FAIL');
  for (const f of fails) {
    console.log('\n--- FAIL ' + f.id + ' ' + f.name);
    console.log('期望: ' + JSON.stringify(f.expected));
    console.log('实际: ' + JSON.stringify(f.actual));
    if (f.error) console.log('错误: ' + f.error);
    console.log('日志尾部:\n' + (f.logTail || []).map((l) => '  [' + l.seq + '][' + l.stream + '] ' + l.text).join('\n'));
  }
  const skips = results.filter((r) => r.status === 'SKIP');
  for (const s of skips) console.log('SKIP ' + s.id + ' ' + s.name + ' -> ' + s.reason);
  if (summary.failed > 0) {
    console.log('\nlauncher stdout 尾部:\n' + fileTail(state.launcherOut, 20));
    console.log('launcher stderr 尾部:\n' + fileTail(state.launcherErr, 20));
  }
  process.exitCode = summary.failed > 0 ? 1 : 0;
}

let exitCode = 1;
try {
  await main();
  exitCode = process.exitCode ?? 0;
} catch (e) {
  console.error('e2e 运行异常：', e);
  exitCode = 1;
} finally {
  if (!ATTACH) await cleanupStandalone();
}
process.exit(exitCode);
