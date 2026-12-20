#!/usr/bin/env node
// low-integrity-smoke.mjs — 低完整性（Low Mandatory Level）降级冒烟（Windows，零依赖，Node >= 22）。
// 用法（必须经包装器启动 PowerShell 助手；沙箱中 Node child_process 为 EPERM）：
//   node tests/low-integrity-smoke.mjs --prepare <dir> --bin <exe> [--api-port 17998] [--dsh-port 31998]
//   node tests/low-integrity-smoke.mjs --attach --dir <dir> --bin <exe> [--api-port 17998] [--dsh-port 31998]
// 或直接：bash tests/low-integrity-smoke.sh [--bin <exe>]
// 退出码：0 全部 PASS；1 有 FAIL；2 环境/准备/致命错误。
import fs from 'node:fs';
import path from 'node:path';
import net from 'node:net';
import { fileURLToPath } from 'node:url';

const ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');
const FAKE_DSH = path.join(ROOT, 'tests', 'fake-dsh', 'fake-dsh.cmd');
const FAKE_NPM = path.join(ROOT, 'tests', 'fake-npm', 'npm.cmd');
const HELPER_PS1 = path.join(ROOT, 'tests', 'win-gui-helper.ps1');

const argv = process.argv.slice(2);
const flag = (n) => argv.includes(n);
const opt = (n, d) => {
  const i = argv.indexOf(n);
  return i >= 0 && i + 1 < argv.length ? argv[i + 1] : (d === undefined ? null : d);
};
const ATTACH = flag('--attach');
const PREPARE_ONLY = opt('--prepare');
const DIR = path.resolve(opt('--dir', path.join(ROOT, '0-AI-WorkSpace', 'tmp', 'low-integrity-run')));
const DEFAULT_BIN = path.join(ROOT, 'target', 'release', process.platform === 'win32' ? 'dsh-web-launcher.exe' : 'dsh-web-launcher');
const BIN = path.resolve(opt('--bin', process.env.LOW_SMOKE_BIN || DEFAULT_BIN));
const API_PORT = parseInt(opt('--api-port', '17998'), 10);
const DSH_PORT = parseInt(opt('--dsh-port', '31998'), 10);
const TOKEN = 'test_token_123';
const configPath = path.join(DIR, 'config.json');
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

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
    autoStart: true,
    openWindowOnLaunch: true,
    windowMode: 'app',
    logBufferSize: 5000,
  };
}

function prepare(dir) {
  fs.rmSync(dir, { recursive: true, force: true });
  fs.mkdirSync(path.join(dir, 'appdata'), { recursive: true });
  fs.mkdirSync(path.join(dir, 'localappdata'), { recursive: true });
  fs.mkdirSync(path.join(dir, 'cli'), { recursive: true });
  fs.mkdirSync(path.join(dir, 'spool'), { recursive: true });
  fs.mkdirSync(path.join(dir, 'web-dist'), { recursive: true });
  fs.mkdirSync(path.join(dir, 'fake-browser'), { recursive: true });
  const cfgPath = path.join(dir, 'config.json');
  fs.writeFileSync(cfgPath, JSON.stringify(initialConfig(), null, 2) + '\n');
  const fakeNpmMsys = pathToMsys(path.join(ROOT, 'tests', 'fake-npm'));
  const fakeDshMsys = pathToMsys(path.join(ROOT, 'tests', 'fake-dsh'));
  const lines = [
    'export APPDATA=' + shq(path.join(dir, 'appdata')),
    'export LocalAppData=' + shq(path.join(dir, 'localappdata')),
    'export DSH_LAUNCHER_LOCALAPPDATA=' + shq(path.join(dir, 'localappdata')),
    'export DSH_LAUNCHER_NPM=' + shq(FAKE_NPM),
    'export DSH_LAUNCHER_WEB_DIR=' + shq(path.join(dir, 'web-dist')),
    'export FAKE_DSH_LOG=' + shq(path.join(dir, 'fake-dsh.log')),
    'export FAKE_DSH_VERSION_FILE=' + shq(path.join(dir, 'installed-version.txt')),
    'export FAKE_NPM_LOG=' + shq(path.join(dir, 'fake-npm.log')),
    'export FAKE_NPM_FAIL_FILE=' + shq(path.join(dir, 'npm-fail.flag')),
    'export FAKE_NPM_DELAY_MS=100',
    'export PATH=' + shq(fakeNpmMsys + ':' + fakeDshMsys) + '":$PATH"',
    'LOW_PROGRAMFILES=' + shq(path.join(dir, 'fake-browser')),
    'LOW_LOCALAPPDATA=' + shq(path.join(dir, 'localappdata')),
    'LOW_DIR=' + shq(dir),
    'LOW_CONFIG=' + shq(cfgPath),
    'LOW_API_PORT=' + API_PORT,
    'LOW_DSH_PORT=' + DSH_PORT,
  ];
  fs.writeFileSync(path.join(dir, 'env.sh'), lines.join('\n') + '\n');
  return { dir, config: cfgPath, apiPort: API_PORT, dshPort: DSH_PORT };
}

// ---------------- 结果、断言与日志读取 ----------------
const results = [];
const warnings = [];
const evidence = {};
let launcherPid = null;
let baselineVisibleHwnds = new Set();
let baselineWebviewPids = new Set();
let smokeStartIso = new Date(Date.now() - 2000).toISOString();
const tracked = new Map();

function addWarning(msg) { warnings.push(msg); console.log('[WARN] ' + msg); }
function assert(cond, msg, expected, actual) {
  if (cond) return;
  const e = new Error(msg + '（期望：' + JSON.stringify(expected) + '；实际：' + JSON.stringify(actual) + '）');
  e.isAssertion = true;
  e.expected = expected;
  e.actual = actual;
  throw e;
}
function eq(actual, expected, msg) {
  if (actual === expected) return;
  const e = new Error(msg + ' 不匹配（期望：' + JSON.stringify(expected) + '；实际：' + JSON.stringify(actual) + '）');
  e.isAssertion = true;
  e.expected = expected;
  e.actual = actual;
  throw e;
}
class SkipError extends Error {}
function trackPid(pid, label) {
  tracked.set(pid, label);
  try { fs.writeFileSync(path.join(DIR, 'pids.json'), JSON.stringify({ pids: Array.from(tracked.keys()), tracked: Array.from(tracked.entries()) }, null, 2)); } catch (e) {}
}
function readText(file) {
  try { return fs.readFileSync(file, 'utf8'); } catch (e) { return ''; }
}
function tailFile(file, n) {
  const lines = readText(file).split(/\r?\n/);
  if (lines.length && lines[lines.length - 1] === '') lines.pop();
  return lines.slice(-n);
}
function readFakeDshEvents(dir) {
  return readText(path.join(dir, 'fake-dsh.log')).split(/\r?\n/).filter(Boolean).map((l) => {
    try { return JSON.parse(l); } catch (e) { return null; }
  }).filter(Boolean);
}
function descendantsOf(all, rootPid) {
  const map = new Map();
  for (const p of all) {
    if (!map.has(p.ppid)) map.set(p.ppid, []);
    map.get(p.ppid).push(p);
  }
  const out = [];
  const seen = new Set([rootPid]);
  const queue = [rootPid];
  while (queue.length) {
    const cur = queue.shift();
    for (const c of (map.get(cur) || [])) {
      if (seen.has(c.pid)) continue;
      seen.add(c.pid);
      out.push(c);
      queue.push(c.pid);
    }
  }
  return out;
}

// ---------------- PowerShell 助手 RPC（attach 模式） ----------------
class Helper {
  constructor(dir) {
    this.spool = path.join(dir, 'spool');
    this.seq = 0;
  }
  async ready(timeoutMs) {
    const deadline = Date.now() + (timeoutMs || 25000);
    let last = '';
    while (Date.now() < deadline) {
      try {
        const r = await this.call('ping', {}, 4000);
        this.ping = r;
        return r;
      } catch (e) {
        last = e.message;
        await sleep(200);
      }
    }
    throw new Error('等待 PowerShell 助手就绪超时：' + last + '（请经 bash tests/low-integrity-smoke.sh 启动助手）');
  }
  async call(op, args, timeoutMs) {
    const id = String(++this.seq).padStart(4, '0') + '-' + Math.random().toString(16).slice(2, 6);
    const reqPath = path.join(this.spool, 'req-' + id + '.json');
    const tmpPath = reqPath + '.tmp';
    fs.writeFileSync(tmpPath, JSON.stringify(Object.assign({ op: op }, args || {})));
    fs.renameSync(tmpPath, reqPath);
    const resPath = path.join(this.spool, 'res-' + id + '.json');
    const budget = timeoutMs || 15000;
    const deadline = Date.now() + budget;
    while (Date.now() < deadline) {
      if (fs.existsSync(resPath)) {
        let raw = '';
        try { raw = fs.readFileSync(resPath, 'utf8'); } catch (e) { await sleep(15); continue; }
        try { fs.unlinkSync(resPath); } catch (e) {}
        let res = null;
        try { res = JSON.parse(raw); } catch (e) { throw new Error('助手响应不是合法 JSON（' + op + '）：' + raw.slice(0, 200)); }
        if (res && res.ok === false) {
          const err = new Error('助手 ' + op + ' 失败：' + (res.error || 'unknown'));
          err.helper = res;
          throw err;
        }
        return res;
      }
      await sleep(20);
    }
    throw new Error('助手调用超时（' + op + '，>' + budget + 'ms）');
  }
  async shutdown() {
    try { await this.call('shutdown', {}, 3000); } catch (e) {}
  }
}
let helper = null;

// ---------------- HTTP / 等待 / 诊断 ----------------
async function http(port, method, p, body, opts) {
  const o = opts || {};
  const ctrl = new AbortController();
  const timer = setTimeout(() => ctrl.abort(), o.timeout || 8000);
  try {
    const headers = {};
    if (body !== undefined) headers['content-type'] = 'application/json';
    const res = await fetch('http://127.0.0.1:' + port + p, {
      method: method,
      headers: headers,
      body: body === undefined ? undefined : (typeof body === 'string' ? body : JSON.stringify(body)),
      signal: ctrl.signal,
    });
    const text = await res.text();
    let json = null;
    try { json = JSON.parse(text); } catch (e) {}
    return { status: res.status, text: text, json: json };
  } finally {
    clearTimeout(timer);
  }
}
async function api(method, p, body, opts) { return http(API_PORT, method, p, body, opts); }
function isPortFree(port) {
  return new Promise((resolve) => {
    const srv = net.createServer();
    srv.once('error', () => resolve(false));
    srv.once('listening', () => { srv.close(() => resolve(true)); });
    srv.listen(port, '127.0.0.1');
  });
}
async function waitFor(fn, timeoutMs, intervalMs, label) {
  const deadline = Date.now() + timeoutMs;
  let last;
  let lastErr = null;
  while (Date.now() < deadline) {
    try {
      const v = await fn();
      if (v) return v;
      last = v;
      lastErr = null;
    } catch (e) {
      last = undefined;
      lastErr = e;
    }
    await sleep(intervalMs || 200);
  }
  throw new Error('等待超时（' + timeoutMs + 'ms）：' + label + '；最后值=' + JSON.stringify(last) + (lastErr ? ('；异常=' + lastErr.message) : ''));
}

async function diagSnapshot() {
  const d = { at: new Date().toISOString(), launcherPid: launcherPid, tracked: Array.from(tracked.entries()) };
  d.launcherStdoutTail = tailFile(path.join(DIR, 'launcher.stdout.log'), 20);
  d.launcherStderrTail = tailFile(path.join(DIR, 'launcher.stderr.log'), 40);
  d.helperStderrTail = tailFile(path.join(DIR, 'helper.stderr.log'), 20);
  d.fakeDshTail = tailFile(path.join(DIR, 'fake-dsh.log'), 20);
  try {
    const lg = await api('GET', '/api/logs', undefined, { timeout: 2000 });
    d.apiLogsTail = ((lg.json && lg.json.lines) || []).slice(-25);
  } catch (e) { d.apiLogsError = e.message; }
  try {
    if (helper) {
      const all = (await helper.call('processes', {}, 4000)).processes || [];
      d.launcherTree = launcherPid ? descendantsOf(all, launcherPid).map((p) => ({ pid: p.pid, ppid: p.ppid, name: p.name })) : [];
      d.webviewProcesses = all.filter((p) => /webview/i.test(p.name || '')).map((p) => ({ pid: p.pid, ppid: p.ppid, name: p.name }));
    }
  } catch (e) { d.procsError = e.message; }
  return d;
}

async function test(id, name, fn) {
  const t0 = Date.now();
  try {
    const detail = await fn();
    const ms = Date.now() - t0;
    results.push({ id: id, name: name, status: 'PASS', ms: ms, detail: detail === undefined ? null : detail });
    console.log('[PASS] ' + id + ' ' + name + ' (' + ms + 'ms)');
  } catch (e) {
    const ms = Date.now() - t0;
    if (e instanceof SkipError) {
      results.push({ id: id, name: name, status: 'SKIP', ms: ms, reason: e.message });
      console.log('[SKIP] ' + id + ' ' + name + ' — ' + e.message);
      return;
    }
    let diag = null;
    try { diag = await diagSnapshot(); } catch (e2) { diag = { error: String((e2 && e2.message) || e2) }; }
    results.push({ id: id, name: name, status: 'FAIL', ms: ms, error: (e && e.message) || String(e), expected: e && e.expected, actual: e && e.actual, diag: diag });
    console.log('[FAIL] ' + id + ' ' + name + ' — ' + ((e && e.message) || String(e)));
  }
}

async function cleanupAll() {
  if (!helper) return;
  try {
    const victims = new Set();
    if (launcherPid) victims.add(launcherPid);
    const events = readFakeDshEvents(DIR);
    const nodePids = Array.from(new Set(events.filter((e) => e.event === 'start' && e.pid).map((e) => Number(e.pid))));
    const all = (await helper.call('processes', {}, 4000)).processes || [];
    const active = new Set(all.map((p) => p.pid));
    for (const root of Array.from(victims)) {
      if (active.has(root)) victims.add(root);
      for (const d of descendantsOf(all, root)) victims.add(d.pid);
    }
    for (const p of nodePids) if (active.has(p)) victims.add(p);
    if (victims.size) await helper.call('kill', { pids: Array.from(victims) }, 6000).catch(() => {});
  } catch (e) {}
}

async function main() {
  if (PREPARE_ONLY) {
    const info = prepare(PREPARE_ONLY);
    console.log(JSON.stringify({ prepared: true, dir: info.dir, config: info.config, apiPort: info.apiPort, dshPort: info.dshPort }));
    return 0;
  }
  if (!ATTACH) {
    console.error('请通过 bash tests/low-integrity-smoke.sh 运行（需由包装器启动 PowerShell 助手，本脚本以 --attach 模式连接）');
    return 2;
  }
  if (!fs.existsSync(BIN)) {
    console.error('可执行文件不存在：' + BIN);
    return 2;
  }
  if (!fs.existsSync(configPath)) {
    console.error('缺少临时配置 ' + configPath + '（先用 --prepare 准备，或直接运行 bash tests/low-integrity-smoke.sh）');
    return 2;
  }
  helper = new Helper(DIR);
  smokeStartIso = new Date(Date.now() - 2000).toISOString();

  await test('A0', '前置检查：可执行文件存在、低完整性环境（Low Mandatory Level）、端口 17998/31998 空闲、助手可用', async () => {
    const st = fs.statSync(BIN);
    assert(st.size > 0, '可执行文件应为非空文件：' + BIN, 'size > 0', st.size);
    const ping = await helper.ready(25000);
    evidence.helper = { pid: ping.pid, ps: ping.ps };
    const ig = await helper.call('integrity', {}, 6000);
    evidence.integrity = ig;
    assert(ig.isLow === true, '本冒烟必须在低完整性环境运行（实际 level=' + ig.level + ', rid=' + ig.rid + '；中等完整性请运行 bash tests/run-gui-smoke.sh）', { isLow: true }, { isLow: ig.isLow, level: ig.level, rid: ig.rid, raw: ig.raw });
    const ports = [API_PORT, DSH_PORT];
    const busy = [];
    for (const port of ports) { if (!(await isPortFree(port))) busy.push(port); }
    assert(busy.length === 0, '测试端口应空闲（如被占用请先清理）', ports, busy);
    const baseProcs = (await helper.call('processes', {}, 5000)).processes || [];
    baselineWebviewPids = new Set(baseProcs.filter((p) => /^msedgewebview2\.exe$/i.test(p.name || '')).map((p) => p.pid));
    const baseWin = await helper.call('windows', { pids: [], titles: [], visibleOnly: true, all: true }, 8000);
    const baseVisible = baseWin.windows || [];
    baselineVisibleHwnds = new Set(baseVisible.map((w) => w.hwnd));
    evidence.bin = { path: BIN, size: st.size, mtime: st.mtime.toISOString() };
    evidence.ports = { api: API_PORT, dsh: DSH_PORT };
    evidence.baseline = { at: smokeStartIso, webviewPids: Array.from(baselineWebviewPids), visibleWindowCount: baseVisible.length };
    return { bin: BIN, size: st.size, integrity: { level: ig.level, rid: ig.rid, isLow: ig.isLow, raw: ig.raw }, portsFree: ports, baselineWebviewPids: Array.from(baselineWebviewPids), baselineVisibleWindows: baseVisible.length, helper: { pid: ping.pid, ps: ping.ps } };
  });

  await test('A1', 'serve（不带 --no-window，openWindowOnLaunch=true，autoStart=true）：/api/health 200，status 变 running，url 含 token', async () => {
    if (!helper || !helper.ping) throw new SkipError('A0 助手未就绪，无法启动 launcher');
    const out = path.join(DIR, 'launcher.stdout.log');
    const err = path.join(DIR, 'launcher.stderr.log');
    const s = await helper.call('start', {
      label: 'low-launcher',
      exe: BIN,
      args: ['serve', '--api-port', String(API_PORT), '--config', configPath],
      cwd: ROOT,
      stdout: out,
      stderr: err,
    }, 15000);
    launcherPid = s.pid;
    trackPid(launcherPid, 'low-launcher');
    evidence.launcherPid = launcherPid;
    const h = await waitFor(async () => {
      try {
        const r = await api('GET', '/api/health', undefined, { timeout: 1500 });
        if (r.status === 200 && r.json && r.json.ok === true) return r;
      } catch (e) {}
      return null;
    }, 20000, 200, '/api/health 200 且 ok=true');
    evidence.health = { status: h.status, json: h.json };
    assert(h.json && h.json.ok === true, 'health.ok 应为 true', true, h.json);
    const st = await waitFor(async () => {
      const r = await api('GET', '/api/status');
      if (r.status === 200 && r.json && r.json.state === 'running' && typeof r.json.url === 'string' && r.json.url.indexOf('token=' + TOKEN) >= 0) return r.json;
      return null;
    }, 20000, 250, 'status.state=running 且 url 含 token=' + TOKEN);
    eq(st.state, 'running', 'status.state');
    assert(st.url.indexOf('http://127.0.0.1:' + DSH_PORT + '/') === 0, 'status.url 应指向 127.0.0.1:' + DSH_PORT, 'http://127.0.0.1:' + DSH_PORT + '/...', st.url);
    assert(st.url.indexOf('token=' + TOKEN) >= 0, 'status.url 应含 token', 'token=' + TOKEN, st.url);
    assert(st.pid || st.version, 'status 应提供 pid 或 version', 'pid/version 非空', { pid: st.pid, version: st.version });
    evidence.statusRunning = st;
    const events = readFakeDshEvents(DIR);
    const starts = events.filter((e) => e.event === 'start');
    assert(starts.length >= 1, 'fake-dsh 应有 start 事件', '>=1', events);
    evidence.fakeDshStart = starts[starts.length - 1];
    return { pid: launcherPid, health: h.json, status: { state: st.state, url: st.url, pid: st.pid || null, version: st.version || null }, fakeDshStart: starts[starts.length - 1] };
  });

  await test('A2', '低完整性系统日志与降级警告：/api/logs 的 stream=system 行含“低完整性”和“WebView2”；stderr 提示手动打开；不自动打开浏览器、不尝试创建 WebView2', async () => {
    if (!launcherPid) throw new SkipError('A1 未启动 launcher，无法检查日志');
    const lg = await waitFor(async () => {
      try {
        const r = await api('GET', '/api/logs', undefined, { timeout: 3000 });
        if (r.status !== 200 || !r.json || !Array.isArray(r.json.lines)) return null;
        const hit = r.json.lines.some((l) => l && l.stream === 'system' && String(l.text || '').indexOf('低完整性') >= 0 && /WebView2/i.test(String(l.text || '')));
        return hit ? r : null;
      } catch (e) { return null; }
    }, 8000, 250, 'GET /api/logs 出现 stream=system 且含 低完整性+WebView2 的日志行');
    eq(lg.status, 200, 'GET /api/logs 状态码');
    const lines = lg.json.lines || [];
    const sysHits = lines.filter((l) => l && l.stream === 'system' && (String(l.text || '').indexOf('低完整性') >= 0 || /WebView2/i.test(String(l.text || ''))));
    assert(sysHits.some((l) => String(l.text || '').indexOf('低完整性') >= 0 && /WebView2/i.test(String(l.text || ''))), '应存在 stream=system 且同时包含“低完整性”和“WebView2”的系统日志', 'stream=system 且 text 同时含 低完整性 与 WebView2', sysHits.slice(-10));
    const stderrText = readText(path.join(DIR, 'launcher.stderr.log'));
    const stdoutText = readText(path.join(DIR, 'launcher.stdout.log'));
    assert(/警告/.test(stderrText) && stderrText.indexOf('低完整性') >= 0 && /WebView2/i.test(stderrText), 'launcher stderr 应包含低完整性/WebView2 中文警告', 'stderr 含 警告、低完整性、WebView2', stderrText.slice(-1500));
    assert(/手动打开/.test(stderrText) && stderrText.indexOf(String(API_PORT)) >= 0, 'launcher stderr 应提示在浏览器中手动打开启动器 URL', 'stderr 含 手动打开 与 API 端口', stderrText.slice(-1500));
    const allText = [stderrText, stdoutText].concat(lines.map((l) => String((l && l.text) || ''))).join('\n');
    const badWebview = allText.match(/[^\n]*(?:WebView2 环境已创建|正在创建启动器窗口（WebView2）|WebView2 控制器已创建并请求导航)[^\n]*/g) || [];
    assert(badWebview.length === 0, '低完整性下不应尝试创建 WebView2（stderr/stdout/系统日志不得出现环境已创建、正在创建或控制器已创建）', [], badWebview.slice(0, 5));
    const badAutoOpen = allText.match(/[^\n]*(?:已在默认浏览器中打开|已用默认浏览器打开|默认浏览器打开启动器界面)[^\n]*/g) || [];
    assert(badAutoOpen.length === 0, '低完整性下不得声称已用默认浏览器打开（openWindowOnLaunch=true 应改为手动打开提示）', [], badAutoOpen.slice(0, 5));
    const sysNotice = lines.filter((l) => l && l.stream === 'system' && String(l.text || '').indexOf('低完整性') >= 0 && String(l.text || '').indexOf('手动打开') >= 0);
    assert(sysNotice.length >= 1, '系统日志应含低完整性手动打开提示', '>=1', sysNotice.slice(-3));
    evidence.logsA2 = { total: lg.json.total, nextSeq: lg.json.nextSeq, systemWebViewLines: sysHits.slice(-10), manualOpenSystemLines: sysNotice.slice(-3), stderrTail: stderrText.slice(-1200) };
    return { logs: { systemHits: sysHits.map((l) => ({ seq: l.seq, stream: l.stream, text: l.text })) }, stderrWarning: stderrText.trim().split(/\r?\n/).filter((x) => x.trim()).slice(-3), webviewCreationTrace: 0, autoOpenClaims: 0, manualOpenHint: true };
  });

  await test('A3', 'POST /api/open（webview/browser/未指定 mode）均返回 409 中文错误含“低完整性”“手动打开”，不启动窗口/浏览器/WebView2，服务仍 running', async () => {
    if (!launcherPid) throw new SkipError('A1 未启动 launcher，无法验证 open 409');
    const cases = [
      { label: 'webview', body: { mode: 'webview' } },
      { label: 'browser', body: { mode: 'browser' } },
      { label: '未指定 mode', body: {} },
    ];
    const responses = [];
    for (const c of cases) {
      const r = await api('POST', '/api/open', c.body, { timeout: 10000 });
      eq(r.status, 409, '低完整性下 POST /api/open ' + c.label + ' 状态码');
      const errText = (r.json && (r.json.error || r.json.message)) || r.text || '';
      assert(typeof errText === 'string' && errText.indexOf('低完整性') >= 0 && errText.indexOf('手动打开') >= 0, '409 错误信息应含“低完整性”和“手动打开”', '含 低完整性 与 手动打开', { case: c.label, status: r.status, body: r.json || r.text });
      assert(!(r.json && r.json.ok === true), '低完整性 open 不应返回 ok=true', 'ok!=true', { case: c.label, body: r.json });
      responses.push({ case: c.label, status: r.status, error: errText });
    }
    await sleep(1500);
    const all = (await helper.call('processes', {}, 5000)).processes || [];
    const desc = descendantsOf(all, launcherPid);
    const badDesc = desc.filter((p) => /msedge|chrome|webview/i.test(p.name || ''));
    assert(badDesc.length === 0, 'launcher 进程树不应出现 msedge/chrome/WebView2 进程', [], badDesc);
    const h2 = await api('GET', '/api/health');
    eq(h2.status, 200, 'open 409 后 GET /api/health 状态码');
    const st2 = await api('GET', '/api/status');
    eq(st2.status, 200, 'open 409 后 GET /api/status 状态码');
    eq(st2.json && st2.json.state, 'running', 'open 409 后 status.state');
    evidence.open409 = { responses, launcherTree: desc.map((p) => ({ pid: p.pid, ppid: p.ppid, name: p.name })) };
    return { cases: responses.map((x) => x.case), status: 409, errors: responses.map((x) => x.error), launcherTreeProcesses: desc.length, badDescendants: 0, healthAfter: h2.status, stateAfter: st2.json.state };
  });

  await test('A4', '无 WebView2 新崩溃/无错误对话框残留：无新 msedgewebview2.exe 进程、无 launcher 可见 GUI 窗口、无新崩溃事件（Application 1000/1001）', async () => {
    if (!launcherPid) throw new SkipError('A1 未启动 launcher，无法检查进程与窗口');
    const all = (await helper.call('processes', {}, 5000)).processes || [];
    const desc = descendantsOf(all, launcherPid);
    const badDesc = desc.filter((p) => /msedgewebview2\.exe$/i.test(p.name || ''));
    const newWebview = all.filter((p) => /^msedgewebview2\.exe$/i.test(p.name || '') && !baselineWebviewPids.has(p.pid));
    assert(badDesc.length === 0, 'launcher 进程树不应出现 msedgewebview2.exe', [], badDesc);
    assert(newWebview.length === 0, '测试开始后不应出现新的 msedgewebview2.exe 进程（相对基线）', [], newWebview);
    const winRes = await helper.call('windows', { pids: [], titles: [], visibleOnly: true, all: true }, 8000);
    const allVisible = winRes.windows || [];
    const ownVisible = allVisible.filter((w) => w.pid === launcherPid && w.cls !== 'ConsoleWindowClass');
    assert(ownVisible.length === 0, '启动器不应有可见顶层 GUI/错误对话框窗口（忽略 ConsoleWindowClass）', [], ownVisible);
    const newVisible = allVisible.filter((w) => !baselineVisibleHwnds.has(w.hwnd) && w.cls !== 'ConsoleWindowClass');
    const suspicious = newVisible.filter((w) => w.cls === '#32770' || /webview|edge|错误|error|dsh web launcher|deepseek harness|critical|fatal/i.test(String(w.title || '') + ' ' + String(w.cls || '')));
    assert(suspicious.length === 0, '测试期间不应新出现 WebView2/Edge/错误对话框等可见窗口', [], suspicious);
    const ev = await helper.call('webviewCrashes', { since: smokeStartIso }, 10000);
    if (ev.warning) addWarning('Application 事件日志查询返回警告：' + ev.warning);
    const events = ev.events || [];
    assert(events.length === 0, '测试开始以来不应有新的 msedge/WebView 崩溃事件（Application Id 1000/1001）', [], events.slice(0, 5));
    evidence.noCrash = {
      since: smokeStartIso,
      launcherTree: desc.map((p) => ({ pid: p.pid, ppid: p.ppid, name: p.name })),
      newWebviewProcesses: newWebview,
      ownVisibleWindows: ownVisible,
      newVisibleWindows: newVisible,
      suspiciousWindows: suspicious,
      crashEvents: events,
      crashQueryWarning: ev.warning || '',
    };
    return { newWebviewProcesses: 0, launcherWebviewDescendants: 0, ownVisibleWindows: 0, suspiciousNewVisibleWindows: 0, crashEvents: 0, crashQueryWarning: ev.warning || '', launcherTree: desc.map((p) => ({ pid: p.pid, ppid: p.ppid, name: p.name })) };
  });

  await test('A5', '清理与收尾：launcher 与 fake-dsh node 全部退出，端口 17998/31998 释放，无残留可见窗口', async () => {
    if (!helper) throw new SkipError('助手不可用，无法清理');
    await cleanupAll();
    await waitFor(async () => {
      const all = (await helper.call('processes', {}, 4000)).processes || [];
      const events = readFakeDshEvents(DIR);
      const nodePids = Array.from(new Set(events.filter((e) => e.event === 'start' && e.pid).map((e) => Number(e.pid))));
      const launcherAlive = launcherPid ? all.some((p) => p.pid === launcherPid) : false;
      const nodesAlive = all.some((p) => nodePids.indexOf(p.pid) >= 0);
      return !launcherAlive && !nodesAlive;
    }, 6000, 250, '清理后 launcher 与 fake-dsh node 退出');
    const all = (await helper.call('processes', {}, 4000)).processes || [];
    const events = readFakeDshEvents(DIR);
    const nodePids = Array.from(new Set(events.filter((e) => e.event === 'start' && e.pid).map((e) => Number(e.pid))));
    const leftoverLauncher = launcherPid ? all.filter((p) => p.pid === launcherPid) : [];
    const leftoverNodes = all.filter((p) => nodePids.indexOf(p.pid) >= 0);
    assert(leftoverLauncher.length === 0, '不应残留 launcher 进程', [], leftoverLauncher);
    assert(leftoverNodes.length === 0, '不应残留 fake-dsh node 进程', [], leftoverNodes);
    for (const port of [API_PORT, DSH_PORT]) {
      await waitFor(async () => await isPortFree(port), 5000, 150, '端口 ' + port + ' 释放');
    }
    let ownWins = [];
    try {
      const winRes = await helper.call('windows', { pids: launcherPid ? [launcherPid] : [], titles: [], visibleOnly: true, all: false }, 5000);
      ownWins = (winRes.windows || []).filter((w) => w.pid === launcherPid);
    } catch (e) {}
    assert(ownWins.length === 0, '清理后不应残留启动器可见窗口', [], ownWins);
    evidence.cleanup = { launcherPid: launcherPid, nodePids: nodePids, leftoverLauncher: leftoverLauncher, leftoverNodes: leftoverNodes, portsFree: { [API_PORT]: true, [DSH_PORT]: true }, ownWins: ownWins };
    return { launcherPid: launcherPid, nodePids: nodePids, leftoverLauncher: 0, leftoverNodes: 0, portsFree: [API_PORT, DSH_PORT], leftoverWindows: 0 };
  });

  return 0;
}

const startedAt = new Date().toISOString();
const t0 = Date.now();
let code = 1;
try {
  code = await main();
} catch (e) {
  console.error('低完整性冒烟脚本致命错误：' + ((e && e.stack) || e));
  code = 2;
} finally {
  try { await cleanupAll(); } catch (e) {}
  if (helper) { try { await helper.shutdown(); } catch (e) {} }
  try {
    if (PREPARE_ONLY === null) {
      const passed = results.filter((r) => r.status === 'PASS').length;
      const failed = results.filter((r) => r.status === 'FAIL').length;
      const skipped = results.filter((r) => r.status === 'SKIP').length;
      let binInfo = { path: BIN, exists: false };
      try { const st = fs.statSync(BIN); binInfo = { path: BIN, exists: true, size: st.size, mtime: st.mtime.toISOString() }; } catch (e) {}
      const report = {
        at: new Date().toISOString(),
        startedAt: startedAt,
        elapsedMs: Date.now() - t0,
        mode: ATTACH ? 'attach' : 'standalone',
        bin: binInfo,
        dir: DIR,
        apiPort: API_PORT,
        dshPort: DSH_PORT,
        smokeStart: smokeStartIso,
        integrity: evidence.integrity || null,
        total: results.length,
        passed: passed,
        failed: failed,
        skipped: skipped,
        warnings: warnings,
        results: results,
        evidence: evidence,
      };
      fs.mkdirSync(DIR, { recursive: true });
      fs.writeFileSync(path.join(DIR, 'low-report.json'), JSON.stringify(report, null, 2));
      console.log('===== 低完整性冒烟汇总：total=' + results.length + ' PASS=' + passed + ' FAIL=' + failed + ' SKIP=' + skipped + ' WARN=' + warnings.length + ' 耗时=' + (Date.now() - t0) + 'ms =====');
      for (const r of results) {
        if (r.status === 'FAIL') console.log('  [FAIL] ' + r.id + ' ' + r.name + ' — ' + r.error + ' | expected=' + JSON.stringify(r.expected) + ' actual=' + JSON.stringify(r.actual));
        if (r.status === 'SKIP') console.log('  [SKIP] ' + r.id + ' ' + r.name + ' — ' + r.reason);
      }
      for (const w of warnings) console.log('  [WARN] ' + w);
      console.log('报告：' + path.join(DIR, 'low-report.json'));
      if (failed > 0) code = 1;
    }
  } catch (e) {
    console.error('写报告失败：' + ((e && e.stack) || e));
    code = 2;
  }
  process.exit(code);
}
