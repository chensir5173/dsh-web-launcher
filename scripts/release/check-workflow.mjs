#!/usr/bin/env node
// scripts/release/check-workflow.mjs — CR-05 发布 workflow 静态门禁（Node 内置模块，零第三方依赖）。
//
// 校验 .github/workflows/release.yml 是否满足发布计划 CR-05 的硬门禁：
//   - 仅通过 push tags 触发（tags 过滤 v*），非稳定 tag 由 validate 步骤（scripts/release/validate.mjs）拒绝后阻断后续 job；
//   - 顶层与所有非 publish job 只读权限；仅 publish job 有 contents: write 且只有它使用 secrets.GITHUB_TOKEN；
//   - validate 步骤：从 github.ref_name 取 tag，调用 validate.mjs 并上传 release-notes artifact；
//   - test job 运行 cargo test 与 node --test，且在 validate 之后；
//   - build job 使用三平台原生矩阵（windows-x64 / macos-x64 / macos-arm64），runner 标签与架构一致，
//     启动时以 uname -m / PROCESSOR_ARCHITECTURE 断言实际架构，调用 scripts/build-release.mjs 并上传平台 zip；
//   - publish job 依赖 validate、test、build 全部门禁，先下载三平台 package-* artifact 与 release-notes，
//     再只经 scripts/release/publish.mjs 完成草稿→远端核对→一次性公开（禁止 gh release/curl 直连）；
//   - 所有 actions 固定到完整 40 位 commit SHA，且与已知固定值一致。
//
// 用法：node scripts/release/check-workflow.mjs [--workflow <file>] [--repo <dir>] [--help]
// 退出码：0 通过；1 校验失败（读取/解析/门禁）；2 用法错误。

import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

export const STRICT_STABLE_TAG_RE = /^v(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)$/;
export const WORKFLOW_TAG_FILTER = "v*";
export const REQUIRED_JOBS = Object.freeze(["validate", "test", "build", "publish"]);
export const REQUIRED_PLATFORMS = Object.freeze(["windows-x64", "macos-x64", "macos-arm64"]);
export const PINNED_ACTION_COMMITS = Object.freeze({
  "actions/checkout": "11bd71901bbe5b1630ceea73d27597364c9af683",
  "actions/setup-node": "49933ea5288caeca8642d1e84afbd3f7d6820020",
  "actions/upload-artifact": "ea165f8d65b6e75b540449e92b4886f43607fa02",
  "actions/download-artifact": "d3f86a106a0bac45b974a628896c90dbdf5c8093",
});

export const WORKFLOW_ERROR_CODES = Object.freeze({
  WORKFLOW_READ_FAILED: "WORKFLOW_READ_FAILED",
  YAML_PARSE: "YAML_PARSE",
  TRIGGER_INVALID: "TRIGGER_INVALID",
  PERMISSIONS_MISSING: "PERMISSIONS_MISSING",
  PERMISSIONS_UNSAFE: "PERMISSIONS_UNSAFE",
  PUBLISH_PERMISSIONS_INVALID: "PUBLISH_PERMISSIONS_INVALID",
  JOB_INVALID: "JOB_INVALID",
  JOB_MISSING: "JOB_MISSING",
  JOB_NEEDS_INVALID: "JOB_NEEDS_INVALID",
  JOB_ORDER_INVALID: "JOB_ORDER_INVALID",
  ACTION_NOT_PINNED: "ACTION_NOT_PINNED",
  PUBLISH_TOKEN_MISSING: "PUBLISH_TOKEN_MISSING",
  PUBLISH_TOKEN_LEAK: "PUBLISH_TOKEN_LEAK",
  VALIDATE_STEP_MISSING: "VALIDATE_STEP_MISSING",
  VALIDATE_STEP_INVALID: "VALIDATE_STEP_INVALID",
  VALIDATE_TAG_INVALID: "VALIDATE_TAG_INVALID",
  VALIDATE_NOTES_ARTIFACT_MISSING: "VALIDATE_NOTES_ARTIFACT_MISSING",
  TEST_STEP_MISSING: "TEST_STEP_MISSING",
  BUILD_MATRIX_INVALID: "BUILD_MATRIX_INVALID",
  BUILD_PLATFORM_MISSING: "BUILD_PLATFORM_MISSING",
  BUILD_PLATFORM_UNKNOWN: "BUILD_PLATFORM_UNKNOWN",
  BUILD_RUNNER_INVALID: "BUILD_RUNNER_INVALID",
  BUILD_ARCH_ASSERT_MISSING: "BUILD_ARCH_ASSERT_MISSING",
  BUILD_SCRIPT_MISSING: "BUILD_SCRIPT_MISSING",
  BUILD_ARTIFACT_INVALID: "BUILD_ARTIFACT_INVALID",
  PUBLISH_NEEDS_INVALID: "PUBLISH_NEEDS_INVALID",
  PUBLISH_STEP_MISSING: "PUBLISH_STEP_MISSING",
  PUBLISH_STEP_INVALID: "PUBLISH_STEP_INVALID",
  PUBLISH_ARTIFACT_MISSING: "PUBLISH_ARTIFACT_MISSING",
  PUBLISH_DIRECT_API: "PUBLISH_DIRECT_API",
  PUBLISH_STEP_ORDER_INVALID: "PUBLISH_STEP_ORDER_INVALID",
});

export class WorkflowCheckError extends Error {
  constructor(code, message) {
    super(message);
    this.name = "WorkflowCheckError";
    this.code = code;
  }
}

export class WorkflowCheckUsageError extends Error {
  constructor(message) {
    super(message);
    this.name = "WorkflowCheckUsageError";
    this.code = "USAGE";
  }
}

function fail(code, message) {
  throw new WorkflowCheckError(code, message);
}

function isPlainObject(value) {
  return value !== null && typeof value === "object" && !Array.isArray(value);
}

function asArray(value) {
  if (value === undefined || value === null) return [];
  return Array.isArray(value) ? value : [value];
}

// ============================ mini YAML（GitHub Actions 工作流子集） ============================

function tokenizeYaml(text) {
  const rawLines = text.replace(/^\uFEFF/, "").split(/\r?\n/);
  const lines = [];
  for (let i = 0; i < rawLines.length; i += 1) {
    const raw = rawLines[i];
    if (/^\s*$/.test(raw)) continue;
    const indentMatch = raw.match(/^ */);
    const indent = indentMatch ? indentMatch[0].length : 0;
    const content = raw.slice(indent);
    if (content.startsWith("#")) continue;
    lines.push({ indent, content, raw, lineNo: i + 1 });
  }
  return lines;
}

function isSequenceItem(content) {
  return content === "-" || content.startsWith("- ");
}

function findKeySeparator(content) {
  let quote = null;
  for (let i = 0; i < content.length; i += 1) {
    const ch = content[i];
    if (quote) {
      if (ch === quote) quote = null;
      continue;
    }
    if (ch === '"' || ch === "'") {
      quote = ch;
      continue;
    }
    if (ch === ":") {
      const next = content[i + 1];
      if (next === undefined || /\s/.test(next)) return i;
    }
  }
  return -1;
}

function parseKeyToken(raw) {
  const t = raw.trim();
  if (t.length >= 2 && ((t.startsWith('"') && t.endsWith('"')) || (t.startsWith("'") && t.endsWith("'")))) {
    return t.slice(1, -1);
  }
  return t;
}

function splitFlowItems(inner) {
  const items = [];
  let current = "";
  let quote = null;
  for (const ch of inner) {
    if (quote) {
      current += ch;
      if (ch === quote) quote = null;
      continue;
    }
    if (ch === '"' || ch === "'") {
      quote = ch;
      current += ch;
      continue;
    }
    if (ch === ",") {
      items.push(current.trim());
      current = "";
      continue;
    }
    current += ch;
  }
  if (current.trim() !== "") items.push(current.trim());
  return items;
}

function stripInlineComment(token) {
  let quote = null;
  for (let i = 0; i < token.length; i += 1) {
    const ch = token[i];
    if (quote) {
      if (ch === quote) quote = null;
      continue;
    }
    if (ch === '"' || ch === "'") {
      quote = ch;
      continue;
    }
    if (ch === "#" && (i === 0 || /\s/.test(token[i - 1]))) return token.slice(0, i).trimEnd();
  }
  return token;
}

function parseScalarValue(token) {
  const t = stripInlineComment(token).trim();
  if (t === "") return "";
  if (t.length >= 2 && t.startsWith('"') && t.endsWith('"')) {
    try {
      return JSON.parse(t);
    } catch {
      return t.slice(1, -1);
    }
  }
  if (t.length >= 2 && t.startsWith("'") && t.endsWith("'")) {
    return t.slice(1, -1).replace(/''/g, "'");
  }
  if (t.startsWith("[") && t.endsWith("]")) {
    const inner = t.slice(1, -1).trim();
    if (inner === "") return [];
    return splitFlowItems(inner).map((item) => parseScalarValue(item));
  }
  if (t.startsWith("[")) throw new WorkflowCheckError(WORKFLOW_ERROR_CODES.YAML_PARSE, `未闭合的 flow 序列：${t}`);
  if (t.startsWith("{") && t !== "{}") throw new WorkflowCheckError(WORKFLOW_ERROR_CODES.YAML_PARSE, `不支持的 flow 映射：${t}`);
  if (t === "{}") return {};
  if (t === "true") return true;
  if (t === "false") return false;
  if (t === "null" || t === "~") return null;
  if (/^-?\d+$/.test(t)) return Number(t);
  return t;
}

function isBlockScalarToken(rest) {
  return /^[|>][+-]?$/.test(rest);
}

function parseBlockScalar(state, parentIndent, token) {
  const collected = [];
  let baseIndent = null;
  while (state.pos < state.lines.length) {
    const line = state.lines[state.pos];
    if (line.indent <= parentIndent) break;
    if (baseIndent === null) baseIndent = line.indent;
    const cut = Math.min(baseIndent, line.indent);
    collected.push(line.raw.slice(cut));
    state.pos += 1;
  }
  let text = collected.join("\n");
  if (!token.includes("-")) text += "\n";
  return text;
}

function parseBlock(state, indentHint) {
  const line = state.lines[state.pos];
  if (!line) fail(WORKFLOW_ERROR_CODES.YAML_PARSE, `${state.sourceName} 在期望子块的位置意外结束`);
  if (isSequenceItem(line.content)) return parseSequence(state, line.indent);
  return parseMapping(state, line.indent);
}

function parseMapping(state, indent, firstContent = null) {
  const result = {};
  const consumePair = (content, lineNo) => {
    const sep = findKeySeparator(content);
    if (sep === -1) fail(WORKFLOW_ERROR_CODES.YAML_PARSE, `${state.sourceName} 第 ${lineNo ?? "?"} 行无法解析键值：${content}`);
    const key = parseKeyToken(content.slice(0, sep));
    const rest = content.slice(sep + 1).trim();
    if (rest === "") {
      const next = state.lines[state.pos];
      if (next && next.indent > indent) {
        result[key] = parseBlock(state, next.indent);
      } else if (next && next.indent === indent && isSequenceItem(next.content)) {
        result[key] = parseSequence(state, next.indent);
      } else {
        result[key] = null;
      }
    } else if (isBlockScalarToken(rest)) {
      result[key] = parseBlockScalar(state, indent, rest);
    } else {
      result[key] = parseScalarValue(rest);
    }
  };
  if (firstContent !== null) consumePair(firstContent, null);
  while (state.pos < state.lines.length) {
    const line = state.lines[state.pos];
    if (line.indent < indent) break;
    if (line.indent > indent) fail(WORKFLOW_ERROR_CODES.YAML_PARSE, `${state.sourceName} 第 ${line.lineNo} 行缩进异常（期望 ${indent}，实际 ${line.indent}）：${line.content}`);
    if (isSequenceItem(line.content)) break;
    state.pos += 1;
    consumePair(line.content, line.lineNo);
  }
  return result;
}

function parseSequence(state, indent) {
  const result = [];
  while (state.pos < state.lines.length) {
    const line = state.lines[state.pos];
    if (line.indent < indent) break;
    if (line.indent > indent) fail(WORKFLOW_ERROR_CODES.YAML_PARSE, `${state.sourceName} 第 ${line.lineNo} 行缩进异常（期望 ${indent}，实际 ${line.indent}）：${line.content}`);
    if (!isSequenceItem(line.content)) break;
    state.pos += 1;
    const prefix = line.content.match(/^-\s+/);
    if (!prefix) {
      const next = state.lines[state.pos];
      if (next && next.indent > indent) result.push(parseBlock(state, next.indent));
      else result.push(null);
      continue;
    }
    const rest = line.content.slice(prefix[0].length);
    if (isBlockScalarToken(rest)) {
      result.push(parseBlockScalar(state, indent, rest));
    } else if (findKeySeparator(rest) !== -1) {
      const itemIndent = line.indent + prefix[0].length;
      result.push(parseMapping(state, itemIndent, rest));
    } else {
      result.push(parseScalarValue(rest));
    }
  }
  return result;
}

/** 解析 workflow YAML 文本（仅支持本仓库发布 workflow 所用的 YAML 子集）。 */
export function parseWorkflowYaml(text, sourceName = "release.yml") {
  if (typeof text !== "string") fail(WORKFLOW_ERROR_CODES.YAML_PARSE, `${sourceName} 内容必须为字符串`);
  const lines = tokenizeYaml(text);
  if (lines.length === 0) fail(WORKFLOW_ERROR_CODES.YAML_PARSE, `${sourceName} 为空`);
  const state = { lines, pos: 0, sourceName };
  const value = parseBlock(state, lines[0].indent);
  if (state.pos < lines.length) {
    const line = lines[state.pos];
    fail(WORKFLOW_ERROR_CODES.YAML_PARSE, `${sourceName} 第 ${line.lineNo} 行无法归入结构（缩进 ${line.indent}）：${line.content}`);
  }
  if (!isPlainObject(value)) fail(WORKFLOW_ERROR_CODES.YAML_PARSE, `${sourceName} 顶层必须是映射（name/on/permissions/jobs）`);
  return value;
}

// ============================ 校验辅助 ============================

const ALLOWED_PERMISSION_KEYS = new Set([
  "actions", "attestations", "checks", "contents", "deployments", "discussions", "id-token",
  "issues", "models", "packages", "pages", "pull-requests", "repository-projects",
  "security-events", "statuses",
]);

const SECRET_REF_RE = /secrets\.[A-Za-z_][A-Za-z0-9_]*/g;

function collectStrings(value, pathName, out) {
  if (typeof value === "string") {
    out.push({ path: pathName, text: value });
  } else if (Array.isArray(value)) {
    value.forEach((item, index) => collectStrings(item, `${pathName}[${index}]`, out));
  } else if (isPlainObject(value)) {
    for (const [k, v] of Object.entries(value)) collectStrings(v, pathName ? `${pathName}.${k}` : k, out);
  }
}

function secretRefsIn(value) {
  const strings = [];
  collectStrings(value, "", strings);
  const refs = [];
  for (const entry of strings) {
    for (const match of entry.text.matchAll(SECRET_REF_RE)) {
      const ref = match[0];
      if (!refs.includes(ref)) refs.push(ref);
    }
  }
  return refs;
}

function stepsOf(job, jobName) {
  if (!Array.isArray(job.steps) || job.steps.length === 0) fail(WORKFLOW_ERROR_CODES.JOB_INVALID, `job ${jobName} 缺少非空 steps`);
  for (const [index, step] of job.steps.entries()) {
    if (!isPlainObject(step)) fail(WORKFLOW_ERROR_CODES.JOB_INVALID, `job ${jobName} 的第 ${index + 1} 个 step 必须是映射`);
  }
  return job.steps;
}

function stepRunText(step) {
  return typeof step.run === "string" ? step.run : "";
}

function stepUsesText(step) {
  return typeof step.uses === "string" ? step.uses : "";
}

function stepWith(step) {
  return isPlainObject(step.with) ? step.with : {};
}

function normalizedCondition(step) {
  return typeof step.if === "string" ? step.if.replace(/\s+/g, " ").trim() : "";
}

function needsOf(job) {
  const needs = job.needs;
  if (needs === undefined || needs === null) return [];
  return asArray(needs).map((item) => String(item));
}

function checkTopLevelPermissions(perms) {
  if (perms === "read-all") return;
  if (!isPlainObject(perms)) {
    fail(WORKFLOW_ERROR_CODES.PERMISSIONS_UNSAFE, `顶层 permissions 必须是只读权限对象（至少 contents: read），实际：${JSON.stringify(perms)}`);
  }
  for (const [key, value] of Object.entries(perms)) {
    if (!ALLOWED_PERMISSION_KEYS.has(key)) fail(WORKFLOW_ERROR_CODES.PERMISSIONS_UNSAFE, `顶层 permissions 含未知权限项：${key}`);
    if (value !== "read" && value !== "none") fail(WORKFLOW_ERROR_CODES.PERMISSIONS_UNSAFE, `顶层 permissions 必须只读：${key}=${String(value)} 不允许`);
  }
  if (perms.contents !== "read") fail(WORKFLOW_ERROR_CODES.PERMISSIONS_UNSAFE, "顶层 permissions 必须显式设置 contents: read");
}

function checkNonPublishPermissions(perms, jobName) {
  if (perms === "read-all") return;
  if (isPlainObject(perms) && Object.keys(perms).length === 0) return;
  if (!isPlainObject(perms)) fail(WORKFLOW_ERROR_CODES.PERMISSIONS_UNSAFE, `job ${jobName} 的 permissions 只允许只读（read-all 或 read/none 对象），实际：${JSON.stringify(perms)}`);
  for (const [key, value] of Object.entries(perms)) {
    if (!ALLOWED_PERMISSION_KEYS.has(key)) fail(WORKFLOW_ERROR_CODES.PERMISSIONS_UNSAFE, `job ${jobName} permissions 含未知权限项：${key}`);
    if (value !== "read" && value !== "none") fail(WORKFLOW_ERROR_CODES.PERMISSIONS_UNSAFE, `job ${jobName} 不得申请写权限：${key}=${String(value)}`);
  }
}

function checkPublishPermissions(perms) {
  if (!isPlainObject(perms)) fail(WORKFLOW_ERROR_CODES.PUBLISH_PERMISSIONS_INVALID, `publish job 必须显式声明 permissions 对象（contents: write，可选 actions: read），实际：${JSON.stringify(perms)}`);
  for (const [key, value] of Object.entries(perms)) {
    if (key === "contents") {
      if (value !== "write") fail(WORKFLOW_ERROR_CODES.PUBLISH_PERMISSIONS_INVALID, `publish job 的 contents 必须为 write（用于公开 Release），实际：${String(value)}`);
      continue;
    }
    if (key === "actions") {
      if (value !== "read" && value !== "none") fail(WORKFLOW_ERROR_CODES.PUBLISH_PERMISSIONS_INVALID, `publish job 的 actions 只能为 read，实际：${String(value)}`);
      continue;
    }
    fail(WORKFLOW_ERROR_CODES.PUBLISH_PERMISSIONS_INVALID, `publish job 只允许 contents: write 与 actions: read，不允许：${key}=${String(value)}`);
  }
  if (perms.contents !== "write") fail(WORKFLOW_ERROR_CODES.PUBLISH_PERMISSIONS_INVALID, "publish job 必须显式申请 contents: write");
}

function validateRunner(platform, runner) {
  if (typeof runner !== "string" || runner.trim() === "") fail(WORKFLOW_ERROR_CODES.BUILD_RUNNER_INVALID, `平台 ${platform} 缺少 runner 标签`);
  const r = runner.trim();
  if (platform === "windows-x64") {
    if (!/^windows-[A-Za-z0-9._-]+$/.test(r)) fail(WORKFLOW_ERROR_CODES.BUILD_RUNNER_INVALID, `windows-x64 必须使用 Windows 原生 runner（windows-*），实际：${r}`);
    return;
  }
  if (platform === "macos-x64") {
    if (/^macos-latest$/.test(r)) fail(WORKFLOW_ERROR_CODES.BUILD_RUNNER_INVALID, `macos-x64 不能使用 macos-latest（当前指向 arm64）；请使用明确的 Intel runner（如 macos-15-intel）`);
    if (/^macos-(?:1[0-3])$/.test(r)) fail(WORKFLOW_ERROR_CODES.BUILD_RUNNER_INVALID, `macos-x64 runner ${r} 不是可用的 Intel runner（macos-13 及更早已退役；请使用 macos-15-intel 等）`);
    if (!/^macos-(?:\d+-intel|\d+-large)$/.test(r)) fail(WORKFLOW_ERROR_CODES.BUILD_RUNNER_INVALID, `macos-x64 必须使用明确的 Intel runner（如 macos-15-intel），实际：${r}`);
    return;
  }
  if (platform === "macos-arm64") {
    if (/intel|large/.test(r)) fail(WORKFLOW_ERROR_CODES.BUILD_RUNNER_INVALID, `macos-arm64 不能使用 Intel/large runner：${r}`);
    if (/^macos-13$/.test(r)) fail(WORKFLOW_ERROR_CODES.BUILD_RUNNER_INVALID, `macos-arm64 不能使用 macos-13（Intel 专属）：${r}`);
    if (!/^macos-(?:(?:1[4-9]|[2-9]\d)|latest)$/.test(r)) fail(WORKFLOW_ERROR_CODES.BUILD_RUNNER_INVALID, `macos-arm64 必须使用 arm64 macOS runner（如 macos-15 或 macos-latest），实际：${r}`);
  }
}

// ============================ 主校验 ============================

export function validateWorkflowObject(workflow) {
  if (!isPlainObject(workflow)) fail(WORKFLOW_ERROR_CODES.YAML_PARSE, "workflow 顶层必须是映射");
  const actionsUsed = [];

  // ---- 触发：仅 push.tags ["v*"] ----
  if (!isPlainObject(workflow.on)) fail(WORKFLOW_ERROR_CODES.TRIGGER_INVALID, "缺少 on 触发定义（必须是 push.tags 过滤）");
  const events = Object.keys(workflow.on);
  if (!(events.length === 1 && events[0] === "push")) {
    fail(WORKFLOW_ERROR_CODES.TRIGGER_INVALID, `只允许 push 标签触发（不能有 pull_request/workflow_dispatch/schedule 等）：${events.join(", ") || "（空）"}`);
  }
  const push = workflow.on.push;
  if (!isPlainObject(push)) fail(WORKFLOW_ERROR_CODES.TRIGGER_INVALID, "on.push 必须是映射且只含 tags 过滤（例如 tags: [\"v*\"]）");
  const pushExtraKeys = Object.keys(push).filter((key) => key !== "tags");
  if (pushExtraKeys.length > 0) fail(WORKFLOW_ERROR_CODES.TRIGGER_INVALID, `on.push 只允许 tags 过滤，不允许：${pushExtraKeys.join(", ")}`);
  const triggerTags = asArray(push.tags);
  if (triggerTags.length !== 1 || String(triggerTags[0]) !== WORKFLOW_TAG_FILTER) {
    fail(WORKFLOW_ERROR_CODES.TRIGGER_INVALID, `on.push.tags 必须恰为 ["${WORKFLOW_TAG_FILTER}"]（实际：${JSON.stringify(push.tags)}）`);
  }

  // ---- 顶层权限只读 ----
  if (!Object.prototype.hasOwnProperty.call(workflow, "permissions")) fail(WORKFLOW_ERROR_CODES.PERMISSIONS_MISSING, "缺少顶层 permissions（必须显式声明 contents: read 只读权限）");
  checkTopLevelPermissions(workflow.permissions);

  // ---- jobs 基本结构 ----
  const jobs = workflow.jobs;
  if (!isPlainObject(jobs)) fail(WORKFLOW_ERROR_CODES.JOB_MISSING, "缺少 jobs 映射");
  for (const required of REQUIRED_JOBS) {
    if (!isPlainObject(jobs[required])) fail(WORKFLOW_ERROR_CODES.JOB_MISSING, `缺少必需的 job：${required}`);
  }

  const jobNames = Object.keys(jobs);
  const stepsByJob = {};
  for (const jobName of jobNames) {
    const job = jobs[jobName];
    if (!isPlainObject(job)) fail(WORKFLOW_ERROR_CODES.JOB_INVALID, `job ${jobName} 必须是映射`);
    if (typeof job["runs-on"] !== "string" || job["runs-on"].trim() === "") fail(WORKFLOW_ERROR_CODES.JOB_INVALID, `job ${jobName} 缺少 runs-on`);
    stepsByJob[jobName] = stepsOf(job, jobName);
    if (Object.prototype.hasOwnProperty.call(job, "permissions")) {
      if (jobName === "publish") checkPublishPermissions(job.permissions);
      else checkNonPublishPermissions(job.permissions, jobName);
    } else if (jobName === "publish") {
      fail(WORKFLOW_ERROR_CODES.PUBLISH_PERMISSIONS_INVALID, "publish job 必须显式声明 permissions（contents: write），不能继承顶层只读");
    }
  }

  // ---- secrets 最小暴露：只有 publish 可用，且只用 secrets.GITHUB_TOKEN ----
  const topLevelWithoutJobs = { ...workflow };
  delete topLevelWithoutJobs.jobs;
  const topSecrets = secretRefsIn(topLevelWithoutJobs);
  if (topSecrets.length > 0) fail(WORKFLOW_ERROR_CODES.PUBLISH_TOKEN_LEAK, `发布 token 只能出现在 publish job：顶层引用了 ${topSecrets.join(", ")}`);
  for (const jobName of jobNames) {
    const refs = secretRefsIn(jobs[jobName]);
    if (jobName !== "publish") {
      if (refs.length > 0) fail(WORKFLOW_ERROR_CODES.PUBLISH_TOKEN_LEAK, `发布 token 只能出现在 publish job：job ${jobName} 引用了 ${refs.join(", ")}`);
      continue;
    }
    const extraRefs = refs.filter((ref) => ref !== "secrets.GITHUB_TOKEN");
    if (extraRefs.length > 0) fail(WORKFLOW_ERROR_CODES.PUBLISH_TOKEN_LEAK, `publish job 只允许使用 secrets.GITHUB_TOKEN，不允许：${extraRefs.join(", ")}`);
    if (!refs.includes("secrets.GITHUB_TOKEN")) fail(WORKFLOW_ERROR_CODES.PUBLISH_TOKEN_MISSING, "publish job 必须使用 secrets.GITHUB_TOKEN 作为发布 token（且仅在该 job 内）");
  }

  // ---- actions 固定完整 40 位 commit SHA ----
  for (const jobName of jobNames) {
    for (const [index, step] of stepsByJob[jobName].entries()) {
      if (!Object.prototype.hasOwnProperty.call(step, "uses")) continue;
      const uses = step.uses;
      if (typeof uses !== "string") fail(WORKFLOW_ERROR_CODES.ACTION_NOT_PINNED, `job ${jobName} 的第 ${index + 1} 个 step 的 uses 必须是字符串`);
      const match = /^([A-Za-z0-9_.-]+)\/([A-Za-z0-9_.-]+)(?:\/[^@\s]+)?@([0-9a-f]{40})$/.exec(uses);
      if (!match) fail(WORKFLOW_ERROR_CODES.ACTION_NOT_PINNED, `action 引用必须固定到完整 40 位 commit SHA（不得用 tag 或短 SHA）：${uses}`);
      const repo = `${match[1]}/${match[2]}`;
      const pinned = PINNED_ACTION_COMMITS[repo];
      if (pinned && pinned !== match[3]) fail(WORKFLOW_ERROR_CODES.ACTION_NOT_PINNED, `action ${repo} 的 SHA 与已知固定值不一致：期望 ${pinned}，实际 ${match[3]}`);
      const ref = `${repo}@${match[3]}`;
      if (!actionsUsed.includes(ref)) actionsUsed.push(ref);
    }
  }

  // ---- needs 图：引用存在、无环、validate 是其余 job 的祖先 ----
  for (const jobName of jobNames) {
    for (const need of needsOf(jobs[jobName])) {
      if (!isPlainObject(jobs[need])) fail(WORKFLOW_ERROR_CODES.JOB_NEEDS_INVALID, `job ${jobName} 的 needs 引用了不存在的 job：${need}`);
    }
  }
  if (needsOf(jobs.validate).length > 0) fail(WORKFLOW_ERROR_CODES.JOB_ORDER_INVALID, `validate job 不应依赖其它 job（实际 needs：${needsOf(jobs.validate).join(", ")}）`);
  const ancestorCache = new Map();
  const collectAncestors = (jobName, stack) => {
    if (ancestorCache.has(jobName)) return ancestorCache.get(jobName);
    if (stack.includes(jobName)) fail(WORKFLOW_ERROR_CODES.JOB_ORDER_INVALID, `job 依赖出现环：${[...stack, jobName].join(" -> ")}`);
    const ancestors = new Set();
    for (const need of needsOf(jobs[jobName])) {
      ancestors.add(need);
      for (const parent of collectAncestors(need, [...stack, jobName])) ancestors.add(parent);
    }
    ancestorCache.set(jobName, ancestors);
    return ancestors;
  };
  for (const jobName of jobNames) {
    const ancestors = collectAncestors(jobName, []);
    if (jobName === "validate") continue;
    if (!ancestors.has("validate")) fail(WORKFLOW_ERROR_CODES.JOB_ORDER_INVALID, `job ${jobName} 必须（直接或间接）依赖 validate 门禁，确保非稳定 tag 在 validate 失败后不会进入测试/构建/发布`);
  }
  for (const jobName of jobNames) {
    if (jobName === "publish") continue;
    if (collectAncestors(jobName, []).has("publish")) fail(WORKFLOW_ERROR_CODES.JOB_ORDER_INVALID, `publish 必须是最后的独立 job；job ${jobName} 不得依赖 publish`);
  }

  // ---- validate job ----
  const vSteps = stepsByJob.validate;
  const vIdx = vSteps.findIndex((step) => stepRunText(step).includes("scripts/release/validate.mjs"));
  if (vIdx === -1) fail(WORKFLOW_ERROR_CODES.VALIDATE_STEP_MISSING, "validate job 必须运行 node scripts/release/validate.mjs 校验 tag/提交版本/唯一 CHANGELOG 正文");
  const vRun = stepRunText(vSteps[vIdx]);
  for (const requiredFlag of ["--tag", "--notes-out"]) {
    if (!vRun.includes(requiredFlag)) fail(WORKFLOW_ERROR_CODES.VALIDATE_STEP_INVALID, `validate.mjs 调用缺少必需参数：${requiredFlag}`);
  }
  if (!vRun.includes("RELEASE_TAG") && !vRun.includes("GITHUB_REF_NAME")) {
    fail(WORKFLOW_ERROR_CODES.VALIDATE_TAG_INVALID, "validate 必须把触发 tag 的引用（RELEASE_TAG 或 GITHUB_REF_NAME）传给 --tag，不能硬编码版本");
  }
  const vEnv = isPlainObject(jobs.validate.env) ? jobs.validate.env : {};
  const envReferencesRef = typeof vEnv.RELEASE_TAG === "string" && /github\.ref/.test(vEnv.RELEASE_TAG);
  if (!envReferencesRef && !vRun.includes("GITHUB_REF_NAME")) {
    fail(WORKFLOW_ERROR_CODES.VALIDATE_TAG_INVALID, "validate job 必须从 github.ref_name（RELEASE_TAG: ${{ github.ref_name }} 或 GITHUB_REF_NAME）取得触发 tag，不能硬编码版本");
  }
  const vNotesIdx = vSteps.findIndex((step) => {
    if (!stepUsesText(step).startsWith("actions/upload-artifact@")) return false;
    const withClause = stepWith(step);
    return withClause.name === "release-notes" && typeof withClause.path === "string" && withClause.path.includes("release-notes.md");
  });
  if (vNotesIdx === -1) fail(WORKFLOW_ERROR_CODES.VALIDATE_NOTES_ARTIFACT_MISSING, "validate job 必须把提取的发布正文作为 release-notes artifact 上传（name: release-notes, path: release-notes.md）");
  if (vNotesIdx < vIdx) fail(WORKFLOW_ERROR_CODES.VALIDATE_NOTES_ARTIFACT_MISSING, "发布正文 artifact 必须在 validate.mjs 校验提取之后上传");

  // ---- test job ----
  const tRuns = stepsByJob.test.map(stepRunText).join("\n");
  if (!/(?:^|\s)cargo\s+test\b/.test(tRuns)) fail(WORKFLOW_ERROR_CODES.TEST_STEP_MISSING, "test job 必须运行 cargo test");
  if (!/(?:^|\s)node\s+--test\b/.test(tRuns)) fail(WORKFLOW_ERROR_CODES.TEST_STEP_MISSING, "test job 必须运行 node --test 发布/启动器测试");

  // ---- build job ----
  const buildSteps = stepsByJob.build;
  const strategy = jobs.build.strategy;
  const matrix = isPlainObject(strategy) ? strategy.matrix : null;
  if (!isPlainObject(matrix) || !Array.isArray(matrix.include)) {
    fail(WORKFLOW_ERROR_CODES.BUILD_MATRIX_INVALID, "build job 必须使用 strategy.matrix.include 明确列出 windows-x64/macos-x64/macos-arm64 三个平台");
  }
  if (matrix.include.length === 0) fail(WORKFLOW_ERROR_CODES.BUILD_MATRIX_INVALID, "build 矩阵为空");
  const platformEntries = [];
  const seenPlatforms = new Set();
  for (const entry of matrix.include) {
    if (!isPlainObject(entry) || typeof entry.platform !== "string") fail(WORKFLOW_ERROR_CODES.BUILD_MATRIX_INVALID, "build 矩阵每个条目都必须含 platform 字符串");
    const platform = entry.platform;
    if (!REQUIRED_PLATFORMS.includes(platform)) fail(WORKFLOW_ERROR_CODES.BUILD_PLATFORM_UNKNOWN, `build 矩阵含未知平台：${platform}（必须使用 windows-x64/macos-x64/macos-arm64，禁止旧命名 win-x64）`);
    if (seenPlatforms.has(platform)) fail(WORKFLOW_ERROR_CODES.BUILD_MATRIX_INVALID, `build 矩阵重复平台：${platform}`);
    seenPlatforms.add(platform);
    if (typeof entry.runner !== "string") fail(WORKFLOW_ERROR_CODES.BUILD_RUNNER_INVALID, `平台 ${platform} 缺少 runner 标签`);
    validateRunner(platform, entry.runner);
    platformEntries.push({ platform, runner: entry.runner.trim() });
  }
  const missingPlatforms = REQUIRED_PLATFORMS.filter((platform) => !seenPlatforms.has(platform));
  if (missingPlatforms.length > 0) fail(WORKFLOW_ERROR_CODES.BUILD_PLATFORM_MISSING, `build 矩阵缺少平台：${missingPlatforms.join("、")}（必须三平台原生构建）`);
  if (platformEntries.length !== REQUIRED_PLATFORMS.length) fail(WORKFLOW_ERROR_CODES.BUILD_MATRIX_INVALID, `build 矩阵必须恰有三个平台条目，实际 ${platformEntries.length}`);

  const buildIdx = buildSteps.findIndex((step) => stepRunText(step).includes("scripts/build-release.mjs"));
  if (buildIdx === -1) fail(WORKFLOW_ERROR_CODES.BUILD_SCRIPT_MISSING, "build job 必须运行 node scripts/build-release.mjs 完成原生打包");
  const checkArchAssertion = (step, label, family) => {
    const run = stepRunText(step);
    const missing = [];
    if (family === "macOS") {
      if (!/ARCH="\$\(uname -m\)"/.test(run)) missing.push('ARCH="$(uname -m)"');
      if (!/OS="\$\(uname -s\)"/.test(run)) missing.push('OS="$(uname -s)"');
      if (!/\[\s*"\$OS"\s*!=\s*"Darwin"\s*\]/.test(run)) missing.push("uname -s 为 Darwin 的校验");
      if (!/\[\s*"\$ACTUAL"\s*!=\s*"\$EXPECTED_PLATFORM"\s*\]/.test(run)) missing.push("ACTUAL 与 EXPECTED_PLATFORM 的比较");
      if (!/exit 1/.test(run)) missing.push("不匹配时 exit 1");
    } else {
      if (!run.includes('--arch "$env:PROCESSOR_ARCHITECTURE"')) missing.push("PROCESSOR_ARCHITECTURE 传给 package-contract.mjs");
      if (!/\$env:OS\s+-ne\s+'Windows_NT'/.test(run)) missing.push("$env:OS 为 Windows_NT 的校验");
      if (!/\$actualText\s+-ne\s+\$env:EXPECTED_PLATFORM/.test(run)) missing.push("实际平台与 EXPECTED_PLATFORM 的比较");
      if (!/throw /.test(run)) missing.push("不匹配时 throw");
    }
    if (!run.includes("scripts/release/package-contract.mjs")) missing.push("scripts/release/package-contract.mjs platform 调用");
    if (missing.length > 0) fail(WORKFLOW_ERROR_CODES.BUILD_ARCH_ASSERT_MISSING, `build job 的 ${label} 架构断言步骤缺少：${missing.join("、")}`);
    const env = isPlainObject(step.env) ? step.env : {};
    if (typeof env.EXPECTED_PLATFORM !== "string" || !env.EXPECTED_PLATFORM.includes("matrix.platform")) {
      fail(WORKFLOW_ERROR_CODES.BUILD_ARCH_ASSERT_MISSING, `build job 的 ${label} 架构断言必须通过 env.EXPECTED_PLATFORM: \${{ matrix.platform }} 取矩阵平台`);
    }
    const stepIndex = buildSteps.indexOf(step);
    if (stepIndex > buildIdx) fail(WORKFLOW_ERROR_CODES.BUILD_ARCH_ASSERT_MISSING, `build job 的 ${label} 架构断言必须位于打包之前（启动时先断言 runner 实际架构）`);
  };
  const macAssertStep = buildSteps.find((step) => normalizedCondition(step) === "runner.os == 'macOS'");
  if (!macAssertStep) fail(WORKFLOW_ERROR_CODES.BUILD_ARCH_ASSERT_MISSING, "build job 缺少 if: runner.os == 'macOS' 的启动架构断言步骤");
  checkArchAssertion(macAssertStep, "macOS", "macOS");
  const winAssertStep = buildSteps.find((step) => normalizedCondition(step) === "runner.os == 'Windows'");
  if (!winAssertStep) fail(WORKFLOW_ERROR_CODES.BUILD_ARCH_ASSERT_MISSING, "build job 缺少 if: runner.os == 'Windows' 的启动架构断言步骤");
  checkArchAssertion(winAssertStep, "Windows", "Windows");
  const uploadIdx = buildSteps.findIndex((step) => stepUsesText(step).startsWith("actions/upload-artifact@"));
  if (uploadIdx === -1) fail(WORKFLOW_ERROR_CODES.BUILD_ARTIFACT_INVALID, "build job 必须用 upload-artifact 上传平台 zip（name: package-${{ matrix.platform }}）");
  const uploadWith = stepWith(buildSteps[uploadIdx]);
  const uploadName = typeof uploadWith.name === "string" ? uploadWith.name : "";
  const uploadPath = typeof uploadWith.path === "string" ? uploadWith.path : "";
  if (!uploadName.includes("package-") || !uploadName.includes("${{ matrix.platform }}")) {
    fail(WORKFLOW_ERROR_CODES.BUILD_ARTIFACT_INVALID, `build 上传 artifact 名称必须为 package-\${{ matrix.platform }}，实际：${uploadName}`);
  }
  if (!uploadPath.includes("release/") || !uploadPath.includes(".zip") || !uploadPath.includes("${{ matrix.platform }}")) {
    fail(WORKFLOW_ERROR_CODES.BUILD_ARTIFACT_INVALID, `build 上传 path 必须为 release/dsh-web-launcher-*-\${{ matrix.platform }}.zip，实际：${uploadPath}`);
  }
  if (uploadIdx < buildIdx) fail(WORKFLOW_ERROR_CODES.BUILD_ARTIFACT_INVALID, "平台 zip 必须在 build-release.mjs 打包之后上传");
  if (buildSteps.some((step) => stepRunText(step).includes("scripts/release/publish.mjs"))) {
    fail(WORKFLOW_ERROR_CODES.PUBLISH_DIRECT_API, "build job 不得调用 publish.mjs；发布只能在独立 publish job 中进行");
  }

  // ---- publish job ----
  const publishNeeds = needsOf(jobs.publish);
  for (const requiredNeed of ["validate", "test", "build"]) {
    if (!publishNeeds.includes(requiredNeed)) fail(WORKFLOW_ERROR_CODES.PUBLISH_NEEDS_INVALID, `publish job 的 needs 必须包含 ${requiredNeed}（所有门禁通过后才发布），实际：${JSON.stringify(jobs.publish.needs)}`);
  }
  const pSteps = stepsByJob.publish;
  const pkgDownloadIdx = pSteps.findIndex((step) => {
    if (!stepUsesText(step).startsWith("actions/download-artifact@")) return false;
    const withClause = stepWith(step);
    return withClause.pattern === "package-*" && withClause["merge-multiple"] === true && withClause.path === "release";
  });
  if (pkgDownloadIdx === -1) fail(WORKFLOW_ERROR_CODES.PUBLISH_ARTIFACT_MISSING, "publish job 必须用 download-artifact 拉取全部三平台 package-* artifact 到 release/（pattern: package-*, merge-multiple: true, path: release）");
  const notesDownloadIdx = pSteps.findIndex((step) => {
    if (!stepUsesText(step).startsWith("actions/download-artifact@")) return false;
    const withClause = stepWith(step);
    return withClause.name === "release-notes" && withClause.path === "notes";
  });
  if (notesDownloadIdx === -1) fail(WORKFLOW_ERROR_CODES.PUBLISH_ARTIFACT_MISSING, "publish job 必须下载 release-notes artifact 到 notes/（name: release-notes, path: notes）");
  const pubIdx = pSteps.findIndex((step) => stepRunText(step).includes("scripts/release/publish.mjs"));
  if (pubIdx === -1) fail(WORKFLOW_ERROR_CODES.PUBLISH_STEP_MISSING, "publish job 必须运行 node scripts/release/publish.mjs 完成草稿上传、远端核对与一次性公开编排");
  const pubRun = stepRunText(pSteps[pubIdx]);
  for (const requiredArg of ["--version", "--release-dir release", "--notes-file notes/release-notes.md"]) {
    if (!pubRun.includes(requiredArg)) fail(WORKFLOW_ERROR_CODES.PUBLISH_STEP_INVALID, `publish.mjs 调用缺少必需参数：${requiredArg}`);
  }
  if (!pubRun.includes("GITHUB_REF_NAME") && !pubRun.includes("github.ref_name")) {
    fail(WORKFLOW_ERROR_CODES.PUBLISH_STEP_INVALID, "publish.mjs 的版本必须来自触发 tag（GITHUB_REF_NAME / github.ref_name），不能硬编码版本号");
  }
  const allPublishRuns = pSteps.map(stepRunText).join("\n");
  if (/(?:^|[\s;&|])gh\s+release\b/.test(allPublishRuns) || allPublishRuns.includes("api.github.com")) {
    fail(WORKFLOW_ERROR_CODES.PUBLISH_DIRECT_API, "publish job 不得用 gh release 或 curl 直连 GitHub API，必须经 scripts/release/publish.mjs 的草稿→远端核对→公开门禁");
  }
  if (pubIdx < pkgDownloadIdx || pubIdx < notesDownloadIdx) {
    fail(WORKFLOW_ERROR_CODES.PUBLISH_STEP_ORDER_INVALID, "publish.mjs 必须在下载三平台 package-* zip 与 release-notes 之后执行");
  }
  if (allPublishRuns.includes("scripts/build-release.mjs")) {
    fail(WORKFLOW_ERROR_CODES.PUBLISH_STEP_INVALID, "publish job 不得重新构建平台包（只能在 build job 中构建）");
  }

  return {
    ok: true,
    workflowName: typeof workflow.name === "string" ? workflow.name : "",
    jobNames,
    platforms: platformEntries.map((entry) => `${entry.platform}=${entry.runner}`),
    publishNeeds,
    actions: actionsUsed,
  };
}

/** 校验 workflow YAML 文本；失败抛出 WorkflowCheckError（带 code）。 */
export function validateReleaseWorkflow(yamlText, options = {}) {
  const sourceName = options.sourceName ?? "release.yml";
  const workflow = parseWorkflowYaml(yamlText, sourceName);
  return validateWorkflowObject(workflow);
}

export function formatSummary(summary, workflowPath) {
  const lines = [
    "[check-workflow] OK: 发布 workflow 静态门禁通过",
    `WORKFLOW: ${workflowPath}`,
    `JOBS: ${summary.jobNames.join(", ")}`,
    `PLATFORMS: ${summary.platforms.join(", ")}`,
    `PUBLISH_NEEDS: ${summary.publishNeeds.join(", ")}`,
  ];
  for (const action of summary.actions) lines.push(`ACTION: ${action}`);
  return lines;
}

export function parseCliArgs(argv) {
  const flags = { workflow: null, repo: null, help: false };
  for (let i = 0; i < argv.length; i += 1) {
    const arg = argv[i];
    if (arg === "--help" || arg === "-h") {
      flags.help = true;
      continue;
    }
    if (!arg.startsWith("--")) throw new WorkflowCheckUsageError(`未知参数：${arg}`);
    const eq = arg.indexOf("=");
    const name = eq >= 0 ? arg.slice(2, eq) : arg.slice(2);
    if (name !== "workflow" && name !== "repo") throw new WorkflowCheckUsageError(`未知参数：--${name}`);
    let value;
    if (eq >= 0) {
      value = arg.slice(eq + 1);
    } else {
      if (i + 1 >= argv.length) throw new WorkflowCheckUsageError(`参数 --${name} 缺少取值`);
      value = argv[i + 1];
      i += 1;
    }
    if (value === "") throw new WorkflowCheckUsageError(`参数 --${name} 的取值不能为空`);
    flags[name] = value;
  }
  return flags;
}

function printUsage(write) {
  write([
    "用法：node scripts/release/check-workflow.mjs [--workflow <file>] [--repo <dir>] [--help]",
    "  --workflow <file>  要校验的 workflow 文件（缺省为 <repo>/.github/workflows/release.yml）",
    "  --repo <dir>       仓库根目录（缺省为本脚本所在仓库根）",
    "  --help             显示本帮助",
    "退出码：0 通过；1 校验失败（读取/解析/门禁）；2 用法错误。",
  ].join("\n"));
}

export function runCli(argv, options = {}) {
  const cwd = options.cwd ?? process.cwd();
  const stdout = options.stdout ?? ((line) => console.log(line));
  const stderr = options.stderr ?? ((line) => console.error(line));
  try {
    const flags = parseCliArgs(argv);
    if (flags.help) {
      printUsage(stdout);
      return 0;
    }
    const scriptDir = path.dirname(fileURLToPath(import.meta.url));
    const defaultRepoRoot = path.resolve(scriptDir, "..", "..");
    const repoRoot = flags.repo ? path.resolve(cwd, flags.repo) : defaultRepoRoot;
    const workflowPath = flags.workflow
      ? path.resolve(cwd, flags.workflow)
      : path.join(repoRoot, ".github", "workflows", "release.yml");
    let text;
    try {
      text = fs.readFileSync(workflowPath, "utf8");
    } catch (err) {
      throw new WorkflowCheckError(WORKFLOW_ERROR_CODES.WORKFLOW_READ_FAILED, `无法读取 workflow 文件 ${workflowPath}：${err instanceof Error ? err.message : String(err)}`);
    }
    const summary = validateReleaseWorkflow(text, { sourceName: workflowPath });
    for (const line of formatSummary(summary, workflowPath)) stdout(line);
    return 0;
  } catch (err) {
    if (err instanceof WorkflowCheckUsageError) {
      stderr(`[check-workflow] 用法错误：${err.message}`);
      return 2;
    }
    if (err instanceof WorkflowCheckError) {
      stderr(`[check-workflow] 校验失败（${err.code}）：${err.message}`);
      return 1;
    }
    stderr(`[check-workflow] 校验异常：${err instanceof Error ? err.message : String(err)}`);
    return 1;
  }
}

const invokedPath = process.argv[1] ? path.resolve(process.argv[1]) : "";
if (invokedPath === fileURLToPath(import.meta.url)) {
  process.exitCode = runCli(process.argv.slice(2), { env: process.env });
}
