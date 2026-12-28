#!/usr/bin/env node
// scripts/release/package-contract.mjs — 发行包布局与 launcher-install.json 契约的唯一真相源。
// 导出纯函数供 Node 构建/校验脚本复用；并提供 CLI 供 bash / PowerShell 打包脚本调用，
// 避免平台标识、架构映射、zip 文件名、入口路径、归档清单与标记字段在这些脚本里各写一份。
import { readFileSync, writeFileSync } from "node:fs";
import path from "node:path";
import process from "node:process";
import { fileURLToPath } from "node:url";

export class PackageContractError extends Error {
  constructor(message) {
    super(message);
    this.name = "PackageContractError";
  }
}

export class PackageContractUsageError extends Error {
  constructor(message) {
    super(message);
    this.name = "PackageContractUsageError";
  }
}

export const INSTALL_MARKER_NAME = "launcher-install.json";
export const INSTALL_MARKER_SCHEMA_VERSION = 1;
export const PACKAGE_PREFIX = "dsh-web-launcher";
// 严格稳定版本：major.minor.patch，三个非负整数、无前导零、无预发布/构建元数据。
export const STRICT_STABLE_VERSION_RE = /^(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)$/;
export const PLATFORM_WINDOWS_X64 = "windows-x64";
export const PLATFORM_MACOS_X64 = "macos-x64";
export const PLATFORM_MACOS_ARM64 = "macos-arm64";

export function isStrictStableVersion(value) {
  return typeof value === "string" && STRICT_STABLE_VERSION_RE.test(value);
}

export function assertStrictStableVersion(value, label = "版本号") {
  if (!isStrictStableVersion(value)) {
    throw new PackageContractError(
      `${label}不是严格稳定版本：需要 major.minor.patch（三个非负整数、无前导零、无预发布或构建元数据），实际为 ${JSON.stringify(value)}`,
    );
  }
  return value;
}

// 安装根语义（与 src/update/delivery.rs 的 InstallExpectation/classify_install_root 一致）：
// - Windows 安装根是启动器所在的目录根；zip 根即该目录（exe、README.md、launcher-install.json）。
// - macOS 安装根是 `DSH Web Launcher.app` 应用包根；launcher-install.json 放在
//   `.app/Contents/Resources/` 内（bundle 根不能出现 Contents 之外的文件，否则 codesign 报
//   `unsealed contents present in the bundle root`），随应用包一起被拖进 Applications；zip 根另有 README.md。
// entrypoint 始终相对于安装根（Windows 为 `dsh-web-launcher.exe`，macOS 为 `Contents/MacOS/dsh-web-launcher`）。
const MACOS_APP_BUNDLE = "DSH Web Launcher.app";
const MACOS_EXECUTABLE_RELATIVE = "Contents/MacOS/dsh-web-launcher";
const MACOS_ENTRYPOINT = MACOS_EXECUTABLE_RELATIVE;
const MACOS_APP_ENTRYPOINT = `${MACOS_APP_BUNDLE}/${MACOS_EXECUTABLE_RELATIVE}`;
const MACOS_MARKER_RELATIVE = `Contents/Resources/${INSTALL_MARKER_NAME}`;
const MACOS_MARKER_ARCHIVE_PATH = `${MACOS_APP_BUNDLE}/${MACOS_MARKER_RELATIVE}`;
const WINDOWS_EXE = "dsh-web-launcher.exe";

const MACOS_ALLOWED_ENTRIES = Object.freeze([
  `${MACOS_APP_BUNDLE}/`,
  `${MACOS_APP_BUNDLE}/Contents/`,
  `${MACOS_APP_BUNDLE}/Contents/MacOS/`,
  MACOS_APP_ENTRYPOINT,
  `${MACOS_APP_BUNDLE}/Contents/Resources/`,
  `${MACOS_APP_BUNDLE}/Contents/Resources/AppIcon.icns`,
  `${MACOS_APP_BUNDLE}/Contents/Info.plist`,
  `${MACOS_APP_BUNDLE}/Contents/PkgInfo`,
  `${MACOS_APP_BUNDLE}/Contents/_CodeSignature/`,
  `${MACOS_APP_BUNDLE}/Contents/_CodeSignature/CodeResources`,
  `${MACOS_APP_BUNDLE}/Contents/_CodeSignature/CodeDirectory`,
  `${MACOS_APP_BUNDLE}/Contents/_CodeSignature/CodeRequirements`,
  `${MACOS_APP_BUNDLE}/Contents/_CodeSignature/CodeRequirements-1`,
  `${MACOS_APP_BUNDLE}/Contents/_CodeSignature/CodeSignature`,
  MACOS_MARKER_ARCHIVE_PATH,
  "README.md",
]);

const MACOS_REQUIRED_ENTRIES = Object.freeze([
  MACOS_APP_ENTRYPOINT,
  `${MACOS_APP_BUNDLE}/Contents/Info.plist`,
  `${MACOS_APP_BUNDLE}/Contents/PkgInfo`,
  `${MACOS_APP_BUNDLE}/Contents/Resources/AppIcon.icns`,
  MACOS_MARKER_ARCHIVE_PATH,
  "README.md",
]);

const WINDOWS_ALLOWED_ENTRIES = Object.freeze([WINDOWS_EXE, "README.md", INSTALL_MARKER_NAME]);
const WINDOWS_REQUIRED_ENTRIES = Object.freeze([WINDOWS_EXE, "README.md", INSTALL_MARKER_NAME]);

/** 三个受支持平台的不可变规范；平台标识与 src/update/release.rs 的 SUPPORTED_PLATFORMS 一致。 */
export const PLATFORM_SPECS = Object.freeze({
  [PLATFORM_WINDOWS_X64]: Object.freeze({
    platform: PLATFORM_WINDOWS_X64,
    os: "windows",
    arch: "x64",
    entrypoint: WINDOWS_EXE,
    executableRelative: WINDOWS_EXE,
    appBundle: null,
    markerRelative: INSTALL_MARKER_NAME,
    markerArchivePath: INSTALL_MARKER_NAME,
    entrypointArchivePath: WINDOWS_EXE,
    stagingSuffix: "",
    archiveRootEntries: Object.freeze([WINDOWS_EXE, "README.md", INSTALL_MARKER_NAME]),
    allowedEntries: WINDOWS_ALLOWED_ENTRIES,
    requiredEntries: WINDOWS_REQUIRED_ENTRIES,
  }),
  [PLATFORM_MACOS_X64]: Object.freeze({
    platform: PLATFORM_MACOS_X64,
    os: "macos",
    arch: "x64",
    entrypoint: MACOS_ENTRYPOINT,
    executableRelative: MACOS_EXECUTABLE_RELATIVE,
    appBundle: MACOS_APP_BUNDLE,
    markerRelative: MACOS_MARKER_RELATIVE,
    markerArchivePath: MACOS_MARKER_ARCHIVE_PATH,
    entrypointArchivePath: MACOS_APP_ENTRYPOINT,
    stagingSuffix: "-macos",
    archiveRootEntries: Object.freeze([`${MACOS_APP_BUNDLE}/`, "README.md"]),
    allowedEntries: MACOS_ALLOWED_ENTRIES,
    requiredEntries: MACOS_REQUIRED_ENTRIES,
  }),
  [PLATFORM_MACOS_ARM64]: Object.freeze({
    platform: PLATFORM_MACOS_ARM64,
    os: "macos",
    arch: "arm64",
    entrypoint: MACOS_ENTRYPOINT,
    executableRelative: MACOS_EXECUTABLE_RELATIVE,
    appBundle: MACOS_APP_BUNDLE,
    markerRelative: MACOS_MARKER_RELATIVE,
    markerArchivePath: MACOS_MARKER_ARCHIVE_PATH,
    entrypointArchivePath: MACOS_APP_ENTRYPOINT,
    stagingSuffix: "-macos",
    archiveRootEntries: Object.freeze([`${MACOS_APP_BUNDLE}/`, "README.md"]),
    allowedEntries: MACOS_ALLOWED_ENTRIES,
    requiredEntries: MACOS_REQUIRED_ENTRIES,
  }),
});

export const SUPPORTED_PLATFORMS = Object.freeze(Object.keys(PLATFORM_SPECS));

export function normalizeOs(os) {
  const value = String(os ?? "").trim().toLowerCase();
  if (["macos", "darwin", "osx", "mac"].includes(value)) return "macos";
  if (["windows", "win32", "win"].includes(value)) return "windows";
  throw new PackageContractError(`无法识别的操作系统：${JSON.stringify(os)}（仅支持 windows 与 macos）`);
}

/** 把 uname -m / process.arch / PROCESSOR_ARCHITECTURE 等归一化为 x64 或 arm64；未知架构直接拒绝。 */
export function normalizeArch(rawArch) {
  const raw = String(rawArch ?? "").trim().toLowerCase();
  if (["x64", "x86_64", "amd64"].includes(raw)) return "x64";
  if (["arm64", "aarch64"].includes(raw)) return "arm64";
  throw new PackageContractError(
    `无法识别的架构：${JSON.stringify(rawArch)}（仅支持 x64（别名 x86_64/amd64）与 arm64（别名 aarch64）；不会把未知架构当作 x64）`,
  );
}

/** 由操作系统与架构得到唯一平台标识；不支持的组合（如 windows-arm64）明确拒绝而不是标成 windows-x64。 */
export function platformFor(os, rawArch) {
  const normalizedOs = normalizeOs(os);
  const arch = normalizeArch(rawArch);
  const platform = `${normalizedOs}-${arch}`;
  if (!PLATFORM_SPECS[platform]) {
    throw new PackageContractError(
      `不支持的平台组合：${normalizedOs} / ${arch}（仅支持 ${SUPPORTED_PLATFORMS.join("、")}；禁止把 arm64 命名为 x64 或用其他架构冒充）`,
    );
  }
  return platform;
}

/** 当前运行宿主对应的平台标识（Node process.platform / process.arch）。 */
export function hostPlatform(platform = process.platform, arch = process.arch) {
  return platformFor(platform, arch);
}

export function getPlatformSpec(platform) {
  const spec = PLATFORM_SPECS[platform];
  if (!spec) {
    throw new PackageContractError(
      `不支持的平台标识：${JSON.stringify(platform)}（仅支持 ${SUPPORTED_PLATFORMS.join("、")}；win-x64 等非规范写法一律拒绝）`,
    );
  }
  return spec;
}

export function entrypointFor(platform) {
  return getPlatformSpec(platform).entrypoint;
}

export function archFor(platform) {
  return getPlatformSpec(platform).arch;
}

/** 期望的发行 zip 根条目（集合语义；目录条目是否显式出现在 zip 目录表中由打包器决定）。 */
export function expectedArchiveRootEntries(platform) {
  return [...getPlatformSpec(platform).archiveRootEntries];
}

/** 发行 zip 文件名：dsh-web-launcher-<version>-<platform>.zip。 */
export function packageFileName(version, platform) {
  assertStrictStableVersion(version, "发行版本号");
  getPlatformSpec(platform);
  return `${PACKAGE_PREFIX}-${version}-${platform}.zip`;
}

/** 打包暂存目录名：Windows 为 dsh-web-launcher-<version>，macOS 为 dsh-web-launcher-<version>-macos。 */
export function stagingDirName(version, platform) {
  assertStrictStableVersion(version, "发行版本号");
  const spec = getPlatformSpec(platform);
  return `${PACKAGE_PREFIX}-${version}${spec.stagingSuffix}`;
}

/** 生成 launcher-install.json 对象（固定字段与顺序）。 */
export function createInstallMarker({ version, platform }) {
  assertStrictStableVersion(version, "launcher-install.json 的 version");
  const spec = getPlatformSpec(platform);
  return {
    schemaVersion: INSTALL_MARKER_SCHEMA_VERSION,
    version,
    platform,
    arch: spec.arch,
    entrypoint: spec.entrypoint,
    managed: true,
  };
}

export function serializeInstallMarker(marker) {
  const valid = validateInstallMarkerObject(marker);
  return `${JSON.stringify(valid, null, 2)}\n`;
}

export function validateInstallMarkerObject(value) {
  if (value === null || typeof value !== "object" || Array.isArray(value)) {
    throw new PackageContractError("launcher-install.json 顶层必须是 JSON 对象");
  }
  const expectedKeys = ["schemaVersion", "version", "platform", "arch", "entrypoint", "managed"];
  const keys = Object.keys(value);
  const missing = expectedKeys.filter((key) => !Object.prototype.hasOwnProperty.call(value, key));
  if (missing.length > 0) {
    throw new PackageContractError(`launcher-install.json 缺少字段：${missing.join("、")}`);
  }
  const unknown = keys.filter((key) => !expectedKeys.includes(key));
  if (unknown.length > 0) {
    throw new PackageContractError(`launcher-install.json 包含未知字段：${unknown.join("、")}`);
  }
  if (value.schemaVersion !== INSTALL_MARKER_SCHEMA_VERSION) {
    throw new PackageContractError(
      `launcher-install.json 的 schemaVersion 必须为 ${INSTALL_MARKER_SCHEMA_VERSION}，实际为 ${JSON.stringify(value.schemaVersion)}`,
    );
  }
  assertStrictStableVersion(value.version, "launcher-install.json 的 version");
  const spec = getPlatformSpec(value.platform);
  if (value.arch !== spec.arch) {
    throw new PackageContractError(
      `launcher-install.json 的 arch 与平台不一致：平台 ${value.platform} 需要 ${spec.arch}，实际为 ${JSON.stringify(value.arch)}`,
    );
  }
  if (value.entrypoint !== spec.entrypoint) {
    throw new PackageContractError(
      `launcher-install.json 的 entrypoint 与平台布局不一致：平台 ${value.platform} 需要 ${JSON.stringify(spec.entrypoint)}，实际为 ${JSON.stringify(value.entrypoint)}`,
    );
  }
  if (value.managed !== true) {
    throw new PackageContractError("launcher-install.json 的 managed 必须为 true");
  }
  return {
    schemaVersion: INSTALL_MARKER_SCHEMA_VERSION,
    version: value.version,
    platform: value.platform,
    arch: spec.arch,
    entrypoint: spec.entrypoint,
    managed: true,
  };
}

/** 解析并严格校验 launcher-install.json 文本（不可信输入：拒绝未知/缺失字段与错误类型）。 */
export function parseInstallMarker(text) {
  if (typeof text !== "string") throw new PackageContractError("launcher-install.json 内容必须是文本");
  let parsed;
  try {
    parsed = JSON.parse(text);
  } catch (err) {
    throw new PackageContractError(`launcher-install.json 不是有效 JSON：${err instanceof Error ? err.message : String(err)}`);
  }
  return validateInstallMarkerObject(parsed);
}

/** 校验 zip 条目清单：仅允许受管布局的根与 .app 内容，必须包含全部必需文件，拒绝逃逸/重复/多余条目。 */
export function validateArchiveEntries(platform, entries) {
  const spec = getPlatformSpec(platform);
  if (!Array.isArray(entries) || entries.length === 0) {
    throw new PackageContractError("发行 zip 条目清单为空或不是数组");
  }
  const seenKeys = new Set();
  const unexpected = [];
  for (const entry of entries) {
    if (typeof entry !== "string" || entry.length === 0) {
      throw new PackageContractError("发行 zip 条目包含空名称或非字符串");
    }
    if (/[\u0000-\u001f\u007f]/.test(entry)) {
      throw new PackageContractError(`发行 zip 条目包含控制字符：${JSON.stringify(entry)}`);
    }
    if (entry.startsWith("/") || entry.includes("\\") || /^[A-Za-z]:/.test(entry)) {
      throw new PackageContractError(`发行 zip 条目包含非法路径：${JSON.stringify(entry)}`);
    }
    const segments = entry.split("/");
    if (entry.endsWith("/")) segments.pop();
    if (segments.length === 0 || segments.some((segment) => segment === "" || segment === "." || segment === "..")) {
      throw new PackageContractError(`发行 zip 条目包含路径逃逸或无效段：${JSON.stringify(entry)}`);
    }
    const duplicateKey = entry.endsWith("/") ? entry.slice(0, -1) : entry;
    if (seenKeys.has(duplicateKey)) {
      throw new PackageContractError(`发行 zip 条目重复：${entry}`);
    }
    seenKeys.add(duplicateKey);
    if (!spec.allowedEntries.includes(entry)) unexpected.push(entry);
  }
  if (unexpected.length > 0) {
    throw new PackageContractError(`发行 zip 包含未允许的条目：${unexpected.join(", ")}`);
  }
  const missing = spec.requiredEntries.filter((required) => !entries.includes(required));
  if (missing.length > 0) {
    throw new PackageContractError(`发行 zip 缺少必需条目：${missing.join(", ")}`);
  }
  return { platform, entries: [...entries] };
}

/** 同时校验 zip 条目清单与安装根内的 launcher-install.json（Windows 在 zip 根，macOS 在 .app/Contents/Resources/），确保标记与平台/版本/入口一致。 */
export function validatePackagedInstall({ platform, version, entries, markerText }) {
  assertStrictStableVersion(version, "期望的发行版本号");
  const spec = getPlatformSpec(platform);
  validateArchiveEntries(platform, entries);
  const marker = parseInstallMarker(markerText);
  if (marker.version !== version) {
    throw new PackageContractError(
      `launcher-install.json 的 version 与期望版本不一致：期望 ${version}，实际 ${marker.version}`,
    );
  }
  if (marker.platform !== platform) {
    throw new PackageContractError(
      `launcher-install.json 的 platform 与期望平台不一致：期望 ${platform}，实际 ${marker.platform}`,
    );
  }
  if (!entries.includes(spec.entrypointArchivePath)) {
    throw new PackageContractError(`发行 zip 缺少 launcher-install.json 声明的入口：${spec.entrypointArchivePath}`);
  }
  return marker;
}

/** 把 lipo/uname 报告的架构与目标平台比对；多架构（universal）或错配都拒绝，禁止把 arm64 标作 x64。 */
export function assertBinaryArchMatchesPlatform(platform, rawArch) {
  const spec = getPlatformSpec(platform);
  const tokens = String(rawArch ?? "").trim().split(/\s+/).filter(Boolean);
  if (tokens.length !== 1) {
    throw new PackageContractError(
      `无法核对二进制架构：期望单一架构，实际 lipo/架构报告为 ${JSON.stringify(rawArch)}；禁止把 arm64 包命名为 x64`,
    );
  }
  const actual = normalizeArch(tokens[0]);
  if (actual !== spec.arch) {
    throw new PackageContractError(
      `二进制架构与发行平台不一致：实际为 ${actual}，平台 ${platform} 需要 ${spec.arch}；禁止把 ${actual} 包命名为 ${platform}`,
    );
  }
  return actual;
}

/** 供测试与文档使用的归档布局快照（深拷贝，避免调用方改到内部常量）。 */
export function archiveLayout(platform) {
  const spec = getPlatformSpec(platform);
  return {
    platform: spec.platform,
    os: spec.os,
    arch: spec.arch,
    entrypoint: spec.entrypoint,
    executableRelative: spec.executableRelative,
    appBundle: spec.appBundle,
    markerRelative: spec.markerRelative,
    markerArchivePath: spec.markerArchivePath,
    entrypointArchivePath: spec.entrypointArchivePath,
    stagingSuffix: spec.stagingSuffix,
    archiveRootEntries: [...spec.archiveRootEntries],
    allowedEntries: [...spec.allowedEntries],
    requiredEntries: [...spec.requiredEntries],
  };
}

function parseCliArgs(argv) {
  if (argv.length === 0) {
    throw new PackageContractUsageError("缺少子命令；使用 --help 查看用法");
  }
  const command = argv[0];
  const flags = {};
  for (let i = 1; i < argv.length; i += 1) {
    const arg = argv[i];
    if (arg === "--help" || arg === "-h") {
      flags.help = "1";
      continue;
    }
    if (!arg.startsWith("--")) {
      throw new PackageContractUsageError(`未知参数：${arg}`);
    }
    const eq = arg.indexOf("=");
    const name = eq >= 0 ? arg.slice(2, eq) : arg.slice(2);
    let value;
    if (eq >= 0) {
      value = arg.slice(eq + 1);
    } else {
      if (i + 1 >= argv.length) throw new PackageContractUsageError(`参数 --${name} 缺少取值`);
      value = argv[i + 1];
      i += 1;
    }
    flags[name] = value;
  }
  return { command, flags };
}

function requireFlag(flags, name) {
  const value = flags[name];
  if (typeof value !== "string" || value === "") {
    throw new PackageContractUsageError(`缺少必需参数 --${name}`);
  }
  return value;
}

function printUsage() {
  const lines = [
    "用法：node scripts/release/package-contract.mjs <子命令> [选项]",
    "  platform --os <windows|macos> --arch <x64|x86_64|arm64|aarch64|amd64>  输出平台标识",
    "  field --platform <平台> --name <platform|os|arch|entrypoint|executableRelative|appBundle|markerRelative|markerArchivePath|entrypointArchivePath|stagingSuffix>  输出字段",
    "  marker-name  输出根标记文件名 launcher-install.json",
    "  package-name --version <X.Y.Z> --platform <平台>  输出发行 zip 文件名",
    "  staging-dir-name --version <X.Y.Z> --platform <平台>  输出打包暂存目录名",
    "  write-marker --version <X.Y.Z> --platform <平台> --out <文件>  写入 launcher-install.json",
    "  verify-archive --platform <平台> --version <X.Y.Z> --entries-file <文件> --marker-file <文件>  校验 zip 清单",
    "  verify-binary-arch --platform <平台> --raw <lipo/架构输出>  校验二进制架构与平台一致",
    "  --help  显示本帮助",
  ];
  console.log(lines.join("\n"));
}

function runCli(argv) {
  if (argv.length === 0) {
    throw new PackageContractUsageError("缺少子命令；使用 --help 查看用法");
  }
  if (argv.includes("--help") || argv.includes("-h")) {
    printUsage();
    return 0;
  }
  const { command, flags } = parseCliArgs(argv);
  if (command === "platform") {
    console.log(platformFor(requireFlag(flags, "os"), requireFlag(flags, "arch")));
    return 0;
  }
  if (command === "field") {
    const spec = getPlatformSpec(requireFlag(flags, "platform"));
    const name = requireFlag(flags, "name");
    const allowed = [
      "platform",
      "os",
      "arch",
      "entrypoint",
      "executableRelative",
      "appBundle",
      "markerRelative",
      "markerArchivePath",
      "entrypointArchivePath",
      "stagingSuffix",
    ];
    if (!allowed.includes(name)) {
      throw new PackageContractUsageError(`field 的 --name 只能是 ${allowed.join("、")}`);
    }
    if (spec[name] === null) {
      throw new PackageContractError(`平台 ${spec.platform} 没有字段 ${name}`);
    }
    console.log(spec[name]);
    return 0;
  }
  if (command === "marker-name") {
    console.log(INSTALL_MARKER_NAME);
    return 0;
  }
  if (command === "package-name") {
    console.log(packageFileName(requireFlag(flags, "version"), requireFlag(flags, "platform")));
    return 0;
  }
  if (command === "staging-dir-name") {
    console.log(stagingDirName(requireFlag(flags, "version"), requireFlag(flags, "platform")));
    return 0;
  }
  if (command === "write-marker") {
    const version = requireFlag(flags, "version");
    const platform = requireFlag(flags, "platform");
    const out = requireFlag(flags, "out");
    const text = serializeInstallMarker(createInstallMarker({ version, platform }));
    writeFileSync(out, text, "utf8");
    return 0;
  }
  if (command === "verify-archive") {
    const platform = requireFlag(flags, "platform");
    const version = requireFlag(flags, "version");
    const entriesFile = requireFlag(flags, "entries-file");
    const markerFile = requireFlag(flags, "marker-file");
    const entriesText = readFileSync(entriesFile, "utf8");
    const entries = entriesText.split(/\r?\n/).filter((line) => line.length > 0);
    const markerText = readFileSync(markerFile, "utf8");
    const marker = validatePackagedInstall({ platform, version, entries, markerText });
    console.log(`OK: ${marker.platform} ${marker.version} ${marker.entrypoint}`);
    return 0;
  }
  if (command === "verify-binary-arch") {
    const platform = requireFlag(flags, "platform");
    const raw = requireFlag(flags, "raw");
    console.log(assertBinaryArchMatchesPlatform(platform, raw));
    return 0;
  }
  throw new PackageContractUsageError(`未知子命令：${command}（使用 --help 查看用法）`);
}

const invokedPath = process.argv[1] ? path.resolve(process.argv[1]) : "";
if (invokedPath === fileURLToPath(import.meta.url)) {
  try {
    process.exitCode = runCli(process.argv.slice(2));
  } catch (err) {
    if (err instanceof PackageContractUsageError) {
      console.error(`[package-contract] ${err.message}`);
      process.exitCode = 2;
    } else {
      console.error(`[package-contract] ${err instanceof Error ? err.message : String(err)}`);
      process.exitCode = 1;
    }
  }
}
