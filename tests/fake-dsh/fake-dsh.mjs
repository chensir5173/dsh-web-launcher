#!/usr/bin/env node
// fake-dsh.mjs — 模拟 dsh CLI，供 DSH Web Launcher 黑盒测试使用（零依赖）。
// 支持: --version / --profile web / --port N / --host / --no-open / --verbose / 其它参数忽略
// 行为: 打印若干日志后输出 "dsh web: http://127.0.0.1:<port>/?token=test_token_123"，并保持运行直到被杀。
import fs from 'node:fs';
import process from 'node:process';

const argv = process.argv.slice(2);
const logFile = process.env.FAKE_DSH_LOG || '';
const versionFile = process.env.FAKE_DSH_VERSION_FILE || '';

function record(obj) {
  if (!logFile) return;
  try { fs.appendFileSync(logFile, JSON.stringify(obj) + '\n'); } catch {}
}
function argValue(name, def) {
  const i = argv.indexOf(name);
  if (i >= 0 && i + 1 < argv.length) return argv[i + 1];
  const pref = name + '=';
  const hit = argv.find((a) => a.startsWith(pref));
  return hit ? hit.slice(pref.length) : def;
}
function readInstalledVersion() {
  let ver = '0.2.2-rc.5';
  if (versionFile) {
    try {
      const v = fs.readFileSync(versionFile, 'utf8').trim();
      if (v) ver = v;
    } catch {}
  }
  return ver;
}

if (argv.includes('--version') || argv.includes('-V')) {
  const ver = readInstalledVersion();
  record({ event: 'version', argv, version: ver, pid: process.pid });
  process.stdout.write(ver + '\n');
  process.exit(0);
}

const profile = argValue('--profile', 'web');
const host = argValue('--host', '127.0.0.1');
const port = parseInt(argValue('--port', '3080'), 10) || 3080;
const verbose = argv.includes('--verbose');
const noOpen = argv.includes('--no-open');
const urlHost = (host === '0.0.0.0' || host === '::') ? '127.0.0.1' : host;
const token = 'test_token_123';
const listenUrl = 'http://' + urlHost + ':' + port + '/?token=' + token;

record({ event: 'start', argv, pid: process.pid, profile, host, port, verbose, noOpen });
process.stderr.write('fake-dsh: (stderr) mock warning line\n');

const lines = [
  'fake-dsh: mock dsh starting',
  'fake-dsh: profile=' + profile + ' host=' + host + ' port=' + port + ' no-open=' + noOpen,
  'fake-dsh: argv=' + JSON.stringify(argv),
  'dsh web: listening on ' + urlHost + ':' + port,
];
for (const line of lines) process.stdout.write(line + '\n');

setTimeout(() => {
  process.stdout.write('dsh web: ' + listenUrl + '\n');
  if (verbose) {
    process.stdout.write('fake-dsh: verbose line 1: config loaded\n');
    process.stdout.write('fake-dsh: verbose line 2: session token issued\n');
  }
  record({ event: 'ready', url: listenUrl, pid: process.pid });
}, 200);

if (verbose) setTimeout(() => process.stdout.write('fake-dsh: verbose heartbeat\n'), 600);

// 保持运行直到被 taskkill / 信号结束
const keepAlive = setInterval(() => {}, 1 << 30);
function shutdown(code) {
  clearInterval(keepAlive);
  record({ event: 'exit', pid: process.pid, code });
  process.exit(code || 0);
}
process.on('SIGINT', () => shutdown(0));
process.on('SIGTERM', () => shutdown(0));
process.on('SIGBREAK', () => shutdown(0));
