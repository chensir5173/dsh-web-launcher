// tests/update-ui-integration.test.mjs — CR-33 启动器更新 UI 的真实无头浏览器集成测试（零第三方依赖）。
// 使用 Node 24 内置 WebSocket 直连 Chrome DevTools Protocol；只访问本机静态 dist 与注入的 API/SSE 替身。
// 这是渲染/交互契约验证：不连接真实后端、不替换真实安装、不启动 WebView，也不代替 CR-34/35 真机验收。
import test, { before, after } from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import net from 'node:net';
import http from 'node:http';
import { spawn } from 'node:child_process';
import { fileURLToPath } from 'node:url';

const ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');
const DIST = path.join(ROOT, 'web', 'dist');
const HOST_TOKEN = 'host-ui-test-token';
const ISO = '2026-12-27T08:00:00.000Z';
const CONFIG = { profile: 'web', dshPath: null, host: null, port: null, noOpen: true, publicUrl: null, trustedHosts: [], tlsCert: null, tlsKey: null, extraArgs: [], autoStart: true, openWindowOnLaunch: true, windowMode: 'app', closeWindowAction: 'ask', keepDshOnExit: false, autoCheckLauncherUpdates: true, logBufferSize: 5000 };
const UPGRADE = { running: false, target: null, phase: 'idle', message: null, finishedAt: null };

function candidate(overrides = {}) {
  return { version: '0.2.0', tag: 'v0.2.0', publishedAt: ISO, notes: '## 本次更新\n\n- 支持原位更新\n- 保持 **dsh** 运行\n', package: { file: 'dsh-web-launcher-0.2.0-windows-x64.zip', size: 12345678, sha256: 'a'.repeat(64) }, releasePageUrl: 'https://github.com/ChenSir5173/dsh-web-launcher/releases/tag/v0.2.0', missingPlatformReason: null, ignored: false, canStart: true, ...overrides };
}
function snapshot(overrides = {}) {
  return { schemaVersion: 1, instanceId: 'ui-test-instance', currentVersion: '0.1.7', platform: 'windows-x64', autoCheckEnabled: true, check: { inProgress: false, trigger: 'automatic', lastCheckedAt: ISO, outcome: { kind: 'available', version: '0.2.0' }, manualFailure: null }, candidate: candidate(), blockedReason: null, progress: null, result: null, warning: null, ...overrides };
}
function initialFixture(snap = snapshot()) {
  const status = { state: 'running', pid: 4242, url: 'http://127.0.0.1:3000', startedAt: ISO, exitCode: null, error: null, version: '0.4.0', profile: 'web', config: CONFIG, upgrading: false, upgrade: UPGRADE, apiPort: 17800 };
  const windowState = { visibility: 'visible', closePrompt: null, exitGuard: null, effectiveConfig: CONFIG, dsh: { state: status.state, url: status.url } };
  return { token: HOST_TOKEN, snapshot: snap, fixture: { status, config: CONFIG, health: { ok: true, version: '0.1.7', configPath: 'C:/ui-test/config.json' }, logs: { lines: [], nextSeq: 1, total: 0 }, versions: { current: '0.4.0', tags: { latest: '0.4.0' }, versions: ['0.4.0'] }, upgrade: UPGRADE, windowState } };
}

// 该函数被序列化后注入页面；只依赖浏览器全局，不能引用 Node 闭包。
function installStub(initial) {
  const api = { token: initial.token, fixture: initial.fixture, snapshot: initial.snapshot, requests: [], unknown: [], actionResponses: {}, holdNext: false, held: null, errors: [], sseInstances: [], currentSse: null };
  window.__LAUNCHER_HOST_TOKEN__ = initial.token;
  window.__uiTest = api;
  window.addEventListener('error', (e) => api.errors.push(String((e.error && e.error.stack) || e.message)));
  window.addEventListener('unhandledrejection', (e) => api.errors.push('unhandledrejection: ' + String((e.reason && e.reason.message) || e.reason)));
  const respond = (body, status = 200) => new Response(JSON.stringify(body), { status, headers: { 'content-type': 'application/json' } });
  async function handle(input, init) {
    const raw = typeof input === 'string' ? input : input.url;
    const pathname = new URL(raw, location.origin).pathname;
    const method = String((init && init.method) || 'GET').toUpperCase();
    const headers = new Headers((init && init.headers) || undefined);
    let body = null;
    if (init && typeof init.body === 'string') { try { body = JSON.parse(init.body); } catch { body = init.body; } }
    const record = { method, pathname, token: headers.get('x-launcher-host-token'), body };
    api.requests.push(record);
    if (method === 'GET') {
      const f = api.fixture;
      switch (pathname) {
        case '/api/status': return respond(f.status);
        case '/api/config': return respond(f.config);
        case '/api/health': return respond(f.health);
        case '/api/logs': return respond(f.logs);
        case '/api/versions': return respond(f.versions);
        case '/api/upgrade/status': return respond(f.upgrade);
        case '/api/upgrade': return respond(f.upgrade);
        case '/api/launcher-update': return respond(api.snapshot);
        case '/api/window/state': return respond(f.windowState);
        default: api.unknown.push('GET ' + pathname); return respond({ error: '测试替身未定义该 GET 路由：' + pathname }, 404);
      }
    }
    const action = pathname === '/api/launcher-update/check' ? 'check' : pathname === '/api/launcher-update/ignore' ? 'ignore' : pathname === '/api/launcher-update/start' ? 'start' : null;
    if (method === 'POST' && action) {
      if (!api.held && api.holdNext) {
        api.holdNext = false;
        const outcome = await new Promise((resolve) => { api.held = { resolve, action }; });
        if (outcome.status) return respond({ error: outcome.message }, outcome.status);
        if (outcome.snapshot !== undefined) api.snapshot = outcome.snapshot;
        return respond(api.snapshot);
      }
      const next = api.actionResponses[action] || api.snapshot;
      api.snapshot = next;
      return respond(next);
    }
    api.unknown.push(method + ' ' + pathname);
    return respond({ error: '测试替身未定义该路由：' + method + ' ' + pathname }, 404);
  }
  window.fetch = function (input, init) {
    return handle(input, init).catch((err) => { api.errors.push('fetch stub: ' + String(err && err.message || err)); throw err; });
  };
  class FakeEventSource {
    constructor(url) {
      this.url = url; this.listeners = new Map(); this.closed = false;
      api.sseInstances.push(this); api.currentSse = this;
      setTimeout(() => { if (api.currentSse === this) this.emit('open'); }, 0);
    }
    addEventListener(type, fn) { if (!this.listeners.has(type)) this.listeners.set(type, []); this.listeners.get(type).push(fn); }
    removeEventListener(type, fn) { this.listeners.set(type, (this.listeners.get(type) || []).filter((f) => f !== fn)); }
    close() { this.closed = true; }
    emit(type, payload) {
      if (this.closed) return;
      const event = (type === 'open' || type === 'error') ? new Event(type) : new MessageEvent(type, { data: JSON.stringify(payload === undefined ? {} : payload) });
      for (const fn of [...(this.listeners.get(type) || [])]) fn.call(this, event);
    }
  }
  window.EventSource = FakeEventSource;
  api.resolveHeld = (next) => { const h = api.held; api.held = null; if (next !== undefined) api.snapshot = next; h && h.resolve({ snapshot: api.snapshot }); };
  api.rejectHeld = (status, message) => { const h = api.held; api.held = null; h && h.resolve({ status, message }); };
  api.emit = (type, payload) => { if (api.currentSse) api.currentSse.emit(type, payload); };
  api.fail = () => { api.emit('error'); };
}

function findBrowser() {
  const candidates = [];
  if (process.env.CHROME_PATH) candidates.push(process.env.CHROME_PATH);
  if (process.platform === 'win32') {
    const pf = process.env.PROGRAMFILES || 'C:/Program Files';
    const pf86 = process.env['PROGRAMFILES(X86)'] || 'C:/Program Files (x86)';
    const local = process.env.LOCALAPPDATA || '';
    candidates.push(path.join(pf, 'Google/Chrome/Application/chrome.exe'), path.join(pf86, 'Google/Chrome/Application/chrome.exe'), path.join(pf86, 'Microsoft/Edge/Application/msedge.exe'), path.join(pf, 'Microsoft/Edge/Application/msedge.exe'));
    if (local) candidates.push(path.join(local, 'Google/Chrome/Application/chrome.exe'), path.join(local, 'Microsoft/Edge/Application/msedge.exe'));
  } else if (process.platform === 'darwin') {
    candidates.push('/Applications/Google Chrome.app/Contents/MacOS/Google Chrome', '/Applications/Microsoft Edge.app/Contents/MacOS/Microsoft Edge', '/Applications/Chromium.app/Contents/MacOS/Chromium');
  } else {
    candidates.push('/usr/bin/google-chrome', '/usr/bin/google-chrome-stable', '/usr/bin/chromium', '/usr/bin/chromium-browser', '/usr/bin/microsoft-edge');
  }
  const found = candidates.find((p) => p && fs.existsSync(p));
  if (!found) throw new Error('UI_BROWSER_UNAVAILABLE: 未找到 Chrome/Chromium/Edge。请安装浏览器或设置 CHROME_PATH；门禁不会跳过或伪通过。已探测：' + candidates.join(', '));
  return found;
}
function freePort(host) {
  return new Promise((resolve, reject) => { const s = net.createServer(); s.once('error', reject); s.listen(0, host, () => { const port = s.address().port; s.close(() => resolve(port)); }); });
}
const MIME = { '.html': 'text/html; charset=utf-8', '.js': 'text/javascript; charset=utf-8', '.mjs': 'text/javascript; charset=utf-8', '.css': 'text/css; charset=utf-8', '.json': 'application/json', '.svg': 'image/svg+xml', '.png': 'image/png', '.ico': 'image/x-icon', '.woff2': 'font/woff2' };
let server; let browser; let browserProcess; let profileDir; let baseUrl; let browserStderr = '';

async function waitHttp(url, timeoutMs, shouldStop = () => false) {
  const deadline = Date.now() + timeoutMs; let lastError;
  while (Date.now() < deadline) {
    if (shouldStop()) throw new Error('浏览器进程提前退出：' + browserStderr.slice(-2000));
    try { const res = await fetch(url); if (res.ok) return await res.json(); lastError = new Error('HTTP ' + res.status); } catch (err) { lastError = err; }
    await new Promise((r) => setTimeout(r, 100));
  }
  throw new Error('等待 ' + url + ' 超时：' + String(lastError) + '；stderr=' + browserStderr.slice(-2000));
}

before(async () => {
  const indexPath = path.join(DIST, 'index.html');
  if (!fs.existsSync(indexPath)) throw new Error('UI_DIST_MISSING: ' + indexPath + ' 不存在；请先运行 npm --prefix web run build。');
  server = http.createServer((req, res) => {
    try {
      const pathname = decodeURIComponent(new URL(req.url, 'http://127.0.0.1').pathname);
      const rel = pathname === '/' ? 'index.html' : pathname.slice(1);
      const file = path.resolve(DIST, rel);
      if (file !== DIST && !file.startsWith(DIST + path.sep)) { res.writeHead(403); res.end('forbidden'); return; }
      if (!fs.existsSync(file) || !fs.statSync(file).isFile()) { res.writeHead(404); res.end('not found'); return; }
      res.writeHead(200, { 'content-type': MIME[path.extname(file).toLowerCase()] || 'application/octet-stream', 'cache-control': 'no-store' });
      fs.createReadStream(file).pipe(res);
    } catch { res.writeHead(400); res.end('bad request'); }
  });
  await new Promise((resolve, reject) => { server.once('error', reject); server.listen(0, '127.0.0.1', resolve); });
  baseUrl = 'http://127.0.0.1:' + server.address().port;
  const executable = findBrowser();
  const port = await freePort('127.0.0.1');
  profileDir = fs.mkdtempSync(path.join(os.tmpdir(), 'dsh-update-ui-cdp-'));
  const args = ['--headless=new', '--remote-debugging-port=' + port, '--user-data-dir=' + profileDir, '--no-first-run', '--no-default-browser-check', '--disable-gpu', '--disable-extensions', '--disable-background-networking', '--disable-component-update', '--disable-sync', '--metrics-recording-only', '--mute-audio', '--window-size=1280,900', '--remote-allow-origins=*', 'about:blank'];
  // 用临时文件接收 stderr，而不是匿名管道：受限 Windows 会话中 Node 的 pipes 会被主机拒绝。
  const stderrFile = path.join(profileDir, 'headless-stderr.log');
  const stderrFd = fs.openSync(stderrFile, 'a');
  try { browserProcess = spawn(executable, args, { stdio: ['ignore', 'ignore', stderrFd], windowsHide: true }); } finally { fs.closeSync(stderrFd); }
  browserProcess.once('error', (err) => { browserStderr += '\n[spawn error] ' + err.message; });
  browserProcess.once('exit', (code, signal) => { browserStderr += '\n[exit code=' + code + ' signal=' + signal + ']'; });
  const readStderr = () => { try { return fs.readFileSync(stderrFile, 'utf8'); } catch { return browserStderr; } };
  try { await waitHttp('http://127.0.0.1:' + port + '/json/version', 15000, () => browserProcess.exitCode !== null); } catch (err) { throw new Error(err.message + '；Chrome stderr=' + readStderr().slice(-3000)); }
  browser = { port, executable };
});

after(async () => {
  if (browserProcess && browserProcess.exitCode === null) {
    try {
      if (process.platform === 'win32') spawn('taskkill', ['/PID', String(browserProcess.pid), '/T', '/F'], { stdio: 'ignore', windowsHide: true });
      else browserProcess.kill('SIGKILL');
    } catch {}
    await new Promise((resolve) => { const timer = setTimeout(resolve, 3000); browserProcess.once('exit', () => { clearTimeout(timer); resolve(); }); });
  }
  if (server) { server.closeAllConnections?.(); await new Promise((resolve) => server.close(resolve)); }
  if (profileDir) { for (let i = 0; i < 5; i++) { try { fs.rmSync(profileDir, { recursive: true, force: true }); break; } catch { await new Promise((r) => setTimeout(r, 200)); } } }
});

class Cdp {
  constructor(ws) { this.ws = ws; this.nextId = 1; this.pending = new Map(); this.listeners = new Map(); this.errors = []; ws.addEventListener('message', (ev) => this.onMessage(ev)); }
  static async connect(url) { const ws = new WebSocket(url); await new Promise((resolve, reject) => { ws.addEventListener('open', resolve, { once: true }); ws.addEventListener('error', () => reject(new Error('CDP WebSocket 连接失败')), { once: true }); }); return new Cdp(ws); }
  onMessage(ev) { const msg = JSON.parse(String(ev.data)); if (msg.id) { const p = this.pending.get(msg.id); if (!p) return; this.pending.delete(msg.id); if (msg.error) p.reject(new Error(p.method + ': ' + msg.error.message)); else p.resolve(msg.result); return; } if (msg.method === 'Runtime.exceptionThrown') this.errors.push(msg.params.exceptionDetails?.exception?.description || msg.params.exceptionDetails?.text || 'exception'); if (msg.method === 'Runtime.consoleAPICalled' && msg.params.type === 'error') this.errors.push('console.error: ' + msg.params.args.map((a) => a.value ?? a.description ?? '').join(' ')); for (const fn of this.listeners.get(msg.method) || []) fn(msg.params); }
  on(method, fn) { if (!this.listeners.has(method)) this.listeners.set(method, []); this.listeners.get(method).push(fn); }
  send(method, params = {}) { const id = this.nextId++; return new Promise((resolve, reject) => { this.pending.set(id, { resolve, reject, method }); this.ws.send(JSON.stringify({ id, method, params })); }); }
  close() { try { this.ws.close(); } catch {} }
}

async function openPage(snap = snapshot()) {
  const created = await (await fetch('http://127.0.0.1:' + browser.port + '/json/new?about:blank', { method: 'PUT' })).json();
  if (!created.webSocketDebuggerUrl) throw new Error('无法创建 Chrome page target：' + JSON.stringify(created));
  const cdp = await Cdp.connect(created.webSocketDebuggerUrl);
  await cdp.send('Page.enable'); await cdp.send('Runtime.enable');
  await cdp.send('Page.addScriptToEvaluateOnNewDocument', { source: '(' + installStub.toString() + ')(' + JSON.stringify(initialFixture(snap)) + ');' });
  const q = (sel) => 'document.querySelector(' + JSON.stringify(sel) + ')';
  async function evaluate(expression) { const res = await cdp.send('Runtime.evaluate', { expression, awaitPromise: true, returnByValue: true }); if (res.exceptionDetails) throw new Error('页面脚本异常：' + (res.exceptionDetails.exception?.description || res.exceptionDetails.text)); return res.result.value; }
  async function waitFor(expression, label, timeoutMs = 8000) { const deadline = Date.now() + timeoutMs; let last; while (Date.now() < deadline) { try { const val = await evaluate(expression); if (val) return val; last = val; } catch (err) { last = err; } await new Promise((r) => setTimeout(r, 50)); } let diag = ''; try { diag = JSON.stringify({ body: await evaluate('document.body.innerText'), uiErrors: await evaluate('window.__uiTest.errors'), cdpErrors: cdp.errors, requests: await evaluate('window.__uiTest.requests'), unknown: await evaluate('window.__uiTest.unknown') }); } catch (err) { diag = String(err); } throw new Error('等待失败 [' + label + ']；最后值=' + JSON.stringify(last) + '；诊断=' + diag); }
  async function clickExpr(expr) { const rect = await evaluate('(() => { const el = (' + expr + '); if (!el) return null; el.scrollIntoView({ block: "center", inline: "center" }); const r = el.getBoundingClientRect(); if (r.width <= 0 || r.height <= 0) return null; return { x: r.left + r.width / 2, y: r.top + r.height / 2 }; })()'); if (!rect) throw new Error('点击目标不可见：' + expr); await cdp.send('Input.dispatchMouseEvent', { type: 'mouseMoved', x: rect.x, y: rect.y }); await cdp.send('Input.dispatchMouseEvent', { type: 'mousePressed', x: rect.x, y: rect.y, button: 'left', clickCount: 1 }); await cdp.send('Input.dispatchMouseEvent', { type: 'mouseReleased', x: rect.x, y: rect.y, button: 'left', clickCount: 1 }); }
  const click = (sel) => clickExpr(q(sel));
  const buttonExpr = (scope, text) => '[...(((' + q(scope) + ') || document).querySelectorAll("button"))].find((b) => b.textContent.trim() === ' + JSON.stringify(text) + ')';
  const clickButton = (scope, text) => clickExpr(buttonExpr(scope, text));
  async function pressKey(key, shift = false) { const keys = { Tab: { code: 'Tab', vk: 9 }, Escape: { code: 'Escape', vk: 27 } }; const k = keys[key]; if (!k) throw new Error('未支持按键：' + key); const base = { key, code: k.code, windowsVirtualKeyCode: k.vk, nativeVirtualKeyCode: k.vk, modifiers: shift ? 8 : 0 }; await cdp.send('Input.dispatchKeyEvent', { type: 'rawKeyDown', ...base }); await cdp.send('Input.dispatchKeyEvent', { type: 'keyUp', ...base }); }
  await cdp.send('Page.navigate', { url: baseUrl + '/#/upgrade' });
  await waitFor('document.readyState === "complete" && !!document.querySelector(".launch-card") && window.__uiTest && window.__uiTest.sseInstances.length > 0', '首屏与 SSE 连接');
  // 首个 open 还会触发自动 reconcile；等待该轮请求落定，避免把初始读取误计为手动动作。
  await new Promise((r) => setTimeout(r, 80));
  return { cdp, evaluate, waitFor, click, clickExpr, clickButton, pressKey, q, buttonExpr };
}

const activeText = '(document.activeElement && document.activeElement.textContent || "").trim()';
const dialog = qSel('.lud-dialog');
function qSel(sel) { return 'document.querySelector(' + JSON.stringify(sel) + ')'; }

test('横幅→详情→真实键盘：版本/平台/说明可见，焦点进入并循环，Escape 关闭后归还触发按钮', async () => {
  const p = await openPage();
  try {
    await p.waitFor('!!document.querySelector(".lud-banner") && document.querySelector(".lud-banner").innerText.includes("启动器有新版本")', '候选横幅');
    assert.equal(await p.evaluate('window.__uiTest.requests.some((r) => r.method === "POST")'), false, '打开页面不得自动提交更新动作');
    await p.click('.lud-banner .primary');
    await p.waitFor('!!document.querySelector(".lud-detail")', '详情弹层');
    const detail = await p.evaluate('(() => { const d = document.querySelector(".lud-detail"); return { state: d.dataset.state, text: d.innerText, role: d.getAttribute("role"), modal: d.getAttribute("aria-modal") }; })()');
    assert.equal(detail.state, 'ready'); assert.equal(detail.role, 'dialog'); assert.equal(detail.modal, 'true');
    assert.match(detail.text, /启动器有新版本|发现启动器新版本/); assert.match(detail.text, /0\.2\.0/);
    assert.match(detail.text, /Windows（x64）/); assert.match(detail.text, /支持原位更新/); assert.match(detail.text, /更新期间 dsh 保持运行/);
    assert.equal(await p.evaluate('document.querySelector(".lud-detail").contains(document.activeElement)'), true, '打开后焦点必须进入 dialog');
    await p.pressKey('Tab');
    assert.equal(await p.evaluate(activeText), '忽略此版本', '从 dialog 按 Tab 应落入首个可操作按钮');
    await p.pressKey('Tab', true);
    assert.equal(await p.evaluate(activeText), '立即更新', '在首个按钮按 Shift+Tab 应绕回最后一个按钮');
    await p.pressKey('Tab');
    assert.equal(await p.evaluate(activeText), '忽略此版本', '在最后一个按钮按 Tab 应回到首个按钮');
    await p.pressKey('Escape');
    await p.waitFor('!document.querySelector(".lud-detail")', 'Escape 关闭详情');
    assert.equal(await p.evaluate(activeText), '查看更新', '关闭后焦点必须回到原来的查看更新按钮');
    assert.deepEqual(await p.evaluate('window.__uiTest.unknown'), []);
  } finally { p.cdp.close(); }
});

test('检查更新：等待时禁用并拒绝无凭据，POST 携带宿主令牌，完成态显示已是最新', async () => {
  const p = await openPage();
  try {
    await p.evaluate('window.__uiTest.holdNext = true');
    await p.clickButton('.launch-card', '检查更新');
    await p.waitFor('window.__uiTest.requests.some((r) => r.method === "POST")', 'check 请求');
    await p.waitFor('!!document.querySelector(".launch-card button[disabled]")', '检查中禁用态');
    const pending = await p.evaluate('(() => { const b = [...document.querySelectorAll(".launch-card button")].find((x) => x.disabled); return b ? b.textContent.trim() : null; })()');
    assert.match(pending, /检查中/);
    const req = await p.evaluate('window.__uiTest.requests.find((r) => r.method === "POST")');
    assert.deepEqual({ method: req.method, pathname: req.pathname, token: req.token, body: req.body }, { method: 'POST', pathname: '/api/launcher-update/check', token: HOST_TOKEN, body: {} });
    const upToDate = snapshot({ candidate: null, check: { inProgress: false, trigger: 'manual', lastCheckedAt: new Date().toISOString(), outcome: { kind: 'up-to-date', latestVersion: '0.2.0' }, manualFailure: null } });
    await p.evaluate('window.__uiTest.resolveHeld(' + JSON.stringify(upToDate) + ')');
    await p.waitFor('!document.querySelector(".lud-banner") && document.querySelector(".launch-card").innerText.includes("已是最新")', '已是最新结果');
    assert.equal(await p.evaluate('window.__uiTest.requests.filter((r) => r.method === "POST").length'), 1);
    assert.equal(await p.evaluate('window.__uiTest.unknown.length'), 0);
  } finally { p.cdp.close(); }
});

test('忽略此版本：POST /ignore 带 version 与宿主令牌，等待时禁用，成功后横幅和详情退出', async () => {
  const p = await openPage();
  try {
    await p.click('.lud-banner .primary'); await p.waitFor('!!document.querySelector(".lud-detail")', '详情');
    await p.evaluate('window.__uiTest.holdNext = true');
    await p.clickButton('.lud-detail', '忽略此版本');
    await p.waitFor('window.__uiTest.requests.some((r) => r.method === "POST")', 'ignore 请求');
    const req = await p.evaluate('window.__uiTest.requests.find((r) => r.method === "POST")');
    assert.deepEqual({ pathname: req.pathname, token: req.token, body: req.body }, { pathname: '/api/launcher-update/ignore', token: HOST_TOKEN, body: { version: '0.2.0' } });
    assert.equal(await p.evaluate('(() => { const b = [...document.querySelectorAll(".lud-detail button")].find((x) => x.textContent.includes("忽略此版本")); return b && b.disabled; })()'), true, '待处理期间忽略按钮必须禁用');
    await p.evaluate('window.__uiTest.resolveHeld(' + JSON.stringify(snapshot({ candidate: candidate({ ignored: true, canStart: false }) })) + ')');
    await p.waitFor('!document.querySelector(".lud-detail") && !document.querySelector(".lud-banner")', '忽略后关闭');
    assert.equal(await p.evaluate('window.__uiTest.requests.filter((r) => r.method === "POST").length'), 1);
  } finally { p.cdp.close(); }
});

test('立即更新：POST /start 后由 SSE 推进下载→校验→成功结果；进度不可 Escape/遮罩关闭且结果可键盘完成', async () => {
  const p = await openPage();
  try {
    await p.click('.lud-banner .primary'); await p.waitFor('!!document.querySelector(".lud-detail")', '详情');
    await p.evaluate('window.__uiTest.holdNext = true');
    await p.clickButton('.lud-detail', '立即更新');
    await p.waitFor('window.__uiTest.requests.some((r) => r.method === "POST")', 'start 请求');
    const req = await p.evaluate('window.__uiTest.requests.find((r) => r.method === "POST")');
    assert.deepEqual({ pathname: req.pathname, token: req.token, body: req.body }, { pathname: '/api/launcher-update/start', token: HOST_TOKEN, body: { version: '0.2.0' } });
    await p.waitFor('document.querySelector(".lud-detail") && document.querySelector(".lud-detail").getAttribute("aria-busy") === "true"', 'start 提交中');
    const downloading = snapshot({ candidate: candidate({ canStart: false }), progress: { transactionId: 'tx-ui-1', version: '0.2.0', phase: 'downloading', detail: '正在下载更新包', completed: 52428800, total: 104857600, cancellable: true } });
    await p.evaluate('window.__uiTest.resolveHeld(' + JSON.stringify(downloading) + ')');
    await p.waitFor('!!document.querySelector(".lud-progress")', '进度对话框');
    const download = await p.evaluate('(() => { const d = document.querySelector(".lud-progress"); const bar = d.querySelector("[role=progressbar]"); return { state: d.dataset.state, title: d.querySelector("#lud-progress-title").innerText, desc: d.querySelector("#lud-progress-desc").innerText, bar: bar ? bar.getAttribute("aria-valuenow") : null, text: d.innerText, focused: d.contains(document.activeElement), active: (document.activeElement.textContent || "").trim() }; })()');
    assert.equal(download.state, 'downloading'); assert.equal(download.title, '正在下载更新'); assert.equal(download.bar, '50');
    assert.match(download.text, /下载更新包/); assert.match(download.text, /50%/); assert.match(download.text, /更新进行中/);
    assert.match(download.desc, /0\.2\.0/);
    assert.equal(download.focused, true, '进度对话框须接管焦点');
    await p.pressKey('Escape'); await new Promise((r) => setTimeout(r, 120));
    assert.equal(await p.evaluate('!!document.querySelector(".lud-progress")'), true, '更新进行中 Escape 不可关闭');
    await p.cdp.send('Input.dispatchMouseEvent', { type: 'mousePressed', x: 6, y: 6, button: 'left', clickCount: 1 }); await p.cdp.send('Input.dispatchMouseEvent', { type: 'mouseReleased', x: 6, y: 6, button: 'left', clickCount: 1 }); await new Promise((r) => setTimeout(r, 120));
    assert.equal(await p.evaluate('!!document.querySelector(".lud-progress")'), true, '更新进行中点击遮罩不可关闭');
    await p.pressKey('Tab');
    assert.equal(await p.evaluate('document.querySelector(".lud-progress").contains(document.activeElement)'), true, '无可操作按钮时 Tab 焦点留在进度对话框');
    const beforeProgressGets = await p.evaluate('window.__uiTest.requests.filter((r) => r.method === "GET" && r.pathname === "/api/launcher-update").length');
    const verifying = snapshot({ candidate: candidate({ canStart: false }), progress: { transactionId: 'tx-ui-1', version: '0.2.0', phase: 'verifying', detail: '校验更新包', completed: 100, total: 100, cancellable: false } });
    await p.evaluate('window.__uiTest.snapshot = ' + JSON.stringify(verifying) + '; window.__uiTest.emit("launcher-update", {})');
    await p.waitFor('document.querySelector(".lud-progress").dataset.state === "verifying"', 'SSE 推进到校验');
    const verify = await p.evaluate('(() => { const d = document.querySelector(".lud-progress"); return { title: d.querySelector("#lud-progress-title").innerText, bar: d.querySelector("[role=progressbar]").getAttribute("aria-valuenow"), text: d.innerText }; })()');
    assert.equal(verify.title, '正在校验并准备交接'); assert.equal(verify.bar, '100'); assert.match(verify.text, /更新包已下载完成/);
    const afterProgressGets = await p.evaluate('window.__uiTest.requests.filter((r) => r.method === "GET" && r.pathname === "/api/launcher-update").length');
    assert.ok(afterProgressGets > beforeProgressGets, 'SSE launcher-update 必须触发重新读取权威快照');
    const success = snapshot({ candidate: null, progress: null, result: { transactionId: 'tx-ui-1', version: '0.2.0', outcome: 'success', phase: 'committed', message: '', at: new Date().toISOString() } });
    await p.evaluate('window.__uiTest.snapshot = ' + JSON.stringify(success) + '; window.__uiTest.emit("launcher-update", {})');
    await p.waitFor('!!document.querySelector(".lud-progress[data-state=success]")', 'SSE 推进到成功结果');
    const done = await p.evaluate('(() => { const d = document.querySelector(".lud-progress"); return { title: d.querySelector("#lud-progress-title").innerText, text: d.innerText, active: (document.activeElement.textContent || "").trim(), focused: d.contains(document.activeElement) }; })()');
    assert.match(done.title, /启动器已更新到 v0\.2\.0/); assert.match(done.text, /配置/); assert.match(done.text, /保持运行/);
    await p.pressKey('Tab');
    assert.equal(await p.evaluate(activeText), '完成', '成功结果中 Tab 焦点应循环在完成按钮');
    await p.pressKey('Escape');
    await p.waitFor('!document.querySelector(".lud-dialog")', 'Escape 关闭可关闭结果');
    assert.equal(await p.evaluate('window.__uiTest.requests.filter((r) => r.method === "POST").length'), 1, '结果展示不得重复提交 start');
    assert.deepEqual(await p.evaluate('window.__uiTest.unknown'), []);
  } finally { p.cdp.close(); }
});

test('动作被后端拒绝：显示具体原因、解除提交锁定并允许再次尝试；中止结果可经按钮重试', async () => {
  const p = await openPage();
  try {
    await p.click('.lud-banner .primary'); await p.waitFor('!!document.querySelector(".lud-detail")', '详情');
    await p.evaluate('window.__uiTest.holdNext = true');
    await p.clickButton('.lud-detail', '立即更新');
    await p.waitFor('!!window.__uiTest.held', 'start 挂起');
    await p.evaluate('window.__uiTest.rejectHeld(409, "已有更新事务正在进行，请稍后重试。")');
    await p.waitFor('!!document.querySelector(".lud-inline-error")', '409 错误提示');
    const err = await p.evaluate('document.querySelector(".lud-inline-error").innerText');
    assert.match(err, /已有更新事务正在进行/);
    await p.waitFor('document.querySelector(".lud-detail").getAttribute("aria-busy") !== "true"', '解除提交中');
    const enabled = await p.evaluate('(() => { const b = [...document.querySelectorAll(".lud-detail button")].find((x) => x.textContent.trim() === "立即更新"); return !!b && !b.disabled; })()');
    assert.equal(enabled, true, '错误后必须允许再次尝试');
    // 服务端结果快照先到：进入 aborted 结果视图，重试按钮必须重新发 POST start。
    const aborted = snapshot({ candidate: candidate({ canStart: true }), progress: null, result: { transactionId: 'tx-ui-abort', version: '0.2.0', outcome: 'failed', phase: 'aborted', message: '另一个退出流程占用了交接触发。', at: new Date().toISOString() } });
    await p.evaluate('window.__uiTest.snapshot = ' + JSON.stringify(aborted) + '; window.__uiTest.actionResponses.start = ' + JSON.stringify(snapshot({ candidate: candidate({ canStart: false }), progress: { transactionId: 'tx-ui-retry', version: '0.2.0', phase: 'downloading', detail: '重试下载中', completed: 1, total: 10, cancellable: true } })) + '; window.__uiTest.emit("launcher-update", {})');
    await p.waitFor('!!document.querySelector(".lud-progress[data-state=aborted]")', '中止结果');
    const abortedView = await p.evaluate('(() => { const d = document.querySelector(".lud-progress"); return { text: d.innerText, title: d.querySelector("#lud-progress-title").innerText }; })()');
    assert.match(abortedView.title, /更新已中止/); assert.match(abortedView.text, /重试更新/);
    await p.clickButton('.lud-progress', '重试更新');
    await p.waitFor('window.__uiTest.requests.filter((r) => r.method === "POST").length === 2', '重试 POST');
    await p.waitFor('!!document.querySelector(".lud-progress[data-state=downloading]")', '重试后进度');
    const posts = await p.evaluate('window.__uiTest.requests.filter((r) => r.method === "POST").map((r) => ({ pathname: r.pathname, token: r.token, body: r.body }))');
    assert.deepEqual(posts, [
      { pathname: '/api/launcher-update/start', token: HOST_TOKEN, body: { version: '0.2.0' } },
      { pathname: '/api/launcher-update/start', token: HOST_TOKEN, body: { version: '0.2.0' } },
    ]);
    assert.deepEqual(await p.evaluate('window.__uiTest.unknown'), []);
  } finally { p.cdp.close(); }
});

test('SSE 断连：显示重连提示，自动重建连接后恢复并补齐权威快照', async () => {
  const p = await openPage();
  try {
    await p.waitFor('!!document.querySelector(".lud-banner")', '初始横幅');
    const firstInstances = await p.evaluate('window.__uiTest.sseInstances.length');
    assert.equal(firstInstances, 1);
    await p.evaluate('window.__uiTest.fail()');
    await p.waitFor('!!document.querySelector(".conn-banner")', '断连提示');
    const banner = await p.evaluate('document.querySelector(".conn-banner").innerText');
    assert.match(banner, /实时连接已中断/); assert.match(banner, /自动重连/);
    const refreshed = snapshot({ candidate: candidate({ version: '0.2.1', tag: 'v0.2.1' }), check: { inProgress: false, trigger: 'automatic', lastCheckedAt: new Date().toISOString(), outcome: { kind: 'available', version: '0.2.1' }, manualFailure: null } });
    await p.evaluate('window.__uiTest.snapshot = ' + JSON.stringify(refreshed));
    await p.waitFor('window.__uiTest.sseInstances.length >= 2 && !window.__uiTest.currentSse.closed', '自动重连 EventSource', 10000);
    const beforeOpenGets = await p.evaluate('window.__uiTest.requests.filter((r) => r.method === "GET" && r.pathname === "/api/launcher-update").length');
    await p.evaluate('window.__uiTest.emit("open")');
    await p.waitFor('!document.querySelector(".conn-banner")', '连接恢复');
    await p.waitFor('document.querySelector(".launch-card").innerText.includes("0.2.1")', '重连后补取新快照');
    const afterOpenGets = await p.evaluate('window.__uiTest.requests.filter((r) => r.method === "GET" && r.pathname === "/api/launcher-update").length');
    assert.ok(afterOpenGets > beforeOpenGets, '重连 open 必须重新读取 launcher-update');
    assert.deepEqual(await p.evaluate('window.__uiTest.unknown'), []);
  } finally { p.cdp.close(); }
});
