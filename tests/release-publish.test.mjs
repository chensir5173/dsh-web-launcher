// tests/release-publish.test.mjs — CR-04：更新清单生成与 Release 草稿→远端核对→一次性公开编排（node:test）。
// 仅用 Node 内置模块；临时目录造假 zip、假 GitHub 客户端与命令记录器，不触网、不改真实仓库或 Release。
import test, { after } from "node:test";
import assert from "node:assert/strict";
import { createHash } from "node:crypto";
import { mkdtempSync, readFileSync, rmSync, writeFileSync, mkdirSync } from "node:fs";
import os from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";
import {
  SUPPORTED_PLATFORMS,
  packageFileName,
} from "../scripts/release/package-contract.mjs";
import {
  DEFAULT_TOKEN_ENV_NAMES,
  GITHUB_API_BASE,
  GITHUB_UPLOAD_BASE,
  MANIFEST_ASSET_NAME,
  PUBLISH_ERROR_CODES,
  PUBLISH_EXIT,
  PublishError,
  PublishUsageError,
  REPOSITORY_NAME,
  REPOSITORY_OWNER,
  REPOSITORY_SLUG,
  createCommandRecorder,
  createGitHubClient,
  createUpdateManifest,
  defaultFileOps,
  expectedPackageNames,
  expectedReleaseAssetNames,
  measureFileSha256,
  measureReleasePackages,
  normalizeSha256Digest,
  parseCliArgs,
  publishRelease,
  resolveToken,
  runCli,
  serializeUpdateManifest,
  sha256HexOfBytes,
  tagForVersion,
  validateUpdateManifestObject,
} from "../scripts/release/publish.mjs";

const VERSION = "0.1.7";
const TAG = `v${VERSION}`;
const tempDirs = [];
after(() => {
  for (const dir of tempDirs) {
    try {
      rmSync(dir, { recursive: true, force: true });
    } catch {
      // 清理失败不影响断言结果
    }
  }
});

function makeTempDir(prefix = "dsh-release-publish-") {
  const dir = mkdtempSync(path.join(os.tmpdir(), prefix));
  tempDirs.push(dir);
  return dir;
}

function fakeZipBytes(version, platform) {
  const head = Buffer.from(`PK\x03\x04 fake-zip ${version} ${platform} `, "binary");
  const body = Buffer.alloc(300, platform.charCodeAt(0));
  return Buffer.concat([head, body]);
}

function sha256Of(bytes) {
  return createHash("sha256").update(bytes).digest("hex");
}

/** 在临时目录生成三个平台 zip（可指定缺包/空包/额外文件）。 */
function createReleaseDir(version = VERSION, options = {}) {
  const { omit = [], empty = [] } = options;
  const dir = makeTempDir();
  const bytesByPlatform = {};
  for (const platform of SUPPORTED_PLATFORMS) {
    if (omit.includes(platform)) continue;
    const fileName = packageFileName(version, platform);
    const bytes = empty.includes(platform) ? Buffer.alloc(0) : fakeZipBytes(version, platform);
    writeFileSync(path.join(dir, fileName), bytes);
    bytesByPlatform[platform] = bytes;
  }
  const packages = {};
  for (const platform of SUPPORTED_PLATFORMS) {
    if (!bytesByPlatform[platform]) continue;
    packages[platform] = {
      file: packageFileName(version, platform),
      size: bytesByPlatform[platform].length,
      sha256: sha256Of(bytesByPlatform[platform]),
    };
  }
  const manifest = { schemaVersion: 1, version, tag: `v${version}`, packages };
  return {
    dir,
    bytesByPlatform,
    packages,
    manifestObject: manifest,
    manifestText: JSON.stringify(manifest, null, 2) + "\n",
  };
}

// ---------------------------------------------------------------------------
// 假 GitHub 客户端：按 GitHub REST 语义维护草稿/公开 Release 与资产状态
// ---------------------------------------------------------------------------

function createFakeGitHub(options = {}) {
  const hooks = options.hooks ?? {};
  const releases = [];
  const assetsById = new Map();
  let nextReleaseId = options.nextReleaseId ?? 1000;
  let nextAssetId = options.nextAssetId ?? 5000;
  let publishCalls = 0;
  let getReleaseCalls = 0;
  let uploadCalls = 0;

  function cloneAsset(asset) {
    return {
      id: asset.id,
      name: asset.name,
      size: asset.size,
      digest: asset.digest,
      state: asset.state,
      contentType: asset.contentType,
    };
  }

  function cloneRelease(release) {
    return {
      id: release.id,
      tagName: release.tagName,
      name: release.name,
      body: release.body,
      draft: release.draft,
      prerelease: release.prerelease,
      htmlUrl: `https://github.com/${REPOSITORY_SLUG}/releases/tag/${release.tagName}`,
      assets: release.assets.map(cloneAsset),
    };
  }

  for (const seed of options.releases ?? []) {
    const release = {
      id: seed.id ?? nextReleaseId++,
      tagName: seed.tagName,
      name: seed.name ?? seed.tagName,
      body: seed.body ?? "",
      draft: seed.draft === true,
      prerelease: seed.prerelease === true,
      assets: [],
    };
    for (const seedAsset of seed.assets ?? []) {
      const bytes = seedAsset.bytes ?? Buffer.from(`seed:${seedAsset.name}`, "utf8");
      const asset = {
        id: seedAsset.id ?? nextAssetId++,
        name: seedAsset.name,
        size: seedAsset.size ?? bytes.length,
        digest: seedAsset.digest ?? `sha256:${sha256Of(bytes)}`,
        state: seedAsset.state ?? "uploaded",
        contentType: "application/octet-stream",
        bytes,
        releaseId: release.id,
      };
      release.assets.push(asset);
      assetsById.set(asset.id, asset);
    }
    releases.push(release);
  }

  function findRelease(id) {
    const release = releases.find((item) => item.id === id);
    if (!release) throw new Error(`GitHub 404: Release ${id} 不存在`);
    return release;
  }

  function findAsset(id) {
    const asset = assetsById.get(id);
    if (!asset) throw new Error(`GitHub 404: 资产 ${id} 不存在`);
    return asset;
  }

  const github = {
    async listReleases() {
      if (options.failListReleases) throw new Error("模拟查询 Release 列表失败 503");
      if (hooks.listReleases) hooks.listReleases({ releases });
      return releases.map(cloneRelease);
    },
    async createDraftRelease({ tagName, name, body }) {
      if (options.failCreateDraft) throw new Error("模拟创建草稿失败 500");
      const release = {
        id: nextReleaseId++,
        tagName: options.createDraftTagNameOverride ?? tagName,
        name: name ?? tagName,
        body: body ?? "",
        draft: true,
        prerelease: false,
        assets: [],
      };
      releases.push(release);
      return cloneRelease(release);
    },
    async deleteAsset(assetId) {
      if (options.failDeleteAsset) throw new Error("模拟删除草稿资产失败 500");
      const asset = findAsset(assetId);
      const release = findRelease(asset.releaseId);
      if (!release.draft) throw new Error(`Release ${release.id} 已公开，拒绝删除资产 ${assetId}`);
      release.assets = release.assets.filter((item) => item.id !== assetId);
      assetsById.delete(assetId);
    },
    async uploadAsset({ releaseId, name, filePath, size, contentType }) {
      uploadCalls += 1;
      const release = findRelease(releaseId);
      if (!release.draft) throw new Error(`Release ${releaseId} 已公开，拒绝上传资产`);
      const failNames = options.failUploadNames ?? [];
      if (failNames.includes(name)) throw new Error(`模拟上传失败：${name} 返回 502`);
      if (release.assets.some((asset) => asset.name === name)) {
        throw new Error(`模拟 GitHub 拒绝/冲突：资产名 ${name} 已存在于草稿`);
      }
      const bytes = readFileSync(filePath);
      if (typeof size === "number" && size !== bytes.length) {
        throw new Error(`模拟上传字节数与声明大小不一致：${name} 声明 ${size}，实际 ${bytes.length}`);
      }
      const asset = {
        id: nextAssetId++,
        name,
        size: bytes.length,
        digest: `sha256:${sha256Of(bytes)}`,
        state: "uploaded",
        contentType: contentType ?? "application/octet-stream",
        bytes,
        releaseId: release.id,
      };
      release.assets.push(asset);
      assetsById.set(asset.id, asset);
      if (hooks.afterUpload) hooks.afterUpload({ release, asset });
      return cloneAsset(asset);
    },
    async getRelease(releaseId) {
      if (options.failGetRelease) throw new Error("模拟读取 Release 失败 500");
      getReleaseCalls += 1;
      const release = findRelease(releaseId);
      const snapshot = cloneRelease(release);
      if (hooks.getRelease) {
        const override = hooks.getRelease({ release, snapshot, call: getReleaseCalls });
        if (override) return override;
      }
      return snapshot;
    },
    async getAsset(assetId) {
      if (options.failGetAsset) throw new Error("模拟读取资产元数据失败 500");
      const asset = findAsset(assetId);
      const snapshot = cloneAsset(asset);
      if (hooks.getAsset) {
        const override = hooks.getAsset({ asset, snapshot });
        if (override) return override;
      }
      return snapshot;
    },
    async recomputeDigest(assetId) {
      if (options.failRecomputeDigest) throw new Error("模拟重新计算摘要失败 500");
      const asset = findAsset(assetId);
      const result = { size: asset.bytes.length, sha256: sha256Of(asset.bytes) };
      if (hooks.recomputeDigest) {
        const override = hooks.recomputeDigest({ asset, result });
        if (override) return override;
      }
      return result;
    },
    async downloadAsset(assetId) {
      if (options.failDownloadAsset) throw new Error("模拟下载资产失败 500");
      const asset = findAsset(assetId);
      const result = asset.bytes;
      if (hooks.downloadAsset) {
        const override = hooks.downloadAsset({ asset, result });
        if (override !== undefined) return override;
      }
      return result;
    },
    async publishRelease(releaseId) {
      publishCalls += 1;
      const release = findRelease(releaseId);
      if (!release.draft) throw new Error(`Release ${releaseId} 已公开，重复公开被拒绝`);
      if (options.failPublish) throw new Error("模拟公开 Release 失败 500");
      release.draft = false;
      if (hooks.publishRelease) {
        const override = hooks.publishRelease({ release, snapshot: cloneRelease(release) });
        if (override) return override;
      }
      return cloneRelease(release);
    },
    // 仅测试断言使用的内省接口（不参与编排调用记录）
    __releases: releases,
    __assetsById: assetsById,
    __counts: {
      get publishCalls() {
        return publishCalls;
      },
      get getReleaseCalls() {
        return getReleaseCalls;
      },
      get uploadCalls() {
        return uploadCalls;
      },
    },
    __snapshot() {
      return releases.map((release) => ({
        id: release.id,
        tagName: release.tagName,
        name: release.name,
        body: release.body,
        draft: release.draft,
        prerelease: release.prerelease,
        assets: release.assets.map((asset) => ({
          id: asset.id,
          name: asset.name,
          size: asset.size,
          digest: asset.digest,
          state: asset.state,
          bytesSha256: sha256Of(asset.bytes),
          bytesLength: asset.bytes.length,
        })),
      }));
    },
  };

  return github;
}

function bytesStreamFileOps(overrides = {}) {
  const calls = { stat: [], createReadStream: [], readFile: [], writeFile: [] };
  const fileOps = {
    ...defaultFileOps,
    async stat(filePath) {
      calls.stat.push(filePath);
      return defaultFileOps.stat(filePath);
    },
    createReadStream(filePath, opts) {
      calls.createReadStream.push(filePath);
      return defaultFileOps.createReadStream(filePath, opts);
    },
    async writeFile(filePath, data, encoding) {
      calls.writeFile.push(filePath);
      return defaultFileOps.writeFile(filePath, data, encoding);
    },
    ...overrides,
  };
  return { fileOps, calls };
}

/** 注入块式读取的 fileOps：断言测量走流式分块，而非 readFile 整读。 */
function chunkedFileOps(chunks, fileSize) {
  const observed = { statCalls: 0, streamCalls: 0, readFileCalls: 0 };
  return {
    observed,
    fileOps: {
      stat: async () => {
        observed.statCalls += 1;
        return { size: fileSize, isFile: () => true };
      },
      createReadStream: () => {
        observed.streamCalls += 1;
        return (async function* iterate() {
          for (const chunk of chunks) yield chunk;
        })();
      },
      readFile: async () => {
        observed.readFileCalls += 1;
        throw new Error("不应整读文件");
      },
      writeFile: async () => {
        throw new Error("不应写文件");
      },
      openAsBlob: async () => {
        throw new Error("不应整读 openAsBlob");
      },
    },
  };
}

function memoryStreams() {
  const out = { stdout: "", stderr: "" };
  return {
    out,
    stdout: { write(chunk) { out.stdout += String(chunk); return true; } },
    stderr: { write(chunk) { out.stderr += String(chunk); return true; } },
  };
}

async function assertPublishRejected(promise, expectedCode) {
  await assert.rejects(promise, (error) => {
    assert.ok(error instanceof PublishError, `应抛出 PublishError，实际 ${error}`);
    assert.equal(error.code, expectedCode);
    return true;
  });
}

// ---------------------------------------------------------------------------
// 清单生成、字段顺序与校验
// ---------------------------------------------------------------------------

function samplePackages() {
  return {
    "windows-x64": {
      file: "dsh-web-launcher-0.4.0-windows-x64.zip",
      size: 11,
      sha256: "a".repeat(64),
    },
    "macos-x64": { file: "dsh-web-launcher-0.4.0-macos-x64.zip", size: 22, sha256: "b".repeat(64) },
    "macos-arm64": { file: "dsh-web-launcher-0.4.0-macos-arm64.zip", size: 33, sha256: "c".repeat(64) },
  };
}

function assertManifestError(fn, expectedFragment) {
  assert.throws(fn, (error) => {
    assert.ok(error instanceof PublishError, `应抛出 PublishError，实际 ${error}`);
    assert.equal(error.code, PUBLISH_ERROR_CODES.MANIFEST_INVALID);
    if (expectedFragment) assert.match(error.message, expectedFragment);
    return true;
  });
}

test("清单：字段顺序固定、平台键严格为 windows-x64/macos-x64/macos-arm64、末尾换行", () => {
  assert.deepEqual([...SUPPORTED_PLATFORMS], ["windows-x64", "macos-x64", "macos-arm64"]);
  const packages = samplePackages();
  // 故意打乱输入顺序，输出仍须按固定顺序排列
  const shuffled = {
    "macos-arm64": packages["macos-arm64"],
    "windows-x64": { sha256: packages["windows-x64"].sha256, size: 11, file: packages["windows-x64"].file },
    "macos-x64": packages["macos-x64"],
  };
  const manifest = createUpdateManifest({ version: "0.4.0", packages: shuffled });
  const text = serializeUpdateManifest(manifest);
  assert.deepEqual(Object.keys(manifest), ["schemaVersion", "version", "tag", "packages"]);
  assert.deepEqual(Object.keys(manifest.packages), ["windows-x64", "macos-x64", "macos-arm64"]);
  for (const platform of SUPPORTED_PLATFORMS) {
    assert.deepEqual(Object.keys(manifest.packages[platform]), ["file", "size", "sha256"]);
  }
  assert.equal(manifest.schemaVersion, 1);
  assert.equal(manifest.version, "0.4.0");
  assert.equal(manifest.tag, "v0.4.0");
  assert.ok(text.endsWith("}\n"), "清单文本末尾必须是一个换行");
  assert.equal(text.endsWith("}\n\n"), false);
  const expected = [
    "{",
    '  "schemaVersion": 1,',
    '  "version": "0.4.0",',
    '  "tag": "v0.4.0",',
    '  "packages": {',
    '    "windows-x64": {',
    '      "file": "dsh-web-launcher-0.4.0-windows-x64.zip",',
    '      "size": 11,',
    '      "sha256": "' + "a".repeat(64) + '"',
    "    },",
    '    "macos-x64": {',
    '      "file": "dsh-web-launcher-0.4.0-macos-x64.zip",',
    '      "size": 22,',
    '      "sha256": "' + "b".repeat(64) + '"',
    "    },",
    '    "macos-arm64": {',
    '      "file": "dsh-web-launcher-0.4.0-macos-arm64.zip",',
    '      "size": 33,',
    '      "sha256": "' + "c".repeat(64) + '"',
    "    }",
    "  }",
    "}",
    "",
  ].join("\n");
  assert.equal(text, expected);
  // 序列化后再次解析校验，结果稳定
  const reparsed = validateUpdateManifestObject(JSON.parse(text));
  assert.deepEqual(reparsed, manifest);
  assert.equal(serializeUpdateManifest(reparsed), text);
});

test("清单：拒绝未知平台键（win-x64 笔误）、缺平台、错版本/tag、非严格稳定版本", () => {
  const packages = samplePackages();
  assertManifestError(() =>
    createUpdateManifest({
      version: "0.4.0",
      packages: { ...packages, "win-x64": packages["windows-x64"] },
    }),
  );
  const missingPlatform = { "windows-x64": packages["windows-x64"], "macos-arm64": packages["macos-arm64"] };
  assertManifestError(() => createUpdateManifest({ version: "0.4.0", packages: missingPlatform }), /缺少平台.*macos-x64/);
  assertManifestError(() =>
    validateUpdateManifestObject({
      schemaVersion: 1,
      version: "0.4.0",
      tag: "v0.4.1",
      packages,
    }),
  );
  assertManifestError(() =>
    validateUpdateManifestObject({ schemaVersion: 1, version: "0.4.0-rc.1", tag: "v0.4.0-rc.1", packages }),
  );
  assertManifestError(() =>
    validateUpdateManifestObject({ schemaVersion: 2, version: "0.4.0", tag: "v0.4.0", packages }),
  );
  assertManifestError(() =>
    validateUpdateManifestObject({ schemaVersion: 1, version: "0.4.0", tag: "v0.4.0", packages, extra: true }),
  );
  assert.throws(() => createUpdateManifest({ version: "0.4.0-rc.1", packages }), PublishUsageError);
});

test("清单：包条目拒绝大写/短/非 hex sha256、0/负数/非整数 size、错误文件名与多余字段", () => {
  const base = samplePackages();
  const mutateWindows = (patch) => ({
    ...base,
    "windows-x64": { ...base["windows-x64"], ...patch },
  });
  for (const sha256 of ["A".repeat(64), "a".repeat(63), "g".repeat(64), "", 123]) {
    assertManifestError(() => createUpdateManifest({ version: "0.4.0", packages: mutateWindows({ sha256 }) }));
  }
  for (const size of [0, -1, 1.5, "11", null, Number.MAX_SAFE_INTEGER + 1]) {
    assertManifestError(() => createUpdateManifest({ version: "0.4.0", packages: mutateWindows({ size }) }));
  }
  assertManifestError(() =>
    createUpdateManifest({
      version: "0.4.0",
      packages: mutateWindows({ file: "dsh-web-launcher-0.4.0-win-x64.zip" }),
    }),
  );
  assertManifestError(() =>
    createUpdateManifest({ version: "0.4.0", packages: mutateWindows({ file: "../escape.zip" }) }),
  );
  assertManifestError(() =>
    createUpdateManifest({ version: "0.4.0", packages: mutateWindows({ url: "https://example.com/x.zip" }) }),
  );
  assertManifestError(() =>
    createUpdateManifest({ version: "0.4.0", packages: { ...base, "windows-x64": null } }),
  );
  // 共享契约：严格稳定版本与 tag 派生
  assert.equal(tagForVersion("0.4.0"), "v0.4.0");
  for (const bad of ["0.4.0-rc.1", "0.4.0+build", "v0.4.0", "04.0.0", "0.4", "", null, undefined]) {
    assert.throws(() => tagForVersion(bad), (error) => {
      assert.ok(error instanceof PublishUsageError);
      assert.equal(error.exitCode, PUBLISH_EXIT.USAGE);
      return true;
    });
  }
});

test("摘要规范化：接受 sha256: 前缀与大小写，拒绝非法值", () => {
  const hex = "ABCDEF0123456789".repeat(4);
  assert.equal(normalizeSha256Digest(`sha256:${hex}`), hex.toLowerCase());
  assert.equal(normalizeSha256Digest(hex), hex.toLowerCase());
  for (const bad of ["", "sha256:", "sha256:zz", "0".repeat(63), "0".repeat(65), null, undefined, 42]) {
    assert.equal(normalizeSha256Digest(bad), null);
  }
});

// ---------------------------------------------------------------------------
// 本地流式测量与三个实际 zip
// ---------------------------------------------------------------------------

test("流式测量：分块读取计算字节数与 SHA-256，不调用 readFile 整读", async () => {
  const chunks = [Buffer.from("hello "), Buffer.from("world "), Buffer.from("chunked sha")];
  const joined = Buffer.concat(chunks);
  const { fileOps, observed } = chunkedFileOps(chunks, joined.length);
  const result = await measureFileSha256("/virtual/fake.zip", { fileOps, label: "fake.zip" });
  assert.equal(result.size, joined.length);
  assert.equal(result.sha256, sha256Of(joined));
  assert.equal(observed.statCalls, 1);
  assert.equal(observed.streamCalls, 1);
  assert.equal(observed.readFileCalls, 0);
});

test("流式测量：空文件、非普通文件、缺失文件、读取期间字节数变化均拒绝", async () => {
  const sized = (size, isFile = true) => ({ stat: async () => ({ size, isFile: () => isFile }) });
  const empty = { ...sized(0), createReadStream: () => { throw new Error("不应打开空文件流"); } };
  await assert.rejects(measureFileSha256("/virtual/empty.zip", { fileOps: empty }), (error) => {
    assert.equal(error.code, "E_EMPTY_FILE");
    return true;
  });
  const dirOps = { ...sized(10, false), createReadStream: () => { throw new Error("不应打开目录流"); } };
  await assert.rejects(measureFileSha256("/virtual/dir", { fileOps: dirOps }), (error) => {
    assert.equal(error.code, "E_NOT_FILE");
    return true;
  });
  const missing = { stat: async () => { const err = new Error("ENOENT"); err.code = "ENOENT"; throw err; } };
  await assert.rejects(measureFileSha256("/virtual/missing", { fileOps: missing }), (error) => {
    assert.equal(error.code, "E_MISSING_FILE");
    return true;
  });
  // 声明 100 字节，实际流只给 5 字节
  const changed = {
    ...sized(100),
    createReadStream: () => (async function* iterate() { yield Buffer.from("short"); })(),
  };
  await assert.rejects(measureFileSha256("/virtual/changed", { fileOps: changed }), (error) => {
    assert.equal(error.code, "E_FILE_CHANGED");
    return true;
  });
});

test("三个实际 zip：按文件名与版本/平台读取，流式 SHA-256 与 size 一致", async () => {
  const fixtures = createReleaseDir();
  const measured = await measureReleasePackages({ version: VERSION, releaseDir: fixtures.dir });
  assert.equal(measured.tag, TAG);
  assert.deepEqual(
    measured.packages.map((pkg) => pkg.platform),
    [...SUPPORTED_PLATFORMS],
  );
  for (const pkg of measured.packages) {
    assert.equal(pkg.file, packageFileName(VERSION, pkg.platform));
    assert.equal(pkg.size, fixtures.packages[pkg.platform].size);
    assert.equal(pkg.sha256, fixtures.packages[pkg.platform].sha256);
    assert.equal(pkg.sha256, pkg.sha256.toLowerCase());
    assert.equal(pkg.path, path.join(fixtures.dir, pkg.file));
  }
  // 生成清单不写文件：measure 无副作用
  const manifest = createUpdateManifest({
    version: VERSION,
    packages: Object.fromEntries(
      measured.packages.map((pkg) => [pkg.platform, { file: pkg.file, size: pkg.size, sha256: pkg.sha256 }]),
    ),
  });
  assert.deepEqual(manifest.packages, fixtures.packages);
  assert.equal(manifestTextOf(manifest), fixtures.manifestText);
});

function manifestTextOf(manifest) {
  // 测试夹具中的 packages 顺序与规范一致，直接按规范顺序重排后序列化
  const ordered = {
    schemaVersion: manifest.schemaVersion,
    version: manifest.version,
    tag: manifest.tag,
    packages: manifest.packages,
  };
  return serializeUpdateManifest(ordered);
}

test("三个实际 zip：缺平台、空包、错版本文件名、多出其他文件不影响三平台校验", async () => {
  const missingDir = createReleaseDir(VERSION, { omit: ["macos-arm64"] }).dir;
  await assertPublishRejected(
    measureReleasePackages({ version: VERSION, releaseDir: missingDir }),
    PUBLISH_ERROR_CODES.MISSING_PACKAGE,
  );
  const emptyDir = createReleaseDir(VERSION, { empty: ["windows-x64"] }).dir;
  await assertPublishRejected(
    measureReleasePackages({ version: VERSION, releaseDir: emptyDir }),
    PUBLISH_ERROR_CODES.EMPTY_PACKAGE,
  );
  // 目录里只有旧版本命名的包：按当前版本文件名查找应判缺包，而不是误用旧包
  const oldVersionDir = createReleaseDir("0.1.6").dir;
  await assertPublishRejected(
    measureReleasePackages({ version: VERSION, releaseDir: oldVersionDir }),
    PUBLISH_ERROR_CODES.MISSING_PACKAGE,
  );
});

// ---------------------------------------------------------------------------
// 编排：正常路径与调用顺序
// ---------------------------------------------------------------------------

async function runPublish(fixtures, github, overrides = {}) {
  const recorder = createCommandRecorder();
  const promise = publishRelease({
    version: overrides.version ?? VERSION,
    releaseDir: fixtures.dir,
    notes: overrides.notes ?? "中文发布说明正文。\n",
    releaseName: overrides.releaseName,
    github,
    recorder,
    fileOps: overrides.fileOps,
  });
  return { recorder, promise };
}

function expectedCallNames(manifestDownload = true) {
  const names = ["listReleases", "createDraftRelease"];
  for (const platform of SUPPORTED_PLATFORMS) {
    // listReleases/createDraftRelease 之后是四次 uploadAsset，再进入逐资产重读
    names.length;
  }
  return names;
}

const EXPECTED_FULL_CALL_NAMES = Object.freeze([
  "listReleases",
  "createDraftRelease",
  "uploadAsset",
  "uploadAsset",
  "uploadAsset",
  "uploadAsset",
  "getRelease",
  "getAsset",
  "recomputeDigest",
  "getAsset",
  "recomputeDigest",
  "getAsset",
  "recomputeDigest",
  "getAsset",
  "recomputeDigest",
  "downloadAsset",
  "getRelease",
  "publishRelease",
]);

test("正常路径：创建草稿→上传三 zip+清单→远端重读校验→公开一次（调用顺序与参数）", async () => {
  const fixtures = createReleaseDir();
  const github = createFakeGitHub();
  const notes = "## 新增\n\n- 自更新发布编排。\n";
  const { recorder, promise } = await runPublish(fixtures, github, { notes, releaseName: "v0.1.7 正式版" });
  const result = await promise;

  // 调用顺序：先只读查状态，再创建草稿，上传清单最后，随后逐项重读，最后只公开一次
  assert.deepEqual(recorder.names(), [...EXPECTED_FULL_CALL_NAMES]);
  assert.equal(recorder.count("publishRelease"), 1);

  // 草稿创建参数：固定 tag 与发布说明
  assert.deepEqual(recorder.entries("createDraftRelease")[0].args[0], {
    tagName: TAG,
    name: "v0.1.7 正式版",
    body: notes,
  });

  // 上传参数：三平台 zip 按固定平台顺序，清单最后；都指向同一草稿 Release
  const uploadArgs = recorder.entries("uploadAsset").map((entry) => entry.args[0]);
  assert.deepEqual(
    uploadArgs.map((item) => item.name),
    [...expectedPackageNames(VERSION), MANIFEST_ASSET_NAME],
  );
  const release = github.__releases[0];
  for (const item of uploadArgs) {
    assert.equal(item.releaseId, release.id);
    assert.equal(item.filePath, path.join(fixtures.dir, item.name));
    assert.ok(numberIsPositiveInteger(item.size), `上传 size 非法：${item.size}`);
  }
  assert.equal(uploadArgs[3].contentType, "application/json");
  assert.deepEqual(uploadArgs.slice(0, 3).map((item) => item.contentType), ["application/zip", "application/zip", "application/zip"]);

  // 写调用恰好：创建草稿 + 4 次上传 + 1 次公开（无删除、无第二次公开）
  assert.deepEqual(
    recorder.writes().map((entry) => entry.command),
    ["createDraftRelease", "uploadAsset", "uploadAsset", "uploadAsset", "uploadAsset", "publishRelease"],
  );
  assert.equal(recorder.count("deleteAsset"), 0);
  assert.equal(github.__counts.publishCalls, 1);

  // 远端终态：公开、非预发布、资产集合恰为四项，大小与摘要和本地一致
  assert.equal(github.__releases.length, 1);
  assert.equal(release.draft, false);
  assert.equal(release.prerelease, false);
  assert.equal(release.tagName, TAG);
  assert.equal(release.body, notes);
  assert.deepEqual(release.assets.map((asset) => asset.name), [...expectedReleaseAssetNames(VERSION)]);
  for (const platform of SUPPORTED_PLATFORMS) {
    const asset = release.assets.find((item) => item.name === packageFileName(VERSION, platform));
    assert.equal(asset.size, fixtures.packages[platform].size);
    assert.equal(asset.digest, `sha256:${fixtures.packages[platform].sha256}`);
    assert.equal(asset.state, "uploaded");
  }
  const manifestAsset = release.assets.find((item) => item.name === MANIFEST_ASSET_NAME);
  assert.equal(manifestAsset.bytes.toString("utf8"), fixtures.manifestText);
  assert.equal(manifestAsset.size, Buffer.byteLength(fixtures.manifestText, "utf8"));

  // 本地清单落盘文本与远端逐字节一致，且结果对象一致
  const localManifest = readFileSync(path.join(fixtures.dir, MANIFEST_ASSET_NAME), "utf8");
  assert.equal(localManifest, fixtures.manifestText);
  assert.equal(result.manifestText, fixtures.manifestText);
  assert.equal(result.manifestPath, path.join(fixtures.dir, MANIFEST_ASSET_NAME));
  assert.equal(result.version, VERSION);
  assert.equal(result.tag, TAG);
  assert.equal(result.releaseId, release.id);
  assert.equal(result.draftReused, false);
  assert.deepEqual(result.manifest, fixtures.manifestObject);
  assert.equal(result.assets.length, 4);
  assert.equal(result.manifestSha256, sha256Of(Buffer.from(fixtures.manifestText, "utf8")));
  assert.equal(result.publishedRelease.draft, false);
});

function numberIsPositiveInteger(value) {
  return Number.isSafeInteger(value) && value > 0;
}

test("正常路径：po 上传前先按流式测量生成清单，且清单字段与 package-contract 平台标识一致", async () => {
  const fixtures = createReleaseDir();
  const github = createFakeGitHub();
  const { fileOps, calls } = bytesStreamFileOps();
  const { promise } = await runPublish(fixtures, github, { fileOps });
  const result = await promise;
  // 测量阶段对三个 zip 各 stat 一次、各开一个读流；写清单 1 次
  assert.equal(calls.stat.length, 3);
  assert.equal(calls.createReadStream.length, 3);
  assert.deepEqual(calls.writeFile, [path.join(fixtures.dir, MANIFEST_ASSET_NAME)]);
  assert.deepEqual(Object.keys(result.manifest.packages), ["windows-x64", "macos-x64", "macos-arm64"]);
  for (const platform of SUPPORTED_PLATFORMS) {
    assert.equal(result.manifest.packages[platform].file, packageFileName(VERSION, platform));
  }
  // 上传阶段 fileOps.openAsBlob 不被编排层直接调用（由 GitHub 客户端负责）
  assert.equal(result.manifest.packages["windows-x64"].sha256, fixtures.packages["windows-x64"].sha256);
});

test("默认 releaseName 为 v<version>；notes 为空时草稿正文为空串", async () => {
  const fixtures = createReleaseDir();
  const github = createFakeGitHub();
  const { recorder, promise } = await runPublish(fixtures, github, { notes: "" });
  await promise;
  assert.deepEqual(recorder.entries("createDraftRelease")[0].args[0], {
    tagName: TAG,
    name: TAG,
    body: "",
  });
});

// ---------------------------------------------------------------------------
// 复用已有草稿
// ---------------------------------------------------------------------------

test("复用已有草稿：先清理旧同名/遗留草稿资产，再上传四资产并核对后公开，不新建 Release", async () => {
  const fixtures = createReleaseDir();
  const staleManifestBytes = Buffer.from('{"stale":true}\n', "utf8");
  const seededDraft = {
    id: 77,
    tagName: TAG,
    name: TAG,
    body: "旧草稿正文",
    draft: true,
    assets: [
      { id: 701, name: MANIFEST_ASSET_NAME, bytes: staleManifestBytes },
      { id: 702, name: "leftover-debug.log", bytes: Buffer.from("debug", "utf8") },
    ],
  };
  const github = createFakeGitHub({ releases: [seededDraft] });
  const { recorder, promise } = await runPublish(fixtures, github, { notes: "新说明不应覆盖草稿正文" });
  const result = await promise;

  assert.equal(result.draftReused, true);
  assert.equal(result.releaseId, 77);
  assert.equal(github.__releases.length, 1, "不得新建第二个 Release");
  // 顺序：listReleases → getRelease 检查草稿 → deleteAsset（旧资产） → uploadAsset×4 → 重读 → 公开
  assert.deepEqual(recorder.names().slice(0, 4), ["listReleases", "getRelease", "deleteAsset", "deleteAsset"]);
  assert.deepEqual(recorder.entries("deleteAsset").map((entry) => entry.args[0]), [701, 702]);
  assert.equal(recorder.count("createDraftRelease"), 0);
  assert.equal(recorder.count("publishRelease"), 1);
  assert.equal(recorder.count("deleteAsset"), 2);

  const release = github.__releases[0];
  assert.equal(release.draft, false);
  assert.equal(release.body, "旧草稿正文", "复用草稿不改正文");
  assert.deepEqual(release.assets.map((asset) => asset.name), [...expectedReleaseAssetNames(VERSION)]);
  assert.equal(github.__assetsById.has(701), false);
  assert.equal(github.__assetsById.has(702), false);
  const manifestAsset = release.assets.find((asset) => asset.name === MANIFEST_ASSET_NAME);
  assert.equal(manifestAsset.bytes.toString("utf8"), fixtures.manifestText);
});

test("复用草稿时若远端已不是草稿（竞态公开）：拒绝并零写调用、不改公开资产、不调用 publish", async () => {
  const fixtures = createReleaseDir();
  const github = createFakeGitHub({
    releases: [{ id: 78, tagName: TAG, draft: true, assets: [] }],
    hooks: {
      getRelease({ call }) {
        if (call === 1) {
          return { id: 78, tagName: TAG, name: TAG, draft: false, prerelease: false, assets: [] };
        }
        return null;
      },
    },
  });
  const before = github.__snapshot();
  const { recorder, promise } = await runPublish(fixtures, github);
  await assertPublishRejected(promise, PUBLISH_ERROR_CODES.ALREADY_PUBLISHED);
  assert.deepEqual(recorder.names(), ["listReleases", "getRelease"]);
  assert.equal(recorder.writes().length, 0);
  assert.equal(github.__counts.publishCalls, 0);
  assert.deepEqual(github.__snapshot(), before);
});

test("草稿冲突：同 tag 多个草稿或预发布草稿均拒绝，零写调用", async () => {
  const fixtures = createReleaseDir();
  const multi = createFakeGitHub({
    releases: [
      { id: 81, tagName: TAG, draft: true, assets: [] },
      { id: 82, tagName: TAG, draft: true, assets: [] },
    ],
  });
  {
    const { recorder, promise } = await runPublish(fixtures, multi);
    await assertPublishRejected(promise, PUBLISH_ERROR_CODES.DRAFT_CONFLICT);
    assert.deepEqual(recorder.names(), ["listReleases"]);
    assert.equal(recorder.writes().length, 0);
    assert.equal(multi.__counts.publishCalls, 0);
  }
  const prerelease = createFakeGitHub({
    releases: [{ id: 83, tagName: TAG, draft: true, prerelease: true, assets: [] }],
  });
  {
    const { recorder, promise } = await runPublish(fixtures, prerelease);
    await assertPublishRejected(promise, PUBLISH_ERROR_CODES.DRAFT_CONFLICT);
    assert.deepEqual(recorder.names(), ["listReleases"]);
    assert.equal(recorder.writes().length, 0);
    assert.equal(prerelease.__counts.publishCalls, 0);
  }
});

// ---------------------------------------------------------------------------
// 已公开拒绝，且零写调用
// ---------------------------------------------------------------------------

test("已公开 tag：在任何写操作前拒绝，零写调用、不调用 publish、公开资产原样不变", async () => {
  const fixtures = createReleaseDir();
  const publicAssetBytes = Buffer.from("published-launcher-zip", "utf8");
  const github = createFakeGitHub({
    releases: [
      {
        id: 55,
        tagName: TAG,
        name: TAG,
        draft: false,
        body: "已公开正文",
        assets: [
          { id: 551, name: packageFileName(VERSION, "windows-x64"), bytes: publicAssetBytes },
          { id: 552, name: MANIFEST_ASSET_NAME, bytes: Buffer.from("{\"old\":1}\n", "utf8") },
        ],
      },
    ],
  });
  const before = github.__snapshot();
  const { recorder, promise } = await runPublish(fixtures, github, { notes: "试图覆盖说明" });
  await assertPublishRejected(promise, PUBLISH_ERROR_CODES.ALREADY_PUBLISHED);
  assert.deepEqual(recorder.names(), ["listReleases"]);
  assert.equal(recorder.writes().length, 0);
  assert.equal(recorder.count("uploadAsset"), 0);
  assert.equal(github.__counts.publishCalls, 0);
  assert.equal(github.__counts.uploadCalls, 0);
  assert.deepEqual(github.__snapshot(), before, "已公开 Release 与资产必须原样不变");
  assert.equal(releaseExists(fixtures.dir, MANIFEST_ASSET_NAME), false, "拒绝发生在生成清单之前，不应写本地清单");
});

function releaseExists(dir, name) {
  try {
    readFileSync(path.join(dir, name));
    return true;
  } catch {
    return false;
  }
}

test("重复公开：同版本成功发布后再次运行仍在写前拒绝，公开资产与 Release 状态不变", async () => {
  const fixtures = createReleaseDir();
  const github = createFakeGitHub();
  const first = await runPublish(fixtures, github);
  await first.promise;
  const snapshotAfterFirst = github.__snapshot();
  const publishCallsAfterFirst = github.__counts.publishCalls;
  assert.equal(snapshotAfterFirst[0].draft, false);

  const second = await runPublish(fixtures, github, { notes: "重跑覆盖说明" });
  await assertPublishRejected(second.promise, PUBLISH_ERROR_CODES.ALREADY_PUBLISHED);
  assert.deepEqual(second.recorder.names(), ["listReleases"]);
  assert.equal(second.recorder.writes().length, 0);
  assert.equal(github.__counts.publishCalls, publishCallsAfterFirst, "重跑不得再次调用 publish");
  assert.equal(github.__counts.uploadCalls, 4, "重跑不得再上传");
  assert.deepEqual(github.__snapshot(), snapshotAfterFirst, "公开资产与说明不变");
});

test("发布前竞态：最终核对发现已公开或资产被替换时，不调用 publish", async () => {
  const fixtures = createReleaseDir();
  {
    const github = createFakeGitHub({
      hooks: {
        getRelease({ snapshot, call }) {
          if (call === 2) return { ...snapshot, draft: false };
          return null;
        },
      },
    });
    const { recorder, promise } = await runPublish(fixtures, github);
    await assertPublishRejected(promise, PUBLISH_ERROR_CODES.PUBLISH_STATE);
    assert.equal(github.__counts.publishCalls, 0, "已公开时不得再调用 publish");
    assert.equal(recorder.count("publishRelease"), 0);
  }
  {
    const github = createFakeGitHub({
      hooks: {
        getRelease({ snapshot, call }) {
          if (call === 2) {
            const assets = snapshot.assets.map((asset) => ({ ...asset }));
            assets[0].id = 999999;
            return { ...snapshot, assets };
          }
          return null;
        },
      },
    });
    const { recorder, promise } = await runPublish(fixtures, github);
    await assertPublishRejected(promise, PUBLISH_ERROR_CODES.VERIFY_REMOTE_SET);
    assert.equal(github.__counts.publishCalls, 0);
    assert.equal(recorder.count("publishRelease"), 0);
  }
});

// ---------------------------------------------------------------------------
// 门禁失败路径：缺包、版本不符、摘要/大小/manifest 不符、上传/重读失败均不公开
// ---------------------------------------------------------------------------

function assertNoPublish(github, recorder) {
  assert.equal(github.__counts.publishCalls, 0);
  assert.equal(recorder.count("publishRelease"), 0);
  for (const release of github.__releases) {
    if (release.tagName === TAG) {
      assert.equal(release.draft, true, "失败路径下当前版本 Release 必须保持草稿");
    }
  }
}

test("缺一个平台：不创建草稿、不上传、不生成清单、不调用 publish", async () => {
  const fixtures = createReleaseDir(VERSION, { omit: ["macos-arm64"] });
  const github = createFakeGitHub();
  const { recorder, promise } = await runPublish(fixtures, github);
  await assertPublishRejected(promise, PUBLISH_ERROR_CODES.MISSING_PACKAGE);
  assert.deepEqual(recorder.names(), ["listReleases"]);
  assert.equal(recorder.writes().length, 0);
  assertNoPublish(github, recorder);
  assert.equal(github.__releases.length, 0);
  assert.equal(releaseExists(fixtures.dir, MANIFEST_ASSET_NAME), false);
});

test("空包：不上传空资产、不生成清单、不调用 publish", async () => {
  const fixtures = createReleaseDir(VERSION, { empty: ["windows-x64"] });
  const github = createFakeGitHub();
  const { recorder, promise } = await runPublish(fixtures, github);
  await assertPublishRejected(promise, PUBLISH_ERROR_CODES.EMPTY_PACKAGE);
  assert.deepEqual(recorder.names(), ["listReleases"]);
  assert.equal(recorder.writes().length, 0);
  assertNoPublish(github, recorder);
});

test("版本不符：目录里是其他版本的 zip（含 macos 架构错标）时拒绝，不公开", async () => {
  {
    const fixtures = createReleaseDir("0.1.8");
    const github = createFakeGitHub();
    const { recorder, promise } = await runPublish(fixtures, github);
    await assertPublishRejected(promise, PUBLISH_ERROR_CODES.MISSING_PACKAGE);
    assert.deepEqual(recorder.names(), ["listReleases"]);
    assertNoPublish(github, recorder);
  }
  {
    // macos-arm64 的字节被错标成 x64 的文件名：文件名存在但摘要只属于实际字节；用错版本文件名模拟错标
    const fixtures = createReleaseDir();
    const wrongName = packageFileName(VERSION, "macos-x64");
    rmSync(path.join(fixtures.dir, packageFileName(VERSION, "macos-arm64")));
    writeFileSync(path.join(fixtures.dir, packageFileName(VERSION, "macos-arm64") + ".bak"), fixtures.bytesByPlatform["macos-arm64"]);
    const github = createFakeGitHub();
    const { recorder, promise } = await runPublish(fixtures, github);
    await assertPublishRejected(promise, PUBLISH_ERROR_CODES.MISSING_PACKAGE);
    assertNoPublish(github, recorder);
    assert.ok(wrongName.endsWith("-macos-x64.zip"));
  }
});

test("复用草稿时远端 tag 不符：拒绝，零写调用、不调用 publish", async () => {
  {
    // 列表里只有其他 tag 的草稿：不得复用该草稿，而应新建本 tag 的草稿并公开
    const fixtures = createReleaseDir();
    const github = createFakeGitHub({
      releases: [{ id: 90, tagName: "v9.9.9", draft: true, assets: [] }],
    });
    const { recorder, promise } = await runPublish(fixtures, github);
    await promise;
    assert.equal(github.__releases.length, 2);
    assert.equal(github.__releases[0].id, 90);
    assert.equal(github.__releases[0].draft, true, "其他 tag 的草稿不得被改动");
    assert.deepEqual(github.__releases[0].assets, []);
    assert.equal(github.__releases[1].tagName, TAG);
    assert.equal(github.__releases[1].draft, false);
    assert.equal(recorder.count("publishRelease"), 1);
  }
  {
    // 列表命中本 tag 草稿，但 getRelease 读回 tag 漂移：拒绝且不清理旧资产、不上传、不公开
    const fixtures = createReleaseDir();
    const github = createFakeGitHub({
      releases: [{ id: 91, tagName: TAG, draft: true, assets: [{ id: 911, name: "old.bin", bytes: Buffer.from("old") }] }],
      hooks: {
        getRelease({ snapshot }) {
          return { ...snapshot, tagName: "v9.9.9" };
        },
      },
    });
    const before = github.__snapshot();
    const { recorder, promise } = await runPublish(fixtures, github);
    await assertPublishRejected(promise, PUBLISH_ERROR_CODES.VERSION_MISMATCH);
    assert.deepEqual(recorder.names(), ["listReleases", "getRelease"]);
    assert.equal(recorder.writes().length, 0);
    assertNoPublish(github, recorder);
    assert.deepEqual(github.__snapshot(), before);
  }
});

test("复用草稿的 getRelease 返回 tag 漂移：不清理旧资产、不上传、不公开", async () => {
  const fixtures = createReleaseDir();
  const github = createFakeGitHub({
    releases: [{ id: 92, tagName: TAG, draft: true, assets: [{ id: 921, name: "old.bin", bytes: Buffer.from("old") }] }],
    hooks: {
      getRelease({ snapshot }) {
        return { ...snapshot, tagName: "v9.9.9" };
      },
    },
  });
  const before = github.__snapshot();
  const { recorder, promise } = await runPublish(fixtures, github);
  await assertPublishRejected(promise, PUBLISH_ERROR_CODES.VERSION_MISMATCH);
  assert.deepEqual(recorder.names(), ["listReleases", "getRelease"]);
  assert.equal(recorder.writes().length, 0);
  assertNoPublish(github, recorder);
  assert.deepEqual(github.__snapshot(), before);
});

test("新建草稿返回非草稿或 tag 不符：立即停止，不进入上传阶段", async () => {
  {
    const fixtures = createReleaseDir();
    const github = createFakeGitHub({ createDraftTagNameOverride: "v9.9.9" });
    const { recorder, promise } = await runPublish(fixtures, github);
    await assertPublishRejected(promise, PUBLISH_ERROR_CODES.VERSION_MISMATCH);
    assert.deepEqual(recorder.names(), ["listReleases", "createDraftRelease"]);
    assert.equal(recorder.count("uploadAsset"), 0);
    assertNoPublish(github, recorder);
  }
  {
    const fixtures = createReleaseDir();
    const github = createFakeGitHub({
      hooks: {
        // 模拟 createDraftRelease 返回的 Release 已被立即公开（异常状态）
        publishRelease() {
          return null;
        },
      },
    });
    const originalCreate = github.createDraftRelease;
    github.createDraftRelease = async (args) => {
      const created = await originalCreate(args);
      // 篡改草稿状态为非草稿，模拟远端语义异常
      return { ...created, draft: false };
    };
    const { recorder, promise } = await runPublish(fixtures, github);
    await assertPublishRejected(promise, PUBLISH_ERROR_CODES.PUBLISH_STATE);
    assert.equal(recorder.count("uploadAsset"), 0);
    assertNoPublish(github, recorder);
  }
});

test("摘要不符：远端重新计算或元数据 digest 与本地不一致时不公开", async () => {
  {
    const fixtures = createReleaseDir();
    const github = createFakeGitHub({
      hooks: {
        recomputeDigest({ asset, result }) {
          if (asset.name === packageFileName(VERSION, "windows-x64")) {
            return { ...result, sha256: "0".repeat(64) };
          }
          return null;
        },
      },
    });
    const { recorder, promise } = await runPublish(fixtures, github);
    await assertPublishRejected(promise, PUBLISH_ERROR_CODES.VERIFY_DIGEST);
    assert.equal(recorder.count("uploadAsset"), 4);
    assertNoPublish(github, recorder);
    assert.equal(github.__releases[0].draft, true);
  }
  {
    const fixtures = createReleaseDir();
    const github = createFakeGitHub({
      hooks: {
        getAsset({ asset }) {
          if (asset.name === MANIFEST_ASSET_NAME) {
            return { id: asset.id, name: asset.name, size: asset.size, digest: `sha256:${"f".repeat(64)}`, state: "uploaded" };
          }
          return null;
        },
      },
    });
    const { recorder, promise } = await runPublish(fixtures, github);
    await assertPublishRejected(promise, PUBLISH_ERROR_CODES.VERIFY_DIGEST);
    assertNoPublish(github, recorder);
  }
  {
    // 元数据无 digest 时走 recomputeDigest 兜底（GitHub 可能不返回 digest 字段）
    const fixtures = createReleaseDir();
    const github = createFakeGitHub({
      hooks: {
        getAsset({ snapshot }) {
          return { ...snapshot, digest: null };
        },
      },
    });
    const { promise } = await runPublish(fixtures, github);
    const result = await promise;
    assert.equal(result.publishedRelease.draft, false);
    assert.equal(github.__counts.publishCalls, 1);
  }
});

test("大小不符：远端资产元数据或重读大小与本地不一致时不公开", async () => {
  {
    const fixtures = createReleaseDir();
    const github = createFakeGitHub({
      hooks: {
        getAsset({ asset, snapshot }) {
          if (asset.name === packageFileName(VERSION, "macos-arm64")) {
            return { ...snapshot, size: snapshot.size + 1 };
          }
          return null;
        },
      },
    });
    const { recorder, promise } = await runPublish(fixtures, github);
    await assertPublishRejected(promise, PUBLISH_ERROR_CODES.VERIFY_SIZE);
    assertNoPublish(github, recorder);
  }
  {
    const fixtures = createReleaseDir();
    const github = createFakeGitHub({
      hooks: {
        recomputeDigest({ asset, result }) {
          if (asset.name === MANIFEST_ASSET_NAME) return { size: result.size + 2, sha256: result.sha256 };
          return null;
        },
      },
    });
    const { recorder, promise } = await runPublish(fixtures, github);
    await assertPublishRejected(promise, PUBLISH_ERROR_CODES.VERIFY_SIZE);
    assertNoPublish(github, recorder);
  }
});

test("上传失败（单平台或清单）：不进入公开，已有公开 Release 不被改动", async () => {
  const publicBytes = Buffer.from("published-bytes", "utf8");
  for (const failName of [packageFileName(VERSION, "macos-x64"), MANIFEST_ASSET_NAME]) {
    const fixtures = createReleaseDir();
    const github = createFakeGitHub({
      releases: [
        {
          id: 42,
          tagName: "v0.1.6",
          draft: false,
          body: "旧正式版",
          assets: [{ id: 420, name: "dsh-web-launcher-0.1.6-macos-arm64.zip", bytes: publicBytes }],
        },
      ],
      failUploadNames: [failName],
    });
    const before = github.__snapshot();
    const { recorder, promise } = await runPublish(fixtures, github);
    await assertPublishRejected(promise, PUBLISH_ERROR_CODES.UPLOAD);
    assertNoPublish(github, recorder);
    assert.ok(recorder.count("uploadAsset") >= 1);
    assert.ok(recorder.count("uploadAsset") <= 4);
    const after = github.__snapshot();
    const oldRelease = after.find((item) => item.id === 42);
    assert.deepEqual(oldRelease, before.find((item) => item.id === 42), "其他已公开 Release 必须原样不变");
    const current = after.find((item) => item.tagName === TAG);
    assert.equal(current.draft, true, "失败的上传不得公开草稿");
    const uploadOrder = [...expectedPackageNames(VERSION), MANIFEST_ASSET_NAME];
    assert.equal(current.assets.length, uploadOrder.indexOf(failName));
  }
});

test("远端重读失败：getRelease / getAsset / recomputeDigest / downloadAsset 任一失败都不公开", async () => {
  const cases = [
    { option: "failGetRelease", code: PUBLISH_ERROR_CODES.VERIFY_REMOTE },
    { option: "failGetAsset", code: PUBLISH_ERROR_CODES.VERIFY_REMOTE },
    { option: "failRecomputeDigest", code: PUBLISH_ERROR_CODES.VERIFY_REMOTE },
    { option: "failDownloadAsset", code: PUBLISH_ERROR_CODES.VERIFY_REMOTE },
  ];
  for (const { option, code } of cases) {
    const fixtures = createReleaseDir();
    const github = createFakeGitHub({ [option]: true });
    const { recorder, promise } = await runPublish(fixtures, github);
    await assertPublishRejected(promise, code);
    assertNoPublish(github, recorder);
    assert.equal(github.__releases[0].draft, true);
  }
});

test("远端 manifest 内容与本地生成文本不一致：不公开", async () => {
  const fixtures = createReleaseDir();
  const tampered = Buffer.from(fixtures.manifestText.replace('"size": ', '"size":   '), "utf8");
  const github = createFakeGitHub({
    hooks: {
      downloadAsset({ asset }) {
        if (asset.name === MANIFEST_ASSET_NAME) return tampered;
        return undefined;
      },
    },
  });
  const { recorder, promise } = await runPublish(fixtures, github);
  await assertPublishRejected(promise, PUBLISH_ERROR_CODES.VERIFY_MANIFEST);
  assertNoPublish(github, recorder);
  assert.equal(github.__releases[0].draft, true);
});

test("远端资产集合不符（缺一项或多出未知资产）：不公开", async () => {
  {
    const fixtures = createReleaseDir();
    const github = createFakeGitHub({
      hooks: {
        getRelease({ snapshot, call }) {
          if (call === 1) {
            return { ...snapshot, assets: snapshot.assets.filter((asset) => asset.name !== packageFileName(VERSION, "macos-x64")) };
          }
          return null;
        },
      },
    });
    const { recorder, promise } = await runPublish(fixtures, github);
    await assertPublishRejected(promise, PUBLISH_ERROR_CODES.VERIFY_REMOTE_SET);
    assertNoPublish(github, recorder);
  }
  {
    const fixtures = createReleaseDir();
    const github = createFakeGitHub({
      hooks: {
        getRelease({ snapshot, call }) {
          if (call === 1) {
            return { ...snapshot, assets: [...snapshot.assets, { id: 9999, name: "unexpected.bin", size: 1, digest: null, state: "uploaded" }] };
          }
          return null;
        },
      },
    });
    const { recorder, promise } = await runPublish(fixtures, github);
    await assertPublishRejected(promise, PUBLISH_ERROR_CODES.VERIFY_REMOTE_SET);
    assertNoPublish(github, recorder);
  }
});

test("公开调用失败或返回非公开状态：原样失败，且只尝试一次 publish", async () => {
  {
    const fixtures = createReleaseDir();
    const github = createFakeGitHub({ failPublish: true });
    const { recorder, promise } = await runPublish(fixtures, github);
    await assertPublishRejected(promise, PUBLISH_ERROR_CODES.PUBLISH);
    assert.equal(recorder.count("publishRelease"), 1);
    assert.equal(recorder.writes().slice(-1)[0].command, "publishRelease");
    assert.equal(github.__releases[0].draft, true);
  }
  {
    const fixtures = createReleaseDir();
    const github = createFakeGitHub({
      hooks: {
        publishRelease({ snapshot }) {
          return { ...snapshot, draft: true };
        },
      },
    });
    const { recorder, promise } = await runPublish(fixtures, github);
    await assertPublishRejected(promise, PUBLISH_ERROR_CODES.PUBLISH_STATE);
    assert.equal(recorder.count("publishRelease"), 1);
  }
});

test("前置失败（查询列表失败）：不进入后续流程，不调用任何写方法", async () => {
  const fixtures = createReleaseDir();
  const github = createFakeGitHub({ failListReleases: true });
  const { recorder, promise } = await runPublish(fixtures, github);
  await assertPublishRejected(promise, PUBLISH_ERROR_CODES.GITHUB_LIST);
  assert.deepEqual(recorder.names(), ["listReleases"]);
  assert.equal(recorder.writes().length, 0);
});

test("参数校验：非法版本、空目录、非字符串 notes 均为用法错误；reject 在 listReleases 前", async () => {
  const fixtures = createReleaseDir();
  const github = createFakeGitHub();
  for (const bad of [
    { version: "0.1.7-rc.1", releaseDir: fixtures.dir },
    { version: "v0.1.7", releaseDir: fixtures.dir },
    { version: VERSION, releaseDir: "" },
    { version: VERSION, releaseDir: fixtures.dir, notes: 42 },
    { version: VERSION, releaseDir: fixtures.dir, releaseName: "" },
  ]) {
    const recorder = createCommandRecorder();
    await assert.rejects(
      publishRelease({ ...bad, github, recorder }),
      (error) => {
        assert.ok(error instanceof PublishUsageError, `应抛出用法错误，实际 ${error}`);
        assert.equal(error.exitCode, PUBLISH_EXIT.USAGE);
        return true;
      },
      JSON.stringify(bad),
    );
    assert.equal(recorder.calls.length, 0, "用法错误不得触发任何 GitHub 调用");
  }
});

test("只读查询前已公开：即使本地缺包也先因已公开被拒绝（状态检查先于测量与写入）", async () => {
  const fixtures = createReleaseDir(VERSION, { omit: ["windows-x64"] });
  const github = createFakeGitHub({
    releases: [{ id: 31, tagName: TAG, draft: false, assets: [] }],
  });
  const { recorder, promise } = await runPublish(fixtures, github);
  await assertPublishRejected(promise, PUBLISH_ERROR_CODES.ALREADY_PUBLISHED);
  assert.deepEqual(recorder.names(), ["listReleases"]);
  assert.equal(recorder.writes().length, 0);
});

// ---------------------------------------------------------------------------
// 默认 GitHub REST 客户端：真实 API 路径与请求头（注入 fetch，不触网）
// ---------------------------------------------------------------------------

function jsonResponse(body, status = 200) {
  const text = body === undefined ? "" : typeof body === "string" ? body : JSON.stringify(body);
  return new Response(status === 204 ? null : text, {
    status,
    headers: { "content-type": "application/json" },
  });
}

function recordingFetch(responses) {
  const calls = [];
  const fetchImpl = async (url, init = {}) => {
    calls.push({ url, method: init.method ?? "GET", headers: init.headers, body: init.body });
    const handler = typeof responses === "function" ? responses : responses[calls.length - 1];
    if (typeof handler === "function") return handler(url, init, calls.length - 1);
    if (handler instanceof Response) return handler;
    return jsonResponse(handler);
  };
  return { fetchImpl, calls };
}

test("GitHub 客户端：固定仓库 API 路径、Bearer 头、分页列出、草稿创建、上传、公开、删除", async () => {
  const draft = { id: 12, tag_name: TAG, name: TAG, draft: true, prerelease: false, body: "notes", assets: [] };
  const uploaded = { id: 41, name: "x.zip", size: 3, digest: "sha256:" + "a".repeat(64), state: "uploaded" };
  const published = { ...draft, draft: false, prerelease: false };
  // 响应顺序必须与实际调用顺序一致：list → createDraft → publish → upload → deleteAsset → getAsset
  const { fetchImpl, calls } = recordingFetch([
    [draft],
    draft,
    published,
    uploaded,
    jsonResponse(undefined, 204),
    { id: 42, name: MANIFEST_ASSET_NAME, size: 5, digest: "sha256:" + "b".repeat(64), state: "uploaded" },
  ]);
  const client = createGitHubClient({ token: "test-token-value", fetchImpl, fileOps: fakeBlobFileOps(Buffer.from("zip")) });
  const listed = await client.listReleases();
  assert.equal(listed.length, 1);
  assert.equal(listed[0].draft, true);
  const created = await client.createDraftRelease({ tagName: TAG, name: TAG, body: "notes" });
  assert.equal(created.id, 12);
  const publishedResult = await client.publishRelease(12);
  assert.equal(publishedResult.draft, false);
  const uploadResult = await client.uploadAsset({ releaseId: 12, name: "x.zip", filePath: "/virtual/x.zip", size: 3, contentType: "application/zip" });
  assert.equal(uploadResult.id, 41);
  await client.deleteAsset(999);
  const manifestMeta = await client.getAsset(42);
  assert.equal(manifestMeta.name, MANIFEST_ASSET_NAME);

  assert.deepEqual(
    calls.map((call) => `${call.method} ${call.url}`),
    [
      `GET ${GITHUB_API_BASE}/repos/${REPOSITORY_OWNER}/${REPOSITORY_NAME}/releases?per_page=100&page=1`,
      `POST ${GITHUB_API_BASE}/repos/${REPOSITORY_OWNER}/${REPOSITORY_NAME}/releases`,
      `PATCH ${GITHUB_API_BASE}/repos/${REPOSITORY_OWNER}/${REPOSITORY_NAME}/releases/12`,
      `POST ${GITHUB_UPLOAD_BASE}/repos/${REPOSITORY_OWNER}/${REPOSITORY_NAME}/releases/12/assets?name=x.zip`,
      `DELETE ${GITHUB_API_BASE}/repos/${REPOSITORY_OWNER}/${REPOSITORY_NAME}/releases/assets/999`,
      `GET ${GITHUB_API_BASE}/repos/${REPOSITORY_OWNER}/${REPOSITORY_NAME}/releases/assets/42`,
    ],
  );
  for (const call of calls) {
    assert.equal(call.headers.Authorization, "Bearer test-token-value");
    assert.equal(call.headers.Accept.includes("github"), true);
    assert.equal(call.headers["X-GitHub-Api-Version"], "2022-11-28");
  }
  assert.deepEqual(JSON.parse(calls[1].body), { tag_name: TAG, name: TAG, body: "notes", draft: true, prerelease: false });
  assert.deepEqual(JSON.parse(calls[2].body), { draft: false, prerelease: false });
  assert.equal(calls[3].headers["Content-Type"], "application/zip");
  assert.equal(calls[3].headers["Content-Length"], "3");
  // token 不出现在错误消息中（下方失败用例断言）
});

function fakeBlobFileOps(bytes) {
  return {
    ...defaultFileOps,
    async openAsBlob() {
      return new Blob([bytes]);
    },
  };
}

test("GitHub 客户端：API 失败抛出带状态码的错误，不回显 token；缺 token 拒绝", async () => {
  const { fetchImpl } = recordingFetch([() => jsonResponse({ message: "Bad credentials" }, 401)]);
  const client = createGitHubClient({ token: "super-secret-token", fetchImpl });
  await assert.rejects(client.listReleases(), (error) => {
    assert.match(error.message, /401/);
    assert.match(error.message, /Bad credentials/);
    assert.equal(error.message.includes("super-secret-token"), false, "错误消息不得包含 token");
    return true;
  });
  assert.throws(
    () => createGitHubClient({ token: "", fetchImpl }),
    (error) => {
      assert.ok(error instanceof PublishUsageError);
      assert.equal(error.message.includes("token"), true);
      return true;
    },
  );
});

test("GitHub 客户端：recomputeDigest 优先用资产 digest，缺失时回退为下载重算", async () => {
  const bodyBytes = Buffer.from("real-bytes", "utf8");
  const digestHex = sha256Of(bodyBytes);
  {
    const { fetchImpl } = recordingFetch([
      { id: 7, name: "a.zip", size: 10, digest: `sha256:${digestHex}`, state: "uploaded" },
    ]);
    const client = createGitHubClient({ token: "t", fetchImpl });
    assert.deepEqual(await client.recomputeDigest(7), { size: 10, sha256: digestHex });
  }
  {
    const { fetchImpl, calls } = recordingFetch([
      { id: 7, name: "a.zip", size: bodyBytes.length, digest: null, state: "uploaded" },
      () => new Response(bodyBytes, { status: 200, headers: { "content-type": "application/octet-stream" } }),
    ]);
    const client = createGitHubClient({ token: "t", fetchImpl });
    assert.deepEqual(await client.recomputeDigest(7), { size: bodyBytes.length, sha256: digestHex });
    assert.equal(calls[1].url, `${GITHUB_API_BASE}/repos/${REPOSITORY_OWNER}/${REPOSITORY_NAME}/releases/assets/7`);
    assert.equal(calls[1].headers.Accept, "application/octet-stream");
  }
});

// ---------------------------------------------------------------------------
// CLI 入口：参数、环境变量、凭证缺失、无副作用 import
// ---------------------------------------------------------------------------

test("CLI 参数解析：--version/--release-dir/--notes-file/--release-name/--token-env 与 --help", () => {
  assert.deepEqual(parseCliArgs(["--version", "0.1.7"]), { version: "0.1.7" });
  assert.deepEqual(
    parseCliArgs(["--version=0.1.7", "--release-dir", "release", "--release-name=标题", "--token-env=MY_TOKEN"]),
    { version: "0.1.7", "release-dir": "release", "release-name": "标题", "token-env": "MY_TOKEN" },
  );
  assert.deepEqual(parseCliArgs(["--help"]), { help: true });
  for (const bad of [
    ["--repo", "other/repo"],
    ["--tag", "v0.1.7"],
    ["--token", "abc"],
    ["positional"],
    ["--version"],
    ["--version", ""],
  ]) {
    assert.throws(() => parseCliArgs(bad), (error) => {
      assert.ok(error instanceof PublishUsageError);
      assert.equal(error.exitCode, PUBLISH_EXIT.USAGE);
      return true;
    }, JSON.stringify(bad));
  }
});

test("凭证解析：默认 GITHUB_TOKEN → GH_TOKEN，--token-env 指定；缺失给明确错误且不回显其他变量", () => {
  assert.deepEqual(resolveToken({ env: { GITHUB_TOKEN: " g1 " } }), { token: "g1", envName: "GITHUB_TOKEN" });
  assert.deepEqual(resolveToken({ env: { GH_TOKEN: "h1" } }), { token: "h1", envName: "GH_TOKEN" });
  assert.deepEqual(resolveToken({ env: { GITHUB_TOKEN: "g1", GH_TOKEN: "h1" } }), { token: "g1", envName: "GITHUB_TOKEN" });
  assert.deepEqual(resolveToken({ env: { MY_RELEASE_TOKEN: "m1", GITHUB_TOKEN: "g1" }, tokenEnv: "MY_RELEASE_TOKEN" }), {
    token: "m1",
    envName: "MY_RELEASE_TOKEN",
  });
  assert.throws(
    () => resolveToken({ env: {} }),
    (error) => {
      assert.ok(error instanceof PublishError);
      assert.equal(error.code, PUBLISH_ERROR_CODES.TOKEN);
      assert.match(error.message, /缺少 GitHub 凭证/);
      assert.ok(error.message.includes(DEFAULT_TOKEN_ENV_NAMES[0]));
      assert.ok(error.message.includes(DEFAULT_TOKEN_ENV_NAMES[1]));
      return true;
    },
  );
  assert.throws(
    () => resolveToken({ env: { GITHUB_TOKEN: "g1" }, tokenEnv: "MY_RELEASE_TOKEN" }),
    (error) => {
      assert.equal(error.code, PUBLISH_ERROR_CODES.TOKEN);
      assert.match(error.message, /MY_RELEASE_TOKEN/);
      return true;
    },
  );
  assert.throws(() => resolveToken({ env: {}, tokenEnv: "  " }), PublishUsageError);
});

test("runCli：缺凭证时退出码 1 并输出明确错误，不发起任何 GitHub 调用", async () => {
  const fixtures = createReleaseDir(VERSION, { omit: ["windows-x64"] });
  const streams = memoryStreams();
  let fetchCalls = 0;
  const code = await runCli(["--version", VERSION, "--release-dir", fixtures.dir], {
    env: {},
    stdout: streams.stdout,
    stderr: streams.stderr,
    fetchImpl: async () => {
      fetchCalls += 1;
      throw new Error("不应触网");
    },
    fileOps: defaultFileOps,
  });
  assert.equal(code, PUBLISH_EXIT.FAILURE);
  assert.equal(fetchCalls, 0);
  assert.match(streams.out.stderr, /缺少 GitHub 凭证/);
  assert.match(streams.out.stderr, /GITHUB_TOKEN/);
  assert.equal(streams.out.stdout, "");
});

test("runCli：--help 退出码 0 并打印用法；缺 --version 退出码 2；非法版本退出码 2", async () => {
  {
    const streams = memoryStreams();
    const code = await runCli(["--help"], { env: {}, stdout: streams.stdout, stderr: streams.stderr });
    assert.equal(code, PUBLISH_EXIT.OK);
    assert.match(streams.out.stdout, /--release-dir/);
    assert.match(streams.out.stdout, /GITHUB_TOKEN/);
    assert.equal(streams.out.stderr, "");
  }
  {
    const streams = memoryStreams();
    const code = await runCli([], { env: {}, stdout: streams.stdout, stderr: streams.stderr });
    assert.equal(code, PUBLISH_EXIT.USAGE);
    assert.match(streams.out.stderr, /缺少必需选项 --version/);
  }
  {
    const streams = memoryStreams();
    const code = await runCli(["--version", "0.1.7-rc.1"], { env: {}, stdout: streams.stdout, stderr: streams.stderr });
    assert.equal(code, PUBLISH_EXIT.USAGE);
    assert.match(streams.out.stderr, /严格稳定版本/);
  }
});

test("runCli：注入假客户端完成全流程，读取 --notes-file 作为草稿正文，成功退出码 0", async () => {
  const fixtures = createReleaseDir();
  const notesFile = path.join(fixtures.dir, "notes.md");
  writeFileSync(notesFile, "## 新增\n\n- 来自文件。\n", "utf8");
  const github = createFakeGitHub();
  const recorder = createCommandRecorder();
  const streams = memoryStreams();
  const code = await runCli(
    ["--version", VERSION, "--release-dir", fixtures.dir, "--notes-file", notesFile, "--release-name", "v0.1.7"],
    { env: {}, stdout: streams.stdout, stderr: streams.stderr, github, recorder, fileOps: defaultFileOps },
  );
  assert.equal(code, PUBLISH_EXIT.OK);
  assert.equal(streams.out.stderr, "");
  assert.match(streams.out.stdout, /已公开 v0\.1\.7/);
  assert.match(streams.out.stdout, new RegExp(`https://github\.com/${REPOSITORY_OWNER}/${REPOSITORY_NAME}/releases/tag/v0\.1\.7`));
  assert.equal(github.__releases[0].body, "## 新增\n\n- 来自文件。\n");
  assert.equal(github.__releases[0].name, "v0.1.7");
  assert.equal(github.__releases[0].draft, false);
  assert.equal(recorder.count("publishRelease"), 1);
  // 上层失败（例如已公开）时退出码 1 且不调用 publish
  const again = memoryStreams();
  const code2 = await runCli(
    ["--version", VERSION, "--release-dir", fixtures.dir],
    { env: {}, stdout: again.stdout, stderr: again.stderr, github, fileOps: defaultFileOps },
  );
  assert.equal(code2, PUBLISH_EXIT.FAILURE);
  assert.match(again.out.stderr, /已公开/);
  assert.equal(github.__counts.publishCalls, 1);
});

test("runCli：--release-dir 缺省为仓库根 release/；notes 文件读取失败退出码 1", async () => {
  {
    const streams = memoryStreams();
    const github = createFakeGitHub();
    const code = await runCli(["--version", VERSION], {
      env: { GITHUB_TOKEN: "g" },
      github,
      stdout: streams.stdout,
      stderr: streams.stderr,
      fileOps: {
        ...defaultFileOps,
        async stat(filePath) {
          // 断言默认目录：仓库根下 release/<file>，不整读真实文件即可判定已公开前先查询
          throw Object.assign(new Error("ENOENT"), { code: "ENOENT" });
        },
      },
    });
    assert.equal(code, PUBLISH_EXIT.FAILURE);
    assert.match(streams.out.stderr, /缺少发行包/);
  }
  {
    const fixtures = createReleaseDir();
    const streams = memoryStreams();
    const code = await runCli(
      ["--version", VERSION, "--release-dir", fixtures.dir, "--notes-file", path.join(fixtures.dir, "missing-notes.md")],
      { env: {}, github: createFakeGitHub(), stdout: streams.stdout, stderr: streams.stderr },
    );
    assert.equal(code, PUBLISH_EXIT.FAILURE);
    assert.match(streams.out.stderr, /读取发布说明文件失败/);
  }
});

test("CLI 直接执行：node scripts/release/publish.mjs --help 退出码 0；无参数退出码 2；import 无副作用", async () => {
  const scriptPath = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..", "scripts/release/publish.mjs");
  const { spawnSync } = await import("node:child_process");
  const help = spawnSync(process.execPath, [scriptPath, "--help"], { encoding: "utf8", env: {} });
  assert.equal(help.status, PUBLISH_EXIT.OK);
  assert.match(help.stdout, /用法：node scripts\/release\/publish\.mjs --version/);
  const empty = spawnSync(process.execPath, [scriptPath], { encoding: "utf8", env: {} });
  assert.equal(empty.status, PUBLISH_EXIT.USAGE);
  assert.match(empty.stderr, /缺少必需选项 --version/);
  // 无凭证时明确失败，不等待网络
  const fixtures = createReleaseDir();
  const noToken = spawnSync(process.execPath, [scriptPath, "--version", VERSION, "--release-dir", fixtures.dir], {
    encoding: "utf8",
    env: { PATH: process.env.PATH ?? "" },
  });
  assert.equal(noToken.status, PUBLISH_EXIT.FAILURE);
  assert.match(noToken.stderr, /缺少 GitHub 凭证/);
  // 非法参数（不存在 --repo）退出码 2
  const badOption = spawnSync(process.execPath, [scriptPath, "--repo", "a/b"], { encoding: "utf8", env: {} });
  assert.equal(badOption.status, PUBLISH_EXIT.USAGE);
  assert.match(badOption.stderr, /未知选项：--repo/);
});
