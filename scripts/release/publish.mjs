#!/usr/bin/env node
// scripts/release/publish.mjs — CR-04：更新清单生成与 GitHub Release 草稿→远端核对→一次性公开编排。
// 纯编排 publishRelease() 供 CLI 与测试直接导入；GitHub 客户端、命令记录器、文件读取可注入。
// 仓库固定为 chensir5173/dsh-web-launcher，tag 固定派生为 v<version>；只使用 Node 内置模块。

import { createHash } from "node:crypto";
import { createReadStream, openAsBlob } from "node:fs";
import { readFile, stat, writeFile } from "node:fs/promises";
import path from "node:path";
import process from "node:process";
import { fileURLToPath } from "node:url";
import {
  SUPPORTED_PLATFORMS,
  assertStrictStableVersion,
  isStrictStableVersion,
  packageFileName,
} from "./package-contract.mjs";

export const REPOSITORY_OWNER = "chensir5173";
export const REPOSITORY_NAME = "dsh-web-launcher";
export const REPOSITORY_SLUG = `${REPOSITORY_OWNER}/${REPOSITORY_NAME}`;
export const GITHUB_API_BASE = "https://api.github.com";
export const GITHUB_UPLOAD_BASE = "https://uploads.github.com";
export const MANIFEST_ASSET_NAME = "launcher-update-manifest.json";
export const MANIFEST_SCHEMA_VERSION = 1;
export const PACKAGE_PREFIX = "dsh-web-launcher";
export const PACKAGE_PLATFORMS = SUPPORTED_PLATFORMS;
export const DEFAULT_TOKEN_ENV_NAMES = Object.freeze(["GITHUB_TOKEN", "GH_TOKEN"]);
export const RELEASES_PER_PAGE = 100;
export const MAX_RELEASE_PAGES = 20;
export const PUBLISH_EXIT = Object.freeze({ OK: 0, FAILURE: 1, USAGE: 2 });

export const PUBLISH_ERROR_CODES = Object.freeze({
  USAGE: "E_USAGE",
  GITHUB_LIST: "E_GITHUB_LIST",
  ALREADY_PUBLISHED: "E_ALREADY_PUBLISHED",
  DRAFT_CONFLICT: "E_DRAFT_CONFLICT",
  DRAFT_ASSET_CONFLICT: "E_DRAFT_ASSET_CONFLICT",
  VERSION_MISMATCH: "E_VERSION_MISMATCH",
  MISSING_PACKAGE: "E_MISSING_PACKAGE",
  EMPTY_PACKAGE: "E_EMPTY_PACKAGE",
  PACKAGE_NAME: "E_PACKAGE_NAME",
  PACKAGE_READ: "E_PACKAGE_READ",
  MANIFEST_INVALID: "E_MANIFEST_INVALID",
  MANIFEST_WRITE: "E_MANIFEST_WRITE",
  CREATE_DRAFT: "E_CREATE_DRAFT",
  DELETE_ASSET: "E_DELETE_ASSET",
  UPLOAD: "E_UPLOAD",
  VERIFY_REMOTE: "E_VERIFY_REMOTE",
  VERIFY_REMOTE_SET: "E_VERIFY_REMOTE_SET",
  VERIFY_SIZE: "E_VERIFY_SIZE",
  VERIFY_DIGEST: "E_VERIFY_DIGEST",
  VERIFY_MANIFEST: "E_VERIFY_MANIFEST",
  PUBLISH_STATE: "E_PUBLISH_STATE",
  PUBLISH: "E_PUBLISH",
  TOKEN: "E_TOKEN",
  NOTES_READ: "E_NOTES_READ",
});

export class PublishError extends Error {
  constructor(message, code = "E_PUBLISH", options = {}) {
    super(message, options.cause !== undefined ? { cause: options.cause } : undefined);
    this.name = "PublishError";
    this.code = code;
    this.exitCode = options.exitCode ?? PUBLISH_EXIT.FAILURE;
  }
}

export class PublishUsageError extends PublishError {
  constructor(message) {
    super(message, PUBLISH_ERROR_CODES.USAGE, { exitCode: PUBLISH_EXIT.USAGE });
    this.name = "PublishUsageError";
  }
}

export function errorMessage(error) {
  return error instanceof Error ? error.message : String(error);
}

const SHA256_RE = /^[0-9a-f]{64}$/;

/** 规范化远端摘要：接受 "sha256:<64hex>"（大小写不限）或裸 64 位 hex；否则返回 null。 */
export function normalizeSha256Digest(raw) {
  if (typeof raw !== "string") return null;
  let value = raw.trim().toLowerCase();
  if (value.startsWith("sha256:")) value = value.slice("sha256:".length);
  return SHA256_RE.test(value) ? value : null;
}

export function sha256HexOfBytes(bytes) {
  return createHash("sha256").update(bytes).digest("hex");
}

/** 由严格稳定版本号得到固定 tag v<version>；版本号非法属于用法错误（退出码 2）。 */
export function tagForVersion(version) {
  try {
    assertStrictStableVersion(version, "发行版本号");
  } catch (error) {
    throw new PublishUsageError(errorMessage(error));
  }
  return `v${version}`;
}

export function expectedPackageNames(version) {
  tagForVersion(version);
  return PACKAGE_PLATFORMS.map((platform) => packageFileName(version, platform));
}

export function expectedReleaseAssetNames(version) {
  return [...expectedPackageNames(version), MANIFEST_ASSET_NAME];
}

function validatePackageEntry(platform, entry, version, code) {
  if (entry === null || typeof entry !== "object" || Array.isArray(entry)) {
    throw new PublishError(`平台 ${platform} 的包条目必须是对象`, code);
  }
  const expectedKeys = ["file", "size", "sha256"];
  const keys = Object.keys(entry);
  const missing = expectedKeys.filter((key) => !Object.prototype.hasOwnProperty.call(entry, key));
  if (missing.length > 0) throw new PublishError(`平台 ${platform} 的包条目缺少字段：${missing.join("、")}`, code);
  const unknown = keys.filter((key) => !expectedKeys.includes(key));
  if (unknown.length > 0) throw new PublishError(`平台 ${platform} 的包条目包含未知字段：${unknown.join("、")}`, code);
  const expectedFile = packageFileName(version, platform);
  if (entry.file !== expectedFile) {
    throw new PublishError(`平台 ${platform} 的清单文件名不符：期望 ${expectedFile}，实际 ${JSON.stringify(entry.file)}`, code);
  }
  if (!Number.isSafeInteger(entry.size) || entry.size <= 0) {
    throw new PublishError(`平台 ${platform} 的包大小必须是大于 0 的安全整数，实际 ${JSON.stringify(entry.size)}`, code);
  }
  if (typeof entry.sha256 !== "string" || !SHA256_RE.test(entry.sha256)) {
    throw new PublishError(`平台 ${platform} 的 sha256 必须是 64 位小写十六进制字符串`, code);
  }
  return { file: expectedFile, size: entry.size, sha256: entry.sha256 };
}

/** 严格校验更新清单对象（顶层/平台键集合/包字段），并返回字段顺序固定的规范对象。 */
export function validateUpdateManifestObject(value) {
  const code = PUBLISH_ERROR_CODES.MANIFEST_INVALID;
  if (value === null || typeof value !== "object" || Array.isArray(value)) {
    throw new PublishError("更新清单顶层必须是 JSON 对象", code);
  }
  const expectedKeys = ["schemaVersion", "version", "tag", "packages"];
  const keys = Object.keys(value);
  const missing = expectedKeys.filter((key) => !Object.prototype.hasOwnProperty.call(value, key));
  if (missing.length > 0) throw new PublishError(`更新清单缺少字段：${missing.join("、")}`, code);
  const unknown = keys.filter((key) => !expectedKeys.includes(key));
  if (unknown.length > 0) throw new PublishError(`更新清单包含未知字段：${unknown.join("、")}`, code);
  if (value.schemaVersion !== MANIFEST_SCHEMA_VERSION) {
    throw new PublishError(`更新清单 schemaVersion 必须为 ${MANIFEST_SCHEMA_VERSION}，实际为 ${JSON.stringify(value.schemaVersion)}`, code);
  }
  if (!isStrictStableVersion(value.version)) {
    throw new PublishError(`更新清单 version 不是严格稳定版本：${JSON.stringify(value.version)}`, code);
  }
  const expectedTag = `v${value.version}`;
  if (value.tag !== expectedTag) {
    throw new PublishError(`更新清单 tag 必须为 ${expectedTag}，实际为 ${JSON.stringify(value.tag)}`, code);
  }
  const packages = value.packages;
  if (packages === null || typeof packages !== "object" || Array.isArray(packages)) {
    throw new PublishError("更新清单 packages 必须是按平台给出的对象", code);
  }
  const packageKeys = Object.keys(packages);
  const missingPlatforms = PACKAGE_PLATFORMS.filter((platform) => !packageKeys.includes(platform));
  if (missingPlatforms.length > 0) {
    throw new PublishError(`更新清单 packages 缺少平台：${missingPlatforms.join("、")}`, code);
  }
  const unknownPlatforms = packageKeys.filter((platform) => !PACKAGE_PLATFORMS.includes(platform));
  if (unknownPlatforms.length > 0) {
    throw new PublishError(`更新清单 packages 包含未知平台：${unknownPlatforms.join("、")}`, code);
  }
  const orderedPackages = {};
  for (const platform of PACKAGE_PLATFORMS) {
    orderedPackages[platform] = validatePackageEntry(platform, packages[platform], value.version, code);
  }
  return {
    schemaVersion: MANIFEST_SCHEMA_VERSION,
    version: value.version,
    tag: expectedTag,
    packages: orderedPackages,
  };
}

/** 按固定字段顺序（schemaVersion、version、tag、platforms 按 SUPPORTED_PLATFORMS 顺序、file/size/sha256）生成清单对象。 */
export function createUpdateManifest({ version, packages } = {}) {
  const tag = tagForVersion(version);
  if (packages === null || typeof packages !== "object" || Array.isArray(packages)) {
    throw new PublishError("createUpdateManifest 需要按平台给出的 packages 对象", PUBLISH_ERROR_CODES.MANIFEST_INVALID);
  }
  const unknownPlatforms = Object.keys(packages).filter((platform) => !PACKAGE_PLATFORMS.includes(platform));
  if (unknownPlatforms.length > 0) {
    throw new PublishError(`清单 packages 包含未知平台：${unknownPlatforms.join("、")}`, PUBLISH_ERROR_CODES.MANIFEST_INVALID);
  }
  const orderedPackages = {};
  for (const platform of PACKAGE_PLATFORMS) {
    const entry = packages[platform];
    if (entry === undefined) {
      throw new PublishError(`清单缺少平台 ${platform} 的包条目`, PUBLISH_ERROR_CODES.MANIFEST_INVALID);
    }
    orderedPackages[platform] = validatePackageEntry(platform, entry, version, PUBLISH_ERROR_CODES.MANIFEST_INVALID);
  }
  return validateUpdateManifestObject({ schemaVersion: MANIFEST_SCHEMA_VERSION, version, tag, packages: orderedPackages });
}

/** 确定性清单文本：2 空格缩进，字段顺序固定，末尾一个换行。 */
export function serializeUpdateManifest(manifest) {
  const valid = validateUpdateManifestObject(manifest);
  const ordered = {
    schemaVersion: valid.schemaVersion,
    version: valid.version,
    tag: valid.tag,
    packages: valid.packages,
  };
  return `${JSON.stringify(ordered, null, 2)}\n`;
}

export const defaultFileOps = Object.freeze({
  stat: (filePath) => stat(filePath),
  createReadStream: (filePath) => createReadStream(filePath),
  writeFile: (filePath, data, encoding) => writeFile(filePath, data, encoding),
  readFile: (filePath, encoding) => readFile(filePath, encoding),
  openAsBlob: (filePath) => openAsBlob(filePath),
});

/** 流式测量单个文件的字节数与小写 SHA-256（不整读文件）。 */
export async function measureFileSha256(filePath, options = {}) {
  const fileOps = options.fileOps ?? defaultFileOps;
  const label = options.label ?? filePath;
  let stats;
  try {
    stats = await fileOps.stat(filePath);
  } catch (error) {
    if (error && error.code === "ENOENT") throw new PublishError(`缺少文件：${label}`, "E_MISSING_FILE");
    throw new PublishError(`无法读取文件状态：${label}（${errorMessage(error)}）`, "E_FILE_READ", { cause: error });
  }
  if (typeof stats?.isFile === "function" && !stats.isFile()) {
    throw new PublishError(`不是普通文件：${label}`, "E_NOT_FILE");
  }
  if (!(stats?.size > 0)) throw new PublishError(`文件为空：${label}`, "E_EMPTY_FILE");
  const hash = createHash("sha256");
  let size = 0;
  try {
    for await (const chunk of fileOps.createReadStream(filePath)) {
      const buf = Buffer.isBuffer(chunk) ? chunk : Buffer.from(chunk);
      size += buf.length;
      hash.update(buf);
    }
  } catch (error) {
    throw new PublishError(`读取文件失败：${label}（${errorMessage(error)}）`, "E_FILE_READ", { cause: error });
  }
  if (size <= 0) throw new PublishError(`文件为空：${label}`, "E_EMPTY_FILE");
  if (size !== stats.size) {
    throw new PublishError(`文件在测量期间发生变化：${label}（stat ${stats.size} 字节，实际读取 ${size} 字节）`, "E_FILE_CHANGED");
  }
  return { size, sha256: hash.digest("hex") };
}

/** 读取三个实际发行 zip 并流式测量；校验文件名与版本/平台一致、均存在且非空。 */
export async function measureReleasePackages({ version, releaseDir, fileOps = defaultFileOps }) {
  const tag = tagForVersion(version);
  const dir = path.resolve(releaseDir);
  const packages = [];
  for (const platform of PACKAGE_PLATFORMS) {
    const fileName = packageFileName(version, platform);
    const filePath = path.join(dir, fileName);
    if (path.basename(filePath) !== fileName || path.dirname(filePath) !== dir) {
      throw new PublishError(`发行包文件名或路径非法：${fileName}`, PUBLISH_ERROR_CODES.PACKAGE_NAME);
    }
    let measured;
    try {
      measured = await measureFileSha256(filePath, { fileOps, label: `${fileName}（平台 ${platform}）` });
    } catch (error) {
      if (error instanceof PublishError) {
        if (error.code === "E_MISSING_FILE") {
          throw new PublishError(`缺少发行包：${fileName}（平台 ${platform}，目录 ${dir}）`, PUBLISH_ERROR_CODES.MISSING_PACKAGE, { cause: error });
        }
        if (error.code === "E_EMPTY_FILE") {
          throw new PublishError(`发行包为空：${fileName}（平台 ${platform}）`, PUBLISH_ERROR_CODES.EMPTY_PACKAGE, { cause: error });
        }
        if (error.code === "E_NOT_FILE") {
          throw new PublishError(`发行包不是普通文件：${fileName}（平台 ${platform}）`, PUBLISH_ERROR_CODES.PACKAGE_NAME, { cause: error });
        }
        throw new PublishError(error.message, PUBLISH_ERROR_CODES.PACKAGE_READ, { cause: error });
      }
      throw new PublishError(`读取发行包失败：${fileName}（${errorMessage(error)}）`, PUBLISH_ERROR_CODES.PACKAGE_READ, { cause: error });
    }
    packages.push({ platform, file: fileName, path: filePath, size: measured.size, sha256: measured.sha256 });
  }
  return { tag, releaseDir: dir, packages };
}

// ---------------------------------------------------------------------------
// 注入点：命令记录器
// ---------------------------------------------------------------------------

const WRITE_COMMANDS = new Set(["createDraftRelease", "deleteAsset", "uploadAsset", "publishRelease"]);

/** 命令记录器：按调用顺序记录编排层发出的 GitHub 客户端命令及参数，供断言顺序、参数与“零写调用”。 */
export function createCommandRecorder() {
  const calls = [];
  return {
    get calls() {
      return calls;
    },
    record(command, args = []) {
      calls.push({ command, args: [...args] });
    },
    clear() {
      calls.length = 0;
    },
    names() {
      return calls.map((entry) => entry.command);
    },
    count(command) {
      return calls.filter((entry) => entry.command === command).length;
    },
    entries(command) {
      return calls.filter((entry) => entry.command === command);
    },
    writes() {
      return calls.filter((entry) => WRITE_COMMANDS.has(entry.command));
    },
  };
}

function requireGitHubClient(github) {
  if (!github || typeof github !== "object") {
    throw new PublishUsageError("缺少注入的 GitHub 客户端");
  }
  return github;
}

async function callGitHub(github, recorder, method, ...args) {
  const fn = github[method];
  if (typeof fn !== "function") {
    throw new PublishUsageError(`GitHub 客户端缺少方法 ${method}`);
  }
  if (recorder && typeof recorder.record === "function") {
    recorder.record(method, args);
  }
  return github[method](...args);
}

function normalizeRelease(raw) {
  if (!raw || typeof raw !== "object" || Array.isArray(raw)) return null;
  const assets = Array.isArray(raw.assets)
    ? raw.assets.map((asset) => (asset && typeof asset === "object" ? normalizeAsset(asset) : null)).filter(Boolean)
    : [];
  const draft = raw.draft === true;
  return {
    id: raw.id,
    tagName: raw.tag_name ?? raw.tagName,
    name: raw.name,
    body: raw.body,
    draft,
    prerelease: raw.prerelease === true,
    htmlUrl: raw.html_url ?? raw.htmlUrl,
    assets,
  };
}

function normalizeAsset(raw) {
  if (!raw || typeof raw !== "object" || Array.isArray(raw)) return null;
  return {
    id: raw.id,
    name: raw.name,
    size: raw.size,
    digest: raw.digest ?? null,
    state: raw.state,
    contentType: raw.content_type ?? raw.contentType,
  };
}

const GITHUB_JSON_ACCEPT = "application/vnd.github+json";
const GITHUB_API_VERSION = "2022-11-28";
const GITHUB_USER_AGENT = "dsh-web-launcher-release-publisher";

/** 默认 GitHub REST 客户端（真实 API 路径）。fetch 可注入用于离线测试；token 永不写入错误消息或日志。 */
export function createGitHubClient({
  token,
  fetchImpl = globalThis.fetch,
  apiBase = GITHUB_API_BASE,
  uploadBase = GITHUB_UPLOAD_BASE,
  owner = REPOSITORY_OWNER,
  repo = REPOSITORY_NAME,
  fileOps = defaultFileOps,
} = {}) {
  if (typeof token !== "string" || token.trim() === "") {
    throw new PublishUsageError("createGitHubClient 需要非空 token");
  }
  if (typeof fetchImpl !== "function") {
    throw new PublishUsageError("createGitHubClient 需要可用的 fetch 实现");
  }
  const authToken = token.trim();
  const base = String(apiBase).replace(/\/+$/, "");
  const uploads = String(uploadBase).replace(/\/+$/, "");
  const repoPath = `/repos/${encodeURIComponent(owner)}/${encodeURIComponent(repo)}`;

  function headers(extra = {}) {
    return {
      Accept: GITHUB_JSON_ACCEPT,
      Authorization: `Bearer ${authToken}`,
      "X-GitHub-Api-Version": GITHUB_API_VERSION,
      "User-Agent": GITHUB_USER_AGENT,
      ...extra,
    };
  }

  async function responseDetail(response) {
    try {
      const text = await response.text();
      return String(text).replace(/\s+/g, " ").trim().slice(0, 300);
    } catch {
      return "";
    }
  }

  async function requestJson(method, pathname, { body, query } = {}) {
    const search = query ? `?${new URLSearchParams(query).toString()}` : "";
    const url = `${base}${pathname}${search}`;
    const requestHeaders = headers();
    let payload;
    if (body !== undefined) {
      requestHeaders["Content-Type"] = "application/json";
      payload = JSON.stringify(body);
    }
    const response = await fetchImpl(url, { method, headers: requestHeaders, body: payload });
    if (!response.ok) {
      const detail = await responseDetail(response);
      throw new Error(`GitHub API ${method} ${pathname} 返回 ${response.status}${detail ? `：${detail}` : ""}`);
    }
    if (response.status === 204) return null;
    const text = await response.text();
    if (!text) return null;
    try {
      return JSON.parse(text);
    } catch {
      throw new Error(`GitHub API ${method} ${pathname} 返回了无效 JSON`);
    }
  }

  async function streamDownload(assetId, { asBuffer }) {
    const pathname = `${repoPath}/releases/assets/${encodeURIComponent(assetId)}`;
    const url = `${base}${pathname}`;
    const response = await fetchImpl(url, {
      method: "GET",
      headers: headers({ Accept: "application/octet-stream" }),
      redirect: "follow",
    });
    if (!response.ok) {
      const detail = await responseDetail(response);
      throw new Error(`GitHub API GET ${pathname} 返回 ${response.status}${detail ? `：${detail}` : ""}`);
    }
    if (asBuffer) return Buffer.from(await response.arrayBuffer());
    const hash = createHash("sha256");
    let size = 0;
    if (response.body && typeof response.body.getReader === "function") {
      const reader = response.body.getReader();
      for (;;) {
        const { done, value } = await reader.read();
        if (done) break;
        const buf = Buffer.from(value);
        size += buf.length;
        hash.update(buf);
      }
    } else if (response.body && typeof response.body[Symbol.asyncIterator] === "function") {
      for await (const chunk of response.body) {
        const buf = Buffer.from(chunk);
        size += buf.length;
        hash.update(buf);
      }
    } else {
      const buf = Buffer.from(await response.arrayBuffer());
      size = buf.length;
      hash.update(buf);
    }
    return { size, sha256: hash.digest("hex") };
  }

  async function getAsset(assetId) {
    return normalizeAsset(await requestJson("GET", `${repoPath}/releases/assets/${encodeURIComponent(assetId)}`));
  }

  return {
    async listReleases() {
      const all = [];
      for (let page = 1; page <= MAX_RELEASE_PAGES; page += 1) {
        const data = await requestJson("GET", `${repoPath}/releases`, {
          query: { per_page: String(RELEASES_PER_PAGE), page: String(page) },
        });
        if (!Array.isArray(data)) throw new Error("GitHub releases 列表响应不是数组");
        all.push(...data.map(normalizeRelease).filter(Boolean));
        if (data.length < RELEASES_PER_PAGE) return all;
      }
      throw new Error(`GitHub releases 列表超过 ${MAX_RELEASE_PAGES} 页上限`);
    },
    async createDraftRelease({ tagName, name, body }) {
      const data = await requestJson("POST", `${repoPath}/releases`, {
        body: { tag_name: tagName, name: name ?? tagName, body: body ?? "", draft: true, prerelease: false },
      });
      return normalizeRelease(data);
    },
    async publishRelease(releaseId) {
      const data = await requestJson("PATCH", `${repoPath}/releases/${encodeURIComponent(releaseId)}`, {
        body: { draft: false, prerelease: false },
      });
      return normalizeRelease(data);
    },
    async deleteAsset(assetId) {
      await requestJson("DELETE", `${repoPath}/releases/assets/${encodeURIComponent(assetId)}`);
    },
    async uploadAsset({ releaseId, name, filePath, size, contentType }) {
      let blob;
      try {
        blob = await fileOps.openAsBlob(filePath);
      } catch (error) {
        throw new Error(`无法读取待上传文件 ${filePath}：${errorMessage(error)}`);
      }
      if (size !== undefined && blob.size !== size) {
        throw new Error(`待上传文件 ${name} 大小与测量值不一致：测量 ${size}，当前 ${blob.size}`);
      }
      const pathname = `${repoPath}/releases/${encodeURIComponent(releaseId)}/assets`;
      const url = `${uploads}${pathname}?name=${encodeURIComponent(name)}`;
      const response = await fetchImpl(url, {
        method: "POST",
        headers: headers({
          "Content-Type": contentType ?? "application/octet-stream",
          "Content-Length": String(blob.size),
        }),
        body: blob,
      });
      if (!response.ok) {
        const detail = await responseDetail(response);
        throw new Error(`GitHub 上传 ${name} 返回 ${response.status}${detail ? `：${detail}` : ""}`);
      }
      const text = await response.text();
      if (!text) return null;
      try {
        return normalizeAsset(JSON.parse(text));
      } catch {
        throw new Error(`GitHub 上传 ${name} 返回了无效 JSON`);
      }
    },
    async getRelease(releaseId) {
      return normalizeRelease(await requestJson("GET", `${repoPath}/releases/${encodeURIComponent(releaseId)}`));
    },
    getAsset,
    async recomputeDigest(assetId) {
      const meta = await getAsset(assetId);
      if (!meta) throw new Error(`GitHub 资产 ${assetId} 元数据为空`);
      const declared = normalizeSha256Digest(meta.digest);
      if (declared !== null) return { size: meta.size, sha256: declared };
      const hashed = await streamDownload(assetId, { asBuffer: false });
      return { size: hashed.size, sha256: hashed.sha256 };
    },
    async downloadAsset(assetId) {
      return streamDownload(assetId, { asBuffer: true });
    },
  };
}

// ---------------------------------------------------------------------------
// 编排：本地测量 → 生成清单 → 查状态 → 草稿 → 上传 → 远端重读门禁 → 一次性公开
// ---------------------------------------------------------------------------

function assertRemoteAssetSet(assets, expectedNames, context) {
  const code = PUBLISH_ERROR_CODES.VERIFY_REMOTE_SET;
  const expectedSet = new Set(expectedNames);
  const byName = new Map();
  for (const asset of assets) {
    if (!asset || typeof asset !== "object" || typeof asset.name !== "string" || asset.name === "") {
      throw new PublishError(`${context}：远端资产缺少有效名称`, code);
    }
    if (byName.has(asset.name)) {
      throw new PublishError(`${context}：远端资产名称重复 ${asset.name}`, code);
    }
    byName.set(asset.name, asset);
  }
  const missing = expectedNames.filter((name) => !byName.has(name));
  const extra = [...byName.keys()].filter((name) => !expectedSet.has(name));
  if (missing.length > 0 || extra.length > 0) {
    const pieces = [];
    if (missing.length > 0) pieces.push(`缺少 ${missing.join("、")}`);
    if (extra.length > 0) pieces.push(`多出 ${extra.join("、")}`);
    throw new PublishError(`${context}：远端资产集合不符（${pieces.join("；")}）`, code);
  }
  return byName;
}

async function normalizeDownloadedBytes(raw, label) {
  if (raw === undefined || raw === null) {
    throw new PublishError(`远端下载资产 ${label} 未返回内容`, PUBLISH_ERROR_CODES.VERIFY_REMOTE);
  }
  if (Buffer.isBuffer(raw)) return raw;
  if (raw instanceof Uint8Array) return Buffer.from(raw.buffer, raw.byteOffset, raw.byteLength);
  if (raw instanceof ArrayBuffer) return Buffer.from(raw);
  if (typeof raw === "string") return Buffer.from(raw, "utf8");
  if (typeof raw.arrayBuffer === "function") {
    try {
      return Buffer.from(await raw.arrayBuffer());
    } catch (error) {
      throw new PublishError(`读取远端资产 ${label} 内容失败：${errorMessage(error)}`, PUBLISH_ERROR_CODES.VERIFY_REMOTE, { cause: error });
    }
  }
  throw new PublishError(`远端资产 ${label} 返回了不支持的内容类型`, PUBLISH_ERROR_CODES.VERIFY_REMOTE);
}

async function deleteDraftAssets(github, recorder, assets) {
  for (const asset of assets) {
    if (!asset || asset.id === undefined || asset.id === null) {
      throw new PublishError("草稿 Release 资产缺少 id，拒绝清理", PUBLISH_ERROR_CODES.DELETE_ASSET);
    }
    try {
      await callGitHub(github, recorder, "deleteAsset", asset.id);
    } catch (error) {
      throw new PublishError(`清理草稿资产 ${asset.name ?? asset.id} 失败：${errorMessage(error)}`, PUBLISH_ERROR_CODES.DELETE_ASSET, { cause: error });
    }
  }
}

/**
 * 纯编排：只有所有本地测量与远端重读门禁通过才调用一次 publishRelease。
 * 已公开 tag 在本地/远端任何写操作前拒绝；缺包、空包、版本不符、上传/重读失败、摘要/大小/manifest 不符均不公开。
 */
export async function publishRelease(options = {}) {
  const { version, releaseDir, notes = "", releaseName, github, fileOps = defaultFileOps, recorder = null } = options ?? {};
  const tag = tagForVersion(version);
  if (typeof releaseDir !== "string" || releaseDir.trim() === "") {
    throw new PublishUsageError("缺少发行包目录 releaseDir（CLI 使用 --release-dir）");
  }
  if (typeof notes !== "string") {
    throw new PublishUsageError("发布说明正文 notes 必须是字符串");
  }
  if (releaseName !== undefined && (typeof releaseName !== "string" || releaseName.trim() === "")) {
    throw new PublishUsageError("releaseName 必须是非空字符串");
  }
  const client = requireGitHubClient(github);
  const resolvedReleaseDir = path.resolve(releaseDir);

  // 1) 先只读查询发布状态：已公开（非草稿）立即拒绝，不做任何写入。
  let releases;
  try {
    releases = await callGitHub(client, recorder, "listReleases");
  } catch (error) {
    if (error instanceof PublishError) throw error;
    throw new PublishError(`查询 Release 列表失败：${errorMessage(error)}`, PUBLISH_ERROR_CODES.GITHUB_LIST, { cause: error });
  }
  if (!Array.isArray(releases)) {
    throw new PublishError("查询 Release 列表失败：响应不是数组", PUBLISH_ERROR_CODES.GITHUB_LIST);
  }
  const matching = releases.filter((release) => release && release.tagName === tag);
  const publicMatch = matching.find((release) => release.draft !== true);
  if (publicMatch) {
    throw new PublishError(
      `版本 ${version}（tag ${tag}）的 Release 已公开（id ${publicMatch.id ?? "未知"}），拒绝覆盖已公开资产或重复发布`,
      PUBLISH_ERROR_CODES.ALREADY_PUBLISHED,
    );
  }
  const draftMatches = matching.filter((release) => release.draft === true);
  if (draftMatches.length > 1) {
    throw new PublishError(`tag ${tag} 存在多个草稿 Release，拒绝自动选择`, PUBLISH_ERROR_CODES.DRAFT_CONFLICT);
  }
  const existingDraft = draftMatches[0] ?? null;
  if (existingDraft && existingDraft.prerelease === true) {
    throw new PublishError(`tag ${tag} 的既有草稿标记为预发布，拒绝复用`, PUBLISH_ERROR_CODES.DRAFT_CONFLICT);
  }

  // 2) 流式测量三个实际 zip。
  const measured = await measureReleasePackages({ version, releaseDir: resolvedReleaseDir, fileOps });

  // 3) 生成更新清单文本并落盘（字段顺序确定、末尾换行）。
  const manifestObject = createUpdateManifest({
    version,
    packages: Object.fromEntries(
      measured.packages.map((pkg) => [pkg.platform, { file: pkg.file, size: pkg.size, sha256: pkg.sha256 }]),
    ),
  });
  const manifestText = serializeUpdateManifest(manifestObject);
  const manifestBuffer = Buffer.from(manifestText, "utf8");
  const manifestSize = manifestBuffer.length;
  const manifestSha256 = sha256HexOfBytes(manifestBuffer);
  const manifestPath = path.join(measured.releaseDir, MANIFEST_ASSET_NAME);
  try {
    await fileOps.writeFile(manifestPath, manifestText, "utf8");
  } catch (error) {
    throw new PublishError(`写入本地更新清单失败：${manifestPath}（${errorMessage(error)}）`, PUBLISH_ERROR_CODES.MANIFEST_WRITE, { cause: error });
  }

  // 4) 复用既有草稿（先清理草稿资产）或创建新草稿。
  let releaseId;
  let draftReused = false;
  if (existingDraft) {
    draftReused = true;
    let detail;
    try {
      detail = await callGitHub(client, recorder, "getRelease", existingDraft.id);
    } catch (error) {
      throw new PublishError(`读取草稿 Release 失败：${errorMessage(error)}`, PUBLISH_ERROR_CODES.VERIFY_REMOTE, { cause: error });
    }
    if (!detail || typeof detail !== "object") {
      throw new PublishError(`读取草稿 Release 失败：响应为空（id ${existingDraft.id}）`, PUBLISH_ERROR_CODES.VERIFY_REMOTE);
    }
    if (detail.draft !== true) {
      throw new PublishError(`Release ${existingDraft.id} 已不是草稿（已公开），拒绝修改公开资产`, PUBLISH_ERROR_CODES.ALREADY_PUBLISHED);
    }
    if (detail.tagName !== tag) {
      throw new PublishError(`草稿 Release tag 不符：期望 ${tag}，实际 ${JSON.stringify(detail.tagName)}`, PUBLISH_ERROR_CODES.VERSION_MISMATCH);
    }
    if (detail.prerelease === true) {
      throw new PublishError(`tag ${tag} 的草稿 Release 标记为预发布，拒绝复用`, PUBLISH_ERROR_CODES.DRAFT_CONFLICT);
    }
    releaseId = detail.id ?? existingDraft.id;
    await deleteDraftAssets(client, recorder, Array.isArray(detail.assets) ? detail.assets : []);
  } else {
    let created;
    try {
      created = await callGitHub(client, recorder, "createDraftRelease", {
        tagName: tag,
        name: releaseName ?? tag,
        body: notes,
      });
    } catch (error) {
      if (error instanceof PublishError) throw error;
      throw new PublishError(`创建草稿 Release 失败：${errorMessage(error)}`, PUBLISH_ERROR_CODES.CREATE_DRAFT, { cause: error });
    }
    if (!created || typeof created !== "object" || created.id === undefined || created.id === null) {
      throw new PublishError("创建草稿 Release 失败：响应缺少 Release id", PUBLISH_ERROR_CODES.CREATE_DRAFT);
    }
    if (created.draft !== true) {
      throw new PublishError(`创建草稿 Release 后的状态不是草稿（draft=${JSON.stringify(created.draft)}）`, PUBLISH_ERROR_CODES.PUBLISH_STATE);
    }
    if (created.tagName !== undefined && created.tagName !== tag) {
      throw new PublishError(`新建草稿 Release 的 tag 不符：期望 ${tag}，实际 ${JSON.stringify(created.tagName)}`, PUBLISH_ERROR_CODES.VERSION_MISMATCH);
    }
    releaseId = created.id;
    if (Array.isArray(created.assets) && created.assets.length > 0) {
      await deleteDraftAssets(client, recorder, created.assets);
    }
  }

  // 5) 上传三平台 zip + 清单（清单最后上传）。
  const uploadPlan = [
    ...measured.packages.map((pkg) => ({
      name: pkg.file,
      filePath: pkg.path,
      size: pkg.size,
      contentType: "application/zip",
    })),
    { name: MANIFEST_ASSET_NAME, filePath: manifestPath, size: manifestSize, contentType: "application/json" },
  ];
  for (const item of uploadPlan) {
    let uploaded;
    try {
      uploaded = await callGitHub(client, recorder, "uploadAsset", {
        releaseId,
        name: item.name,
        filePath: item.filePath,
        size: item.size,
        contentType: item.contentType,
      });
    } catch (error) {
      if (error instanceof PublishError) throw error;
      throw new PublishError(`上传资产 ${item.name} 失败：${errorMessage(error)}`, PUBLISH_ERROR_CODES.UPLOAD, { cause: error });
    }
    if (!uploaded || typeof uploaded !== "object" || uploaded.id === undefined || uploaded.id === null) {
      throw new PublishError(`上传资产 ${item.name} 失败：响应缺少资产 id`, PUBLISH_ERROR_CODES.UPLOAD);
    }
    if (uploaded.name !== undefined && uploaded.name !== item.name) {
      throw new PublishError(`上传资产响应名称不符：期望 ${item.name}，实际 ${JSON.stringify(uploaded.name)}`, PUBLISH_ERROR_CODES.UPLOAD);
    }
  }

  // 6) 远端重读：Release 仍为草稿、tag 一致、资产集合恰为期望四项。
  const expectedNames = expectedReleaseAssetNames(version);
  let releaseNow;
  try {
    releaseNow = await callGitHub(client, recorder, "getRelease", releaseId);
  } catch (error) {
    throw new PublishError(`远端重读 Release 失败：${errorMessage(error)}`, PUBLISH_ERROR_CODES.VERIFY_REMOTE, { cause: error });
  }
  if (!releaseNow || typeof releaseNow !== "object") {
    throw new PublishError(`远端重读 Release 失败：响应为空（id ${releaseId}）`, PUBLISH_ERROR_CODES.VERIFY_REMOTE);
  }
  if (releaseNow.draft !== true) {
    throw new PublishError(`Release ${releaseId} 在核对时已不是草稿，拒绝修改公开资产或重复公开`, PUBLISH_ERROR_CODES.PUBLISH_STATE);
  }
  if (releaseNow.tagName !== tag) {
    throw new PublishError(`远端 Release tag 不符：期望 ${tag}，实际 ${JSON.stringify(releaseNow.tagName)}`, PUBLISH_ERROR_CODES.VERSION_MISMATCH);
  }
  if (releaseNow.prerelease === true) {
    throw new PublishError(`tag ${tag} 的 Release 被标记为预发布，拒绝公开`, PUBLISH_ERROR_CODES.DRAFT_CONFLICT);
  }
  const remoteAssets = Array.isArray(releaseNow.assets) ? releaseNow.assets : [];
  const assetByName = assertRemoteAssetSet(remoteAssets, expectedNames, "上传后核对");

  const expectedDigest = new Map([
    ...measured.packages.map((pkg) => [pkg.file, { size: pkg.size, sha256: pkg.sha256 }]),
    [MANIFEST_ASSET_NAME, { size: manifestSize, sha256: manifestSha256 }],
  ]);
  const verifiedAssets = [];
  for (const name of expectedNames) {
    const asset = assetByName.get(name);
    const local = expectedDigest.get(name);
    if (!asset || asset.id === undefined || asset.id === null) {
      throw new PublishError(`远端资产 ${name} 缺少 id，无法核对`, PUBLISH_ERROR_CODES.VERIFY_REMOTE_SET);
    }
    let meta;
    try {
      meta = await callGitHub(client, recorder, "getAsset", asset.id);
    } catch (error) {
      throw new PublishError(`远端重读资产 ${name} 元数据失败：${errorMessage(error)}`, PUBLISH_ERROR_CODES.VERIFY_REMOTE, { cause: error });
    }
    if (!meta || typeof meta !== "object") {
      throw new PublishError(`远端重读资产 ${name} 元数据为空`, PUBLISH_ERROR_CODES.VERIFY_REMOTE);
    }
    if (meta.name !== undefined && meta.name !== name) {
      throw new PublishError(`远端资产名称不符：期望 ${name}，实际 ${JSON.stringify(meta.name)}`, PUBLISH_ERROR_CODES.VERIFY_REMOTE);
    }
    if (meta.state !== undefined && meta.state !== null && meta.state !== "uploaded") {
      throw new PublishError(`远端资产 ${name} 状态为 ${JSON.stringify(meta.state)}，尚未完成上传`, PUBLISH_ERROR_CODES.VERIFY_REMOTE);
    }
    if (meta.size !== local.size) {
      throw new PublishError(`远端资产 ${name} 大小不符：本地 ${local.size}，远端 ${JSON.stringify(meta.size)}`, PUBLISH_ERROR_CODES.VERIFY_SIZE);
    }
    if (meta.digest !== undefined && meta.digest !== null) {
      const metaDigest = normalizeSha256Digest(meta.digest);
      if (metaDigest === null) {
        throw new PublishError(`远端资产 ${name} 的 digest 格式无效：${JSON.stringify(meta.digest)}`, PUBLISH_ERROR_CODES.VERIFY_DIGEST);
      }
      if (metaDigest !== local.sha256) {
        throw new PublishError(`远端资产 ${name} 摘要不符：本地 ${local.sha256}，远端 ${metaDigest}`, PUBLISH_ERROR_CODES.VERIFY_DIGEST);
      }
    }
    let recomputed;
    try {
      recomputed = await callGitHub(client, recorder, "recomputeDigest", asset.id);
    } catch (error) {
      throw new PublishError(`远端重新计算资产 ${name} 摘要失败：${errorMessage(error)}`, PUBLISH_ERROR_CODES.VERIFY_REMOTE, { cause: error });
    }
    if (!recomputed || typeof recomputed !== "object") {
      throw new PublishError(`远端重新计算资产 ${name} 摘要响应为空`, PUBLISH_ERROR_CODES.VERIFY_REMOTE);
    }
    if (recomputed.size !== local.size) {
      throw new PublishError(`远端重新读取资产 ${name} 大小不符：本地 ${local.size}，远端 ${JSON.stringify(recomputed.size)}`, PUBLISH_ERROR_CODES.VERIFY_SIZE);
    }
    const recomputedDigest = normalizeSha256Digest(recomputed.sha256);
    if (recomputedDigest === null) {
      throw new PublishError(`远端重新计算资产 ${name} 摘要无效：${JSON.stringify(recomputed.sha256)}`, PUBLISH_ERROR_CODES.VERIFY_DIGEST);
    }
    if (recomputedDigest !== local.sha256) {
      throw new PublishError(`远端重新读取资产 ${name} 摘要不符：本地 ${local.sha256}，远端 ${recomputedDigest}`, PUBLISH_ERROR_CODES.VERIFY_DIGEST);
    }
    if (name === MANIFEST_ASSET_NAME) {
      let raw;
      try {
        raw = await callGitHub(client, recorder, "downloadAsset", asset.id);
      } catch (error) {
        throw new PublishError(`远端下载更新清单失败：${errorMessage(error)}`, PUBLISH_ERROR_CODES.VERIFY_REMOTE, { cause: error });
      }
      const remoteBytes = await normalizeDownloadedBytes(raw, name);
      if (!remoteBytes.equals(manifestBuffer)) {
        throw new PublishError("远端 launcher-update-manifest.json 内容与本地生成文本不一致", PUBLISH_ERROR_CODES.VERIFY_MANIFEST);
      }
    }
    verifiedAssets.push({ id: asset.id, name, size: local.size, sha256: local.sha256 });
  }

  // 7) 公开前再只读确认：仍是草稿、tag 一致、四项资产未被替换或增减。
  let finalCheck;
  try {
    finalCheck = await callGitHub(client, recorder, "getRelease", releaseId);
  } catch (error) {
    throw new PublishError(`发布前重读 Release 失败：${errorMessage(error)}`, PUBLISH_ERROR_CODES.VERIFY_REMOTE, { cause: error });
  }
  if (!finalCheck || typeof finalCheck !== "object" || finalCheck.draft !== true) {
    throw new PublishError(`Release ${releaseId} 在公开前已不是草稿，拒绝重复公开`, PUBLISH_ERROR_CODES.PUBLISH_STATE);
  }
  if (finalCheck.tagName !== tag) {
    throw new PublishError(`发布前远端 tag 不符：期望 ${tag}，实际 ${JSON.stringify(finalCheck.tagName)}`, PUBLISH_ERROR_CODES.VERSION_MISMATCH);
  }
  const finalByName = assertRemoteAssetSet(
    Array.isArray(finalCheck.assets) ? finalCheck.assets : [],
    expectedNames,
    "发布前核对",
  );
  for (const verified of verifiedAssets) {
    const current = finalByName.get(verified.name);
    if (!current || current.id !== verified.id) {
      throw new PublishError(`发布前远端资产 ${verified.name} 已被替换或移除，拒绝公开`, PUBLISH_ERROR_CODES.VERIFY_REMOTE_SET);
    }
  }

  // 8) 全部门禁通过：只调用一次公开（draft→published 的 PATCH）。
  let published;
  try {
    published = await callGitHub(client, recorder, "publishRelease", releaseId);
  } catch (error) {
    if (error instanceof PublishError) throw error;
    throw new PublishError(`公开 Release 失败：${errorMessage(error)}`, PUBLISH_ERROR_CODES.PUBLISH, { cause: error });
  }
  if (!published || typeof published !== "object" || published.draft !== false) {
    throw new PublishError(
      `公开调用后未确认 Release ${releaseId} 已公开（需要 draft=false，实际 draft=${JSON.stringify(published?.draft ?? null)}）`,
      PUBLISH_ERROR_CODES.PUBLISH_STATE,
    );
  }
  if (published.tagName !== undefined && published.tagName !== tag) {
    throw new PublishError(`公开后 Release tag 不符：期望 ${tag}，实际 ${JSON.stringify(published.tagName)}`, PUBLISH_ERROR_CODES.VERSION_MISMATCH);
  }
  if (published.prerelease === true) {
    throw new PublishError("公开后的 Release 被标记为预发布，拒绝视为正式稳定版", PUBLISH_ERROR_CODES.PUBLISH_STATE);
  }

  return {
    version,
    tag,
    releaseId,
    releaseName: releaseName ?? tag,
    draftReused,
    manifest: manifestObject,
    manifestText,
    manifestPath,
    manifestSize,
    manifestSha256,
    packages: measured.packages.map((pkg) => ({
      platform: pkg.platform,
      file: pkg.file,
      path: pkg.path,
      size: pkg.size,
      sha256: pkg.sha256,
    })),
    assets: verifiedAssets,
    publishedRelease: published,
  };
}

// ---------------------------------------------------------------------------
// CLI：仅直接执行时读取参数与环境变量；import 无副作用
// ---------------------------------------------------------------------------

const CLI_OPTION_NAMES = Object.freeze(["version", "release-dir", "notes-file", "release-name", "token-env"]);

export function parseCliArgs(argv = []) {
  const flags = {};
  for (let i = 0; i < argv.length; i += 1) {
    const arg = argv[i];
    if (arg === "--help" || arg === "-h") {
      flags.help = true;
      continue;
    }
    if (typeof arg !== "string" || !arg.startsWith("--") || arg === "--") {
      throw new PublishUsageError(`未知参数：${String(arg)}（使用 --help 查看用法）`);
    }
    const eq = arg.indexOf("=");
    const name = eq >= 0 ? arg.slice(2, eq) : arg.slice(2);
    if (!CLI_OPTION_NAMES.includes(name)) {
      throw new PublishUsageError(`未知选项：--${name}（使用 --help 查看用法）`);
    }
    let value;
    if (eq >= 0) {
      value = arg.slice(eq + 1);
    } else {
      if (i + 1 >= argv.length) throw new PublishUsageError(`选项 --${name} 缺少取值`);
      value = argv[i + 1];
      i += 1;
    }
    if (typeof value !== "string" || value === "") throw new PublishUsageError(`选项 --${name} 取值不能为空`);
    flags[name] = value;
  }
  return flags;
}

/** 从环境变量解析发布 token；不接受命令行明文 token，错误消息不回显 token 值。 */
export function resolveToken({ env = process.env, tokenEnv = null } = {}) {
  if (tokenEnv !== null && tokenEnv !== undefined) {
    const name = String(tokenEnv).trim();
    if (name === "") throw new PublishUsageError("--token-env 取值不能为空");
    const value = typeof env[name] === "string" ? env[name].trim() : "";
    if (value === "") {
      throw new PublishError(
        `缺少 GitHub 凭证：环境变量 ${name} 未设置或为空（需要 contents:write 的发布 token；不接受命令行明文 token）`,
        PUBLISH_ERROR_CODES.TOKEN,
      );
    }
    return { token: value, envName: name };
  }
  for (const name of DEFAULT_TOKEN_ENV_NAMES) {
    const value = typeof env[name] === "string" ? env[name].trim() : "";
    if (value !== "") return { token: value, envName: name };
  }
  throw new PublishError(
    `缺少 GitHub 凭证：请设置环境变量 ${DEFAULT_TOKEN_ENV_NAMES.join("（或 ")}）为具有该仓库 contents:write 权限的发布 token（不接受命令行明文 token）`,
    PUBLISH_ERROR_CODES.TOKEN,
  );
}

export function printUsage(stream = process.stdout) {
  const lines = [
    "用法：node scripts/release/publish.mjs --version <X.Y.Z> [选项]",
    "  --version <X.Y.Z>      必需：严格稳定版本号（更新清单与草稿/公开 Release 的 tag 固定为 v<version>）",
    `  --release-dir <目录>   含 ${expectedPackageNames("0.0.0").join("、")}; 实际按版本生成文件名；默认为仓库根下 release/`,
    "  --notes-file <文件>    可选：发布说明正文文件（逐字作为新建草稿的 body；复用草稿不改正文）",
    "  --release-name <名称>  可选：Release 标题，默认 v<version>",
    "  --token-env <变量名>   可选：指定保存 GitHub 发布 token 的环境变量名；默认依次取 GITHUB_TOKEN、GH_TOKEN",
    "  --help                显示本帮助",
    `固定仓库：${REPOSITORY_SLUG}；流程：校验版本与本地三平台 zip → 生成 ${MANIFEST_ASSET_NAME} → 查发布状态（已公开即拒绝）→ 复用/创建草稿 → 上传四资产 → 远端重读大小/摘要/清单内容并确认仍为草稿 → 全部通过才公开一次。`,
    "退出码：0 成功（已公开）；1 失败（凭证、校验、上传、核对或公开失败）；2 用法错误。",
  ];
  stream.write(`${lines.join("\n")}\n`);
}

export function formatPublishSummary(result) {
  const lines = [
    `[publish] 已公开 ${result.tag}（Release id ${result.releaseId}，${result.draftReused ? "复用既有草稿" : "新建草稿"}）`,
    `[publish] 页面：https://github.com/${REPOSITORY_OWNER}/${REPOSITORY_NAME}/releases/tag/${encodeURIComponent(result.tag)}`,
    `[publish] 清单：${result.manifestPath}（${result.manifestSize} 字节，sha256=${result.manifestSha256}）`,
  ];
  for (const asset of result.assets) {
    lines.push(`[publish] 资产：${asset.name}  ${asset.size} bytes  sha256=${asset.sha256}`);
  }
  return `${lines.join("\n")}\n`;
}

/** CLI 入口（可注入依赖测试）。直接执行时由文件底部调用，使用 process.argv/env；import 不触发。 */
export async function runCli(argv, options = {}) {
  const env = options.env ?? process.env;
  const stdout = options.stdout ?? process.stdout;
  const stderr = options.stderr ?? process.stderr;
  const fetchImpl = options.fetchImpl ?? globalThis.fetch;
  const fileOps = options.fileOps ?? defaultFileOps;
  const recorder = options.recorder ?? null;
  const cwd = options.cwd ?? process.cwd();
  try {
    const flags = parseCliArgs(argv);
    if (flags.help) {
      printUsage(stdout);
      return PUBLISH_EXIT.OK;
    }
    if (!flags.version) {
      throw new PublishUsageError("缺少必需选项 --version <X.Y.Z>（使用 --help 查看用法）");
    }
    tagForVersion(flags.version);
    const scriptDir = path.dirname(fileURLToPath(import.meta.url));
    const repoRoot = path.resolve(scriptDir, "..", "..");
    const releaseDir = flags["release-dir"]
      ? path.resolve(cwd, flags["release-dir"])
      : path.join(repoRoot, "release");
    let notes = "";
    if (flags["notes-file"]) {
      const notesPath = path.resolve(cwd, flags["notes-file"]);
      try {
        notes = await fileOps.readFile(notesPath, "utf8");
      } catch (error) {
        throw new PublishError(`读取发布说明文件失败：${notesPath}（${errorMessage(error)}）`, PUBLISH_ERROR_CODES.NOTES_READ, { cause: error });
      }
      if (typeof notes !== "string") notes = String(notes);
    }
    let github = options.github ?? null;
    if (!github) {
      const resolved = resolveToken({ env, tokenEnv: flags["token-env"] ?? null });
      github = createGitHubClient({ token: resolved.token, fetchImpl, fileOps });
    }
    const result = await publishRelease({
      version: flags.version,
      releaseDir,
      notes,
      releaseName: flags["release-name"],
      github,
      fileOps,
      recorder,
    });
    stdout.write(formatPublishSummary(result));
    return PUBLISH_EXIT.OK;
  } catch (error) {
    const err = error instanceof PublishError ? error : new PublishError(errorMessage(error));
    stderr.write(`[publish] ${err.message}\n`);
    return err.exitCode ?? PUBLISH_EXIT.FAILURE;
  }
}

const invokedPath = process.argv[1] ? path.resolve(process.argv[1]) : "";
if (invokedPath === fileURLToPath(import.meta.url)) {
  runCli(process.argv.slice(2)).then((code) => {
    process.exitCode = code;
  });
}
