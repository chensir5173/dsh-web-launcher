#!/usr/bin/env node
// fake-npm.mjs — 模拟 npm，供 DSH Web Launcher 升级流程黑盒测试使用（零依赖）。
// 拦截:
//   npm view @deepseek-ai/dsh versions dist-tags --json（合并查询，输出 { versions, dist-tags }）
//   npm view @deepseek-ai/dsh versions --json（兼容旧格式）
//   npm view @deepseek-ai/dsh dist-tags --json（兼容旧格式）
//   npm install -g @deepseek-ai/dsh@<ver>
// 环境变量:
//   FAKE_NPM_LOG            调用参数日志文件（JSONL）
//   FAKE_DSH_VERSION_FILE   安装成功后把目标版本写入该文件（fake-dsh --version 读取）
//   FAKE_NPM_FAIL=1         所有 install 模拟失败
//   FAKE_NPM_FAIL_FILE      文件内容以 fail 开头时 install 模拟失败（可在测试中动态切换）
//   FAKE_NPM_DELAY_MS       每步延时，默认 300ms（4 步 ≈ 1.2s）
import fs from 'node:fs';
import process from 'node:process';

const argv = process.argv.slice(2);
const logFile = process.env.FAKE_NPM_LOG || '';
const versionFile = process.env.FAKE_DSH_VERSION_FILE || '';
const FAKE_VERSIONS = ['0.2.2-rc.5', '0.3.0-alpha.1', '0.3.0-rc.2'];
const FAKE_TAGS = { latest: '0.3.0-rc.2', alpha: '0.3.0-alpha.1', next: '0.3.0-rc.2' };

function record(obj) {
  if (!logFile) return;
  try { fs.appendFileSync(logFile, JSON.stringify(obj) + '\n'); } catch {}
}
function sleep(ms) { return new Promise((r) => setTimeout(r, ms)); }
function shouldFail() {
  if (process.env.FAKE_NPM_FAIL === '1') return true;
  const ctl = process.env.FAKE_NPM_FAIL_FILE;
  if (ctl) {
    try { if (fs.readFileSync(ctl, 'utf8').trim().startsWith('fail')) return true; } catch {}
  }
  return false;
}

const cmd = argv[0];

if (cmd === 'view') {
  // npm view <pkg> <field> --json
  const field = argv[2];
  record({ event: 'view', argv, pid: process.pid });
  if (field === 'versions' && argv[3] === 'dist-tags') {
    process.stdout.write(JSON.stringify({ versions: FAKE_VERSIONS, 'dist-tags': FAKE_TAGS }) + '\n');
    process.exit(0);
  }
  if (field === 'versions') {
    process.stdout.write(JSON.stringify(FAKE_VERSIONS) + '\n');
    process.exit(0);
  }
  if (field === 'dist-tags') {
    process.stdout.write(JSON.stringify(FAKE_TAGS) + '\n');
    process.exit(0);
  }
  process.stderr.write('fake-npm: unsupported view field: ' + String(field) + '\n');
  process.exit(1);
}

if (cmd === 'install') {
  const spec = argv[argv.length - 1] || '';
  const m = /^@deepseek-ai\/dsh@(.+)$/.exec(spec);
  const version = m ? m[1] : null;
  const fail = shouldFail();
  record({ event: 'install', argv, version, fail, pid: process.pid });
  if (!m) {
    process.stderr.write('fake-npm: unsupported install spec: ' + spec + '\n');
    process.exit(1);
  }
  let delay = 300;
  const envDelay = parseInt(process.env.FAKE_NPM_DELAY_MS || '', 10);
  if (Number.isFinite(envDelay) && envDelay >= 0) delay = envDelay;
  const steps = [
    'fake-npm: resolving @deepseek-ai/dsh@' + version,
    'fake-npm: fetching tarball for @deepseek-ai/dsh@' + version,
    'fake-npm: extracting @deepseek-ai/dsh@' + version,
    'fake-npm: linking global bin dsh',
  ];
  (async () => {
    for (let i = 0; i < steps.length; i++) {
      if (fail && i === 1) {
        process.stdout.write(steps[i] + '\n');
        await sleep(delay);
        process.stderr.write('npm ERR! code E404\n');
        process.stderr.write('npm ERR! 404 Not Found - @deepseek-ai/dsh@' + version + ' (fake-npm simulated failure)\n');
        record({ event: 'install-failed', version, pid: process.pid });
        process.exit(1);
      }
      process.stdout.write(steps[i] + '\n');
      await sleep(delay);
    }
    if (versionFile) {
      try { fs.writeFileSync(versionFile, version + '\n'); } catch {}
    }
    process.stdout.write('added 1 package, and audited 2 packages in 1s\n');
    record({ event: 'install-ok', version, pid: process.pid });
    process.exit(0);
  })();
  // 保持事件循环直到异步流程结束
} else {
  process.stderr.write('fake-npm: unsupported command: ' + JSON.stringify(argv) + '\n');
  process.exit(1);
}
