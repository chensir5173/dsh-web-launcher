// tests/version-list.test.mjs — 版本列表折叠纯函数测试（node:test，直接导入 TS 源码，零依赖）。
import test from 'node:test';
import assert from 'node:assert/strict';
import {
  VERSION_PREVIEW_LIMIT,
  previewVersions,
  hasMoreVersions,
} from '../web/src/lib/versionList.ts';

const FIVE = ['5.0.0', '4.0.0', '3.0.0', '2.0.0', '1.0.0'];
const MANY = ['9.0.0', '8.1.0', '8.0.0', '7.2.0-beta.1', '7.1.0', '7.0.0', '6.0.0'];
const UNSORTED = ['1.0.0', '3.0.0', '2.0.0', '5.0.0', '4.0.0', '0.9.0', '6.0.0'];

test('VERSION_PREVIEW_LIMIT 默认上限为 5', () => {
  assert.equal(VERSION_PREVIEW_LIMIT, 5);
});

test('previewVersions: 不超过 5 个时（含正好 5 个与空列表）始终全量展示', () => {
  for (const list of [[], ['1.0.0'], ['2.0.0', '1.0.0'], ['4.0.0', '3.0.0', '2.0.0', '1.0.0'], FIVE]) {
    assert.deepEqual(previewVersions(list, false), list);
    assert.deepEqual(previewVersions(list, true), list);
  }
});

test('previewVersions: 超过 5 个默认只展示前 5 个（保持入参顺序，不排序）', () => {
  assert.equal(MANY.length, 7);
  assert.deepEqual(previewVersions(MANY, false), MANY.slice(0, 5));
  assert.equal(previewVersions(MANY, false).length, 5);
  assert.ok(!previewVersions(MANY, false).includes('7.0.0'));
  assert.ok(!previewVersions(MANY, false).includes('6.0.0'));
  // 6 个（刚好超过上限 1 个）也默认折叠到前 5
  const six = MANY.slice(0, 6);
  assert.deepEqual(previewVersions(six, false), six.slice(0, 5));
  // 任意顺序都按原顺序切片，不重排
  assert.deepEqual(previewVersions(UNSORTED, false), ['1.0.0', '3.0.0', '2.0.0', '5.0.0', '4.0.0']);
});

test('previewVersions: 展开后展示全部版本（6 个 / 7 个 / 乱序）', () => {
  const six = MANY.slice(0, 6);
  assert.deepEqual(previewVersions(six, true), six);
  assert.deepEqual(previewVersions(MANY, true), MANY);
  assert.equal(previewVersions(MANY, true).length, 7);
  assert.deepEqual(previewVersions(UNSORTED, true), UNSORTED);
});

test('previewVersions: 自定义 limit 边界（正好等于、低于、高于长度，以及 limit=1）', () => {
  // 等于上限：不折叠
  assert.deepEqual(previewVersions(['3.0.0', '2.0.0'], false, 2), ['3.0.0', '2.0.0']);
  // 超过上限 1 个：折叠
  assert.deepEqual(previewVersions(['3.0.0', '2.0.0', '1.0.0'], false, 2), ['3.0.0', '2.0.0']);
  // limit=1
  assert.deepEqual(previewVersions(FIVE, false, 1), ['5.0.0']);
  assert.deepEqual(previewVersions([], false, 1), []);
  // limit 大于列表长度：全量
  assert.deepEqual(previewVersions(FIVE, false, 100), FIVE);
  // expanded=true 时忽略 limit
  assert.deepEqual(previewVersions(MANY, true, 2), MANY);
  assert.deepEqual(previewVersions(MANY, true, 0), MANY);
});

test('previewVersions: limit 为 0/负数/小数时按下取整且不出现负上限', () => {
  assert.deepEqual(previewVersions(MANY, false, 0), []);
  assert.deepEqual(previewVersions(MANY, false, -3), []);
  assert.deepEqual(previewVersions(MANY, false, 2.9), MANY.slice(0, 2));
  assert.deepEqual(previewVersions(FIVE, false, 5.9), FIVE);
  // 空列表始终返回空
  assert.deepEqual(previewVersions([], false, 0), []);
  assert.deepEqual(previewVersions([], true, 0), []);
});

test('previewVersions: 不修改原数组，返回独立副本（切片互不影响）', () => {
  const source = [...MANY];
  const snapshot = [...source];
  const folded = previewVersions(source, false);
  const expanded = previewVersions(source, true);
  assert.deepEqual(source, snapshot, '调用后原数组不得改变');
  assert.notEqual(folded, source, '折叠结果应为新数组而非原引用');
  assert.notEqual(expanded, source, '展开结果应为新数组而非原引用');
  folded.push('mutated-folded');
  expanded.pop();
  assert.deepEqual(source, snapshot, '修改返回值不得影响原数组');
  assert.deepEqual(expanded, MANY.slice(0, 6));
  // 不超过上限时同样返回副本
  const small = [...FIVE];
  const all = previewVersions(small, false);
  assert.deepEqual(all, FIVE);
  assert.notEqual(all, small);
  all.push('x');
  assert.deepEqual(small, FIVE);
});

test('hasMoreVersions: 默认上限 5，严格大于才需要「展开更多」', () => {
  for (let n = 0; n <= 10; n += 1) {
    const list = Array.from({ length: n }, (_, i) => (n - i) + '.0.0');
    assert.equal(hasMoreVersions(list), n > VERSION_PREVIEW_LIMIT, 'n=' + n);
    assert.equal(hasMoreVersions(list), n > 5, 'n=' + n);
  }
  assert.equal(hasMoreVersions(FIVE), false);
  assert.equal(hasMoreVersions([...FIVE, '0.9.0']), true);
  assert.equal(hasMoreVersions([]), false);
});

test('hasMoreVersions: 自定义 limit 边界（含 0、负数、小数、大于长度）', () => {
  assert.equal(hasMoreVersions(['a', 'b'], 2), false);
  assert.equal(hasMoreVersions(['a', 'b', 'c'], 2), true);
  assert.equal(hasMoreVersions([], 0), false);
  assert.equal(hasMoreVersions(['a'], 0), true);
  assert.equal(hasMoreVersions(['a'], -1), true);
  assert.equal(hasMoreVersions(['a', 'b', 'c'], 2.9), true);
  assert.equal(hasMoreVersions(['a', 'b'], 2.9), false);
  assert.equal(hasMoreVersions(MANY, 100), false);
  // 查询过程不修改原数组
  const list = [...MANY];
  hasMoreVersions(list);
  assert.deepEqual(list, MANY);
});

test('previewVersions 与 hasMoreVersions 组合：默认折叠时按钮条件与可见数量一致', () => {
  for (const list of [[], ['1'], MANY, FIVE, [...FIVE, '0.9.0'], MANY.slice(0, 6)]) {
    const needMore = hasMoreVersions(list);
    const collapsed = previewVersions(list, false);
    const expanded = previewVersions(list, true);
    assert.equal(collapsed.length, needMore ? 5 : list.length);
    assert.equal(expanded.length, list.length);
    if (!needMore) assert.deepEqual(collapsed, list);
  }
});
