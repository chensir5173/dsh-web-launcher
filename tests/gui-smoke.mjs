#!/usr/bin/env node
// gui-smoke.mjs — DSH Web Launcher 桌面 GUI/WebView2 黑盒冒烟脚本（零外部依赖，Node >= 22，Windows）。
// 用法：
//   node tests/gui-smoke.mjs --prepare <dir> --bin <exe> [--api-port 17995]   # 准备隔离目录/配置/env.sh（供 run-gui-smoke.sh）
//   node tests/gui-smoke.mjs --attach --dir <dir> --bin <exe> [--api-port 17995]  # 附加模式：PowerShell 窗口助手已由包装器启动
//   node tests/gui-smoke.mjs [--dir <dir>] [--bin <exe>]                     # 独立模式：自行启动 PowerShell 助手（普通桌面可用；沙箱里 Node spawn EPERM 会被拒）
// 沙箱约束：Node child_process 创建子进程被 EPERM；因此起停进程、枚举/关闭窗口都经 PowerShell 助手（tests/win-gui-helper.ps1，文件 spool RPC）。
// 退出码：0 全部 PASS；1 存在 FAIL；2 环境/准备错误。
import fs from 'node:fs';
import path from 'node:path';
import net from 'node:net';
import { spawn } from 'node:child_process';
import { fileURLToPath } from 'node:url';

const ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');
const FAKE_DSH = path.join(ROOT, 'tests', 'fake-dsh', 'fake-dsh.cmd');
const FAKE_NPM = path.join(ROOT, 'tests', 'fake-npm', 'npm.cmd');
const WEB_DIST = path.join(ROOT, 'web', 'dist');
const HELPER_PS1 = path.join(ROOT, 'tests', 'win-gui-helper.ps1');

const argv = process.argv.slice(2);
const flag = (n) => argv.includes(n);
const opt = (n, d) => {
  const i = argv.indexOf(n);
  return i >= 0 && i + 1 < argv.length ? argv[i + 1] : (d === undefined ? null : d);
};
const ATTACH = flag('--attach');
const PREPARE_ONLY = opt('--prepare');
const DIR = path.resolve(opt('--dir', path.join(ROOT, '0-AI-WorkSpace', 'tmp', 'gui-run')));
const DEFAULT_BIN = path.join(ROOT, 'target', 'release', process.platform === 'win32' ? 'dsh-web-launcher.exe' : 'dsh-web-launcher');
const BIN = path.resolve(opt('--bin', process.env.GUI_SMOKE_BIN || DEFAULT_BIN));
const API_PORT = parseInt(opt('--api-port', '17995'), 10);
const DSH_PORT = parseInt(opt('--dsh-port', '31995'), 10);
const API_PORT_NOWIN = parseInt(opt('--api-port-nowin', String(API_PORT + 2)), 10);
const DSH_PORT_NOWIN = parseInt(opt('--dsh-port-nowin', String(DSH_PORT + 1)), 10);
const TITLE_LAUNCHER = 'DSH Web Launcher';
const TITLE_DSH = 'DeepSeek Harness';
const WINDOW_CLASS = 'DshWebLauncherWebView2Window';
const TOKEN = 'test_token_123';
const LOW_INTEGRITY_MSG = '低完整性环境不支持 WebView2 桌面窗口，请使用 low-integrity-smoke';
let integrityInfo = null;
let lowIntegrityAbort = false;
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

function pathToMsys(p) {
  const abs = path.resolve(p).replace(/\\/g, '/');
  const m = /^([A-Za-z]):\/(.*)$/.exec(abs);
  return m ? '/' + m[1].toLowerCase() + '/' + m[2] : abs;
}
function shq(s) { return "'" + String(s).replace(/'/g, "'\\''") + "'"; }

function initialConfig(port, overrides) {
  const c = {
    profile: 'web',
    dshPath: FAKE_DSH,
    host: null,
    port: port,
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
  return Object.assign(c, overrides || {});
}

function launchEnvLocal(dir) {
  const ov = {
    APPDATA: path.join(dir, 'appdata'),
    DSH_LAUNCHER_LOCALAPPDATA: path.join(dir, 'localappdata'),
    DSH_LAUNCHER_NPM: FAKE_NPM,
    DSH_LAUNCHER_WEB_DIR: WEB_DIST,
    FAKE_DSH_LOG: path.join(dir, 'fake-dsh.log'),
    FAKE_DSH_VERSION_FILE: path.join(dir, 'installed-version.txt'),
    FAKE_NPM_LOG: path.join(dir, 'fake-npm.log'),
    FAKE_NPM_FAIL_FILE: path.join(dir, 'npm-fail.flag'),
    FAKE_NPM_DELAY_MS: '300',
    GUI_MSEDGE_MARKER: path.join(dir, 'msedge-called.txt'),
    ProgramFiles: path.join(dir, 'fake-browser'),
    'ProgramFiles(x86)': path.join(dir, 'fake-browser'),
    LocalAppData: path.join(dir, 'localappdata'),
    PATH: [path.join(ROOT, 'tests', 'fake-npm'), path.join(ROOT, 'tests', 'fake-dsh'), process.env.PATH || ''].join(';'),
  };
  const env = {};
  for (const k of Object.keys(process.env)) {
    if (!(k in ov)) env[k] = process.env[k];
  }
  const low = new Set(Object.keys(ov).map((k) => k.toLowerCase()));
  for (const k of Object.keys(env)) {
    if (low.has(k.toLowerCase())) delete env[k];
  }
  return Object.assign({}, env, ov);
}

function prepare(dir) {
  fs.rmSync(dir, { recursive: true, force: true });
  fs.mkdirSync(path.join(dir, 'appdata'), { recursive: true });
  fs.mkdirSync(path.join(dir, 'localappdata'), { recursive: true });
  fs.mkdirSync(path.join(dir, 'cli'), { recursive: true });
  fs.mkdirSync(path.join(dir, 'spool'), { recursive: true });
  fs.mkdirSync(path.join(dir, 'fake-browser', 'Microsoft', 'Edge', 'Application'), { recursive: true });
  const cfgPath = path.join(dir, 'config.json');
  const nowinCfgPath = path.join(dir, 'nowindow-config.json');
  fs.writeFileSync(cfgPath, JSON.stringify(initialConfig(DSH_PORT, { autoStart: true, openWindowOnLaunch: true }), null, 2) + '\n');
  fs.writeFileSync(nowinCfgPath, JSON.stringify(initialConfig(DSH_PORT_NOWIN, { autoStart: false, openWindowOnLaunch: false }), null, 2) + '\n');
  const env = launchEnvLocal(dir);
  const lines = [
    'export APPDATA=' + shq(env.APPDATA),
    'export DSH_LAUNCHER_LOCALAPPDATA=' + shq(env.DSH_LAUNCHER_LOCALAPPDATA),
    'export DSH_LAUNCHER_NPM=' + shq(env.DSH_LAUNCHER_NPM),
    'export DSH_LAUNCHER_WEB_DIR=' + shq(env.DSH_LAUNCHER_WEB_DIR),
    'export FAKE_DSH_LOG=' + shq(env.FAKE_DSH_LOG),
    'export FAKE_DSH_VERSION_FILE=' + shq(env.FAKE_DSH_VERSION_FILE),
    'export FAKE_NPM_LOG=' + shq(env.FAKE_NPM_LOG),
    'export FAKE_NPM_FAIL_FILE=' + shq(env.FAKE_NPM_FAIL_FILE),
    'export FAKE_NPM_DELAY_MS=300',
    'export GUI_MSEDGE_MARKER=' + shq(env.GUI_MSEDGE_MARKER),
    'export PATH=' + shq(pathToMsys(path.join(ROOT, 'tests', 'fake-npm')) + ':' + pathToMsys(path.join(ROOT, 'tests', 'fake-dsh'))) + '":$PATH"',
    'GUI_PROGRAMFILES=' + shq(env.ProgramFiles),
    'GUI_PROGRAMFILES_X86=' + shq(env['ProgramFiles(x86)']),
    'GUI_LOCALAPPDATA=' + shq(env.LocalAppData),
    'GUI_DIR=' + shq(dir),
    'GUI_CONFIG=' + shq(cfgPath),
    'GUI_NOWIN_CONFIG=' + shq(nowinCfgPath),
    'GUI_API_PORT=' + shq(String(API_PORT)),
    'GUI_DSH_PORT=' + shq(String(DSH_PORT)),
    'GUI_API_PORT_NOWIN=' + shq(String(API_PORT_NOWIN)),
    'GUI_DSH_PORT_NOWIN=' + shq(String(DSH_PORT_NOWIN)),
  ];
  fs.writeFileSync(path.join(dir, 'env.sh'), lines.join('\n') + '\n');
  return { dir: dir, config: cfgPath, nowinConfig: nowinCfgPath };
}

// ---------------- 结果与断言 ----------------
const results = [];
const warnings = [];
const evidence = {};
const tracked = new Map(); // pid -> label
let helper = null;

function addWarning(msg) { warnings.push(msg); console.log('[WARN] ' + msg); }
class SkipError extends Error {}
function assert(cond, msg, expected, actual) {
  if (!cond) {
    const e = new Error(msg + '（期望：' + JSON.stringify(expected) + '；实际：' + JSON.stringify(actual) + '）');
    e.isAssertion = true;
    e.expected = expected;
    e.actual = actual;
    throw e;
  }
}
function eq(actual, expected, msg) {
  if (actual !== expected) {
    const e = new Error(msg + '（期望：' + JSON.stringify(expected) + '；实际：' + JSON.stringify(actual) + '）');
    e.isAssertion = true;
    e.expected = expected;
    e.actual = actual;
    throw e;
  }
}
function trackPid(pid, label) {
  tracked.set(Number(pid), label);
  try {
    fs.writeFileSync(path.join(DIR, 'pids.json'), JSON.stringify({ pids: Array.from(tracked.keys()), labels: Object.fromEntries(tracked) }, null, 2));
  } catch (e) {}
}
function tailFile(file, n) {
  try {
    const lines = fs.readFileSync(file, 'utf8').split(/\r?\n/);
    while (lines.length && lines[lines.length - 1] === '') lines.pop();
    return lines.slice(-(n || 20));
  } catch (e) {
    return ['<无法读取 ' + file + ': ' + e.message + '>'];
  }
}
function readFakeDshEvents(dir) {
  const out = [];
  try {
    const lines = fs.readFileSync(path.join(dir, 'fake-dsh.log'), 'utf8').split(/\r?\n/).filter(Boolean);
    for (const l of lines) { try { out.push(JSON.parse(l)); } catch (e) {} }
  } catch (e) {}
  return out;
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

// ---------------- PowerShell 助手 RPC ----------------
class Helper {
  constructor(dir, attach) {
    this.spool = path.join(dir, 'spool');
    this.attach = attach;
    this.seq = 0;
    this.proc = null;
    this.ping = null;
    this.spawnError = null;
  }
  async startLocal() {
    fs.mkdirSync(this.spool, { recursive: true });
    const outFd = fs.openSync(path.join(DIR, 'helper.stdout.log'), 'a');
    const errFd = fs.openSync(path.join(DIR, 'helper.stderr.log'), 'a');
    try {
      this.proc = spawn('powershell', ['-NoProfile', '-ExecutionPolicy', 'Bypass', '-File', HELPER_PS1, '-Spool', this.spool], {
        cwd: ROOT,
        env: launchEnvLocal(DIR),
        stdio: ['ignore', outFd, errFd],
        windowsHide: true,
      });
      this.proc.on('error', (e) => { this.spawnError = e; });
    } catch (e) {
      this.spawnError = e;
    }
  }
  async ready(timeoutMs) {
    const deadline = Date.now() + (timeoutMs || 25000);
    let last = '';
    while (Date.now() < deadline) {
      if (this.spawnError) {
        throw new Error('无法启动 PowerShell 助手：' + this.spawnError.message + '（本沙箱中 Node child_process 被 EPERM；请用 bash tests/run-gui-smoke.sh 运行）');
      }
      try {
        const r = await this.call('ping', {}, 4000);
        this.ping = r;
        return r;
      } catch (e) {
        last = e.message;
        if (last.indexOf('沙箱') >= 0) throw e;
        await sleep(250);
      }
    }
    throw new Error('等待 PowerShell 助手就绪超时：' + last);
  }
  async call(op, args, timeoutMs) {
    if (!helper) helper = this;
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
    if (this.proc) { try { this.proc.kill(); } catch (e) {} }
  }
}

// ---------------- HTTP 与等待工具 ----------------
async function http(port, method, p, body, opts) {
  const o = opts || {};
  const init = { method: method, headers: {}, signal: AbortSignal.timeout(o.timeout || 8000) };
  if (body !== undefined) {
    init.headers['content-type'] = 'application/json';
    init.body = JSON.stringify(body);
  }
  const res = await fetch('http://127.0.0.1:' + port + p, init);
  const text = await res.text();
  let json = null;
  try { json = text.length ? JSON.parse(text) : null; } catch (e) {}
  return { status: res.status, text: text, json: json };
}
async function api(method, p, body, opts) { return http(API_PORT, method, p, body, opts); }

function isPortFree(port) {
  return new Promise((resolve) => {
    const srv = net.createServer();
    let done = false;
    const finish = (v) => {
      if (done) return;
      done = true;
      try { srv.close(); } catch (e) {}
      resolve(v);
    };
    srv.once('error', () => finish(false));
    srv.once('listening', () => finish(true));
    try { srv.listen(port, '127.0.0.1'); } catch (e) { finish(false); }
    setTimeout(() => finish(false), 2000);
  });
}

async function waitFor(fn, timeoutMs, intervalMs, label) {
  const deadline = Date.now() + timeoutMs;
  let lastErr = null;
  let lastVal = null;
  while (Date.now() < deadline) {
    try {
      const v = await fn();
      lastVal = v;
      if (v) return v;
    } catch (e) {
      lastErr = e;
    }
    await sleep(intervalMs || 150);
  }
  const e = new Error('等待超时（' + timeoutMs + 'ms）：' + label + (lastErr ? '；最后错误：' + lastErr.message : ''));
  e.isAssertion = true;
  e.expected = label;
  e.actual = lastErr ? lastErr.message : lastVal;
  throw e;
}

async function waitHealth(port, timeoutMs) {
  return waitFor(async () => {
    try {
      const r = await http(port, 'GET', '/api/health', undefined, { timeout: 1000 });
      if (r.status === 200 && r.json && r.json.ok === true) return r;
    } catch (e) {}
    return null;
  }, timeoutMs || 20000, 200, 'GET http://127.0.0.1:' + port + '/api/health 返回 200 {ok:true}');
}

async function listWindows(pids, titles) {
  const r = await helper.call('windows', { pids: pids || [], titles: titles || [], visibleOnly: false, all: false });
  return r.windows || [];
}

async function waitWindow(pred, timeoutMs, label) {
  const deadline = Date.now() + timeoutMs;
  let last = [];
  while (Date.now() < deadline) {
    last = await listWindows(pred.pid !== undefined ? [pred.pid] : [], pred.title !== undefined ? [pred.title] : []);
    const hit = last.find((w) => (pred.pid === undefined || w.pid === pred.pid) && (pred.title === undefined || w.title === pred.title) && (pred.cls === undefined || w.cls === pred.cls) && (pred.visible === undefined || w.visible === pred.visible));
    if (hit) return hit;
    await sleep(160);
  }
  const e = new Error('等待窗口超时（' + timeoutMs + 'ms）：' + label + '（已见候选窗口：' + JSON.stringify(last) + '）');
  e.isAssertion = true;
  e.expected = pred;
  e.actual = last;
  throw e;
}

// ---------------- 诊断快照与测试框架 ----------------
async function diagSnapshot() {
  const diag = { at: new Date().toISOString(), trackedPids: Array.from(tracked.keys()) };
  if (helper) {
    try {
      const wins = await listWindows(Array.from(tracked.keys()), [TITLE_LAUNCHER, TITLE_DSH]);
      diag.windows = wins.filter((w) => tracked.has(w.pid) || w.title === TITLE_LAUNCHER || w.title === TITLE_DSH || /WebView2/i.test(w.cls || ''));
    } catch (e) { diag.windowsError = e.message; }
    try {
      const all = (await helper.call('processes', {}, 4000)).processes || [];
      const our = [];
      for (const pid of tracked.keys()) {
        const root = all.find((p) => p.pid === pid);
        if (root) our.push(root);
        for (const d of descendantsOf(all, pid)) our.push(d);
      }
      diag.ourProcesses = our;
      diag.webviewProcesses = all.filter((p) => /webview/i.test(p.name || ''));
    } catch (e) { diag.procsError = e.message; }
  }
  diag.launcherStdoutTail = tailFile(path.join(DIR, 'launcher.stdout.log'), 15);
  diag.launcherStderrTail = tailFile(path.join(DIR, 'launcher.stderr.log'), 25);
  diag.secondStdoutTail = tailFile(path.join(DIR, 'second.stdout.log'), 10);
  diag.secondStderrTail = tailFile(path.join(DIR, 'second.stderr.log'), 15);
  diag.nowinStdoutTail = tailFile(path.join(DIR, 'nowin.stdout.log'), 10);
  diag.nowinStderrTail = tailFile(path.join(DIR, 'nowin.stderr.log'), 15);
  diag.fakeDshTail = tailFile(path.join(DIR, 'fake-dsh.log'), 15);
  diag.helperStdoutTail = tailFile(path.join(DIR, 'helper.stdout.log'), 10);
  diag.helperStderrTail = tailFile(path.join(DIR, 'helper.stderr.log'), 25);
  return diag;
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
    try { diag = await diagSnapshot(); } catch (e2) { diag = { error: String(e2 && e2.message || e2) }; }
    results.push({ id: id, name: name, status: 'FAIL', ms: ms, error: e && e.message || String(e), expected: e && e.expected, actual: e && e.actual, diag: diag });
    console.log('[FAIL] ' + id + ' ' + name + ' — ' + (e && e.message || String(e)));
  }
}

// ---------------- 主流程 ----------------
let firstPid = null;
let secondPid = null;
let nowinPid = null;
let launcherWin = null;
let dshWin = null;
let msedgeMode = 'unknown';
let preconditionOk = false;
const configPath = path.join(DIR, 'config.json');
const nowinConfigPath = path.join(DIR, 'nowindow-config.json');
const localappdataDir = path.join(DIR, 'localappdata');
const msedgeMarker = path.join(DIR, 'msedge-called.txt');
const msedgeExe = path.join(DIR, 'fake-browser', 'Microsoft', 'Edge', 'Application', 'msedge.exe');

async function cleanupAll() {
  if (!helper) return;
  const trackedList = [firstPid, secondPid, nowinPid].filter(Boolean);
  try {
    const all = (await helper.call('processes', {}, 4000)).processes || [];
    const victims = new Set();
    for (const root of trackedList) {
      if (all.some((p) => p.pid === root)) victims.add(root);
      for (const d of descendantsOf(all, root)) victims.add(d.pid);
    }
    const events = readFakeDshEvents(DIR);
    const nodePids = Array.from(new Set(events.filter((e) => e.event === 'start' && e.pid).map((e) => e.pid)));
    for (const p of all) if (nodePids.indexOf(p.pid) >= 0) victims.add(p.pid);
    // 把仍是 tracked 的窗口宿主（若被错误归属）也纳入
    const pidsToKill = Array.from(victims);
    if (pidsToKill.length) await helper.call('kill', { pids: pidsToKill }, 6000).catch(() => {});
  } catch (e) {}
}

async function main() {
  if (PREPARE_ONLY) {
    const info = prepare(PREPARE_ONLY);
    console.log(JSON.stringify({ prepared: true, dir: info.dir, config: info.config, nowinConfig: info.nowinConfig }));
    return 0;
  }
  if (!fs.existsSync(BIN)) {
    console.error('可执行文件不存在：' + BIN);
    return 2;
  }
  if (!fs.existsSync(configPath)) {
    console.error('缺少临时配置 ' + configPath + '（先用 --prepare 准备，或用 bash tests/run-gui-smoke.sh）');
    return 2;
  }
  fs.mkdirSync(path.join(DIR, 'spool'), { recursive: true });
  helper = new Helper(DIR, ATTACH);
  if (!ATTACH) await helper.startLocal();

  // 低完整性守卫：WebView2 需要 Medium 及以上完整性；低完整性下直接如实报告不支持并返回非零（退出码 3），
  // 绝不进入窗口测试，避免把 controller 失败前的子窗口/进程误判为 PASS（假阳性）。
  try {
    await helper.ready(25000);
    const ig = await helper.call('integrity', {}, 6000);
    integrityInfo = { level: ig.level || 'unknown', rid: ig.rid === undefined ? null : ig.rid, isLow: ig.isLow === true, raw: ig.raw || '' };
  } catch (e) {
    integrityInfo = { level: 'unknown', rid: null, isLow: false, error: String((e && e.message) || e) };
  }
  if (integrityInfo.isLow) {
    lowIntegrityAbort = true;
    console.error(LOW_INTEGRITY_MSG);
    console.log('[SKIP] ENV ' + LOW_INTEGRITY_MSG + '（integrity=' + integrityInfo.level + ', rid=' + integrityInfo.rid + '）');
    results.push({ id: 'ENV', name: '环境检查：低完整性不支持 WebView2 桌面窗口', status: 'SKIP', reason: LOW_INTEGRITY_MSG, integrity: integrityInfo });
    return 3;
  }

  await test('B0', '前置检查：可执行文件存在、测试端口空闲、PowerShell 助手可用、假 msedge 标记 exe 就绪', async () => {
    const st = fs.statSync(BIN);
    assert(st.size > 0, '可执行文件应为非空文件：' + BIN, 'size > 0', st.size);
    const ping = await helper.ready(25000);
    evidence.helper = { pid: ping.pid, ps: ping.ps };
    const ports = [API_PORT, DSH_PORT, API_PORT_NOWIN, DSH_PORT_NOWIN];
    const busy = [];
    for (const port of ports) {
      const free = await isPortFree(port);
      if (!free) busy.push(port);
    }
    assert(busy.length === 0, '测试端口应空闲（如被占用请先查明并清理）', ports, busy);
    try { fs.unlinkSync(msedgeMarker); } catch (e) {}
    const cs = await helper.call('compileMsedge', { out: msedgeExe }, 45000);
    msedgeMode = cs.mode || 'unknown';
    if (msedgeMode !== 'marker') addWarning('假 msedge 标记 exe 编译失败（' + (cs.reason || '?') + '），已回退复制 whoami.exe；无法用 marker 精确判定 msedge 未被调用');
    assert(fs.existsSync(msedgeExe), '假 msedge 占位 exe 应存在：' + msedgeExe, 'exists', 'missing');
    preconditionOk = true;
    evidence.bin = { path: BIN, size: st.size, mtime: st.mtime.toISOString() };
    evidence.ports = { api: API_PORT, dsh: DSH_PORT, apiNoWindow: API_PORT_NOWIN, dshNoWindow: DSH_PORT_NOWIN, allFreeAtStart: true };
    evidence.msedge = { mode: msedgeMode, size: cs.size || null, path: msedgeExe };
    return { bin: BIN, size: st.size, helper: ping, portsFree: ports, msedgeMode: msedgeMode };
  });

  await test('B1', 'GUI 启动：/api/health 可用，出现标题 "' + TITLE_LAUNCHER + '" 的顶层窗口且属启动器进程', async () => {
    if (!preconditionOk) throw new SkipError('前置检查 B0 未通过（助手/端口/可执行文件不可用），无法执行窗口测试');
    const out = path.join(DIR, 'launcher.stdout.log');
    const err = path.join(DIR, 'launcher.stderr.log');
    const s = await helper.call('start', {
      label: 'first',
      exe: BIN,
      args: ['serve', '--api-port', String(API_PORT), '--config', configPath],
      cwd: ROOT,
      stdout: out,
      stderr: err,
    }, 15000);
    firstPid = s.pid;
    trackPid(firstPid, 'first-launcher');
    evidence.firstPid = firstPid;
    const h = await waitHealth(API_PORT, 20000);
    evidence.health = { status: h.status, json: h.json };
    assert(h.json && h.json.ok === true, 'health.ok 应为 true', true, h.json);
    launcherWin = await waitWindow({ pid: firstPid, title: TITLE_LAUNCHER }, 12000, '启动器顶层窗口（标题 ' + TITLE_LAUNCHER + '，PID ' + firstPid + '）');
    assert(launcherWin.visible === true, '启动器窗口应可见（IsWindowVisible）', true, launcherWin.visible);
    eq(launcherWin.cls, WINDOW_CLASS, '启动器窗口类名');
    evidence.launcherWindow = launcherWin;
    evidence.windowsAfterB1 = await listWindows([firstPid], [TITLE_LAUNCHER, TITLE_DSH]);
    return { pid: firstPid, hwnd: launcherWin.hwnd, pidOfWindow: launcherWin.pid, title: launcherWin.title, cls: launcherWin.cls, visible: launcherWin.visible, health: h.json };
  });

  await test('B2', '内嵌 WebView2 生效：系统日志出现“WebView2 控制器已创建并请求导航”且无 WebView2 错误；窗口有子窗口/msedgewebview2 后代进程，WebView2Loader.dll 与用户数据目录就绪', async () => {
    if (!preconditionOk) throw new SkipError('前置检查 B0 未通过，无法执行 WebView2 检查');
    if (!launcherWin) throw new Error('B1 未取得启动器窗口，无法检查 WebView2');
    const baseDir = path.join(localappdataDir, 'dsh-web-launcher');
    const loaderPath = path.join(baseDir, 'WebView2Loader.dll');
    const webviewDataDir = path.join(baseDir, 'webview2');
    let loaderOk = false;
    let loaderSize = 0;
    let ci = { count: 0, classes: {}, titles: [] };
    let webviewProcs = [];
    let desc = [];
    let systemWebViewLogs = [];
    let controllerCreatedLogFound = false;
    let webviewErrorLogs = [];
    const controllerLogRe = /WebView2 控制器已创建并请求导航/;
    const webviewErrorRe = /WebView2 错误|创建 WebView2 控制器失败/;
    const deadline = Date.now() + 15000;
    while (Date.now() < deadline) {
      try {
        if (fs.existsSync(loaderPath)) {
          const sz = fs.statSync(loaderPath).size;
          loaderSize = sz;
          if (sz > 1000) loaderOk = true;
        }
      } catch (e) {}
      const c = await helper.call('childInfo', { hwnd: launcherWin.hwnd }, 5000);
      ci = c.info || ci;
      const allNow = (await helper.call('processes', {}, 5000)).processes || [];
      desc = descendantsOf(allNow, firstPid);
      webviewProcs = desc.filter((p) => /^msedgewebview2\.exe$/i.test(p.name || ''));
      try {
        const lr = await api('GET', '/api/logs', undefined, { timeout: 3000 });
        const ls = (lr.json && lr.json.lines) || [];
        systemWebViewLogs = ls.filter((l) => l && l.stream === 'system' && /WebView2/i.test(String(l.text || '')));
        controllerCreatedLogFound = ls.some((l) => l && l.stream === 'system' && controllerLogRe.test(String(l.text || '')));
        webviewErrorLogs = ls.filter((l) => l && webviewErrorRe.test(String(l.text || '')));
      } catch (e) {}
      const classNamesNow = Object.keys(ci.classes || {});
      const chromeNow = classNamesNow.filter((x) => /^Chrome_|^WebView/i.test(x));
      if (loaderOk && fs.existsSync(webviewDataDir) && ci.count > 0 && (chromeNow.length > 0 || webviewProcs.length > 0) && controllerCreatedLogFound) break;
      await sleep(350);
    }
    const classNames = Object.keys(ci.classes || {});
    const chromeClasses = classNames.filter((x) => /^Chrome_|^WebView/i.test(x));
    evidence.webview = {
      childInfo: ci,
      chromeClasses: chromeClasses,
      descendants: desc.map((p) => ({ pid: p.pid, ppid: p.ppid, name: p.name })),
      webviewProcs: webviewProcs.map((p) => ({ pid: p.pid, ppid: p.ppid, name: p.name })),
      loaderPath: loaderPath,
      loaderOk: loaderOk,
      loaderSize: loaderSize,
      webviewDataDirExists: fs.existsSync(webviewDataDir),
      controllerCreatedLogFound: controllerCreatedLogFound,
      systemWebViewLogs: systemWebViewLogs.slice(-10),
      webviewErrorLogs: webviewErrorLogs.slice(-10),
    };
    assert(controllerCreatedLogFound, '系统日志应出现“WebView2 控制器已创建并请求导航”', 'stream=system 且 text 含 WebView2 控制器已创建并请求导航', systemWebViewLogs.slice(-10));
    assert(webviewErrorLogs.length === 0, '系统日志不应出现 WebView2 错误 / 创建 WebView2 控制器失败', [], webviewErrorLogs.slice(-10));
    assert(loaderOk, 'WebView2Loader.dll 应释放到 ' + loaderPath + '（size > 1000）', { exists: fs.existsSync(loaderPath), size: loaderSize }, { loaderPath: loaderPath, loaderOk: loaderOk });
    assert(fs.existsSync(webviewDataDir), 'WebView2 用户数据目录应创建：' + webviewDataDir, 'exists', 'missing');
    assert(ci.count > 0 || webviewProcs.length > 0, '启动器窗口应有 WebView2 子窗口或存在 msedgewebview2.exe 后代进程', 'childCount>0 或 webviewProcs>0', { childCount: ci.count, webviewProcs: webviewProcs.length });
    assert(webviewProcs.length > 0 || chromeClasses.length > 0, 'WebView2 运行时应有 msedgewebview2.exe 后代进程或 Chrome_* 子窗口', 'msedgewebview2.exe 或 Chrome_*', { webviewProcs: webviewProcs.length, classes: classNames });
    const lg = await api('GET', '/api/logs');
    eq(lg.status, 200, 'GET /api/logs 状态码');
    assert(Array.isArray(lg.json && lg.json.lines), 'GET /api/logs 应返回 lines 数组', 'lines[]', lg.json);
    evidence.logsDuringB2 = { total: lg.json.total, nextSeq: lg.json.nextSeq, tail: (lg.json.lines || []).slice(-8) };
    return { childCount: ci.count, classes: ci.classes, webviewProcs: webviewProcs.map((p) => ({ pid: p.pid, ppid: p.ppid, name: p.name })), loaderSize: loaderSize, webviewDataDirExists: true, controllerCreatedLogFound: controllerCreatedLogFound, systemWebViewLogs: systemWebViewLogs.slice(-5), webviewErrorLogs: webviewErrorLogs.slice(-5) };
  });

  await test('B3', 'fake-dsh 运行且 POST /api/open 以 mode=webview 打开 "' + TITLE_DSH + '" 窗口，未回退假 msedge', async () => {
    if (!preconditionOk) throw new SkipError('前置检查 B0 未通过，无法执行 open 检查');
    if (!firstPid) throw new Error('B1 未启动启动器实例');
    const st = await waitFor(async () => {
      const r = await api('GET', '/api/status');
      if (r.status === 200 && r.json && r.json.state === 'running' && typeof r.json.url === 'string' && r.json.url.indexOf('token=' + TOKEN) >= 0) return r.json;
      return null;
    }, 20000, 250, '初始 dsh 状态 running 且 url 含 token=' + TOKEN);
    eq(st.state, 'running', 'status.state');
    assert(st.url.indexOf('http://127.0.0.1:' + DSH_PORT + '/') === 0, 'status.url 应指向 127.0.0.1:' + DSH_PORT, 'http://127.0.0.1:' + DSH_PORT + '/...', st.url);
    assert(st.url.indexOf('token=' + TOKEN) >= 0, 'status.url 应含 token', 'token=' + TOKEN, st.url);
    assert(st.pid || st.version, 'status 应提供 pid 或 version', 'pid/version 非空', { pid: st.pid, version: st.version });
    evidence.statusRunning = st;
    const r = await api('POST', '/api/open', undefined, { timeout: 15000 });
    eq(r.status, 200, 'POST /api/open 状态码');
    assert(r.json && r.json.ok === true, 'open.ok 应为 true', true, r.json);
    eq(r.json.mode, 'webview', 'open.mode（GUI 模式应为 webview）');
    eq(r.json.url, st.url, 'open.url 应等于 status.url');
    dshWin = await waitWindow({ pid: firstPid, title: TITLE_DSH }, 12000, 'DSH 顶层窗口（标题 ' + TITLE_DSH + '，PID ' + firstPid + '）');
    assert(dshWin.visible === true, 'DSH 窗口应可见（IsWindowVisible）', true, dshWin.visible);
    eq(dshWin.cls, WINDOW_CLASS, 'DSH 窗口类名');
    await sleep(600);
    if (msedgeMode === 'marker') {
      assert(!fs.existsSync(msedgeMarker), 'GUI 模式不应调用假 msedge.exe', 'marker 文件不存在', fs.existsSync(msedgeMarker) ? fs.readFileSync(msedgeMarker, 'utf8') : 'absent');
    } else {
      addWarning('假 msedge 标记不可用（回退 whoami），未以 marker 验证 msedge 是否被调用；仅能由 mode=webview 与窗口归属推断');
    }
    const windows = await listWindows([firstPid], [TITLE_LAUNCHER, TITLE_DSH]);
    evidence.windowsB3 = windows;
    const lg = await api('GET', '/api/logs');
    const lines = (lg.json && lg.json.lines) || [];
    const hasUrlLog = lines.some((l) => JSON.stringify(l).indexOf('dsh web: http://127.0.0.1:' + DSH_PORT + '/') >= 0);
    assert(hasUrlLog, 'GET /api/logs 应含 dsh web URL 日志行', '含 dsh web: http://127.0.0.1:' + DSH_PORT + '/', lines.slice(-12));
    evidence.logsB3 = { total: lg.json.total, nextSeq: lg.json.nextSeq, tail: lines.slice(-12) };
    return {
      open: r.json,
      dshWindow: { hwnd: dshWin.hwnd, pid: dshWin.pid, title: dshWin.title, cls: dshWin.cls, visible: dshWin.visible },
      windows: windows.map((w) => ({ pid: w.pid, title: w.title, cls: w.cls, visible: w.visible })),
      msedgeMarkerExists: fs.existsSync(msedgeMarker),
      msedgeMode: msedgeMode,
    };
  });

  await test('B5', '单实例：二次启动新建 "' + TITLE_LAUNCHER + '" 窗口并保持运行，关闭后退出且首实例不受影响', async () => {
    if (!preconditionOk) throw new SkipError('前置检查 B0 未通过，无法执行单实例检查');
    if (!firstPid) throw new Error('B1 未启动启动器实例，无法验证单实例');
    const out = path.join(DIR, 'second.stdout.log');
    const err = path.join(DIR, 'second.stderr.log');
    const s = await helper.call('start', {
      label: 'second',
      exe: BIN,
      args: ['serve', '--api-port', String(API_PORT), '--config', configPath],
      cwd: ROOT,
      stdout: out,
      stderr: err,
    }, 15000);
    secondPid = s.pid;
    trackPid(secondPid, 'second-launcher');
    const win2 = await waitWindow({ pid: secondPid, title: TITLE_LAUNCHER }, 12000, '第二实例顶层窗口（标题 ' + TITLE_LAUNCHER + '，PID ' + secondPid + '）');
    assert(win2.visible === true, '第二实例窗口应可见', true, win2.visible);
    eq(win2.cls, WINDOW_CLASS, '第二实例窗口类名');
    await sleep(900);
    const alive1 = await helper.call('alive', { pid: secondPid });
    assert(alive1.alive === true, '第二实例应保持运行（阻塞等待其窗口关闭），而不是立即退出', true, alive1.alive);
    const h1 = await api('GET', '/api/health');
    eq(h1.status, 200, '第二实例运行期间首实例 /api/health 状态码');
    const winsBefore = await listWindows([firstPid], [TITLE_LAUNCHER, TITLE_DSH]);
    const firstLauncher = winsBefore.find((w) => w.pid === firstPid && w.title === TITLE_LAUNCHER && w.visible === true);
    const firstDsh = winsBefore.find((w) => w.pid === firstPid && w.title === TITLE_DSH && w.visible === true);
    assert(firstLauncher, '首实例启动器窗口应仍在且可见', TITLE_LAUNCHER, winsBefore);
    assert(firstDsh, '首实例 DSH 窗口应仍在且可见', TITLE_DSH, winsBefore);
    const cw = await helper.call('closeWindow', { hwnd: win2.hwnd });
    assert(cw.posted === true, 'PostMessageW(WM_CLOSE) 第二实例窗口应返回非 0', true, cw.posted);
    await waitFor(async () => {
      const a = await helper.call('alive', { pid: secondPid });
      return a.alive === false;
    }, 8000, 200, '关闭窗口后第二实例进程应在 8s 内退出');
    const h2 = await api('GET', '/api/health');
    eq(h2.status, 200, '第二实例退出后首实例 /api/health 状态码');
    const winsAfter = await listWindows([firstPid], [TITLE_LAUNCHER, TITLE_DSH]);
    assert(winsAfter.some((w) => w.hwnd === firstLauncher.hwnd && w.visible === true), '第二实例退出后首实例启动器窗口应仍在', firstLauncher.hwnd, winsAfter);
    assert(winsAfter.some((w) => w.hwnd === firstDsh.hwnd && w.visible === true), '第二实例退出后首实例 DSH 窗口应仍在', firstDsh.hwnd, winsAfter);
    const secondOut = tailFile(out, 30).join('\n');
    const secondErr = tailFile(err, 20).join('\n');
    const winsSecond = await listWindows([secondPid], []);
    evidence.secondInstance = { pid: secondPid, window: win2, stdout: secondOut, stderr: secondErr, windowsAfterClose: winsSecond };
    if (secondOut.indexOf('已在运行') < 0) addWarning('第二实例 stdout 未出现“已在运行”提示（可能 stdout 缓冲或文案变化），仅作提示：' + secondOut.slice(0, 200));
    return { secondPid: secondPid, window: { hwnd: win2.hwnd, pid: win2.pid, title: win2.title, cls: win2.cls, visible: win2.visible }, aliveWhileOpen: true, exitedAfterClose: true, firstWindowsIntact: true, secondStdoutHead: secondOut.slice(0, 300) };
  });

  await test('B4', '关闭生命周期：先关启动器窗口进程仍存活；再关 "' + TITLE_DSH + '" 窗口进程 8s 内退出、fake-dsh 退出、端口释放', async () => {
    if (!preconditionOk) throw new SkipError('前置检查 B0 未通过，无法执行窗口关闭生命周期检查');
    if (!firstPid) throw new Error('B1 未启动启动器实例，无法验证关闭生命周期');
    const wins = await listWindows([firstPid], [TITLE_LAUNCHER, TITLE_DSH]);
    const lw = wins.find((w) => w.pid === firstPid && w.title === TITLE_LAUNCHER);
    const dw = wins.find((w) => w.pid === firstPid && w.title === TITLE_DSH);
    assert(lw, '应能找到首实例启动器窗口', TITLE_LAUNCHER, wins);
    assert(dw, '应能找到首实例 DSH 窗口（B3 应已打开）', TITLE_DSH, wins);
    launcherWin = lw;
    dshWin = dw;
    const eventsBefore = readFakeDshEvents(DIR);
    const startsBefore = eventsBefore.filter((e) => e.event === 'start');
    assert(startsBefore.length > 0, 'fake-dsh 应有 start 事件', '>=1', eventsBefore);
    const lastStart = startsBefore[startsBefore.length - 1];
    const lastNodePid = lastStart.pid;
    assert(lastNodePid, 'fake-dsh start 事件应含 node 进程 pid', 'pid', lastStart);
    const aliveBefore = await helper.call('alive', { pid: lastNodePid });
    assert(aliveBefore.alive === true, 'fake-dsh 的 node 子进程（PID ' + lastNodePid + '）关闭前应存活', true, aliveBefore.alive);
    // 先关启动器窗口：DSH 窗口还开着，进程应继续存活
    const c1 = await helper.call('closeWindow', { hwnd: lw.hwnd });
    assert(c1.posted === true, 'PostMessageW(WM_CLOSE) 启动器窗口应成功', true, c1.posted);
    await sleep(1800);
    const aliveAfterFirst = await helper.call('alive', { pid: firstPid });
    assert(aliveAfterFirst.alive === true, '仅关闭启动器窗口后（DSH 窗口未关）启动器进程应仍存活', true, aliveAfterFirst.alive);
    const hMid = await api('GET', '/api/health', undefined, { timeout: 3000 });
    eq(hMid.status, 200, '关闭启动器窗口后 GET /api/health 状态码');
    const winsMid = await listWindows([firstPid], [TITLE_DSH]);
    const dshStill = winsMid.find((w) => w.hwnd === dw.hwnd);
    assert(dshStill && dshStill.visible === true, '关闭启动器窗口后 DSH 窗口应仍可见', { hwnd: dw.hwnd, visible: true }, winsMid);
    evidence.afterLauncherWindowClosed = { windows: winsMid, health: hMid.json };
    // 再关 DSH 窗口：进程应退出
    const c2 = await helper.call('closeWindow', { hwnd: dw.hwnd });
    assert(c2.posted === true, 'PostMessageW(WM_CLOSE) DSH 窗口应成功', true, c2.posted);
    await waitFor(async () => {
      const a = await helper.call('alive', { pid: firstPid });
      return a.alive === false;
    }, 8000, 200, '关闭最后一个窗口后启动器进程应在 8s 内退出');
    await waitFor(async () => {
      try {
        await api('GET', '/api/health', undefined, { timeout: 700 });
        return false;
      } catch (e) {
        return true;
      }
    }, 3000, 150, '启动器退出后 GET /api/health 应不可达（连接被拒）');
    await waitFor(async () => {
      const a = await helper.call('alive', { pid: lastNodePid });
      return a.alive === false;
    }, 6000, 200, 'fake-dsh node 子进程（PID ' + lastNodePid + '）应在启动器退出后退出');
    await waitFor(async () => await isPortFree(API_PORT), 5000, 200, 'API 端口 ' + API_PORT + ' 应释放');
    let exitCode = null;
    try {
      const info = await helper.call('procInfo', { pids: [firstPid] });
      const item = (info.items || []).find((x) => x.pid === firstPid);
      if (item && typeof item.exitCode === 'number') exitCode = item.exitCode;
    } catch (e) {}
    if (exitCode !== null) eq(exitCode, 0, '启动器正常退出码');
    await sleep(300);
    const procsAfter = (await helper.call('processes', {}, 4000)).processes || [];
    const leftoverDesc = descendantsOf(procsAfter, firstPid);
    if (leftoverDesc.length) addWarning('B4：启动器退出后进程树内仍有子进程存活（' + leftoverDesc.map((p) => p.name + ':' + p.pid).join(', ') + '），B7 将兜底清理');
    const winsAfter = await listWindows([firstPid], []);
    const ownWins = winsAfter.filter((w) => w.pid === firstPid);
    assert(ownWins.length === 0, '首实例退出后不应残留其顶层窗口', 0, ownWins);
    evidence.closeLifecycle = { firstPid: firstPid, lastNodePid: lastNodePid, exitCode: exitCode, leftoverDescendants: leftoverDesc.map((p) => ({ pid: p.pid, name: p.name })) };
    return { firstPid: firstPid, lastNodePid: lastNodePid, exitCode: exitCode, healthUnreachable: true, fakeDshExited: true, apiPortFree: true, leftoverDescendants: leftoverDesc.length };
  });

  await test('B6', '--no-window 回归：不创建任何顶层窗口、无主窗口，服务可用且 autoStart=false 时状态 stopped', async () => {
    if (!preconditionOk) throw new SkipError('前置检查 B0 未通过，无法执行 --no-window 回归');
    const out = path.join(DIR, 'nowin.stdout.log');
    const err = path.join(DIR, 'nowin.stderr.log');
    const s = await helper.call('start', {
      label: 'nowin',
      exe: BIN,
      args: ['serve', '--api-port', String(API_PORT_NOWIN), '--no-window', '--config', nowinConfigPath],
      cwd: ROOT,
      stdout: out,
      stderr: err,
    }, 15000);
    nowinPid = s.pid;
    trackPid(nowinPid, 'nowin-launcher');
    const h = await waitHealth(API_PORT_NOWIN, 20000);
    assert(h.json && h.json.ok === true, '--no-window health.ok 应为 true', true, h.json);
    await sleep(1200);
    const wins = await listWindows([nowinPid], []);
    const ownAll = wins.filter((w) => w.pid === nowinPid);
    const own = ownAll.filter((w) => w.cls !== 'ConsoleWindowClass');
    const info = await helper.call('procInfo', { pids: [nowinPid] });
    const item = (info.items || []).find((x) => x.pid === nowinPid) || null;
    assert(own.length === 0, '--no-window 实例不应创建任何 GUI 顶层窗口（忽略隐藏控制台 ConsoleWindowClass）', 0, own);
    assert(item && item.alive === true, '--no-window 进程应存活', true, item);
    assert(item.mainWindowHandle === 0 && item.mainWindowTitle === '', '--no-window 进程不应有主窗口', { mainWindowHandle: 0, mainWindowTitle: '' }, item);
    const st = await http(API_PORT_NOWIN, 'GET', '/api/status');
    eq(st.status, 200, 'GET /api/status（--no-window）');
    eq(st.json && st.json.state, 'stopped', 'autoStart=false 时初始 state');
    await helper.call('kill', { pids: [nowinPid] });
    await waitFor(async () => (await helper.call('alive', { pid: nowinPid })).alive === false, 5000, 150, '--no-window 进程在 kill 后退出');
    await waitFor(async () => await isPortFree(API_PORT_NOWIN), 5000, 150, '--no-window API 端口 ' + API_PORT_NOWIN + ' 释放');
    evidence.noWindow = { pid: nowinPid, topWindows: own, consoleWindowsIgnored: ownAll.filter((w) => w.cls === 'ConsoleWindowClass'), procInfo: item, health: h.json, state: st.json.state };
    return { pid: nowinPid, topWindows: own.length, mainWindowHandle: item.mainWindowHandle, mainWindowTitle: item.mainWindowTitle, health: h.json, state: st.json.state };
  });

  await test('B7', '清理与收尾：自启 launcher、其 WebView2 后代、fake-dsh node 全部退出，端口释放，无残留窗口', async () => {
    await cleanupAll();
    await sleep(500);
    const all = (await helper.call('processes', {}, 4000)).processes || [];
    const events = readFakeDshEvents(DIR);
    const nodePids = Array.from(new Set(events.filter((e) => e.event === 'start' && e.pid).map((e) => e.pid)));
    const trackedList = [firstPid, secondPid, nowinPid].filter(Boolean);
    const leftoverTracked = all.filter((p) => trackedList.indexOf(p.pid) >= 0);
    const leftoverTree = [];
    for (const root of trackedList) {
      for (const d of descendantsOf(all, root)) {
        if (d.pid !== root) leftoverTree.push(d);
      }
    }
    const leftoverNodes = all.filter((p) => nodePids.indexOf(p.pid) >= 0);
    const ports = {};
    for (const port of [API_PORT, DSH_PORT, API_PORT_NOWIN, DSH_PORT_NOWIN]) ports[port] = await isPortFree(port);
    const wins = await listWindows(trackedList, []);
    const ourWins = wins.filter((w) => trackedList.indexOf(w.pid) >= 0);
    assert(leftoverTracked.length === 0, '不应残留自启 launcher 进程', [], leftoverTracked.map((p) => ({ pid: p.pid, name: p.name })));
    assert(leftoverTree.length === 0, '不应残留自启 launcher 的 WebView2 等子进程', [], leftoverTree.map((p) => ({ pid: p.pid, ppid: p.ppid, name: p.name })));
    assert(leftoverNodes.length === 0, '不应残留 fake-dsh node 进程', [], leftoverNodes.map((p) => ({ pid: p.pid, name: p.name })));
    for (const port of Object.keys(ports)) assert(ports[port] === true, '端口 ' + port + ' 应释放', 'free', 'in use');
    assert(ourWins.length === 0, '不应残留自启实例的顶层窗口', [], ourWins);
    evidence.cleanup = { leftoverTracked: leftoverTracked, leftoverTree: leftoverTree, leftoverNodes: leftoverNodes, ports: ports, ourWins: ourWins };
    return { ports: ports, leftoverTracked: 0, leftoverTree: 0, leftoverNodes: 0, leftoverWindows: 0 };
  });

  return 0;
}

const startedAt = new Date().toISOString();
const t0 = Date.now();
let code = 1;
try {
  code = await main();
} catch (e) {
  console.error('GUI 冒烟脚本致命错误：' + (e && e.stack || e));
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
        apiPortNoWindow: API_PORT_NOWIN,
        dshPortNoWindow: DSH_PORT_NOWIN,
        helperPid: helper && helper.ping ? helper.ping.pid : null,
        helperPs: helper && helper.ping ? helper.ping.ps : null,
        msedgeMode: msedgeMode,
        lowIntegrityAbort: lowIntegrityAbort,
        integrity: integrityInfo,
        total: results.length,
        passed: passed,
        failed: failed,
        skipped: skipped,
        warnings: warnings,
        results: results,
        evidence: evidence,
      };
      fs.writeFileSync(path.join(DIR, 'gui-report.json'), JSON.stringify(report, null, 2));
      console.log('===== GUI 冒烟汇总：total=' + results.length + ' PASS=' + passed + ' FAIL=' + failed + ' SKIP=' + skipped + ' WARN=' + warnings.length + ' 耗时=' + (Date.now() - t0) + 'ms =====');
      for (const r of results) {
        if (r.status === 'FAIL') console.log('  [FAIL] ' + r.id + ' ' + r.name + ' — ' + r.error);
        if (r.status === 'SKIP') console.log('  [SKIP] ' + r.id + ' ' + r.name + ' — ' + r.reason);
      }
      for (const w of warnings) console.log('  [WARN] ' + w);
      console.log('报告：' + path.join(DIR, 'gui-report.json'));
      if (failed > 0) code = 1;
    }
  } catch (e) {
    console.error('写报告失败：' + (e && e.stack || e));
    code = 2;
  }
  process.exit(code);
}
