#!/usr/bin/env node
// fake-dsh.mjs — 模拟 dsh CLI，供 DSH Web Launcher 集成测试/黑盒测试使用（零依赖，Node 18+）。
//
// 命令行参数（未知参数忽略，但仍记入 start 事件的 argv）:
//   --version | -V               打印版本后退出（版本来自 FAKE_DSH_VERSION_FILE，缺省 0.2.2-rc.5）
//   --profile <name>             缺省 web
//   --host <host>                缺省 127.0.0.1
//   --port <port>                缺省 3080；0 表示让系统分配（真实端口见 URL / listening 事件）
//   --no-open / --verbose        透传行为；--verbose 额外打印两行并产生一条 verbose 心跳
//   --after-exit-writer ...      内部使用：退出后延迟追加一行日志（父进程以 detached 方式拉起）
//   --fake-child                 内部使用：子进程模式（父进程用 stdin 管道拉起）
//
// 环境变量:
//   FAKE_DSH_LOG=path            JSONL 事件日志：start/listening/child-start/ready/heartbeat/signal/exit/after-exit ...
//   FAKE_DSH_VERSION_FILE=path   --version 读取的版本文件
//   FAKE_DSH_PID_FILE=path       start 前把本进程 PID 写入该文件
//   FAKE_DSH_CHILD=1             额外拉起一个子进程（缺省关闭）
//   FAKE_DSH_CHILD_PID_FILE=path 子进程 PID 写入该文件
//   FAKE_DSH_CHILD_PORT=N        子进程在 127.0.0.1:N 上提供 HTTP / 与 /child（缺省 0=不监听）
//   FAKE_DSH_CHILD_LOG=path      子进程心跳行追加到该文件
//   FAKE_DSH_HEARTBEAT_MS=N      每 N ms 向 stdout 追加 `fake-dsh: heartbeat seq=<n> pid=<pid>` 并记 heartbeat 事件
//   FAKE_DSH_CHILD_HEARTBEAT_MS=N 子进程心跳间隔（stdout + FAKE_DSH_CHILD_LOG）
//   FAKE_DSH_APPEND_LOG=path     每条 stdout 行同步追加到该文件（模拟持久运行日志；启动器退出后心跳仍会追加）
//   FAKE_DSH_AFTER_EXIT_MS=N     退出时另起 detached 写入器，N ms 后向 FAKE_DSH_APPEND_LOG 追加 `fake-dsh: after-exit ...`
//   FAKE_DSH_READY_DELAY_MS=N    打印 URL 之前的就绪延迟，缺省 200
//   FAKE_DSH_NO_URL=1            正常监听但不打印 URL（模拟一直卡在 Starting）
//   FAKE_DSH_FAIL_START=1        启动即失败：stderr 一行 + 退出码，不监听
//   FAKE_DSH_FAIL_CODE=N         失败/崩溃退出码，缺省 7
//   FAKE_DSH_EXIT_AFTER_MS=N     ready 后 N ms 自行退出（模拟运行中崩溃），退出码 FAKE_DSH_FAIL_CODE
//   FAKE_DSH_IGNORE_SIGNALS=1    忽略 SIGTERM/SIGINT/SIGBREAK（模拟无法停止的进程；测试须兜底 kill）
//
// 行为: 默认在 http://<urlHost>:<port>/ 真正提供 HTTP 服务（GET / 与 GET /health 返回 JSON 200）；
//       打印 `fake-dsh: pid=<pid>` 与 `dsh web: http://.../?token=test_token_123`，保持运行直到被信号结束。
import fs from 'node:fs';
import http from 'node:http';
import process from 'node:process';
import { spawn } from 'node:child_process';

const argv = process.argv.slice(2);
const scriptPath = process.argv[1];
const logFile = process.env.FAKE_DSH_LOG || '';
const versionFile = process.env.FAKE_DSH_VERSION_FILE || '';
const appendLogPath = process.env.FAKE_DSH_APPEND_LOG || '';
const failCode = Number(process.env.FAKE_DSH_FAIL_CODE || 7) || 7;

function record(obj) {
  if (!logFile) return;
  try {
    fs.appendFileSync(logFile, JSON.stringify({ ts: Date.now(), ...obj }) + '\n');
  } catch {}
}

function appendText(file, text) {
  try { fs.appendFileSync(file, text); } catch {}
}

// stdout 的每一行同时落到 FAKE_DSH_APPEND_LOG（持久日志模拟）。
function stdoutLine(line) {
  process.stdout.write(line + '\n');
  if (appendLogPath) appendText(appendLogPath, line + '\n');
}

function argValue(name, def) {
  const i = argv.indexOf(name);
  if (i >= 0 && i + 1 < argv.length) return argv[i + 1];
  const pref = name + '=';
  const hit = argv.find((a) => a.startsWith(pref));
  return hit ? hit.slice(pref.length) : def;
}

function writePidFile(file) {
  if (!file) return;
  try { fs.writeFileSync(file, String(process.pid)); } catch {}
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

const writerIdx = argv.indexOf('--after-exit-writer');
if (writerIdx >= 0) {
  // detached 一次性写入器：父进程（fake dsh）退出后延迟追加一行日志与 after-exit 事件。
  const target = argv[writerIdx + 1] || appendLogPath;
  const delayMs = Number(argv[writerIdx + 2] || 0) || 0;
  const payload = argv[writerIdx + 3] || 'fake-dsh: after-exit';
  record({ event: 'after-exit-writer', pid: process.pid, target, delayMs });
  setTimeout(() => {
    appendText(target, payload + '\n');
    record({ event: 'after-exit', pid: process.pid, payload });
    process.exit(0);
  }, delayMs);
} else if (argv.includes('--fake-child')) {
  runChild();
} else {
  runServer();
}

function runChild() {
  const parent = Number(argValue('--parent-pid', String(process.ppid))) || process.ppid;
  let exiting = false;
  function finish(code) {
    if (exiting) return;
    exiting = true;
    record({ event: 'child-exit', pid: process.pid, code });
    process.exit(code);
  }

  record({ event: 'child-start', pid: process.pid, parent });
  writePidFile(process.env.FAKE_DSH_CHILD_PID_FILE);

  // stdin 由父进程持有：父进程退出/被杀后管道关闭 → 子进程跟着退出（进程树语义）。
  // Windows 沙箱禁止新建匿名管道：子进程改用 NUL，不注册 stdin 关闭即退出。
  if (process.platform !== 'win32') {
    process.stdin.resume();
    process.stdin.on('end', () => finish(0));
    process.stdin.on('close', () => finish(0));
  } else {
    // stdin 不是可等待的管道；保留一个长定时器，模拟应一直存活到父进程树被结束。
    setInterval(() => {}, 1 << 30);
  }
  process.on('SIGINT', () => finish(0));
  process.on('SIGTERM', () => finish(0));
  process.on('SIGBREAK', () => finish(0));

  const childLog = process.env.FAKE_DSH_CHILD_LOG || '';
  const beatMs = Number(process.env.FAKE_DSH_CHILD_HEARTBEAT_MS || 0) || 0;
  if (beatMs > 0) {
    let seq = 0;
    setInterval(() => {
      seq += 1;
      const line = 'fake-dsh-child: heartbeat seq=' + seq + ' pid=' + process.pid;
      stdoutLine(line);
      if (childLog) appendText(childLog, line + '\n');
      record({ event: 'child-heartbeat', seq, pid: process.pid });
    }, beatMs);
  }

  const childPort = Number(process.env.FAKE_DSH_CHILD_PORT || 0) || 0;
  if (childPort > 0) {
    const helpServer = http.createServer((req, res) => {
      const pathname = String(req.url || '/').split('?')[0];
      const ok = pathname === '/' || pathname === '/child';
      const payload = JSON.stringify({ ok, role: 'child', pid: process.pid, parent });
      res.writeHead(ok ? 200 : 404, {
        'content-type': 'application/json',
        'content-length': Buffer.byteLength(payload),
      });
      res.end(payload);
    });
    helpServer.on('error', (err) => {
      process.stderr.write('fake-dsh-child: listen error: ' + (err && err.code ? err.code + ' ' : '') + (err && err.message ? err.message : String(err)) + '\n');
      record({ event: 'child-listen-error', pid: process.pid, port: childPort, code: err && err.code, message: String(err && err.message ? err.message : err) });
      finish(failCode);
    });
    helpServer.listen(childPort, '127.0.0.1', () => {
      record({ event: 'child-listening', pid: process.pid, port: childPort });
    });
  }
}

function runServer() {
  if (process.env.FAKE_DSH_FAIL_START === '1') {
    const message = 'fake-dsh: simulated startup failure (FAKE_DSH_FAIL_START)';
    record({ event: 'start-failure', pid: process.pid, code: failCode, message });
    process.stderr.write(message + '\n');
    process.exit(failCode);
  }

  const profile = argValue('--profile', 'web');
  const host = argValue('--host', '127.0.0.1');
  let port = Number(argValue('--port', '3080'));
  if (!Number.isInteger(port) || port < 0) port = 3080;
  const verbose = argv.includes('--verbose');
  const noOpen = argv.includes('--no-open');
  const urlHost = (host === '0.0.0.0' || host === '::') ? '127.0.0.1' : host;
  const token = 'test_token_123';
  let readyDelay = Number(process.env.FAKE_DSH_READY_DELAY_MS || 200);
  if (!Number.isFinite(readyDelay) || readyDelay < 0) readyDelay = 200;

  writePidFile(process.env.FAKE_DSH_PID_FILE);
  record({ event: 'start', argv, pid: process.pid, ppid: process.ppid, profile, host, port, verbose, noOpen });
  stdoutLine('fake-dsh: pid=' + process.pid);
  process.stderr.write('fake-dsh: (stderr) mock warning line\n');

  let child = null;
  let readyUrl = '';
  let exiting = false;
  let heartbeatTimer = null;
  let verboseTimer = null;
  let exitTimer = null;
  let readyTimer = null;

  function spawnChild() {
    if (process.env.FAKE_DSH_CHILD !== '1') return;
    try {
      child = spawn(process.execPath, [scriptPath, '--fake-child', '--parent-pid', String(process.pid), '--profile', profile], {
        stdio: [process.platform === 'win32' ? 'ignore' : 'pipe', 'inherit', 'inherit'],
        env: process.env,
      });
    } catch (err) {
      record({ event: 'child-spawn-error', pid: process.pid, message: String(err && err.message ? err.message : err) });
      return;
    }
    record({ event: 'child-spawned', pid: child.pid || 0, parent: process.pid });
    child.on('exit', (code, signal) => record({ event: 'child-exit-observed', pid: child.pid || 0, code, signal }));
  }

  function scheduleAfterExit() {
    const afterMs = Number(process.env.FAKE_DSH_AFTER_EXIT_MS || 0) || 0;
    if (!(afterMs > 0) || !appendLogPath) return;
    const payload = 'fake-dsh: after-exit pid=' + process.pid + ' ts=' + Date.now();
    try {
      const writer = spawn(process.execPath, [scriptPath, '--after-exit-writer', appendLogPath, String(afterMs), payload], {
        detached: true,
        stdio: 'ignore',
        env: process.env,
      });
      writer.unref();
    } catch {}
  }

  function shutdown(source, code) {
    if (exiting) return;
    exiting = true;
    clearInterval(heartbeatTimer);
    clearTimeout(verboseTimer);
    clearTimeout(exitTimer);
    clearTimeout(readyTimer);
    record({ event: 'exit', pid: process.pid, code, source });
    if (appendLogPath) appendText(appendLogPath, 'fake-dsh: exit source=' + source + ' pid=' + process.pid + ' code=' + code + '\n');
    try { if (child && child.pid) child.kill('SIGTERM'); } catch {}
    try { server.close(); } catch {}
    scheduleAfterExit();
    process.exit(code);
  }

  function onSignal(signal) {
    if (process.env.FAKE_DSH_IGNORE_SIGNALS === '1') {
      record({ event: 'signal-ignored', pid: process.pid, signal });
      return;
    }
    record({ event: 'signal', pid: process.pid, signal });
    shutdown('signal:' + signal, 0);
  }
  process.on('SIGINT', () => onSignal('SIGINT'));
  process.on('SIGTERM', () => onSignal('SIGTERM'));
  process.on('SIGBREAK', () => onSignal('SIGBREAK'));

  const server = http.createServer((req, res) => {
    const pathname = String(req.url || '/').split('?')[0];
    if (pathname === '/' || pathname === '/health') {
      const payload = JSON.stringify({ ok: true, role: 'dsh', pid: process.pid, url: readyUrl || null });
      res.writeHead(200, {
        'content-type': 'application/json',
        'content-length': Buffer.byteLength(payload),
      });
      res.end(payload);
    } else {
      res.writeHead(404, { 'content-type': 'text/plain' });
      res.end('not found');
    }
  });
  server.on('error', (err) => {
    const message = 'fake-dsh: listen error: ' + (err && err.code ? err.code + ' ' : '') + (err && err.message ? err.message : String(err));
    process.stderr.write(message + '\n');
    record({ event: 'listen-error', pid: process.pid, host, port, code: err && err.code, message });
    process.exit(failCode);
  });
  server.listen(port, host, () => {
    const actualPort = server.address().port;
    record({ event: 'listening', pid: process.pid, host, port: actualPort });

    const lines = [
      'fake-dsh: mock dsh starting',
      'fake-dsh: profile=' + profile + ' host=' + host + ' port=' + actualPort + ' no-open=' + noOpen,
      'fake-dsh: argv=' + JSON.stringify(argv),
      'dsh web: listening on ' + urlHost + ':' + actualPort,
    ];
    for (const line of lines) stdoutLine(line);

    spawnChild();

    readyTimer = setTimeout(() => {
      if (exiting) return;
      if (process.env.FAKE_DSH_NO_URL === '1') {
        record({ event: 'ready-suppressed', pid: process.pid, port: actualPort });
        return;
      }
      readyUrl = 'http://' + urlHost + ':' + actualPort + '/?token=' + token;
      stdoutLine('dsh web: ' + readyUrl);
      if (verbose) {
        stdoutLine('fake-dsh: verbose line 1: config loaded');
        stdoutLine('fake-dsh: verbose line 2: session token issued');
      }
      record({ event: 'ready', url: readyUrl, pid: process.pid, port: actualPort, childPid: child && child.pid ? child.pid : 0 });

      const heartbeatMs = Number(process.env.FAKE_DSH_HEARTBEAT_MS || 0) || 0;
      if (heartbeatMs > 0) {
        let seq = 0;
        heartbeatTimer = setInterval(() => {
          seq += 1;
          stdoutLine('fake-dsh: heartbeat seq=' + seq + ' pid=' + process.pid);
          record({ event: 'heartbeat', seq, pid: process.pid });
        }, heartbeatMs);
      }
      const exitAfter = Number(process.env.FAKE_DSH_EXIT_AFTER_MS || 0) || 0;
      if (exitAfter > 0) exitTimer = setTimeout(() => shutdown('exit-after', failCode), exitAfter);
    }, readyDelay);

    if (verbose) {
      verboseTimer = setTimeout(() => {
        if (!exiting) stdoutLine('fake-dsh: verbose heartbeat');
      }, 600);
    }
  });
}
