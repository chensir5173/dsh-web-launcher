#!/usr/bin/env node
// scripts/release/validate.mjs — 发布前置校验器（Node 20+，只用内置模块，零第三方依赖）。
// 校验内容：严格稳定 tag v<major>.<minor>.<patch> → 解析到提交 → Cargo.toml 版本 == 源码跟随版本
// （Cargo.lock、web/package.json、web/package-lock.json） == CHANGELOG.md 中唯一非空小节版本；
// 正文从 tag 对应提交的 CHANGELOG.md 原样提取（去掉首尾空白），不读取工作树、不让手工正文覆盖。
// CLI：node scripts/release/validate.mjs [--tag <tag>] [--repo <目录>] [--root <目录>]
//        [--expected-body-file <文件>] [--notes-out <文件>] [--help]
// 环境变量：RELEASE_TAG（其次 GITHUB_REF_NAME）、RELEASE_REPO / RELEASE_ROOT、GIT_BINARY。
import { spawnSync } from "node:child_process";
import { readFileSync, writeFileSync } from "node:fs";
import path from "node:path";
import process from "node:process";
import { fileURLToPath } from "node:url";

export const STRICT_STABLE_TAG_RE = /^v(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)$/;
export const STRICT_STABLE_VERSION_RE = /^(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)$/;
const PACKAGE_NAME = "dsh-web-launcher";
const DATE_RE = /^(\d{4})-(\d{2})-(\d{2})$/;
const DEFAULT_REPO_ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..", "..");
export const SOURCE_VERSION_FILES = Object.freeze(["Cargo.lock", "web/package.json", "web/package-lock.json"]);

export class ReleaseValidationError extends Error {
  constructor(code, message) {
    super(message);
    this.name = "ReleaseValidationError";
    this.code = code;
  }
}

export class ReleaseValidationUsageError extends Error {
  constructor(message) {
    super(message);
    this.name = "ReleaseValidationUsageError";
  }
}

function escapeRegExp(value) {
  return String(value).replace(/[.*+?^${}()|[\]\\]/g, "\\$&");
}

/** 严格稳定 tag：只能 v<major>.<minor>.<patch>（无前导零、无预发布后缀、无构建元数据、无 refs/ 前缀）。返回版本号。 */
export function parseStableTag(tag) {
  const base = "tag 必须是严格稳定版本 v<major>.<minor>.<patch>（三个非负整数、无前导零、无预发布后缀、无构建元数据）";
  if (typeof tag !== "string" || tag.length === 0) {
    throw new ReleaseValidationError("TAG_INVALID", `${base}；实际为空或非字符串：${JSON.stringify(tag)}`);
  }
  if (tag.includes("+")) {
    throw new ReleaseValidationError("TAG_INVALID", `${base}；拒绝构建元数据：${JSON.stringify(tag)}`);
  }
  if (tag.includes("-")) {
    throw new ReleaseValidationError("TAG_INVALID", `${base}；拒绝预发布后缀：${JSON.stringify(tag)}`);
  }
  const match = STRICT_STABLE_TAG_RE.exec(tag);
  if (!match) {
    throw new ReleaseValidationError("TAG_INVALID", `${base}：${JSON.stringify(tag)}`);
  }
  return `${match[1]}.${match[2]}.${match[3]}`;
}

/** 校验 YYYY-MM-DD 是否为真实存在的日历日期。 */
export function isRealCalendarDate(dateText) {
  if (typeof dateText !== "string") return false;
  const match = DATE_RE.exec(dateText);
  if (!match) return false;
  const year = Number.parseInt(match[1], 10);
  const month = Number.parseInt(match[2], 10);
  const day = Number.parseInt(match[3], 10);
  if (year < 1 || month < 1 || month > 12 || day < 1) return false;
  const leap = (year % 4 === 0 && year % 100 !== 0) || year % 400 === 0;
  const days = [31, leap ? 29 : 28, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31];
  return day <= days[month - 1];
}

/** 从 Cargo.toml 的 [package] 表读取 name 与 version（最小 TOML 解析，不依赖第三方包）。 */
export function parseCargoPackageVersion(manifestText) {
  if (typeof manifestText !== "string") {
    throw new ReleaseValidationError("CARGO_TOML_INVALID", "Cargo.toml 内容不是文本");
  }
  let inPackage = false;
  let name = null;
  let version = null;
  for (const rawLine of manifestText.split(/\r?\n/)) {
    const line = rawLine.trim();
    if (line.startsWith("[")) {
      inPackage = /^\[package\]\s*(?:#.*)?$/.test(line);
      continue;
    }
    if (!inPackage || line.length === 0 || line.startsWith("#")) continue;
    const nameMatch = /^name\s*=\s*"([^"]*)"\s*(?:#.*)?$/.exec(line);
    if (nameMatch) {
      name = nameMatch[1];
      continue;
    }
    const versionMatch = /^version\s*=\s*"([^"]*)"\s*(?:#.*)?$/.exec(line);
    if (versionMatch) version = versionMatch[1];
  }
  if (name === null || version === null) {
    throw new ReleaseValidationError("CARGO_TOML_INVALID", "Cargo.toml 缺少 [package] 的 name 或 version");
  }
  if (name !== PACKAGE_NAME) {
    throw new ReleaseValidationError("CARGO_TOML_INVALID", `Cargo.toml 的 [package].name 必须为 ${PACKAGE_NAME}，实际为 ${JSON.stringify(name)}`);
  }
  return { name, version };
}

/** 从 Cargo.lock 的 [[package]] 块读取 dsh-web-launcher 的 version。 */
export function parseCargoLockPackageVersion(lockText, packageName = PACKAGE_NAME) {
  if (typeof lockText !== "string") {
    throw new ReleaseValidationError("SOURCE_VERSION_MISSING", "Cargo.lock 内容不是文本");
  }
  const packages = [];
  let current = null;
  for (const rawLine of lockText.split(/\r?\n/)) {
    const line = rawLine.trim();
    if (/^\[\[package\]\]$/.test(line)) {
      if (current) packages.push(current);
      current = {};
      continue;
    }
    if (/^\[[^\]]+\]$/.test(line)) {
      if (current) packages.push(current);
      current = null;
      continue;
    }
    if (!current) continue;
    const nameMatch = /^name\s*=\s*"([^"]*)"$/.exec(line);
    if (nameMatch) {
      current.name = nameMatch[1];
      continue;
    }
    const versionMatch = /^version\s*=\s*"([^"]*)"$/.exec(line);
    if (versionMatch) current.version = versionMatch[1];
  }
  if (current) packages.push(current);
  const found = packages.filter((pkg) => pkg.name === packageName);
  if (found.length === 0) {
    throw new ReleaseValidationError("SOURCE_VERSION_MISSING", `Cargo.lock 缺少 ${packageName} 的 [[package]] 条目`);
  }
  if (found.length > 1) {
    throw new ReleaseValidationError("SOURCE_VERSION_INVALID", `Cargo.lock 中 ${packageName} 出现多个 package 条目`);
  }
  if (typeof found[0].version !== "string" || found[0].version.length === 0) {
    throw new ReleaseValidationError("SOURCE_VERSION_MISSING", `Cargo.lock 中 ${packageName} 缺少 version`);
  }
  return found[0].version;
}

function parseJsonObject(text, label) {
  let parsed;
  try {
    parsed = JSON.parse(text);
  } catch (err) {
    throw new ReleaseValidationError("SOURCE_VERSION_INVALID", `${label} 不是有效 JSON：${err instanceof Error ? err.message : String(err)}`);
  }
  if (parsed === null || typeof parsed !== "object" || Array.isArray(parsed)) {
    throw new ReleaseValidationError("SOURCE_VERSION_INVALID", `${label} 顶层必须是 JSON 对象`);
  }
  return parsed;
}

/** 读取 web/package.json 的 version 字段。 */
export function parseWebPackageVersion(jsonText) {
  const pkg = parseJsonObject(jsonText, "web/package.json");
  if (typeof pkg.version !== "string" || pkg.version.length === 0) {
    throw new ReleaseValidationError("SOURCE_VERSION_MISSING", "web/package.json 缺少 version");
  }
  return pkg.version;
}

/** 读取 web/package-lock.json 的顶层 version 与 packages[""] 的 version，二者都必须存在且一致。 */
export function parseWebPackageLockVersions(jsonText) {
  const lock = parseJsonObject(jsonText, "web/package-lock.json");
  if (typeof lock.version !== "string" || lock.version.length === 0) {
    throw new ReleaseValidationError("SOURCE_VERSION_MISSING", "web/package-lock.json 缺少顶层 version");
  }
  const root = lock.packages && typeof lock.packages === "object" ? lock.packages[""] : null;
  if (!root || typeof root !== "object" || typeof root.version !== "string" || root.version.length === 0) {
    throw new ReleaseValidationError("SOURCE_VERSION_MISSING", "web/package-lock.json 缺少 packages[\"\"].version");
  }
  return [
    { field: "version", actual: lock.version },
    { field: "packages[\"\"].version", actual: root.version },
  ];
}

/** 把 CHANGELOG.md 拆成行并记录每行在原文中的字符区间（保留原始 \r\n/\n 与内容，便于逐字提取）。 */
function splitLinesWithOffsets(text) {
  const lines = [];
  let position = 0;
  while (position < text.length) {
    const newline = text.indexOf("\n", position);
    const lineEnd = newline === -1 ? text.length : newline;
    const nextStart = newline === -1 ? text.length : newline + 1;
    const rawLine = text.slice(position, lineEnd);
    lines.push({ start: position, end: nextStart, text: rawLine.endsWith("\r") ? rawLine.slice(0, -1) : rawLine });
    position = nextStart;
  }
  return lines;
}

/** 判断一行是否为（围栏代码块之外的）二级标题，并返回标题文本。 */
function level2HeadingText(line, fenceState) {
  const fenceMatch = /^\s{0,3}(`{3,}|~{3,})/.exec(line);
  if (!fenceState.open) {
    if (fenceMatch) {
      fenceState.open = true;
      fenceState.char = fenceMatch[1][0];
      fenceState.len = fenceMatch[1].length;
      return null;
    }
    if (line.startsWith("## ") || line.startsWith("##\t")) {
      return line.slice(3).replace(/\s+$/, "");
    }
    return null;
  }
  if (fenceMatch && fenceMatch[1][0] === fenceState.char && fenceMatch[1].length >= fenceState.len) {
    const rest = line.slice(fenceMatch[0].length);
    if (/^\s*$/.test(rest)) fenceState.open = false;
  }
  return null;
}

/**
 * 从 CHANGELOG.md 原文提取指定版本的唯一小节。
 * 标题必须逐字为 `## [v<version>] - YYYY-MM-DD`（同版本出现多个候选即重复失败）。
 * 正文从标题下一行到下一个同级 `## ` 标题前（或文件末尾），rawBody 是提交原文的精确切片，
 * body 为 rawBody.trim()（发布用正文，保留标点与限制说明，不做其它改写）。
 */
export function extractChangelogSection(changelogText, version) {
  if (typeof changelogText !== "string") {
    throw new ReleaseValidationError("CHANGELOG_INVALID", "CHANGELOG.md 内容不是文本");
  }
  const lines = splitLinesWithOffsets(changelogText);
  const fenceState = { open: false, char: null, len: 0 };
  const headings = [];
  for (let i = 0; i < lines.length; i += 1) {
    const title = level2HeadingText(lines[i].text, fenceState);
    if (title === null) continue;
    const bracket = /^\[v([^\]]+)\](.*)$/.exec(title);
    headings.push({ index: i, title, bracketVersion: bracket ? bracket[1] : null });
  }
  const candidates = headings.filter((h) => h.bracketVersion === version);
  if (candidates.length === 0) {
    throw new ReleaseValidationError(
      "CHANGELOG_SECTION_MISSING",
      `CHANGELOG.md 缺少版本 v${version} 的唯一小节（应为 ## [v${version}] - YYYY-MM-DD）`,
    );
  }
  if (candidates.length > 1) {
    const where = candidates.map((c) => `第 ${c.index + 1} 行`).join("、");
    throw new ReleaseValidationError(
      "CHANGELOG_SECTION_DUPLICATE",
      `CHANGELOG.md 中版本 v${version} 出现多个候选小节（${candidates.length} 个：${where}）`,
    );
  }
  const candidate = candidates[0];
  const lineNumber = candidate.index + 1;
  const rawHeading = lines[candidate.index].text;
  const strictPrefix = `## [v${version}]`;
  if (!rawHeading.startsWith(strictPrefix)) {
    throw new ReleaseValidationError(
      "CHANGELOG_HEADING_INVALID",
      `CHANGELOG.md 第 ${lineNumber} 行标题格式无效：应为 ## [v${version}] - YYYY-MM-DD，实际为 ${JSON.stringify(rawHeading)}`,
    );
  }
  const afterVersion = rawHeading.slice(strictPrefix.length);
  const dateMatch = /^ - (\S+)$/.exec(afterVersion);
  if (!dateMatch) {
    const hasDateLike = /^ - /.test(afterVersion);
    throw new ReleaseValidationError(
      hasDateLike ? "CHANGELOG_DATE_INVALID" : "CHANGELOG_HEADING_INVALID",
      hasDateLike
        ? `CHANGELOG.md 第 ${lineNumber} 行日期格式无效：必须为 YYYY-MM-DD（四位年-两位月-两位日），实际为 ${JSON.stringify(afterVersion.slice(3))}`
        : `CHANGELOG.md 第 ${lineNumber} 行标题格式无效：应为 ## [v${version}] - YYYY-MM-DD，实际为 ${JSON.stringify(rawHeading)}`,
    );
  }
  const date = dateMatch[1];
  if (!DATE_RE.test(date) || !isRealCalendarDate(date)) {
    throw new ReleaseValidationError(
      "CHANGELOG_DATE_INVALID",
      `CHANGELOG.md 第 ${lineNumber} 行日期无效：必须为真实的 YYYY-MM-DD（四位年-两位月-两位日），实际为 ${JSON.stringify(date)}`,
    );
  }
  const nextHeading = headings.find((h) => h.index > candidate.index);
  const bodyStart = lines[candidate.index].end;
  const bodyEnd = nextHeading ? lines[nextHeading.index].start : changelogText.length;
  const rawBody = changelogText.slice(bodyStart, bodyEnd);
  const body = rawBody.trim();
  if (body.length === 0) {
    throw new ReleaseValidationError(
      "CHANGELOG_BODY_EMPTY",
      `CHANGELOG.md 版本 v${version} 的正文为空白（去掉首尾空白后为空）`,
    );
  }
  return { version, heading: rawHeading, headingLine: lineNumber, date, rawBody, body };
}

/** 提取发布用正文（已去首尾空白；与提交 CHANGELOG.md 小节逐字一致）。 */
export function extractReleaseNotes(changelogText, version) {
  return extractChangelogSection(changelogText, version).body;
}

/**
 * 生产 git 读取器。返回对象接口（可注入 validateRelease）：
 *   resolveTag(tag) -> { exists, commit, objectType }
 *   readFile(commit, filePath) -> { exists, content }
 *   headTags() -> string[]（指向 HEAD 的 tag）
 */
export function createGitReader({ repo, gitBinary = "git", spawn = spawnSync } = {}) {
  const repoDir = path.resolve(repo ?? DEFAULT_REPO_ROOT);
  let repoChecked = false;
  const run = (args) => {
    const result = spawn(gitBinary, ["-C", repoDir, ...args], { encoding: "utf8", stdio: ["ignore", "pipe", "pipe"] });
    if (result.error) {
      throw new ReleaseValidationError("GIT_ERROR", `无法运行 git（${gitBinary}）：${result.error.message}`);
    }
    return result;
  };
  const ensureRepo = () => {
    if (repoChecked) return;
    const result = run(["rev-parse", "--git-dir"]);
    if (result.status !== 0) {
      const detail = (result.stderr || "").trim() || `git 退出码 ${result.status}`;
      throw new ReleaseValidationError("GIT_ERROR", `无法读取 git 仓库 ${repoDir}：${detail}`);
    }
    repoChecked = true;
  };
  return {
    repo: repoDir,
    resolveTag(tag) {
      ensureRepo();
      const ref = `refs/tags/${tag}`;
      const refResult = run(["rev-parse", "--verify", "--quiet", ref]);
      if (refResult.status !== 0) return { exists: false, commit: null, objectType: null };
      const objectId = (refResult.stdout || "").trim();
      const typeResult = run(["cat-file", "-t", objectId]);
      if (typeResult.status !== 0) {
        throw new ReleaseValidationError("GIT_ERROR", `无法读取 tag ${tag} 指向的对象：${(typeResult.stderr || "").trim()}`);
      }
      const objectType = (typeResult.stdout || "").trim();
      if (objectType === "commit") return { exists: true, commit: objectId, objectType };
      if (objectType === "tag") {
        const peeled = run(["rev-parse", "--verify", "--quiet", `${ref}^{commit}`]);
        if (peeled.status === 0) return { exists: true, commit: (peeled.stdout || "").trim(), objectType };
        return { exists: true, commit: null, objectType };
      }
      return { exists: true, commit: null, objectType };
    },
    readFile(commit, filePath) {
      ensureRepo();
      const result = run(["cat-file", "blob", `${commit}:${filePath}`]);
      if (result.status !== 0) return { exists: false, content: null };
      return { exists: true, content: result.stdout };
    },
    headTags() {
      ensureRepo();
      const result = run(["tag", "--points-at", "HEAD"]);
      if (result.status !== 0) return [];
      return (result.stdout || "")
        .split(/\r?\n/)
        .map((line) => line.trim())
        .filter((line) => line.length > 0);
    },
  };
}

/** 未显式给出 --tag 时：要求 HEAD 恰好被打了一个 tag，否则明确失败（不猜最新版本）。 */
export function selectDefaultTag(git) {
  if (!git || typeof git.headTags !== "function") {
    throw new ReleaseValidationError("HEAD_TAG_MISSING", "无法确定当前 HEAD 的 tag：请传 --tag 或 RELEASE_TAG");
  }
  const tags = git.headTags();
  if (!tags || tags.length === 0) {
    throw new ReleaseValidationError("HEAD_TAG_MISSING", "当前 HEAD 未打 tag：请用 --tag <vX.Y.Z> 或 RELEASE_TAG 指定要校验的稳定 tag");
  }
  if (tags.length > 1) {
    throw new ReleaseValidationError("HEAD_TAG_AMBIGUOUS", `当前 HEAD 指向多个 tag（${tags.join("、")}），请用 --tag 指定要校验的稳定 tag`);
  }
  return tags[0];
}

function readBlob(git, commit, filePath, missingCode, missingMessage) {
  const result = git.readFile(commit, filePath);
  if (!result || result.exists !== true || typeof result.content !== "string") {
    throw new ReleaseValidationError(missingCode, missingMessage);
  }
  return result.content;
}

/** 源码跟随版本（Cargo.lock、web/package.json、web/package-lock.json）必须全部等于期望版本。 */
export function validateSourceVersions({ git, commit, version }) {
  const results = [];
  const cargoLock = readBlob(git, commit, "Cargo.lock", "SOURCE_VERSION_MISSING", "tag 对应提交缺少 Cargo.lock，无法核对源码跟随版本");
  results.push({ file: "Cargo.lock", field: `${PACKAGE_NAME}.version`, actual: parseCargoLockPackageVersion(cargoLock) });
  const webPackage = readBlob(git, commit, "web/package.json", "SOURCE_VERSION_MISSING", "tag 对应提交缺少 web/package.json，无法核对源码跟随版本");
  results.push({ file: "web/package.json", field: "version", actual: parseWebPackageVersion(webPackage) });
  const webLock = readBlob(git, commit, "web/package-lock.json", "SOURCE_VERSION_MISSING", "tag 对应提交缺少 web/package-lock.json，无法核对源码跟随版本");
  for (const entry of parseWebPackageLockVersions(webLock)) {
    results.push({ file: "web/package-lock.json", field: entry.field, actual: entry.actual });
  }
  const mismatches = results.filter((entry) => entry.actual !== version);
  if (mismatches.length > 0) {
    const detail = mismatches.map((entry) => `${entry.file}（${entry.field}）为 ${JSON.stringify(entry.actual)}`).join("；");
    throw new ReleaseValidationError(
      "SOURCE_VERSION_MISMATCH",
      `源码跟随版本不一致：tag/期望版本 ${version}，但 ${detail}`,
    );
  }
  return results;
}

/**
 * 执行完整发布前置校验。可注入 git 读取器（见 createGitReader 接口）与 repo 路径。
 * 成功返回 { tag, version, commit, date, sourceVersions, changelog, body }；失败抛 ReleaseValidationError。
 */
export function validateRelease({ tag, repo, git, expectedBody } = {}) {
  const reader = git ?? createGitReader({
    repo: repo ?? process.env.RELEASE_REPO ?? process.env.RELEASE_ROOT ?? DEFAULT_REPO_ROOT,
    gitBinary: process.env.GIT_BINARY || "git",
  });
  const resolvedTag = tag ?? selectDefaultTag(reader);
  const version = parseStableTag(resolvedTag);
  const tagInfo = reader.resolveTag(resolvedTag);
  if (!tagInfo || tagInfo.exists !== true) {
    throw new ReleaseValidationError("TAG_NOT_FOUND", `标签不存在或不是 tag 引用：refs/tags/${resolvedTag}（需要指向版本提交的稳定 tag）`);
  }
  if (!tagInfo.commit) {
    throw new ReleaseValidationError(
      "TAG_UNRESOLVABLE_COMMIT",
      `标签 ${resolvedTag} 指向 ${tagInfo.objectType ?? "非提交对象"}，无法解析为提交`,
    );
  }
  const commit = tagInfo.commit;
  const cargoToml = readBlob(reader, commit, "Cargo.toml", "CARGO_TOML_MISSING", "tag 对应提交缺少 Cargo.toml");
  const cargoPackage = parseCargoPackageVersion(cargoToml);
  if (!STRICT_STABLE_VERSION_RE.test(cargoPackage.version)) {
    throw new ReleaseValidationError(
      "CARGO_VERSION_INVALID",
      `Cargo.toml 的 [package].version 不是严格稳定版本：${JSON.stringify(cargoPackage.version)}`,
    );
  }
  if (cargoPackage.version !== version) {
    throw new ReleaseValidationError(
      "CARGO_VERSION_MISMATCH",
      `版本不一致：tag ${resolvedTag} 对应 ${version}，但 Cargo.toml 的 package.version 为 ${cargoPackage.version}`,
    );
  }
  const sourceVersions = validateSourceVersions({ git: reader, commit, version });
  const changelogText = readBlob(
    reader,
    commit,
    "CHANGELOG.md",
    "CHANGELOG_MISSING",
    `tag 对应提交缺少 CHANGELOG.md，无法提取版本 v${version} 的发布正文`,
  );
  const section = extractChangelogSection(changelogText, version);
  if (expectedBody !== undefined && expectedBody !== null) {
    if (typeof expectedBody !== "string") {
      throw new ReleaseValidationError("CHANGELOG_BODY_MISMATCH", "期望正文必须是字符串");
    }
    if (section.body !== expectedBody) {
      throw new ReleaseValidationError(
        "CHANGELOG_BODY_MISMATCH",
        `发布正文与提交 CHANGELOG.md 的版本 v${version} 小节正文不逐字相等（提交正文 ${section.body.length} 字符，期望正文 ${expectedBody.length} 字符）`,
      );
    }
  }
  return {
    tag: resolvedTag,
    version,
    commit,
    date: section.date,
    cargoVersion: cargoPackage.version,
    sourceVersions,
    changelog: section,
    body: section.body,
  };
}

function parseCliArgs(argv) {
  const flags = {};
  const valueFlags = new Set(["tag", "repo", "root", "expected-body-file", "notes-out"]);
  for (let i = 0; i < argv.length; i += 1) {
    const arg = argv[i];
    if (arg === "--help" || arg === "-h") {
      flags.help = true;
      continue;
    }
    if (!arg.startsWith("--")) throw new ReleaseValidationUsageError(`未知参数：${arg}`);
    const eq = arg.indexOf("=");
    const name = eq >= 0 ? arg.slice(2, eq) : arg.slice(2);
    if (!valueFlags.has(name)) throw new ReleaseValidationUsageError(`未知参数：--${name}`);
    let value;
    if (eq >= 0) {
      value = arg.slice(eq + 1);
    } else {
      if (i + 1 >= argv.length) throw new ReleaseValidationUsageError(`参数 --${name} 缺少取值`);
      value = argv[i + 1];
      i += 1;
    }
    if (value === "") throw new ReleaseValidationUsageError(`参数 --${name} 的取值不能为空`);
    flags[name] = value;
  }
  return flags;
}

function printUsage(write) {
  write([
    "用法：node scripts/release/validate.mjs [--tag <vX.Y.Z>] [--repo <目录>] [--root <目录>]",
    "  --tag <tag>  指定要校验的稳定 tag（缺省用 RELEASE_TAG / GITHUB_REF_NAME，或 HEAD 上唯一的 tag）",
    "  --repo <目录> 指定 git 仓库目录（别名 --root；也可用 RELEASE_REPO / RELEASE_ROOT）",
    "  --expected-body-file <文件>  断言该文件内容与提交中提取的发布正文逐字相等",
    "  --notes-out <文件>  把提交中提取的发布正文原样写出，供发布流程使用",
    "  --help  显示本帮助",
  ].join("\n"));
}

export function runCli(argv, { env = process.env, stdout = (line) => console.log(line), stderr = (line) => console.error(line) } = {}) {
  try {
    const flags = parseCliArgs(argv);
    if (flags.help) {
      printUsage(stdout);
      return 0;
    }
    // 未显式给出 tag 时由 validateRelease 用 HEAD 上唯一的 tag；没有或多个 tag 都明确失败，不猜版本。
    const tag = flags.tag ?? env.RELEASE_TAG ?? env.GITHUB_REF_NAME;
    const repo = flags.repo ?? flags.root ?? env.RELEASE_REPO ?? env.RELEASE_ROOT ?? DEFAULT_REPO_ROOT;
    let expectedBody;
    if (flags["expected-body-file"]) {
      try {
        expectedBody = readFileSync(flags["expected-body-file"], "utf8");
      } catch (err) {
        throw new ReleaseValidationError("BODY_FILE_ERROR", `无法读取 --expected-body-file：${err instanceof Error ? err.message : String(err)}`);
      }
    }
    const result = validateRelease({ tag, repo, expectedBody });
    if (flags["notes-out"]) {
      try {
        writeFileSync(flags["notes-out"], result.body, "utf8");
      } catch (err) {
        throw new ReleaseValidationError("NOTES_OUT_ERROR", `无法写出 --notes-out：${err instanceof Error ? err.message : String(err)}`);
      }
    }
    stdout("OK: 发布前置校验通过");
    stdout(`TAG: ${result.tag}`);
    stdout(`VERSION: ${result.version}`);
    stdout(`COMMIT: ${result.commit}`);
    stdout(`DATE: ${result.date}`);
    stdout("SOURCE_VERSIONS: " + result.sourceVersions.map((v) => `${v.file}:${v.field}=${v.actual}`).join(" "));
    stdout(`NOTES: ${result.body.length} 字符（提交 CHANGELOG.md 版本 v${result.version} 小节正文逐字提取）`);
    if (flags["notes-out"]) stdout(`NOTES_OUT: ${flags["notes-out"]}`);
    return 0;
  } catch (err) {
    if (err instanceof ReleaseValidationUsageError) {
      stderr(`[release-validate] 用法错误：${err.message}`);
      return 2;
    }
    if (err instanceof ReleaseValidationError) {
      stderr(`[release-validate] 校验失败（${err.code}）：${err.message}`);
      return 1;
    }
    stderr(`[release-validate] 校验异常：${err instanceof Error ? err.message : String(err)}`);
    return 1;
  }
}


const invokedPath = process.argv[1] ? path.resolve(process.argv[1]) : "";
if (invokedPath === fileURLToPath(import.meta.url)) {
  process.exitCode = runCli(process.argv.slice(2), { env: process.env });
}
