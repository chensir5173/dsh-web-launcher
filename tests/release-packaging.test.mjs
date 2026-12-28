// tests/release-packaging.test.mjs — 发行包契约（scripts/release/package-contract.mjs）与打包脚本的契约/真实产物测试。
import test from 'node:test';
import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import {
  INSTALL_MARKER_NAME,
  INSTALL_MARKER_SCHEMA_VERSION,
  PACKAGE_PREFIX,
  PLATFORM_WINDOWS_X64,
  PLATFORM_MACOS_X64,
  PLATFORM_MACOS_ARM64,
  SUPPORTED_PLATFORMS,
  PackageContractError,
  PackageContractUsageError,
  normalizeOs,
  normalizeArch,
  platformFor,
  hostPlatform,
  getPlatformSpec,
  entrypointFor,
  archFor,
  expectedArchiveRootEntries,
  packageFileName,
  stagingDirName,
  createInstallMarker,
  serializeInstallMarker,
  validateInstallMarkerObject,
  parseInstallMarker,
  validateArchiveEntries,
  validatePackagedInstall,
  assertBinaryArchMatchesPlatform,
  archiveLayout,
} from '../scripts/release/package-contract.mjs';
import { darwinPlatform, requiredRepoFiles, requiredTools } from '../scripts/build-release.mjs';

const ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');
const VERSION = '0.1.7';
const CONTRACT_SCRIPT = path.join(ROOT, 'scripts', 'release', 'package-contract.mjs');
const MACOS_SCRIPT = path.join(ROOT, 'scripts', 'package-macos.sh');
const PS1_SCRIPT = path.join(ROOT, 'scripts', 'package-release.ps1');
const BUILD_SCRIPT = path.join(ROOT, 'scripts', 'build-release.mjs');

// 真实打包产物的条目清单（macOS zip 根：.app/ 与 README.md；marker 在 .app/Contents/Resources/）。
const MACOS_ENTRIES = [
  'README.md',
  'DSH Web Launcher.app/',
  'DSH Web Launcher.app/Contents/',
  'DSH Web Launcher.app/Contents/_CodeSignature/',
  'DSH Web Launcher.app/Contents/_CodeSignature/CodeResources',
  'DSH Web Launcher.app/Contents/MacOS/',
  'DSH Web Launcher.app/Contents/MacOS/dsh-web-launcher',
  'DSH Web Launcher.app/Contents/Resources/',
  'DSH Web Launcher.app/Contents/Resources/launcher-install.json',
  'DSH Web Launcher.app/Contents/Resources/AppIcon.icns',
  'DSH Web Launcher.app/Contents/Info.plist',
  'DSH Web Launcher.app/Contents/PkgInfo',
];
const WINDOWS_ENTRIES = ['dsh-web-launcher.exe', 'README.md', 'launcher-install.json'];

function macMarkerText(version = VERSION, platform = PLATFORM_MACOS_X64) {
  return serializeInstallMarker(createInstallMarker({ version, platform }));
}

function errorCode(err) {
  return err instanceof PackageContractError || err instanceof PackageContractUsageError ? err.name : null;
}

test('平台与架构映射：x64/arm64 别名归一化，未知架构与不支持的组合都拒绝，禁止把 arm64 标成 x64', () => {
  assert.deepEqual(SUPPORTED_PLATFORMS, ['windows-x64', 'macos-x64', 'macos-arm64']);
  assert.equal(normalizeOs('darwin'), 'macos');
  assert.equal(normalizeOs('macOS'), 'macos');
  assert.equal(normalizeOs('windows'), 'windows');
  assert.equal(normalizeOs('win32'), 'windows');
  assert.equal(normalizeArch('x86_64'), 'x64');
  assert.equal(normalizeArch('amd64'), 'x64');
  assert.equal(normalizeArch('x64'), 'x64');
  assert.equal(normalizeArch('arm64'), 'arm64');
  assert.equal(normalizeArch('aarch64'), 'arm64');
  assert.equal(platformFor('windows', 'x86_64'), PLATFORM_WINDOWS_X64);
  assert.equal(platformFor('macos', 'x86_64'), PLATFORM_MACOS_X64);
  assert.equal(platformFor('macos', 'arm64'), PLATFORM_MACOS_ARM64);
  assert.equal(platformFor('macos', 'aarch64'), PLATFORM_MACOS_ARM64);
  // arm64 必须命名为 macos-arm64，绝不能变成 macos-x64。
  assert.notEqual(platformFor('macos', 'arm64'), PLATFORM_MACOS_X64);
  // 不支持的组合：windows-arm64 明确拒绝，不冒充 windows-x64。
  assert.throws(() => platformFor('windows', 'arm64'), (e) => errorCode(e) === 'PackageContractError');
  // 未知架构/系统拒绝，不默认当作 x64。
  for (const raw of ['ppc', 'mips', 'riscv64', '', null, undefined]) {
    assert.throws(() => normalizeArch(raw), (e) => errorCode(e) === 'PackageContractError', String(raw));
  }
  assert.throws(() => normalizeOs('linux'), (e) => errorCode(e) === 'PackageContractError');
  assert.equal(hostPlatform('darwin', 'x64'), PLATFORM_MACOS_X64);
  assert.equal(hostPlatform('darwin', 'arm64'), PLATFORM_MACOS_ARM64);
  assert.equal(hostPlatform('win32', 'x64'), PLATFORM_WINDOWS_X64);
})

test('布局契约：macOS zip 根为 .app/ 与 README.md（marker 在 .app/Contents/Resources），Windows zip 根含 exe、README、marker', () => {
  const mac = archiveLayout(PLATFORM_MACOS_X64);
  assert.equal(mac.entrypoint, 'Contents/MacOS/dsh-web-launcher');
  assert.equal(mac.executableRelative, 'Contents/MacOS/dsh-web-launcher');
  assert.equal(mac.appBundle, 'DSH Web Launcher.app');
  assert.equal(mac.markerRelative, 'Contents/Resources/launcher-install.json');
  assert.equal(mac.markerArchivePath, 'DSH Web Launcher.app/Contents/Resources/launcher-install.json');
  assert.equal(mac.entrypointArchivePath, 'DSH Web Launcher.app/Contents/MacOS/dsh-web-launcher');
  assert.deepEqual(mac.archiveRootEntries, ['DSH Web Launcher.app/', 'README.md']);
  assert.deepEqual(expectedArchiveRootEntries(PLATFORM_MACOS_X64), ['DSH Web Launcher.app/', 'README.md']);
  assert.deepEqual(archiveLayout(PLATFORM_MACOS_ARM64), { ...mac, platform: PLATFORM_MACOS_ARM64, arch: 'arm64' });

  const win = archiveLayout(PLATFORM_WINDOWS_X64);
  assert.equal(win.entrypoint, 'dsh-web-launcher.exe');
  assert.equal(win.executableRelative, 'dsh-web-launcher.exe');
  assert.equal(win.appBundle, null);
  assert.equal(win.markerRelative, 'launcher-install.json');
  assert.equal(win.markerArchivePath, 'launcher-install.json');
  assert.equal(win.entrypointArchivePath, 'dsh-web-launcher.exe');
  assert.deepEqual(win.archiveRootEntries, ['dsh-web-launcher.exe', 'README.md', 'launcher-install.json']);
  assert.equal(entrypointFor(PLATFORM_MACOS_ARM64), 'Contents/MacOS/dsh-web-launcher');
  assert.equal(archFor(PLATFORM_MACOS_ARM64), 'arm64');
  assert.equal(archFor(PLATFORM_WINDOWS_X64), 'x64');
})

test('文件名契约：Windows 固定 windows-x64 命名，macOS 按架构命名；拒绝 win-x64 与非严格版本', () => {
  assert.equal(packageFileName(VERSION, PLATFORM_WINDOWS_X64), 'dsh-web-launcher-0.1.7-windows-x64.zip');
  assert.equal(packageFileName(VERSION, PLATFORM_MACOS_X64), 'dsh-web-launcher-0.1.7-macos-x64.zip');
  assert.equal(packageFileName(VERSION, PLATFORM_MACOS_ARM64), 'dsh-web-launcher-0.1.7-macos-arm64.zip');
  assert.ok(packageFileName(VERSION, PLATFORM_MACOS_ARM64).endsWith('-macos-arm64.zip'));
  assert.ok(!packageFileName(VERSION, PLATFORM_MACOS_ARM64).includes('x64'));
  assert.equal(stagingDirName(VERSION, PLATFORM_WINDOWS_X64), 'dsh-web-launcher-0.1.7');
  assert.equal(stagingDirName(VERSION, PLATFORM_MACOS_X64), 'dsh-web-launcher-0.1.7-macos');
  assert.equal(stagingDirName(VERSION, PLATFORM_MACOS_ARM64), 'dsh-web-launcher-0.1.7-macos');
  assert.equal(PACKAGE_PREFIX, 'dsh-web-launcher');
  for (const badPlatform of ['win-x64', 'windows-arm64', 'macos-universal', '']) {
    assert.throws(() => packageFileName(VERSION, badPlatform), (e) => errorCode(e) === 'PackageContractError', badPlatform);
  }
  for (const badVersion of ['v0.1.7', '0.1.7-rc.1', '0.1', '01.1.7', '0.1.7+build', '']) {
    assert.throws(() => packageFileName(badVersion, PLATFORM_WINDOWS_X64), (e) => errorCode(e) === 'PackageContractError', badVersion);
  }
})

test('launcher-install.json：字段、序列化、回环与严格拒绝（缺/多/类型/平台/arch/entrypoint/managed）', () => {
  const macMarker = createInstallMarker({ version: VERSION, platform: PLATFORM_MACOS_X64 });
  assert.deepEqual(macMarker, {
    schemaVersion: 1,
    version: VERSION,
    platform: 'macos-x64',
    arch: 'x64',
    entrypoint: 'Contents/MacOS/dsh-web-launcher',
    managed: true,
  });
  assert.deepEqual(Object.keys(macMarker), ['schemaVersion', 'version', 'platform', 'arch', 'entrypoint', 'managed']);
  assert.equal(INSTALL_MARKER_NAME, 'launcher-install.json');
  assert.equal(INSTALL_MARKER_SCHEMA_VERSION, 1);
  const winMarker = createInstallMarker({ version: VERSION, platform: PLATFORM_WINDOWS_X64 });
  assert.deepEqual(winMarker, { schemaVersion: 1, version: VERSION, platform: 'windows-x64', arch: 'x64', entrypoint: 'dsh-web-launcher.exe', managed: true });
  const armMarker = createInstallMarker({ version: VERSION, platform: PLATFORM_MACOS_ARM64 });
  assert.equal(armMarker.arch, 'arm64');
  assert.equal(armMarker.platform, 'macos-arm64');

  const text = serializeInstallMarker(macMarker);
  assert.ok(text.startsWith('{\n  "schemaVersion": 1,\n  "version": "0.1.7",\n'));
  assert.ok(text.endsWith('\n'));
  assert.deepEqual(parseInstallMarker(text), macMarker);
  assert.deepEqual(validateInstallMarkerObject(parseInstallMarker(text)), macMarker);
  assert.deepEqual(parseInstallMarker(serializeInstallMarker(winMarker)), winMarker);

  const badCases = [
    null,
    [],
    { ...macMarker, managed: false },
    { ...macMarker, managed: 'true' },
    { ...macMarker, schemaVersion: 2 },
    { ...macMarker, version: 'v0.1.7' },
    { ...macMarker, platform: 'macos-arm64', arch: 'x64' },
    { ...macMarker, platform: 'windows-x64', entrypoint: 'dsh-web-launcher' },
    { ...macMarker, entrypoint: 'DSH Web Launcher.app/Contents/MacOS/dsh-web-launcher' },
    { ...macMarker, platform: 'win-x64' },
    { ...macMarker, extra: true },
    (() => { const copy = { ...macMarker }; delete copy.entrypoint; return copy; })(),
  ];
  for (const bad of badCases) {
    assert.throws(() => validateInstallMarkerObject(bad), (e) => errorCode(e) === 'PackageContractError', JSON.stringify(bad));
  }
  for (const badText of ['not json', '[]', JSON.stringify({ ...macMarker, managed: false })]) {
    assert.throws(() => parseInstallMarker(badText), (e) => errorCode(e) === 'PackageContractError', badText);
  }
  assert.throws(() => createInstallMarker({ version: '0.1', platform: PLATFORM_MACOS_X64 }), (e) => errorCode(e) === 'PackageContractError');
})

test('归档条目校验：拒绝回车根 marker、缺必需文件、web/ 旧布局、路径逃逸、重复条目与多余文件', () => {
  assert.equal(validateArchiveEntries(PLATFORM_MACOS_X64, MACOS_ENTRIES).platform, PLATFORM_MACOS_X64);
  assert.equal(validateArchiveEntries(PLATFORM_MACOS_ARM64, MACOS_ENTRIES).platform, PLATFORM_MACOS_ARM64);
  assert.equal(validateArchiveEntries(PLATFORM_WINDOWS_X64, WINDOWS_ENTRIES).platform, PLATFORM_WINDOWS_X64);

  const macMissing = [
    MACOS_ENTRIES.filter((e) => e !== 'DSH Web Launcher.app/Contents/MacOS/dsh-web-launcher'),
    MACOS_ENTRIES.filter((e) => e !== 'DSH Web Launcher.app/Contents/Resources/launcher-install.json'),
    MACOS_ENTRIES.filter((e) => e !== 'DSH Web Launcher.app/Contents/Resources/AppIcon.icns'),
    MACOS_ENTRIES.filter((e) => e !== 'DSH Web Launcher.app/Contents/Info.plist'),
    MACOS_ENTRIES.filter((e) => e !== 'DSH Web Launcher.app/Contents/PkgInfo'),
    MACOS_ENTRIES.filter((e) => e !== 'README.md'),
  ];
  for (const entries of macMissing) {
    assert.throws(() => validateArchiveEntries(PLATFORM_MACOS_X64, entries), (e) => errorCode(e) === 'PackageContractError' && /缺少必需条目/.test(e.message), JSON.stringify(entries));
  }
  // marker 误放到 zip 根（旧方案）在 macOS 不允许，也缺 .app/Contents/Resources 的必需 marker。
  const rootMarker = [...MACOS_ENTRIES.filter((e) => e !== 'DSH Web Launcher.app/Contents/Resources/launcher-install.json'), 'launcher-install.json'];
  assert.throws(() => validateArchiveEntries(PLATFORM_MACOS_X64, rootMarker), (e) => /缺少必需条目|未允许的条目/.test(e.message));
  // 旧布局的 web/ 与 .app 内多余文件、.app 根散落 marker 都拒绝。
  for (const extra of ['web/', 'web/index.html', 'DSH Web Launcher.app/launcher-install.json', 'DSH Web Launcher.app/Contents/MacOS/extra.txt', 'debug.log']) {
    assert.throws(() => validateArchiveEntries(PLATFORM_MACOS_X64, [...MACOS_ENTRIES, extra]), (e) => errorCode(e) === 'PackageContractError' && /未允许的条目/.test(e.message), extra);
  }
  // 路径逃逸/非法路径/重复/空条目。
  for (const bad of ['../evil', '/etc/passwd', 'DSH Web Launcher.app\\Contents\\Info.plist', 'C:/x', 'DSH Web Launcher.app//Contents/Info.plist', 'a\\u0000b']) {
    assert.throws(() => validateArchiveEntries(PLATFORM_MACOS_X64, [...MACOS_ENTRIES, bad]), (e) => errorCode(e) === 'PackageContractError', bad);
  }
  assert.throws(() => validateArchiveEntries(PLATFORM_MACOS_X64, [...MACOS_ENTRIES, 'README.md']), (e) => /重复/.test(e.message));
  assert.throws(() => validateArchiveEntries(PLATFORM_MACOS_X64, [...MACOS_ENTRIES, 'DSH Web Launcher.app']), (e) => /重复/.test(e.message));
  assert.throws(() => validateArchiveEntries(PLATFORM_MACOS_X64, []), (e) => errorCode(e) === 'PackageContractError');
  // Windows 只允许 exe、README.md、launcher-install.json 三件；缺 marker/多文件都拒绝。
  for (const entries of [['dsh-web-launcher.exe', 'README.md'], ['dsh-web-launcher.exe', 'launcher-install.json'], ['dsh-web-launcher.exe', 'README.md', 'launcher-install.json', 'web/index.html']]) {
    assert.throws(() => validateArchiveEntries(PLATFORM_WINDOWS_X64, entries), (e) => errorCode(e) === 'PackageContractError', JSON.stringify(entries));
  }
})

test('组合校验：条目 + marker 必须与平台/版本/入口一致', () => {
  const ok = validatePackagedInstall({ platform: PLATFORM_MACOS_X64, version: VERSION, entries: MACOS_ENTRIES, markerText: macMarkerText() });
  assert.equal(ok.platform, 'macos-x64');
  assert.equal(ok.arch, 'x64');
  const winOk = validatePackagedInstall({ platform: PLATFORM_WINDOWS_X64, version: VERSION, entries: WINDOWS_ENTRIES, markerText: serializeInstallMarker(createInstallMarker({ version: VERSION, platform: PLATFORM_WINDOWS_X64 })) });
  assert.equal(winOk.entrypoint, 'dsh-web-launcher.exe');
  // marker 版本/平台不匹配
  assert.throws(() => validatePackagedInstall({ platform: PLATFORM_MACOS_X64, version: '0.1.8', entries: MACOS_ENTRIES, markerText: macMarkerText() }), (e) => /version/.test(e.message));
  const wrongPlatformMarker = serializeInstallMarker(createInstallMarker({ version: VERSION, platform: PLATFORM_MACOS_ARM64 }));
  assert.throws(() => validatePackagedInstall({ platform: PLATFORM_MACOS_X64, version: VERSION, entries: MACOS_ENTRIES, markerText: wrongPlatformMarker }), (e) => /platform/.test(e.message));
  // 不支持的平台名不被接受
  assert.throws(() => validatePackagedInstall({ platform: 'win-x64', version: VERSION, entries: WINDOWS_ENTRIES, markerText: '{}' }), (e) => errorCode(e) === 'PackageContractError');
})

test('二进制架构核对：lipo 输出与平台一致才通过，universal/错配/未知架构都拒绝（禁止把 arm64 标作 x64）', () => {
  assert.equal(assertBinaryArchMatchesPlatform(PLATFORM_MACOS_X64, 'x86_64'), 'x64');
  assert.equal(assertBinaryArchMatchesPlatform(PLATFORM_MACOS_X64, 'x64'), 'x64');
  assert.equal(assertBinaryArchMatchesPlatform(PLATFORM_MACOS_ARM64, 'arm64\n'), 'arm64');
  assert.equal(assertBinaryArchMatchesPlatform(PLATFORM_MACOS_ARM64, 'aarch64'), 'arm64');
  for (const [platform, raw] of [
    [PLATFORM_MACOS_X64, 'arm64'],
    [PLATFORM_MACOS_ARM64, 'x86_64'],
    [PLATFORM_MACOS_ARM64, 'x64'],
    [PLATFORM_MACOS_X64, 'x86_64 arm64'],
    [PLATFORM_MACOS_ARM64, 'x86_64 arm64'],
    [PLATFORM_MACOS_X64, ''],
    [PLATFORM_MACOS_X64, 'ppc'],
  ]) {
    assert.throws(() => assertBinaryArchMatchesPlatform(platform, raw), (e) => errorCode(e) === 'PackageContractError', `${platform} <- ${raw}`);
  }
})

test('契约 CLI：platform/field/package-name/staging-dir-name/write-marker/verify-archive/verify-binary-arch 与退出码', () => {
  const run = (args) => spawnSync(process.execPath, [CONTRACT_SCRIPT, ...args], { cwd: ROOT, encoding: 'utf8', timeout: 20000 });
  const platform = run(['platform', '--os', 'macos', '--arch', 'arm64']);
  assert.equal(platform.status, 0, platform.stderr);
  assert.equal(platform.stdout.trim(), 'macos-arm64');
  assert.equal(run(['platform', '--os', 'windows', '--arch', 'x86_64']).stdout.trim(), 'windows-x64');
  const badPlatform = run(['platform', '--os', 'windows', '--arch', 'arm64']);
  assert.equal(badPlatform.status, 1);
  assert.match(badPlatform.stderr, /package-contract/);
  assert.equal(run(['field', '--platform', 'macos-x64', '--name', 'entrypoint']).stdout.trim(), 'Contents/MacOS/dsh-web-launcher');
  assert.equal(run(['field', '--platform', 'macos-x64', '--name', 'markerRelative']).stdout.trim(), 'Contents/Resources/launcher-install.json');
  assert.equal(run(['field', '--platform', 'windows-x64', '--name', 'markerRelative']).stdout.trim(), 'launcher-install.json');
  assert.equal(run(['marker-name']).stdout.trim(), 'launcher-install.json');
  assert.equal(run(['package-name', '--version', VERSION, '--platform', 'windows-x64']).stdout.trim(), 'dsh-web-launcher-0.1.7-windows-x64.zip');
  assert.equal(run(['staging-dir-name', '--version', VERSION, '--platform', 'macos-arm64']).stdout.trim(), 'dsh-web-launcher-0.1.7-macos');

  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'dsh-package-contract-'));
  try {
    const markerFile = path.join(tmp, 'launcher-install.json');
    const w = run(['write-marker', '--version', VERSION, '--platform', 'macos-arm64', '--out', markerFile]);
    assert.equal(w.status, 0, w.stderr);
    const markerText = fs.readFileSync(markerFile, 'utf8');
    assert.deepEqual(parseInstallMarker(markerText), createInstallMarker({ version: VERSION, platform: 'macos-arm64' }));
    const entriesFile = path.join(tmp, 'entries.txt');
    fs.writeFileSync(entriesFile, MACOS_ENTRIES.join('\n') + '\n', 'utf8');
    const verify = run(['verify-archive', '--platform', 'macos-arm64', '--version', VERSION, '--entries-file', entriesFile, '--marker-file', markerFile]);
    assert.equal(verify.status, 0, verify.stderr);
    assert.match(verify.stdout, /OK: macos-arm64 0\.1\.7 Contents\/MacOS\/dsh-web-launcher/);
    // marker 里的 arch=arm64 与版本匹配，但若清单删掉入口则失败并退出 1
    const badEntries = path.join(tmp, 'bad-entries.txt');
    fs.writeFileSync(badEntries, MACOS_ENTRIES.filter((e) => !e.endsWith('Contents/MacOS/dsh-web-launcher')).join('\n') + '\n', 'utf8');
    const badVerify = run(['verify-archive', '--platform', 'macos-arm64', '--version', VERSION, '--entries-file', badEntries, '--marker-file', markerFile]);
    assert.equal(badVerify.status, 1);
    assert.match(badVerify.stderr, /缺少必需条目/);
    // 二进制架构核对：arm64 正确、x86_64 错配退出 1
    assert.equal(run(['verify-binary-arch', '--platform', 'macos-arm64', '--raw', 'arm64']).status, 0);
    const wrongArch = run(['verify-binary-arch', '--platform', 'macos-arm64', '--raw', 'x86_64']);
    assert.equal(wrongArch.status, 1);
    assert.match(wrongArch.stderr, /架构/);
    // 用法错误退出 2
    assert.equal(run(['--help']).status, 0);
    assert.equal(run(['unknown-cmd']).status, 2);
    assert.equal(run(['platform', '--os', 'macos']).status, 2);
  } finally {
    fs.rmSync(tmp, { recursive: true, force: true });
  }
})

test('打包脚本静态契约：共用 package-contract（不散落旧 win-x64 命名），marker 在签名前写入并由契约校验', () => {
  const buildSrc = fs.readFileSync(BUILD_SCRIPT, 'utf8');
  const macSrc = fs.readFileSync(MACOS_SCRIPT, 'utf8');
  const ps1Src = fs.readFileSync(PS1_SCRIPT, 'utf8');
  for (const [name, src] of [['build-release.mjs', buildSrc], ['package-macos.sh', macSrc], ['package-release.ps1', ps1Src]]) {
    assert.ok(src.includes('package-contract.mjs'), `${name} 必须调用 scripts/release/package-contract.mjs`);
    assert.ok(!/win-x64/.test(src), `${name} 不得再输出旧命名 win-x64`);
    if (name === 'build-release.mjs') assert.match(src, /PLATFORM_WINDOWS_X64|windows-x64/);
    if (name === 'package-release.ps1') assert.match(src, /--os',\s*'windows'|--os",\s*"windows"/);
  }
  // macOS 脚本：marker 写入必须在 codesign 之前；zip 根包含 README.md；release 后解包用契约校验。
  const writeMarkerAt = macSrc.indexOf('contract write-marker');
  const codesignAt = macSrc.indexOf('codesign --force --sign -');
  assert.ok(writeMarkerAt > 0, '缺少 write-marker 调用');
  assert.ok(codesignAt > writeMarkerAt, 'launcher-install.json 必须在 ad-hoc 签名之前写入，由签名一并封存');
  assert.ok(macSrc.includes('verify-binary-arch'), '打包脚本必须核对 lipo 架构与平台标识一致');
  assert.ok(macSrc.includes('verify-archive'), '打包脚本必须按契约校验 zip 清单与 marker');
  assert.ok(macSrc.includes('README.md'), 'zip 根需要 README.md');
  assert.ok(macSrc.includes('lipo -archs'), '必须用 lipo 核对产物架构');
  const syntax = spawnSync('bash', ['-n', MACOS_SCRIPT], { encoding: 'utf8' });
  assert.equal(syntax.status, 0, syntax.stderr);
  // Windows 脚本：写入 marker 并从 zip 中读取真实 marker 交契约校验；不再手工维护条目规则。
  assert.ok(ps1Src.includes("'write-marker'"), 'PowerShell 脚本必须生成 launcher-install.json');
  assert.ok(ps1Src.includes("'verify-archive'"), 'PowerShell 脚本必须按契约校验 zip');
  assert.ok(ps1Src.includes("'markerRelative'"));
  // 构建脚本的仓库文件与工具清单覆盖新契约脚本与打包所需 node。
  assert.ok(requiredRepoFiles('darwin', true).includes('scripts/release/package-contract.mjs'));
  assert.ok(requiredRepoFiles('darwin', true).includes('scripts/package-macos.sh'));
  assert.ok(requiredRepoFiles('win32', false).includes('scripts/package-release.ps1'));
  assert.ok(requiredTools('darwin', true).some((t) => t.label === 'node'));
  assert.ok(requiredTools('win32', true).some((t) => t.command === 'node.exe'));
})

test('darwinPlatform: 由 uname -m 值推断平台，未知架构拒绝（不默认 x64）', () => {
  assert.equal(darwinPlatform('x86_64'), 'macos-x64');
  assert.equal(darwinPlatform('arm64'), 'macos-arm64');
  assert.equal(darwinPlatform('aarch64'), 'macos-arm64');
  assert.equal(darwinPlatform('amd64'), 'macos-x64');
  assert.throws(() => darwinPlatform('ppc'), (e) => errorCode(e) === 'PackageContractError');
})

test('macOS 真实打包（SKIP_BUILD=1 临时夹具）：zip 清单、marker、lipo/file、codesign、--version 全部核对', (t) => {
  if (process.platform !== 'darwin') {
    t.skip('仅在 macOS 上运行真实打包');
    return;
  }
  const requiredToolsForReal = ['sips', 'iconutil', 'plutil', 'ditto', 'lipo', 'unzip', 'codesign'];
  const missing = requiredToolsForReal.filter((tool) => {
    const res = spawnSync(tool, ['--version'], { stdio: 'ignore' });
    return res.error?.code === 'ENOENT';
  });
  if (missing.length > 0) {
    t.skip(`缺少 macOS 打包工具：${missing.join(', ')}`);
    return;
  }
  const sources = [
    ['scripts/package-macos.sh', 'scripts/package-macos.sh'],
    ['scripts/release/package-contract.mjs', 'scripts/release/package-contract.mjs'],
    ['Cargo.toml', 'Cargo.toml'],
    ['README.md', 'README.md'],
    ['design/brand-icon.png', 'design/brand-icon.png'],
    ['web/dist/index.html', 'web/dist/index.html'],
    ['target/release/dsh-web-launcher', 'target/release/dsh-web-launcher'],
  ];
  const missingSources = sources.filter(([rel]) => !fs.existsSync(path.join(ROOT, rel))).map(([rel]) => rel);
  if (missingSources.length > 0) {
    t.skip(`缺少真实打包前置文件（未真实构建）：${missingSources.join(', ')}`);
    return;
  }
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'dsh-package-macos-'));
  try {
    for (const [rel, destRel] of sources) {
      const dest = path.join(tmp, destRel);
      fs.mkdirSync(path.dirname(dest), { recursive: true });
      fs.copyFileSync(path.join(ROOT, rel), dest);
      if (rel === 'target/release/dsh-web-launcher') fs.chmodSync(dest, 0o755);
    }
    const version = fs.readFileSync(path.join(tmp, 'Cargo.toml'), 'utf8').match(/^version\s*=\s*"([^"]+)"/m)[1];
    const rawArch = spawnSync('uname', ['-m'], { encoding: 'utf8' }).stdout.trim();
    const platform = platformFor('macos', rawArch);
    const run = spawnSync('bash', ['scripts/package-macos.sh'], {
      cwd: tmp,
      env: { ...process.env, SKIP_BUILD: '1' },
      encoding: 'utf8',
      timeout: 180000,
      maxBuffer: 8 * 1024 * 1024,
    });
    assert.equal(run.status, 0, `打包失败：\n${run.stdout}\n${run.stderr}`);
    const zipPath = path.join(tmp, 'release', packageFileName(version, platform));
    assert.ok(fs.existsSync(zipPath), `未生成预期 zip：${path.relative(tmp, zipPath)}\n${run.stdout}`);
    assert.ok(run.stdout.includes(`平台: ${platform}`), run.stdout);
    assert.ok(run.stdout.includes(`ZIP: release/${packageFileName(version, platform)}`), run.stdout);
    // 禁止旧命名 win-x64 与把当前架构错标为其它平台（宿主为 arm64 时不得出现 macos-x64，反之亦然）。
    const releases = fs.readdirSync(path.join(tmp, 'release'));
    const wrongPlatform = platform === PLATFORM_MACOS_ARM64 ? PLATFORM_MACOS_X64 : PLATFORM_MACOS_ARM64;
    for (const name of releases) {
      assert.ok(!name.includes('win-x64'), `不得出现旧命名 win-x64：${name}`);
      assert.ok(!name.includes(wrongPlatform), `不得把 ${platform} 产物命名为 ${wrongPlatform}：${name}`);
    }

    const unzipList = spawnSync('unzip', ['-Z1', zipPath], { encoding: 'utf8', maxBuffer: 4 * 1024 * 1024 });
    assert.equal(unzipList.status, 0, unzipList.stderr);
    const entries = unzipList.stdout.split(/\r?\n/).filter(Boolean);
    const spec = getPlatformSpec(platform);
    // zip 根必须含 .app/ 与 README.md（没有散落的 marker 或旧 web/ 目录）。
    assert.ok(entries.includes(`${spec.appBundle}/`), entries.join('\n'));
    assert.ok(entries.includes('README.md'), entries.join('\n'));
    assert.ok(!entries.some((e) => e.startsWith('web/') || e.includes('debug.log')), entries.join('\n'));
    // marker 位于 .app/Contents/Resources/launcher-install.json，字段由契约核对。
    assert.ok(entries.includes(spec.markerArchivePath), entries.join('\n'));
    assert.ok(entries.includes(spec.entrypointArchivePath), entries.join('\n'));
    const markerRead = spawnSync('unzip', ['-p', zipPath, spec.markerArchivePath], { encoding: 'utf8' });
    assert.equal(markerRead.status, 0, markerRead.stderr);
    const marker = validatePackagedInstall({ platform, version, entries, markerText: markerRead.stdout });
    assert.equal(marker.version, version);
    assert.equal(marker.platform, platform);
    assert.equal(marker.managed, true);
    assert.deepEqual(parseInstallMarker(markerRead.stdout), createInstallMarker({ version, platform }));

    // 解包到一个独立目录，核对架构、签名、版本。
    const extractDir = path.join(tmp, 'extracted');
    const extract = spawnSync('ditto', ['-x', '-k', zipPath, extractDir], { encoding: 'utf8' });
    assert.equal(extract.status, 0, extract.stderr);
    const appPath = path.join(extractDir, spec.appBundle);
    const executable = path.join(appPath, spec.executableRelative);
    assert.ok(fs.existsSync(executable), executable);
    const lipo = spawnSync('lipo', ['-archs', executable], { encoding: 'utf8' });
    assert.equal(lipo.status, 0, lipo.stderr);
    assert.equal(assertBinaryArchMatchesPlatform(platform, lipo.stdout), spec.arch);
    const fileOut = spawnSync('file', [executable], { encoding: 'utf8' });
    assert.equal(fileOut.status, 0, fileOut.stderr);
    assert.match(fileOut.stdout, /Mach-O 64-bit executable/);
    assert.ok(fileOut.stdout.includes(spec.arch === 'x64' ? 'x86_64' : 'arm64'), fileOut.stdout);
    const verify = spawnSync('codesign', ['--verify', '--deep', '--strict', appPath], { encoding: 'utf8' });
    assert.equal(verify.status, 0, verify.stderr);
    const signDv = spawnSync('codesign', ['-dv', appPath], { encoding: 'utf8' });
    assert.equal(signDv.status, 0, signDv.stderr);
    assert.match(signDv.stderr + signDv.stdout, /Signature=adhoc/);
    const reported = spawnSync(executable, ['--version'], { encoding: 'utf8' });
    assert.equal(reported.status, 0, reported.stderr);
    assert.ok(reported.stdout.includes(version), reported.stdout);
  } finally {
    fs.rmSync(tmp, { recursive: true, force: true });
  }
})
