#!/usr/bin/env node
// ui-check.mjs — 前端构建产物静态检查与假数据扫描（零依赖）。退出码 1 表示硬失败，WARN 不影响退出码。
import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');
const WEB = path.join(ROOT, 'web');
const DIST = path.join(WEB, 'dist');
const out = [];
const fails = [];
const warns = [];
function ok(id, name, detail) { out.push('PASS  ' + id + '  ' + name + (detail ? ' — ' + detail : '')); }
function fail(id, name, detail) { out.push('FAIL  ' + id + '  ' + name + ' — ' + detail); fails.push(id); }
function warn(id, name, detail) { out.push('WARN  ' + id + '  ' + name + ' — ' + detail); warns.push(id); }
function walk(dir, filter, acc = []) {
  if (!fs.existsSync(dir)) return acc;
  for (const ent of fs.readdirSync(dir, { withFileTypes: true })) {
    const p = path.join(dir, ent.name);
    if (ent.isDirectory()) {
      if (['node_modules', '.git'].includes(ent.name)) continue;
      walk(p, filter, acc);
    } else if (filter(p)) acc.push(p);
  }
  return acc;
}

// 1. web/dist 存在且结构正确
const idxPath = path.join(DIST, 'index.html');
if (!fs.existsSync(idxPath)) {
  fail('UI1', 'web/dist/index.html 存在', '未找到 ' + idxPath);
} else {
  const idx = fs.readFileSync(idxPath, 'utf8');
  if (/<div[^>]+id=["']root["']/.test(idx)) ok('UI1', 'index.html 含 #root 挂载点');
  else fail('UI1', 'index.html 含 #root 挂载点', '未匹配 <div id="root">');
  const refs = [...idx.matchAll(/(?:src|href)=["']([^"']+)["']/g)].map((m) => m[1]).filter((u) => !/^https?:/.test(u));
  const jsRefs = refs.filter((u) => /\.js(\?|$)/.test(u));
  if (jsRefs.length > 0) ok('UI2', 'index.html 引用构建 JS', jsRefs.join(', '));
  else fail('UI2', 'index.html 引用构建 JS', '未发现 script src=*.js');
  for (const ref of refs) {
    const rel = ref.replace(/^\.?\//, '');
    const p = path.join(DIST, rel);
    if (fs.existsSync(p)) ok('UI3', '静态引用存在: ' + ref, fs.statSync(p).size + ' bytes');
    else fail('UI3', '静态引用存在: ' + ref, '缺少 ' + p);
  }
  const assetsDir = path.join(DIST, 'assets');
  const assetFiles = fs.existsSync(assetsDir) ? fs.readdirSync(assetsDir) : [];
  const jsFiles = assetFiles.filter((f) => f.endsWith('.js'));
  const cssFiles = assetFiles.filter((f) => f.endsWith('.css'));
  if (jsFiles.length > 0) ok('UI4', 'dist/assets 含 JS 产物', jsFiles.join(', '));
  else fail('UI4', 'dist/assets 含 JS 产物', '目录 ' + assetsDir + ' 为空或不存在');
  if (cssFiles.length > 0) ok('UI5', 'dist/assets 含 CSS 产物', cssFiles.join(', '));
  else warn('UI5', 'dist/assets 含 CSS 产物', '未发现 .css 文件（可能被内联）');
  // 构建产物是否新于源码（仅提示，避免误报）
  let newestSrc = 0;
  for (const f of walk(path.join(WEB, 'src'), () => true)) newestSrc = Math.max(newestSrc, fs.statSync(f).mtimeMs);
  const newestDist = fs.statSync(idxPath).mtimeMs;
  if (newestSrc > newestDist + 1000) warn('UI6', '构建产物可能过期', 'web/src 有文件比 dist/index.html 新，建议重新 npm run build');
  else ok('UI6', '构建产物时间不早于最新源码');
  // JS 中是否含 /api 前缀（前端用 API_BASE='/api' + 相对路径拼接，构建产物里是 "/api" 字面量而非 "/api/"）
  let apiHits = 0;
  let fullApiHits = 0;
  for (const f of jsFiles) {
    const t = fs.readFileSync(path.join(assetsDir, f), 'utf8');
    fullApiHits += (t.match(/\/api\//g) || []).length;
    apiHits += (t.match(/["'\x60]\/api(?:\/|["'\x60])/g) || []).length;
  }
  if (apiHits > 0) ok('UI7', '产物 JS 含 /api 前缀（API_BASE）', apiHits + ' 处（其中 /api/ 完整路径 ' + fullApiHits + ' 处）');
  else fail('UI7', '产物 JS 含 /api 前缀', '未在 JS 中发现 "/api" 基础路径字面量');
}

// 2. 源码结构与 API 客户端
const pkgPath = path.join(WEB, 'package.json');
if (fs.existsSync(pkgPath)) {
  try {
    const pkg = JSON.parse(fs.readFileSync(pkgPath, 'utf8'));
    const deps = { ...(pkg.dependencies || {}), ...(pkg.devDependencies || {}) };
    const checks = [['react', 'UI8'], ['react-dom', 'UI9'], ['vite', 'UI10'], ['typescript', 'UI11'], ['@vitejs/plugin-react', 'UI12']];
    for (const [dep, id] of checks) {
      if (deps[dep]) ok(id, 'package.json 依赖 ' + dep, deps[dep]);
      else warn(id, 'package.json 依赖 ' + dep, '未声明');
    }
    if (pkg.scripts && pkg.scripts.build) ok('UI13', 'package.json 有 build 脚本', pkg.scripts.build);
    else fail('UI13', 'package.json 有 build 脚本', '缺少 scripts.build');
  } catch (e) { fail('UI8', '读取 web/package.json', String(e)); }
} else fail('UI8', 'web/package.json 存在', '缺少');

const srcFiles = walk(path.join(WEB, 'src'), (p) => /\.(tsx?|jsx?|css)$/.test(p));
if (srcFiles.length > 0) ok('UI14', 'web/src 源码文件', srcFiles.length + ' 个');
else fail('UI14', 'web/src 源码文件', '未找到源码文件');
let apiPaths = new Set();
const fakePatterns = [
  { re: /test_token_123/, label: '测试 token 硬编码' },
  { re: /127\.0\.0\.1:3080/g, label: '硬编码本机 3080 端口' },
  { re: /localhost:3080/g, label: '硬编码 localhost:3080' },
  { re: /\bdummy\b|\bfake[-_ ]?pid\b/i, label: 'dummy/fake 字样' },
];
for (const f of srcFiles) {
  const rel = path.relative(ROOT, f);
  const t = fs.readFileSync(f, 'utf8');
  for (const m of t.matchAll(/["'\x60](\/api\/[A-Za-z0-9_\/-]*)/g)) apiPaths.add(m[1]);
  for (const { re, label } of fakePatterns) {
    const hits = [...t.matchAll(new RegExp(re.source, re.flags.includes('g') ? re.flags : re.flags + 'g'))];
    if (hits.length) {
      const lines = t.split(/\r?\n/).map((l, i) => ({ l, i: i + 1 })).filter(({ l }) => re.test(l)).map(({ i }) => i);
      warn('UI15', '可疑硬编码/假数据: ' + rel, label + ' 行 ' + lines.slice(0, 5).join(','));
    }
  }
}
const allSrcForApi = srcFiles.map((f) => fs.readFileSync(f, 'utf8')).join('\n');
const usesApiBase = /API_BASE\s*=\s*['"\x60]\/api['"\x60]/.test(allSrcForApi);
const expectedApis = ['health', 'status', 'config', 'command-preview', 'local-ips', 'logs', 'events', 'versions', 'upgrade', 'open', 'plugins', 'plugins/versions', 'plugins/enable', 'plugins/disable', 'plugins/remove', 'plugins/upgrade'];
const foundApis = expectedApis.filter((name) =>
  [...apiPaths].some((p) => p === '/api/' + name || p.startsWith('/api/' + name + '/')) ||
  (usesApiBase && new RegExp('/' + name.replace(/[-]/g, '\\-') + "(?=['\"\x60$?&/])").test(allSrcForApi)));
// plugins/enable 与 plugins/disable 在前端由 `/plugins/${action}` 动态拼接（action 为 'enable' / 'disable'），
// 静态扫描兼容这种写法；其余 plugins 端点仍要求出现 /plugins/... 字面路径。
const pluginActionDynamic = /\/plugins\/\$\{\s*action\s*\}/.test(allSrcForApi) && /['"]enable['"]/.test(allSrcForApi) && /['"]disable['"]/.test(allSrcForApi);
for (const n of ['plugins/enable', 'plugins/disable']) {
  if (pluginActionDynamic && !foundApis.includes(n)) foundApis.push(n);
}
foundApis.sort((a, b) => expectedApis.indexOf(a) - expectedApis.indexOf(b));
const missingApis = expectedApis.filter((n) => !foundApis.includes(n));
if (missingApis.length === 0) ok('UI16', 'web/src 覆盖全部 /api 端点', 'API_BASE=' + usesApiBase + '; ' + foundApis.map((n) => '/' + n).join(', '));
else warn('UI16', 'web/src 未覆盖全部 /api 端点', '缺少: ' + missingApis.map((n) => '/' + n).join(', ') + '；已见: ' + foundApis.map((n) => '/' + n).join(', '));
const hasEvents = foundApis.includes('events');
if (hasEvents) ok('UI17', 'web/src 使用 /api/events SSE 端点');
else warn('UI17', 'web/src 使用 /api/events SSE 端点', '未发现 events 端点');
// 事件名检查
const allSrc = srcFiles.map((f) => fs.readFileSync(f, 'utf8')).join('\n');
for (const ev of ['upgrade', 'status', 'log']) {
  if (new RegExp("addEventListener\\(['\"\x60]" + ev + "['\"\x60]|event:\\s*['\"\x60]" + ev + "['\"\x60]").test(allSrc)) ok('UI18-' + ev, 'SSE 监听事件 ' + ev);
  else warn('UI18-' + ev, 'SSE 监听事件 ' + ev, '未在源码中找到对应监听');
}

// 3. 插件管理 / 日志入口 / 版本折叠静态契约（源码级，硬失败）
const readWebSrc = (rel) => {
  const p = path.join(WEB, 'src', rel);
  return fs.existsSync(p) ? fs.readFileSync(p, 'utf8') : '';
};
/** 截取两个标记之间的源码片段（找不到任一边界返回空串，由断言报缺失）。 */
function sliceBetween(text, startMarker, endMarker) {
  const s = text.indexOf(startMarker);
  if (s < 0) return '';
  const e = text.indexOf(endMarker, s + startMarker.length);
  return e < 0 ? '' : text.slice(s, e);
}
const shellSrc = readWebSrc('components/Shell.tsx');
const logDockSrc = readWebSrc('components/LogDock.tsx');
const appSrc = readWebSrc('App.tsx');
const upgradeSrc = readWebSrc('pages/UpgradePage.tsx');
const pluginsSrc = readWebSrc('pages/PluginsPage.tsx');
const sidebarSrc = sliceBetween(shellSrc, 'export function Sidebar', 'export function StatusBar');
const navSrc = sliceBetween(sidebarSrc, '<nav', '</nav>');

// UI19：侧栏「插件管理」入口且工作台仅 4 项；App 将 plugins 页路由到 PluginsPage（不落入升级页）
{
  const navTargets = [...navSrc.matchAll(/onNavigate\('([a-z-]+)'\)/g)].map((m) => m[1]);
  const navButtons = (navSrc.match(/<button[\s>]/g) || []).length;
  const expectedNav = ['overview', 'settings', 'plugins', 'upgrade'];
  const expectedLabels = ['服务概览', '启动设置', '插件管理', '版本与升级'];
  const missingNav = expectedNav.filter((k) => !navTargets.includes(k));
  const missingLabels = expectedLabels.filter((t) => !navSrc.includes(t));
  const appRoutesPlugins = /page === 'plugins'/.test(appSrc) && /<PluginsPage\s*\/>/.test(appSrc) && /import\s*\{\s*PluginsPage\s*\}\s*from\s*'\.\/pages\/PluginsPage'/.test(appSrc);
  if (navSrc && navButtons === 4 && navTargets.length === 4 && missingNav.length === 0 && missingLabels.length === 0 && appRoutesPlugins) {
    ok('UI19', '侧栏工作台含插件管理入口且仅 4 项，App 路由到 PluginsPage', '导航: ' + navTargets.join(', '));
  } else {
    fail('UI19', '侧栏工作台含插件管理入口且仅 4 项，App 路由到 PluginsPage', 'buttons=' + navButtons + ' targets=' + JSON.stringify(navTargets) + ' missingNav=' + JSON.stringify(missingNav) + ' missingLabels=' + JSON.stringify(missingLabels) + ' appRoutesPlugins=' + appRoutesPlugins);
  }
}

// UI20：日志入口仍只在底部 LogDock，侧栏不得出现日志项；App 在 main 内页面分支之后渲染 <LogDock />
{
  const sidebarHasLog = /日志|LogDock|LogBar|LogPanel|toggleLogs/.test(sidebarSrc);
  const mainSrc = sliceBetween(appSrc, '<main', '</main>');
  const appLogInMain = /<LogDock\s*\/>/.test(mainSrc) && /import\s*\{\s*LogDock\s*\}\s*from\s*'\.\/components\/LogDock'/.test(appSrc);
  const logDockApiOk = /export function LogDock\(\)/.test(logDockSrc) && logDockSrc.includes('运行日志') && logDockSrc.includes('展开日志');
  if (!sidebarHasLog && appLogInMain && logDockApiOk) {
    ok('UI20', '日志入口仍只在底部 LogDock，侧栏无日志项', 'Sidebar 仅 4 项导航；App 在 main 内渲染 <LogDock />');
  } else {
    fail('UI20', '日志入口仍只在底部 LogDock，侧栏无日志项', 'sidebarHasLog=' + sidebarHasLog + ' appLogInMain=' + appLogInMain + ' logDockApiOk=' + logDockApiOk);
  }
}

// UI21：DSH 版本列表与插件版本面板均默认折叠前 5 个，提供「展开更多（共 N 个版本）」/「收起」文案
{
  const versionListOk = /export const VERSION_PREVIEW_LIMIT\s*=\s*5\b/.test(readWebSrc('lib/versionList.ts')) && /export function previewVersions\(/.test(readWebSrc('lib/versionList.ts')) && /export function hasMoreVersions\(/.test(readWebSrc('lib/versionList.ts'));
  const upgradeFoldOk = /from\s*'\.\.\/lib\/versionList'/.test(upgradeSrc) && upgradeSrc.includes('VERSION_PREVIEW_LIMIT') && /previewVersions\(filtered,\s*showAll\)/.test(upgradeSrc) && /filtered\.length\s*>\s*VERSION_PREVIEW_LIMIT/.test(upgradeSrc) && upgradeSrc.includes('展开更多（共 ${filtered.length} 个版本）') && upgradeSrc.includes('收起');
  const pluginsFoldOk = /from\s*'\.\.\/lib\/versionList'/.test(pluginsSrc) && pluginsSrc.includes('VERSION_PREVIEW_LIMIT') && /previewVersions\(versions,\s*panel\.expanded\)/.test(pluginsSrc) && /versions\.length\s*>\s*VERSION_PREVIEW_LIMIT/.test(pluginsSrc) && pluginsSrc.includes("'展开更多（共 ' + versions.length + ' 个版本）'") && pluginsSrc.includes('收起');
  if (versionListOk && upgradeFoldOk && pluginsFoldOk) {
    ok('UI21', 'DSH 与插件版本列表默认前 5 折叠，含「展开更多（共 N 个版本）」/「收起」文案', 'previewVersions + VERSION_PREVIEW_LIMIT=5 两处复用');
  } else {
    fail('UI21', 'DSH 与插件版本列表默认前 5 折叠，含「展开更多（共 N 个版本）」/「收起」文案', 'versionListOk=' + versionListOk + ' upgradeFoldOk=' + upgradeFoldOk + ' pluginsFoldOk=' + pluginsFoldOk);
  }
}

// UI22：启动设置 --host 始终按已保存配置回显（含留空），不得自动填入推荐地址覆盖选择
{
  const settingsSrc = readWebSrc('pages/SettingsPage.tsx');
  const noAutoFill = !settingsSrc.includes('pickRecommendedHost') && !settingsSrc.includes('autoFilledRef') && !settingsSrc.includes('hostTouchedRef') && !settingsSrc.includes('默认填入推荐项') && !/setDraft\(\{\s*\.\.\.base[^}]*host:/.test(settingsSrc);
  const savedDriven = /const form = draft \?\? toForm\(saved\)/.test(settingsSrc) && /const hostValue = form\.host\.trim\(\)/.test(settingsSrc) && /value=\{hostSelectValue\}/.test(settingsSrc) && /if \(value === MANUAL_HOST_VALUE\)/.test(settingsSrc) && /patch\(\{ host: value \}\)/.test(settingsSrc) && /onChange=\{\(e\) => patch\(\{ host: e\.target\.value \}\)\}/.test(settingsSrc);
  const hintOk = settingsSrc.includes('不会自动填入或覆盖') && settingsSrc.includes('始终按上次保存的选择显示') && settingsSrc.includes('留空（使用 dsh 默认值）');
  if (noAutoFill && savedDriven && hintOk) {
    ok('UI22', '启动设置 --host 不自动填入推荐项，按已保存选择（含留空）回显', '无 autoFilledRef/pickRecommendedHost；form.host -> hostSelectValue；提示明确不覆盖');
  } else {
    fail('UI22', '启动设置 --host 不自动填入推荐项，按已保存选择（含留空）回显', 'noAutoFill=' + noAutoFill + ' savedDriven=' + savedDriven + ' hintOk=' + hintOk);
  }
}

console.log(out.join('\n'));
console.log('\nUI 检查汇总: FAIL=' + fails.length + ' WARN=' + warns.length + '  (硬失败: ' + (fails.join(',') || '无') + '; 提示: ' + (warns.join(',') || '无') + ')');
process.exitCode = fails.length > 0 ? 1 : 0;
