// tests/plugin-import.test.mjs — 插件导出/导入纯函数测试（node:test，直接导入 TS 源码，零依赖）。
import test from 'node:test';
import assert from 'node:assert/strict';
import {
  PLUGIN_EXPORT_FORMAT,
  PLUGIN_EXPORT_VERSION,
  PLUGIN_IMPORT_STORAGE_KEY,
  PLUGIN_IMPORT_VERSION_CONCURRENCY,
  INSTALL_ACTION_LABELS,
  isPluginSource,
  parsePluginExportDocument,
  pickDefaultTargetVersion,
  resolveRegistryTargetVersion,
  normalizeRegistryVersions,
  createImportPlanItem,
  createImportPlan,
  effectiveCurrentVersion,
  computeImportAction,
  summarizeImportPlan,
  planPrimaryActionLabel,
  planRunningLabel,
  formatPlanSummaryText,
  nonRegistryMigrationHint,
  buildInstallBatchItems,
  buildInstallBatchPayload,
  formatPluginExportJson,
  buildPluginExportFilename,
  serializeImportPlan,
  parseStoredImportPlan,
  restoreImportPlan,
  installActionLabel,
  summarizeInstallResults,
  formatInstallResultToast,
  collectCompletedImportNames,
  removeCompletedImportItems,
  formatInstallResultDetail,
  encodeImportPlanStorage,
} from '../web/src/lib/pluginImport.ts';

function validDoc(over = {}) {
  return {
    format: 'dsh-web-launcher.plugins',
    version: 1,
    exportedAt: '2026-12-23T07:45:12.000Z',
    launcherVersion: '0.1.7',
    profile: 'web',
    plugins: [
      { name: 'dsh-pet', spec: '^1.2.3', version: '1.2.3', enabled: true, source: 'registry' },
      { name: 'dsh-local', spec: 'file:../dsh-local', version: '0.2.0', enabled: false, source: 'local' },
    ],
    ...over,
  };
}

function registryRow(over = {}) {
  return {
    name: 'dsh-pet',
    version: '1.2.0',
    spec: '^1.2.3',
    enabled: true,
    source: 'registry',
    upgradable: true,
    ...over,
  };
}

function localRow(over = {}) {
  return {
    name: 'dsh-local',
    version: '0.2.0',
    spec: 'file:../dsh-local',
    enabled: true,
    source: 'local',
    upgradable: false,
    ...over,
  };
}

function planRow(over = {}) {
  return {
    name: 'dsh-pet',
    source: 'registry',
    spec: '^1.2.3',
    exportedVersion: '1.2.0',
    exportedEnabled: true,
    targetVersion: '1.4.0',
    versions: ['1.4.0', '1.3.0', '1.2.0', '1.0.0'],
    latest: '1.4.0',
    currentVersion: '1.2.0',
    loading: false,
    error: null,
    versionsLoaded: true,
    ...over,
  };
}

function planLocal(over = {}) {
  return planRow({
    name: 'dsh-local',
    source: 'local',
    spec: 'file:../dsh-local',
    exportedVersion: '0.1.0',
    exportedEnabled: true,
    targetVersion: null,
    versions: [],
    latest: null,
    currentVersion: null,
    loading: false,
    error: null,
    versionsLoaded: false,
    ...over,
  });
}

test('常量与来源校验：格式/版本/存储键/并发上限符合契约', () => {
  assert.equal(PLUGIN_EXPORT_FORMAT, 'dsh-web-launcher.plugins');
  assert.equal(PLUGIN_EXPORT_VERSION, 1);
  assert.equal(PLUGIN_IMPORT_STORAGE_KEY, 'dsh-launcher.pluginImport');
  assert.equal(PLUGIN_IMPORT_VERSION_CONCURRENCY, 4);
  for (const s of ['registry', 'local', 'git', 'url']) assert.equal(isPluginSource(s), true, s);
  for (const s of ['', 'npm', 'link', null, undefined, 1, {}]) assert.equal(isPluginSource(s), false, String(s));
});

test('parsePluginExportDocument: 正常文档解析并规范化条目（忽略多余字段）', () => {
  const doc = validDoc();
  doc.plugins[0].extra = 'ignored';
  const parsed = parsePluginExportDocument(JSON.stringify(doc));
  assert.equal(parsed.ok, true);
  assert.equal(parsed.document.format, PLUGIN_EXPORT_FORMAT);
  assert.equal(parsed.document.version, 1);
  assert.equal(parsed.document.profile, 'web');
  assert.equal(parsed.document.exportedAt, '2026-12-23T07:45:12.000Z');
  assert.equal(parsed.document.launcherVersion, '0.1.7');
  assert.deepEqual(parsed.items, [
    { name: 'dsh-pet', spec: '^1.2.3', version: '1.2.3', enabled: true, source: 'registry' },
    { name: 'dsh-local', spec: 'file:../dsh-local', version: '0.2.0', enabled: false, source: 'local' },
  ]);
  assert.equal('extra' in parsed.items[0], false);
  assert.deepEqual(parsed.document.plugins, parsed.items);
});

test('parsePluginExportDocument: 允许 version 为 null、空 plugins 与缺失的可选元数据', () => {
  const doc = validDoc({ exportedAt: undefined, launcherVersion: undefined });
  doc.plugins = [{ name: 'dsh-git', spec: 'github:u/r', version: null, enabled: false, source: 'git' }];
  const parsed = parsePluginExportDocument(JSON.stringify(doc));
  assert.equal(parsed.ok, true);
  assert.equal(parsed.document.exportedAt, '');
  assert.equal(parsed.document.launcherVersion, '');
  assert.deepEqual(parsed.items, [{ name: 'dsh-git', spec: 'github:u/r', version: null, enabled: false, source: 'git' }]);
  const empty = parsePluginExportDocument(JSON.stringify(validDoc({ plugins: [] })));
  assert.equal(empty.ok, true);
  assert.deepEqual(empty.items, []);
});

test('parsePluginExportDocument: 非法 JSON / 根节点不是对象时报中文错误', () => {
  for (const text of ['', '   ', '{bad', 'not json', '[]', 'null', '123', '"str"', 'true']) {
    const parsed = parsePluginExportDocument(text);
    assert.equal(parsed.ok, false, JSON.stringify(text));
    assert.match(parsed.error, /[\u4e00-\u9fff]/);
  }
  assert.match(parsePluginExportDocument('{bad').error, /JSON/);
  assert.match(parsePluginExportDocument('[]').error, /对象/);
});

test('parsePluginExportDocument: format 不匹配或缺失被拒绝', () => {
  for (const format of [undefined, null, '', 'dsh-web-launcher.plugin', 'other']) {
    const doc = validDoc();
    if (format === undefined) delete doc.format;
    else doc.format = format;
    const parsed = parsePluginExportDocument(JSON.stringify(doc));
    assert.equal(parsed.ok, false);
    assert.match(parsed.error, /format|格式/);
  }
});

test('parsePluginExportDocument: 不支持的 version 与缺失/非数字版本被拒绝', () => {
  for (const version of [2, 0, 99, 1.1]) {
    const parsed = parsePluginExportDocument(JSON.stringify(validDoc({ version })));
    assert.equal(parsed.ok, false);
    assert.match(parsed.error, /不支持的导出版本/);
    assert.ok(parsed.error.includes(String(version)));
  }
  for (const version of [undefined, null, '1', 'v1', true]) {
    const doc = validDoc();
    if (version === undefined) delete doc.version;
    else doc.version = version;
    const parsed = parsePluginExportDocument(JSON.stringify(doc));
    assert.equal(parsed.ok, false);
    assert.match(parsed.error, /version|版本/);
  }
});

test('parsePluginExportDocument: profile 与 plugins 结构校验', () => {
  for (const profile of [undefined, null, '', '   ', 123, {}]) {
    const doc = validDoc();
    if (profile === undefined) delete doc.profile;
    else doc.profile = profile;
    const parsed = parsePluginExportDocument(JSON.stringify(doc));
    assert.equal(parsed.ok, false);
    assert.match(parsed.error, /profile/);
  }
  for (const plugins of [undefined, null, {}, 'x', 1]) {
    const doc = validDoc();
    if (plugins === undefined) delete doc.plugins;
    else doc.plugins = plugins;
    const parsed = parsePluginExportDocument(JSON.stringify(doc));
    assert.equal(parsed.ok, false);
    assert.match(parsed.error, /plugins/);
  }
});

test('parsePluginExportDocument: 非法插件项（名称/来源/规格/版本/启用/重复）被逐项拒绝', () => {
  const base = { name: 'pkg', spec: '^1.0.0', version: '1.0.0', enabled: true, source: 'registry' };
  const badEntries = [
    [null, /应为对象/],
    ['pkg', /应为对象/],
    [{ ...base, name: '' }, /name/],
    [{ ...base, name: '   ' }, /name/],
    [{ ...base, name: 123 }, /name/],
    [{ ...base, source: 'npm' }, /source/],
    [{ ...base, source: undefined }, /source/],
    [{ ...base, spec: '' }, /spec/],
    [{ ...base, spec: '   ' }, /spec/],
    [{ ...base, spec: 3 }, /spec/],
    [{ ...base, version: 1 }, /version/],
    [{ ...base, version: {} }, /version/],
    [{ ...base, enabled: 'true' }, /enabled/],
    [{ ...base, enabled: 1 }, /enabled/],
  ];
  for (const [entry, pattern] of badEntries) {
    const parsed = parsePluginExportDocument(JSON.stringify(validDoc({ plugins: [base, entry] })));
    assert.equal(parsed.ok, false, JSON.stringify(entry));
    assert.match(parsed.error, /第 2 项无效/);
    assert.match(parsed.error, pattern);
  }
  const dup = parsePluginExportDocument(JSON.stringify(validDoc({ plugins: [base, { ...base, name: 'PKG' }] })));
  assert.equal(dup.ok, false);
  assert.match(dup.error, /重复/);
});

test('createImportPlan: registry 默认等待查询且 target=null，非 registry 不查询', () => {
  const parsed = parsePluginExportDocument(JSON.stringify(validDoc({
    plugins: [
      { name: 'dsh-pet', spec: '^1.2.3', version: '1.2.3', enabled: true, source: 'registry' },
      { name: 'dsh-local', spec: 'file:../p', version: null, enabled: false, source: 'local' },
      { name: 'dsh-git', spec: 'github:u/r', version: '0.1.0', enabled: true, source: 'git' },
      { name: 'dsh-url', spec: 'https://x/y.tgz', version: null, enabled: true, source: 'url' },
    ],
  })));
  assert.equal(parsed.ok, true);
  const plan = createImportPlan(parsed.items);
  assert.equal(plan.length, 4);
  const reg = plan[0];
  assert.equal(reg.name, 'dsh-pet');
  assert.equal(reg.source, 'registry');
  assert.equal(reg.spec, '^1.2.3');
  assert.equal(reg.exportedVersion, '1.2.3');
  assert.equal(reg.exportedEnabled, true);
  assert.equal(reg.targetVersion, null);
  assert.deepEqual(reg.versions, []);
  assert.equal(reg.latest, null);
  assert.equal(reg.currentVersion, null);
  assert.equal(reg.loading, true);
  assert.equal(reg.error, null);
  assert.equal(reg.versionsLoaded, false);
  for (const item of plan.slice(1)) {
    assert.equal(item.loading, false, item.name);
    assert.equal(item.targetVersion, null, item.name);
    assert.equal(item.versionsLoaded, false, item.name);
    assert.equal(item.error, null, item.name);
  }
  assert.deepEqual(createImportPlanItem(parsed.items[1]), plan[1]);
  assert.deepEqual(createImportPlan([]), []);
});

test('默认目标版本：优先 latest，缺失或不在版本列表时回退 versions[0]', () => {
  assert.equal(pickDefaultTargetVersion('1.4.0', ['1.4.0', '1.3.0']), '1.4.0');
  assert.equal(pickDefaultTargetVersion('1.4.0', []), '1.4.0');
  assert.equal(pickDefaultTargetVersion(null, ['1.4.0', '1.3.0']), '1.4.0');
  assert.equal(pickDefaultTargetVersion(undefined, ['1.3.0', '1.4.0']), '1.3.0');
  assert.equal(pickDefaultTargetVersion('', ['1.3.0']), '1.3.0');
  assert.equal(pickDefaultTargetVersion('2.0.0', ['1.4.0', '1.3.0']), '1.4.0');
  assert.equal(pickDefaultTargetVersion(' 1.4.0 ', ['1.4.0']), '1.4.0');
  assert.equal(pickDefaultTargetVersion(null, []), null);
  assert.equal(pickDefaultTargetVersion(undefined, []), null);
  assert.equal(pickDefaultTargetVersion('   ', []), null);
});

test('resolveRegistryTargetVersion: 保留仍可用的手动选择，否则回退默认最新', () => {
  const versions = ['1.4.0', '1.3.0', '1.2.0'];
  assert.equal(resolveRegistryTargetVersion('1.2.0', '1.4.0', versions), '1.2.0');
  assert.equal(resolveRegistryTargetVersion(null, '1.4.0', versions), '1.4.0');
  assert.equal(resolveRegistryTargetVersion(undefined, '1.4.0', versions), '1.4.0');
  assert.equal(resolveRegistryTargetVersion('9.9.9', '1.4.0', versions), '1.4.0');
  assert.equal(resolveRegistryTargetVersion('9.9.9', null, versions), '1.4.0');
  assert.equal(resolveRegistryTargetVersion('9.9.9', null, []), null);
  // 模拟查询完成：默认 null -> latest；latest 缺失 -> versions[0]
  const normalized = normalizeRegistryVersions({ name: 'dsh-pet', current: '1.2.0', latest: '1.4.0', tags: { latest: '1.4.0' }, versions: ['1.3.0', '1.4.0', '1.2.0'], error: null });
  assert.equal(resolveRegistryTargetVersion(null, normalized.latest, normalized.versions), '1.4.0');
  const noLatest = normalizeRegistryVersions({ name: 'dsh-pet', current: null, latest: null, tags: {}, versions: ['1.2.0', '1.5.0'], error: null });
  assert.equal(noLatest.latest, '1.5.0');
  assert.equal(resolveRegistryTargetVersion(null, noLatest.latest, noLatest.versions), '1.5.0');
});

test('normalizeRegistryVersions: 排序降序、去重、标签回退、current/error 归一且不修改入参', () => {
  const input = {
    name: 'dsh-pet',
    current: ' 1.2.0 ',
    latest: '1.4.0',
    tags: { latest: '1.4.0', next: '1.5.0-beta.1' },
    versions: ['1.2.0', '1.4.0', '1.3.0', '1.4.0', ' 1.1.0 ', '', null, 3, '1.10.0'],
    error: null,
  };
  const snapshot = JSON.parse(JSON.stringify(input));
  const res = normalizeRegistryVersions(input);
  assert.deepEqual(res, {
    versions: ['1.10.0', '1.4.0', '1.3.0', '1.2.0', '1.1.0'],
    latest: '1.4.0',
    current: '1.2.0',
    error: null,
  });
  assert.deepEqual(input, snapshot, '入参不得被修改');
  // latest 字段缺失时回退 tags.latest
  assert.equal(normalizeRegistryVersions({ ...input, latest: null }).latest, '1.4.0');
  assert.equal(normalizeRegistryVersions({ ...input, latest: '', tags: { latest: '1.3.0' } }).latest, '1.3.0');
  // latest 不在可用版本中时回退 versions[0]
  assert.equal(normalizeRegistryVersions({ ...input, latest: '9.0.0', tags: {} }).latest, '1.10.0');
  // 查询失败：error 去空白；空版本与空 current
  const failed = normalizeRegistryVersions({ name: 'x', current: null, latest: null, tags: {}, versions: [], error: ' 获取插件版本失败：boom ' });
  assert.deepEqual(failed, { versions: [], latest: null, current: null, error: '获取插件版本失败：boom' });
  // 容错：运行时缺少 tags/versions
  assert.deepEqual(normalizeRegistryVersions({ name: 'x', current: null, latest: null, versions: null }), { versions: [], latest: null, current: null, error: null });
});

test('computeImportAction registry: 未安装→待安装，等于当前→无需变更，更高→待更新，更低→待降级', () => {
  const notInstalled = planRow({ targetVersion: '1.4.0', currentVersion: null, versionsLoaded: true });
  assert.deepEqual(computeImportAction(notInstalled, []), { kind: 'install', label: '待安装', executable: true, currentVersion: null });

  const installed = [registryRow({ version: '1.2.0' })];
  assert.deepEqual(computeImportAction(planRow({ targetVersion: '1.4.0' }), installed), { kind: 'update', label: '待更新', executable: true, currentVersion: '1.2.0' });
  assert.deepEqual(computeImportAction(planRow({ targetVersion: '1.0.0' }), installed), { kind: 'downgrade', label: '待降级', executable: true, currentVersion: '1.2.0' });
  assert.deepEqual(computeImportAction(planRow({ targetVersion: '1.2.0' }), installed), { kind: 'none', label: '无需变更', executable: false, currentVersion: '1.2.0' });
  // target 为空/查询中/查询失败均不可执行
  for (const over of [
    { targetVersion: null },
    { targetVersion: '' },
    { targetVersion: '   ' },
    { targetVersion: '1.4.0', loading: true },
    { targetVersion: '1.4.0', error: '获取插件版本失败：timeout' },
  ]) {
    const action = computeImportAction(planRow(over), installed);
    assert.equal(action.kind, 'select', JSON.stringify(over));
    assert.equal(action.label, '待选版本');
    assert.equal(action.executable, false);
    assert.equal(action.currentVersion, '1.2.0');
  }
});

test('computeImportAction registry: 当前版本回退顺序为插件列表优先、其次查询 current', () => {
  const item = planRow({ targetVersion: '2.0.0', currentVersion: '2.0.0' });
  assert.equal(effectiveCurrentVersion(item, []), '2.0.0');
  assert.deepEqual(computeImportAction(item, []), { kind: 'none', label: '无需变更', executable: false, currentVersion: '2.0.0' });
  // 插件列表版本优先于暂存项记录的 current
  assert.equal(effectiveCurrentVersion(item, [registryRow({ version: '1.9.0' })]), '1.9.0');
  assert.equal(computeImportAction(item, [registryRow({ version: '1.9.0' })]).kind, 'update');
  // 插件在列表中但 version 为 null 时回退到暂存项 current
  assert.equal(effectiveCurrentVersion(item, [registryRow({ version: null })]), '2.0.0');
  // 预发布版本比较：正式版高于同号预发布
  assert.equal(computeImportAction(planRow({ targetVersion: '1.4.0' }), [registryRow({ version: '1.4.0-beta.1' })]).kind, 'update');
  assert.equal(computeImportAction(planRow({ targetVersion: '1.4.0-beta.1' }), [registryRow({ version: '1.4.0' })]).kind, 'downgrade');
});

test('computeImportAction 非 registry: 未安装→待安装，spec 相同→无需变更，不同→待更新', () => {
  assert.deepEqual(computeImportAction(planLocal(), []), { kind: 'install', label: '待安装', executable: true, currentVersion: null });
  assert.deepEqual(computeImportAction(planLocal(), [localRow()]), { kind: 'none', label: '无需变更', executable: false, currentVersion: '0.2.0' });
  assert.deepEqual(computeImportAction(planLocal(), [localRow({ spec: 'file:../other' })]), { kind: 'update', label: '待更新', executable: true, currentVersion: '0.2.0' });
  // 版本读不到但插件存在：仍按 spec 判断
  assert.equal(computeImportAction(planLocal(), [localRow({ version: null })]).kind, 'none');
  // git/url 来源同样适用
  const gitPlan = planLocal({ name: 'dsh-git', source: 'git', spec: 'github:u/r' });
  assert.equal(computeImportAction(gitPlan, []).label, '待安装');
  assert.equal(computeImportAction(gitPlan, [localRow({ name: 'dsh-git', source: 'git', spec: 'github:u/r' })]).label, '无需变更');
  const urlPlan = planLocal({ name: 'dsh-url', source: 'url', spec: 'https://x/y.tgz' });
  assert.equal(computeImportAction(urlPlan, [localRow({ name: 'dsh-url', source: 'url', spec: 'https://x/z.tgz' })]).label, '待更新');
  // spec 首尾空白不影响相等判断
  assert.equal(computeImportAction(planLocal({ spec: ' file:../dsh-local ' }), [localRow()]).kind, 'none');
});

test('summarizeImportPlan 与按钮/汇总文案：空清单、仅安装、仅更新/降级、混合、无待执行项', () => {
  const plugins = [registryRow({ version: '1.2.0' }), localRow({ spec: 'file:../old' })];
  const empty = summarizeImportPlan([], plugins);
  assert.deepEqual(empty, { total: 0, installCount: 0, updateCount: 0, downgradeCount: 0, noopCount: 0, selectCount: 0, executableCount: 0 });
  assert.equal(planPrimaryActionLabel(empty), '暂无可执行项');
  assert.equal(planRunningLabel(empty), '正在执行…');
  assert.equal(formatPlanSummaryText(empty), '暂存清单为空');

  // 仅安装：新建 registry + 新建 local
  const onlyInstall = summarizeImportPlan([
    planRow({ name: 'new-a', targetVersion: '1.0.0', currentVersion: null }),
    planLocal({ name: 'new-b' }),
  ], []);
  assert.equal(onlyInstall.total, 2);
  assert.equal(onlyInstall.installCount, 2);
  assert.equal(onlyInstall.updateCount, 0);
  assert.equal(onlyInstall.executableCount, 2);
  assert.equal(planPrimaryActionLabel(onlyInstall), '立即安装（2）');
  assert.equal(planRunningLabel(onlyInstall), '正在安装…');

  // 仅更新/降级（含非 registry spec 变更）
  const onlyUpdate = summarizeImportPlan([
    planRow({ name: 'dsh-pet', targetVersion: '1.4.0' }),
    planRow({ name: 'dsh-pet-old', targetVersion: '1.0.0' }),
    planLocal({ name: 'dsh-local', spec: 'file:../new' }),
  ], [registryRow({ name: 'dsh-pet', version: '1.2.0' }), registryRow({ name: 'dsh-pet-old', version: '1.2.0' }), localRow()]);
  assert.equal(onlyUpdate.installCount, 0);
  assert.equal(onlyUpdate.updateCount, 3);
  assert.equal(onlyUpdate.downgradeCount, 1);
  assert.equal(onlyUpdate.executableCount, 3);
  assert.equal(planPrimaryActionLabel(onlyUpdate), '立即更新（3）');
  assert.equal(planRunningLabel(onlyUpdate), '正在更新…');

  // 既有安装又有更新/降级，另有无需变更与待选版本
  const mixed = summarizeImportPlan([
    planRow({ name: 'new-a', targetVersion: '1.0.0', currentVersion: null }),
    planRow({ name: 'dsh-pet', targetVersion: '1.4.0' }),
    planRow({ name: 'dsh-pet-old', targetVersion: '1.0.0' }),
    planRow({ name: 'dsh-pet', targetVersion: '1.2.0' }),
    planRow({ name: 'pending', targetVersion: null }),
    planLocal({ name: 'dsh-local', spec: 'file:../dsh-local' }),
  ], [registryRow({ name: 'dsh-pet', version: '1.2.0' }), registryRow({ name: 'dsh-pet-old', version: '1.2.0' }), localRow()]);
  assert.deepEqual(mixed, { total: 6, installCount: 1, updateCount: 2, downgradeCount: 1, noopCount: 2, selectCount: 1, executableCount: 3 });
  assert.equal(planPrimaryActionLabel(mixed), '立即安装 / 更新（3）');
  assert.equal(planRunningLabel(mixed), '正在执行…');
  assert.equal(formatPlanSummaryText(mixed), '共 6 项：待安装 1 项、待更新/降级 2 项、无需变更 2 项、待选版本 1 项');

  // 只有无需变更/待选版本时按钮禁用文案
  const nothing = summarizeImportPlan([planLocal({ name: 'dsh-local' }), planRow({ targetVersion: null })], [localRow(), registryRow({ version: '1.2.0' })]);
  assert.equal(nothing.executableCount, 0);
  assert.equal(planPrimaryActionLabel(nothing), '暂无可执行项');
});

test('nonRegistryMigrationHint 按来源提示目标主机需能访问路径/仓库/URL', () => {
  for (const source of ['local', 'git', 'url']) {
    const hint = nonRegistryMigrationHint(source);
    assert.ok(hint.includes('按原规格迁移'), source);
    assert.ok(hint.includes('目标主机需能访问'), source);
  }
  assert.ok(nonRegistryMigrationHint('local').includes('路径'));
  assert.ok(nonRegistryMigrationHint('git').includes('仓库'));
  assert.ok(nonRegistryMigrationHint('url').includes('URL'));
});

test('buildInstallBatchPayload: 只发送安装/更新/降级项；registry 带 version，非 registry 不带 version', () => {
  const plugins = [
    registryRow({ name: 'dsh-upd', version: '1.2.0' }),
    registryRow({ name: 'dsh-down', version: '1.4.0' }),
    registryRow({ name: 'dsh-same', version: '1.4.0' }),
    localRow({ name: 'dsh-local-upd', spec: 'file:../old' }),
    localRow({ name: 'dsh-local-same', spec: 'file:../same' }),
  ];
  const plan = [
    planRow({ name: 'dsh-new', spec: '^1.0.0', targetVersion: '2.0.0' }),
    planRow({ name: 'dsh-upd', spec: '^1.2.3', targetVersion: '1.4.0' }),
    planRow({ name: 'dsh-down', spec: '^1.4.0', targetVersion: '1.2.0' }),
    planRow({ name: 'dsh-same', targetVersion: '1.4.0' }),
    planRow({ name: 'dsh-null-target', targetVersion: null }),
    planRow({ name: 'dsh-loading', targetVersion: '1.4.0', loading: true }),
    planRow({ name: 'dsh-error', targetVersion: '1.4.0', error: '获取插件版本失败：timeout' }),
    planLocal({ name: 'dsh-local-new' }),
    planLocal({ name: 'dsh-local-upd', spec: 'file:../new' }),
    planLocal({ name: 'dsh-local-same', spec: 'file:../same' }),
  ];
  const snapshot = JSON.parse(JSON.stringify({ plan, plugins }));
  const payload = buildInstallBatchPayload(plan, plugins);
  assert.deepEqual(payload.items, [
    { name: 'dsh-new', source: 'registry', spec: '^1.0.0', version: '2.0.0' },
    { name: 'dsh-upd', source: 'registry', spec: '^1.2.3', version: '1.4.0' },
    { name: 'dsh-down', source: 'registry', spec: '^1.4.0', version: '1.2.0' },
    { name: 'dsh-local-new', source: 'local', spec: 'file:../dsh-local' },
    { name: 'dsh-local-upd', source: 'local', spec: 'file:../new' },
  ]);
  for (const item of payload.items) {
    if (item.source === 'registry') {
      assert.equal(typeof item.version, 'string', item.name);
      assert.ok(item.version.length > 0);
    } else {
      assert.equal(Object.hasOwn(item, 'version'), false, item.name + ' 不得带 version 字段');
    }
  }
  // payload 即 { items }，与 buildInstallBatchItems 一致
  assert.deepEqual(buildInstallBatchItems(plan, plugins), payload.items);
  assert.deepEqual(Object.keys(payload), ['items']);
  // 不修改入参
  assert.deepEqual({ plan, plugins }, snapshot);
  // 空清单 / 无可执行项
  assert.deepEqual(buildInstallBatchPayload([], plugins), { items: [] });
  assert.deepEqual(buildInstallBatchPayload([planRow({ targetVersion: null }), planLocal({ name: 'dsh-local-same', spec: 'file:../same' })], plugins), { items: [] });
  // git/url 非 registry 同样不带 version
  const extra = buildInstallBatchPayload([planLocal({ name: 'dsh-git', source: 'git', spec: 'github:u/r' }), planLocal({ name: 'dsh-url', source: 'url', spec: 'https://x/y.tgz' })], []);
  assert.deepEqual(extra.items, [
    { name: 'dsh-git', source: 'git', spec: 'github:u/r' },
    { name: 'dsh-url', source: 'url', spec: 'https://x/y.tgz' },
  ]);
  for (const item of extra.items) assert.equal(Object.hasOwn(item, 'version'), false);
});

test('导出 JSON 格式化与下载文件名', () => {
  const doc = validDoc();
  const text = formatPluginExportJson(doc);
  assert.equal(text.includes('\n  "format":'), true);
  assert.deepEqual(JSON.parse(text), doc);
  assert.equal(JSON.stringify(doc), JSON.stringify(validDoc()), '格式化不得修改文档');

  const fixed = new Date(Date.UTC(2026, 11, 23, 15, 45, 12));
  assert.equal(buildPluginExportFilename('web', fixed), 'dsh-plugins-web-20261223-154512.json');
  assert.equal(buildPluginExportFilename(' my profile/测试 ', fixed), 'dsh-plugins-my-profile-20261223-154512.json');
  assert.equal(buildPluginExportFilename('../evil', fixed), 'dsh-plugins-evil-20261223-154512.json');
  assert.equal(buildPluginExportFilename('', fixed), 'dsh-plugins-profile-20261223-154512.json');
  assert.equal(buildPluginExportFilename('web', new Date(Date.UTC(2026, 0, 2, 3, 4, 5))), 'dsh-plugins-web-20260102-030405.json');
  assert.match(buildPluginExportFilename('web'), /^dsh-plugins-web-\d{8}-\d{6}\.json$/);
});

test('持久化：serializeImportPlan 仅保留必要字段，targetVersion 仅 registry 保留', () => {
  const plan = [
    planRow({ targetVersion: '1.3.0' }),
    planLocal({ targetVersion: '9.9.9' }),
  ];
  const persisted = serializeImportPlan('web', plan);
  assert.deepEqual(persisted, {
    profile: 'web',
    items: [
      { name: 'dsh-pet', source: 'registry', spec: '^1.2.3', exportedVersion: '1.2.0', exportedEnabled: true, targetVersion: '1.3.0' },
      { name: 'dsh-local', source: 'local', spec: 'file:../dsh-local', exportedVersion: '0.1.0', exportedEnabled: true, targetVersion: null },
    ],
  });
  for (const item of persisted.items) {
    assert.deepEqual(Object.keys(item).sort(), ['exportedEnabled', 'exportedVersion', 'name', 'source', 'spec', 'targetVersion']);
  }
  const encoded = encodeImportPlanStorage('web', plan);
  assert.deepEqual(JSON.parse(encoded), persisted);
  const empty = serializeImportPlan('web', []);
  assert.deepEqual(empty, { profile: 'web', items: [] });
});

test('持久化：parseStoredImportPlan 拒绝损坏/缺字段/重复项/空清单', () => {
  const valid = serializeImportPlan('web', [planRow({ targetVersion: '1.3.0' }), planLocal()]);
  assert.deepEqual(parseStoredImportPlan(JSON.stringify(valid)), valid);
  assert.equal(parseStoredImportPlan(null), null);
  assert.equal(parseStoredImportPlan(undefined), null);
  assert.equal(parseStoredImportPlan(''), null);
  assert.equal(parseStoredImportPlan('{bad'), null);
  assert.equal(parseStoredImportPlan('[]'), null);
  assert.equal(parseStoredImportPlan('null'), null);
  const mutations = [
    (p) => { delete p.profile; },
    (p) => { p.profile = '   '; },
    (p) => { p.items = []; },
    (p) => { p.items = {}; },
    (p) => { p.items = [null]; },
    (p) => { p.items[0].name = ''; },
    (p) => { p.items[0].source = 'npm'; },
    (p) => { p.items[0].spec = ''; },
    (p) => { p.items[0].spec = 1; },
    (p) => { p.items[0].exportedVersion = 1; },
    (p) => { p.items[0].exportedEnabled = 'yes'; },
    (p) => { p.items[0].targetVersion = 1; },
    (p) => { p.items.push({ ...p.items[0] }); },
  ];
  for (const mutate of mutations) {
    const raw = JSON.parse(JSON.stringify(valid));
    mutate(raw);
    assert.equal(parseStoredImportPlan(JSON.stringify(raw)), null, mutate.toString());
  }
});

test('持久化恢复：profile 不一致丢弃；一致时恢复待查询状态并保留手动 targetVersion', () => {
  const stored = {
    profile: 'web',
    items: [
      { name: 'dsh-pet', source: 'registry', spec: '^1.2.3', exportedVersion: '1.2.0', exportedEnabled: true, targetVersion: '1.3.0' },
      { name: 'dsh-local', source: 'local', spec: 'file:../p', exportedVersion: null, exportedEnabled: false, targetVersion: 'ignored' },
    ],
  };
  assert.equal(restoreImportPlan(stored, 'other'), null);
  assert.equal(restoreImportPlan(null, 'web'), null);
  assert.equal(restoreImportPlan({ profile: 'web', items: [] }, 'web'), null);
  const restored = restoreImportPlan(stored, 'web');
  assert.equal(restored.length, 2);
  assert.deepEqual(restored[0], {
    name: 'dsh-pet', source: 'registry', spec: '^1.2.3', exportedVersion: '1.2.0', exportedEnabled: true,
    targetVersion: '1.3.0', versions: [], latest: null, currentVersion: null, loading: true, error: null, versionsLoaded: false,
  });
  assert.deepEqual(restored[1], {
    name: 'dsh-local', source: 'local', spec: 'file:../p', exportedVersion: null, exportedEnabled: false,
    targetVersion: null, versions: [], latest: null, currentVersion: null, loading: false, error: null, versionsLoaded: false,
  });
  // 完整往返：手动选择的目标版本持久化后不丢失
  const roundTrip = restoreImportPlan(parseStoredImportPlan(encodeImportPlanStorage('web', [planRow({ targetVersion: '1.1.0' }), planLocal()])), 'web');
  assert.equal(roundTrip[0].targetVersion, '1.1.0');
  assert.equal(roundTrip[0].loading, true);
  assert.equal(roundTrip[0].versionsLoaded, false);
});

test('跨 profile 导入：导出文档的 profile 仅作参考，暂存清单按当前 profile 持久化', () => {
  // 导出主机 profile 为 web，当前主机 profile 为 prod：解析不依赖当前 profile，不因来源不同而拒绝
  const parsed = parsePluginExportDocument(JSON.stringify(validDoc({ profile: 'web' })));
  assert.equal(parsed.ok, true);
  assert.equal(parsed.document.profile, 'web');
  const plan = createImportPlan(parsed.items);
  // 持久化时按当前 profile 'prod' 保存，来源 profile 不写入暂存清单
  const encoded = encodeImportPlanStorage('prod', plan);
  const stored = parseStoredImportPlan(encoded);
  assert.equal(stored.profile, 'prod');
  assert.equal(stored.items.length, 2);
  assert.equal('profile' in stored.items[0], false);
  // 恢复时按当前 profile 'prod' 校验：匹配则恢复；用来源 profile 'web' 校验则视为不一致丢弃
  const restored = restoreImportPlan(stored, 'prod');
  assert.equal(restored.length, 2);
  assert.equal(restored[0].source, 'registry');
  assert.equal(restoreImportPlan(stored, 'web'), null);
});

test('执行结果：统计、toast 汇总与动作标签', () => {
  assert.deepEqual(INSTALL_ACTION_LABELS, { installed: '已安装', updated: '已更新', skipped: '已跳过', failed: '失败' });
  assert.equal(installActionLabel('installed'), '已安装');
  assert.equal(installActionLabel('updated'), '已更新');
  assert.equal(installActionLabel('skipped'), '已跳过');
  assert.equal(installActionLabel('failed'), '失败');
  assert.equal(installActionLabel('weird'), 'weird');
  const results = [
    { name: 'a', action: 'installed', from: null, version: '1.0.0', message: null },
    { name: 'b', action: 'updated', from: '1.0.0', version: '1.1.0', message: null },
    { name: 'c', action: 'skipped', from: '1.1.0', version: '1.1.0', message: '已是最新' },
    { name: 'd', action: 'failed', from: '1.0.0', version: null, message: '网络错误' },
    { name: 'e', action: 'failed', from: null, version: null, message: null },
  ];
  const summary = summarizeInstallResults(results);
  assert.deepEqual(summary, { total: 5, installed: 1, updated: 1, skipped: 1, failed: 2 });
  assert.equal(formatInstallResultToast(summary), '导入执行完成：已安装 1 个，已更新 1 个，已跳过 1 个，失败 2 个');
  const emptySummary = summarizeInstallResults([]);
  assert.deepEqual(emptySummary, { total: 0, installed: 0, updated: 0, skipped: 0, failed: 0 });
  assert.equal(formatInstallResultToast(emptySummary), '导入执行完成，但服务未返回逐项结果');
});

test('执行结果：installed/updated/skipped 移出清单，failed 与未执行项保留', () => {
  const results = [
    { name: 'a', action: 'installed', from: null, version: '1.0.0', message: null },
    { name: 'b', action: 'updated', from: '1.0.0', version: '1.1.0', message: null },
    { name: 'c', action: 'skipped', from: '1.1.0', version: '1.1.0', message: null },
    { name: 'd', action: 'failed', from: '1.0.0', version: '1.2.0', message: '网络错误' },
    { name: 'b', action: 'updated', from: '0.9.0', version: '1.1.0', message: null },
  ];
  assert.deepEqual(collectCompletedImportNames(results), ['a', 'b', 'c']);
  const plan = [
    planRow({ name: 'a' }),
    planRow({ name: 'b' }),
    planRow({ name: 'c' }),
    planRow({ name: 'd', targetVersion: '1.2.0' }),
    planRow({ name: 'e', targetVersion: null }),
    planLocal({ name: 'f' }),
  ];
  const snapshot = JSON.parse(JSON.stringify(plan));
  const remaining = removeCompletedImportItems(plan, results);
  assert.deepEqual(remaining.map((x) => x.name), ['d', 'e', 'f']);
  assert.deepEqual(plan, snapshot, '不得修改原清单');
  assert.notEqual(remaining, plan);
  // failed 项保留原 targetVersion 供重试
  assert.equal(remaining[0].targetVersion, '1.2.0');
  // 空结果返回副本，不删除任何项
  const copy = removeCompletedImportItems(plan, []);
  assert.deepEqual(copy.map((x) => x.name), plan.map((x) => x.name));
  assert.notEqual(copy, plan);
  assert.deepEqual(removeCompletedImportItems([], results), []);
});

test('formatInstallResultDetail: 各动作明细文案（含空字段与失败原因）', () => {
  assert.equal(formatInstallResultDetail({ name: 'a', action: 'installed', from: null, version: '1.0.0', message: null }), '安装 1.0.0');
  assert.equal(formatInstallResultDetail({ name: 'a', action: 'installed', from: null, version: null, message: '已存在' }), '已安装（已存在）');
  assert.equal(formatInstallResultDetail({ name: 'b', action: 'updated', from: '1.0.0', version: '1.1.0', message: null }), '1.0.0 → 1.1.0');
  assert.equal(formatInstallResultDetail({ name: 'b', action: 'updated', from: null, version: '1.1.0', message: '重装' }), '未知版本 → 1.1.0（重装）');
  assert.equal(formatInstallResultDetail({ name: 'c', action: 'skipped', from: null, version: null, message: '已是最新' }), '已是最新');
  assert.equal(formatInstallResultDetail({ name: 'c', action: 'skipped', from: '1.0.0', version: '1.0.0', message: null }), '已跳过（1.0.0 → 1.0.0）');
  assert.equal(formatInstallResultDetail({ name: 'd', action: 'failed', from: '1.0.0', version: '1.2.0', message: '网络错误' }), '网络错误（1.0.0 → 1.2.0）');
  assert.equal(formatInstallResultDetail({ name: 'd', action: 'failed', from: null, version: '1.2.0', message: '包不存在' }), '包不存在（目标 1.2.0）');
  assert.equal(formatInstallResultDetail({ name: 'd', action: 'failed', from: null, version: null, message: null }), '未提供失败原因');
});

test('端到端纯函数链路：解析→暂存→默认最新/手动调整→汇总→payload→结果回填', () => {
  const parsed = parsePluginExportDocument(JSON.stringify(validDoc()));
  assert.equal(parsed.ok, true);
  let plan = createImportPlan(parsed.items);
  // 模拟 registry 查询返回：dsh-pet 当前 1.2.0，可用 1.4.0/1.3.0/1.2.0
  const normalized = normalizeRegistryVersions({ name: 'dsh-pet', current: '1.2.0', latest: '1.4.0', tags: { latest: '1.4.0' }, versions: ['1.2.0', '1.4.0', '1.3.0'], error: null });
  plan = plan.map((item) => item.name === 'dsh-pet' ? {
    ...item,
    loading: false,
    versionsLoaded: true,
    versions: normalized.versions,
    latest: normalized.latest,
    currentVersion: normalized.current,
    targetVersion: resolveRegistryTargetVersion(item.targetVersion, normalized.latest, normalized.versions),
  } : item);
  assert.equal(plan[0].targetVersion, '1.4.0', '默认选中最新');
  assert.equal(computeImportAction(plan[0], [registryRow()]).label, '待更新');
  assert.equal(computeImportAction(plan[1], []).label, '待安装');
  // 用户手动改为当前版本 → 无需变更，不进入 payload
  const adjusted = plan.map((item) => item.name === 'dsh-pet' ? { ...item, targetVersion: '1.2.0' } : item);
  assert.equal(computeImportAction(adjusted[0], [registryRow()]).label, '无需变更');
  assert.deepEqual(buildInstallBatchPayload(adjusted, [registryRow()]).items, [
    { name: 'dsh-local', source: 'local', spec: 'file:../dsh-local' },
  ]);
  // 用户手动改为更低版本 → 待降级，进入 payload
  const downgraded = plan.map((item) => item.name === 'dsh-pet' ? { ...item, targetVersion: '1.3.0' } : item);
  const payload = buildInstallBatchPayload(downgraded, [registryRow()]);
  assert.deepEqual(payload.items, [
    { name: 'dsh-pet', source: 'registry', spec: '^1.2.3', version: '1.3.0' },
    { name: 'dsh-local', source: 'local', spec: 'file:../dsh-local' },
  ]);
  // 执行结果：dsh-pet 成功、dsh-local 失败 → 仅保留失败项
  const results = [
    { name: 'dsh-pet', action: 'updated', from: '1.2.0', version: '1.3.0', message: null },
    { name: 'dsh-local', action: 'failed', from: null, version: null, message: '路径不存在' },
  ];
  const remaining = removeCompletedImportItems(downgraded, results);
  assert.deepEqual(remaining.map((x) => x.name), ['dsh-local']);
  assert.equal(formatInstallResultToast(summarizeInstallResults(results)), '导入执行完成：已安装 0 个，已更新 1 个，已跳过 0 个，失败 1 个');
});
