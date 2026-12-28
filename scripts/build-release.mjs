#!/usr/bin/env node
// 跨平台的一键构建脚本（Node 20+，仅支持 Windows / macOS）：
//   前端（npm ci + npm run build）→ cargo build --release → 生成版本化发行 zip。
// 用法：node scripts/build-release.mjs [--skip-build]
// 也可在 Windows 双击根目录 build-release.bat，或在 macOS 双击 build-release.command。

import { spawnSync } from "node:child_process";
import { createHash } from "node:crypto";
import { copyFileSync, existsSync, mkdirSync, readFileSync, statSync, writeFileSync } from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";
import {
  INSTALL_MARKER_NAME,
  PLATFORM_WINDOWS_X64,
  assertStrictStableVersion,
  createInstallMarker,
  packageFileName,
  platformFor,
  serializeInstallMarker,
  stagingDirName,
} from "./release/package-contract.mjs";

const ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const RELEASE_DIR = path.join(ROOT, "release");

/** 常见工具链安装目录（macOS 从访达启动时 PATH 往往只有 /usr/bin:/bin:/usr/sbin:/sbin）。 */
export function toolPathDirs(env = process.env, platform = process.platform) {
  const home = env.HOME || env.USERPROFILE || "";
  const dirs = [path.dirname(process.execPath)];
  if (home) {
    dirs.push(
      path.join(home, ".cargo", "bin"),
      path.join(home, ".local", "bin"),
      path.join(home, "Library", "pnpm"),
      path.join(home, ".npm-global", "bin"),
    );
  }
  if (platform === "darwin") dirs.push("/opt/homebrew/bin", "/usr/local/bin");
  if (platform === "win32" && env.APPDATA) dirs.push(path.join(env.APPDATA, "npm"));
  return dirs;
}

/** 把存在且尚未在 PATH 中的常见工具链目录追加到 PATH，返回本次新增的目录。 */
export function augmentPath(envPath = process.env.PATH || "", dirs = toolPathDirs()) {
  const current = String(envPath || "").split(path.delimiter).filter(Boolean);
  const additions = [];
  for (const dir of dirs) {
    if (dir && existsSync(dir) && !current.includes(dir) && !additions.includes(dir)) {
      additions.push(dir);
    }
  }
  if (additions.length > 0) {
    process.env.PATH = [...current, ...additions].join(path.delimiter);
  }
  return additions;
}

/** 探测命令是否可执行：Windows 用 where；其它平台以能否启动为准（不要求 --version 退出 0）。 */
function commandAvailable(command) {
  if (process.platform === "win32") {
    // .cmd 经 shell 执行时找不到命令不会产生 spawn ENOENT（cmd 退出码 1）；
    // 用 where 判断 PATH 中是否存在该命令（npm.cmd / powershell.exe 均可）。
    const result = spawnSync("where", [command], { stdio: "ignore" });
    return !result.error && result.status === 0;
  }
  const result = spawnSync(command, ["--version"], { stdio: "ignore" });
  // 命令存在但可能不支持 --version（如 macOS iconutil/plutil/ditto 会报选项错误并退出 1）；
  // 只有 spawn 本身失败（ENOENT/EACCES 等）才视为缺失。
  return !result.error;
}

/** 必需工具列表：构建需要 npm 与 cargo，并始终需要平台打包工具（与 package-macos.sh / package-release.ps1 实际调用一致）。 */
export function requiredTools(platform, skipBuild) {
  const tools = [];
  if (!skipBuild) {
    tools.push({
      command: platform === "win32" ? "npm.cmd" : "npm",
      label: "npm",
      hint:
        platform === "win32"
          ? "请安装 Node.js 20+（https://nodejs.org/）并确认 npm 位于 PATH 或 %APPDATA% 下的 npm 目录"
          : "请安装 Node.js 20+（https://nodejs.org/，或使用 nvm）并确认 npm 位于 PATH",
    });
    tools.push({
      command: "cargo",
      label: "cargo",
      hint: "请安装 Rust 工具链（https://rustup.rs/），确认 ~/.cargo/bin 在 PATH 中",
    });
  }
  if (platform === "darwin") {
    for (const tool of ["sips", "iconutil", "plutil", "ditto", "lipo", "unzip"]) {
      tools.push({
        command: tool,
        label: tool,
        hint: "macOS 打包需要系统自带工具，请确认已安装 Xcode Command Line Tools 且 PATH 正常",
      });
    }
  } else if (platform === "win32") {
    tools.push({
      command: "powershell.exe",
      label: "PowerShell",
      hint: "请确认 powershell.exe 位于 PATH 中",
    });
  }
  // 打包脚本（scripts/package-macos.sh 与 scripts/package-release.ps1）都会调用 package-contract.mjs 的 CLI，需要 node。
  tools.push({
    command: platform === "win32" ? "node.exe" : "node",
    label: "node",
    hint: "请确认 node（Node.js 20+）位于 PATH 中，打包脚本需要通过 node 调用 scripts/release/package-contract.mjs",
  });
  return tools;
}

/** 返回缺失的必需工具（保持 requiredTools 的顺序）；isAvailable 可注入以便单测。 */
export function findMissingTools(platform, skipBuild, isAvailable = commandAvailable) {
  return requiredTools(platform, skipBuild).filter((tool) => !isAvailable(tool.command));
}

/** 生成缺失构建环境的中文提示（逐项列出缺失工具、安装方向与未执行任何构建的说明）。 */
export function formatMissingEnvironment(missing, platform) {
  const lines = ["[缺少构建环境] 无法继续，请先安装或配置以下必需工具："];
  for (const tool of missing) lines.push("  - " + tool.label + "：" + tool.hint);
  lines.push("");
  if (platform === "darwin") {
    lines.push("提示：从访达双击脚本时 PATH 很短，可在终端执行");
    lines.push('  export PATH="$HOME/.cargo/bin:/opt/homebrew/bin:$PATH"');
    lines.push("后重新运行本脚本（或在终端直接执行 node scripts/build-release.mjs）。");
  } else if (platform === "win32") {
    lines.push("提示：可先在命令提示符 / PowerShell 中确认 node -v、npm -v、cargo --version 均可执行，再重新运行构建。");
  } else {
    lines.push("提示：请先在终端确认所需工具均可在 PATH 中找到，再重新运行构建。");
  }
  lines.push("本次未执行任何前端构建、cargo 编译或打包操作。");
  return lines.join("\n");
}

/** 打包所需的仓库文件（脚本、契约、README 与 macOS 图标源）；缺失时列出明确提示。 */
export function requiredRepoFiles(platform, skipBuild = false) {
  const files = ["Cargo.toml", "README.md", "scripts/release/package-contract.mjs"];
  if (platform === "darwin") {
    files.push("scripts/package-macos.sh", "design/brand-icon.png");
    if (skipBuild) files.push("web/dist/index.html");
  } else if (platform === "win32") {
    files.push("scripts/package-release.ps1");
  }
  return files;
}

/** 返回缺失的打包仓库文件（相对路径，保持 requiredRepoFiles 的顺序）；exists 可注入以便单测。 */
export function findMissingRepoFiles(platform, root = ROOT, skipBuild = false, exists = existsSync) {
  return requiredRepoFiles(platform, skipBuild).filter((rel) => !exists(path.join(root, rel)));
}

/** 生成缺失打包脚本/文件的中文提示。 */
export function formatMissingRepoFiles(missing, skipBuild = false) {
  const lines = ["[缺少打包脚本或文件] 无法继续，请确认以下仓库文件完整："];
  for (const rel of missing) lines.push("  - " + rel);
  if (missing.includes("web/dist/index.html")) {
    lines.push("");
    lines.push("web/dist/index.html 需先执行：cd web && npm ci && npm run build（或去掉 --skip-build 重新构建）。");
  }
  lines.push("");
  lines.push("本次未执行任何前端构建、cargo 编译或打包操作。");
  return lines.join("\n");
}

/** 检查当前构建环境：完整时返回 null，否则返回可直接打印的中文提示。 */
function checkEnvironment(skipBuild) {
  const missing = findMissingTools(process.platform, skipBuild);
  return missing.length > 0 ? formatMissingEnvironment(missing, process.platform) : null;
}

/** 打印命令行帮助。 */
function printHelp() {
  console.log("用法：node scripts/build-release.mjs [--skip-build]");
  console.log("  --skip-build  跳过前端与 cargo 构建，直接复用已有的 release 产物重新打包");
  console.log("产物：");
  console.log("  Windows: release/dsh-web-launcher-<版本>-windows-x64.zip");
  console.log("  macOS:   release/dsh-web-launcher-<版本>-macos-<arch>.zip（arch 为 arm64 或 x64）");
}

/** 从 Cargo.toml 读取严格稳定版本号；格式不符直接报错。 */
function readVersion() {
  const manifest = readFileSync(path.join(ROOT, "Cargo.toml"), "utf8");
  const match = manifest.match(/^version\s*=\s*"([^"]+)"/m);
  if (!match) throw new Error("无法从 Cargo.toml 读取版本号");
  return assertStrictStableVersion(match[1], "Cargo.toml 版本号");
}

/** 同步执行子命令（继承标准输入输出），非零退出或启动失败时抛错。 */
function run(command, args, options = {}) {
  console.log(`\n> ${command} ${args.join(" ")}`);
  const result = spawnSync(command, args, { cwd: ROOT, stdio: "inherit", ...options });
  if (result.error) {
    if (result.error.code === "ENOENT") {
      throw new Error(`未找到命令 ${command}，请确认已安装并在 PATH 中`);
    }
    throw new Error(`无法启动命令 ${command}：${result.error.message}`);
  }
  if (result.status !== 0) {
    const detail = result.status ?? result.signal ?? "unknown";
    throw new Error(`命令失败（退出码 ${detail}）：${command} ${args.join(" ")}`);
  }
}

/** 在 web/ 目录执行 npm 命令；Windows 的 npm 是 npm.cmd，需要 shell 才能被 spawn 启动。 */
function runNpm(args, cwd) {
  if (process.platform === "win32") {
    // shell: true 时只传完整命令字符串（不传 args 数组），避免 Node 24 的 DEP0190 警告。
    runShell(`npm.cmd ${args.join(" ")}`, cwd);
  } else {
    run("npm", args, { cwd });
  }
}

/** 通过系统 shell 执行一条固定命令字符串（继承标准输入输出），非零退出或启动失败时抛错。 */
function runShell(line, cwd) {
  console.log(`\n> ${line}`);
  const result = spawnSync(line, { cwd, stdio: "inherit", shell: true });
  if (result.error) {
    if (result.error.code === "ENOENT") {
      throw new Error(`未找到命令 ${line}，请确认已安装并在 PATH 中`);
    }
    throw new Error(`无法启动命令 ${line}：${result.error.message}`);
  }
  if (result.status !== 0) {
    const detail = result.status ?? result.signal ?? "unknown";
    throw new Error(`命令失败（退出码 ${detail}）：${line}`);
  }
}

/** 构建前端：node_modules 缺失时先 npm ci，再 npm run build 生成 web/dist。 */
function buildWeb() {
  const webDir = path.join(ROOT, "web");
  if (!existsSync(path.join(webDir, "node_modules"))) {
    console.log("未找到 web/node_modules，先执行 npm ci ...");
    runNpm(["ci"], webDir);
  }
  runNpm(["run", "build"], webDir);
}

/** 打包 Windows 发行 zip：暂存 exe + README + launcher-install.json 到版本目录，再调用 PowerShell 打包脚本。 */
function packageWindows(version) {
  const platform = PLATFORM_WINDOWS_X64;
  const exeSource = path.join(ROOT, "target", "release", "dsh-web-launcher.exe");
  if (!existsSync(exeSource)) {
    throw new Error(`缺少 release 可执行文件：${path.relative(ROOT, exeSource)}（请去掉 --skip-build 重新构建）`);
  }
  const stagingDir = path.join(RELEASE_DIR, stagingDirName(version, platform));
  mkdirSync(stagingDir, { recursive: true });
  console.log(`\n暂存发行文件到 ${path.relative(ROOT, stagingDir)} ...`);
  copyFileSync(exeSource, path.join(stagingDir, "dsh-web-launcher.exe"));
  copyFileSync(path.join(ROOT, "README.md"), path.join(stagingDir, "README.md"));
  writeFileSync(
    path.join(stagingDir, INSTALL_MARKER_NAME),
    serializeInstallMarker(createInstallMarker({ version, platform })),
    "utf8",
  );

  run("powershell.exe", [
    "-NoProfile",
    "-ExecutionPolicy",
    "Bypass",
    "-File",
    path.join(ROOT, "scripts", "package-release.ps1"),
  ]);
  return path.join(RELEASE_DIR, packageFileName(version, platform));
}

/** 由 uname -m（或注入的架构值）与 package-contract 确定 macOS 发行平台标识（macos-x64 / macos-arm64）；未知架构直接拒绝。 */
export function darwinPlatform(rawArch) {
  let raw = rawArch;
  if (raw === undefined) {
    const result = spawnSync("uname", ["-m"], { encoding: "utf8" });
    if (!result.error && result.status === 0 && typeof result.stdout === "string" && result.stdout.trim() !== "") {
      raw = result.stdout.trim();
    } else {
      raw = process.arch;
    }
  }
  return platformFor("macos", raw);
}

/** 打包 macOS .app 与 zip：复用已构建的 release 二进制，调用 package-macos.sh 并设置 SKIP_BUILD=1。 */
function packageDarwin(version) {
  const platform = darwinPlatform();
  run("bash", [path.join(ROOT, "scripts", "package-macos.sh")], {
    env: { ...process.env, SKIP_BUILD: "1" },
  });
  return path.join(RELEASE_DIR, packageFileName(version, platform));
}

/** 计算文件 SHA-256（小写十六进制）。 */
function sha256(file) {
  return createHash("sha256").update(readFileSync(file)).digest("hex");
}

/** 主流程：校验平台与参数 → 构建前端 → cargo release 构建 → 打包 → 输出 zip 路径/大小/SHA-256。 */
function main() {
  const args = process.argv.slice(2);
  if (args.includes("--help") || args.includes("-h")) {
    printHelp();
    return;
  }
  const addedDirs = augmentPath();
  if (addedDirs.length > 0) {
    console.log("已补充工具链搜索目录：" + addedDirs.join(path.delimiter));
  }
  const nodeMajor = Number.parseInt(process.versions.node.split(".")[0] ?? "0", 10);
  if (!(nodeMajor >= 20)) {
    console.error(
      "\n[缺少构建环境] 需要 Node.js 20 及以上，当前为 " +
        process.versions.node +
        "；请升级 Node.js 后重试。本次未执行任何构建或打包操作。",
    );
    process.exitCode = 1;
    return;
  }
  const unknown = args.filter((arg) => arg !== "--skip-build");
  if (unknown.length > 0) throw new Error(`未知参数：${unknown.join(" ")}（使用 --help 查看用法）`);
  const skipBuild = args.includes("--skip-build");

  if (process.platform !== "win32" && process.platform !== "darwin") {
    throw new Error(`当前平台 ${process.platform} 不受支持：只支持 Windows 与 macOS`);
  }

  // 在任何构建/打包动作之前完成必需工具检查；缺失时只打印中文提示并正常退出（不抛异常）。
  const missingMessage = checkEnvironment(skipBuild);
  if (missingMessage) {
    console.error("\n" + missingMessage);
    process.exitCode = 1;
    return;
  }
  // 接着核对打包脚本、契约与所需仓库文件，缺失时同样只打印中文提示并退出 1。
  const missingFiles = findMissingRepoFiles(process.platform, ROOT, skipBuild);
  if (missingFiles.length > 0) {
    console.error("\n" + formatMissingRepoFiles(missingFiles, skipBuild));
    process.exitCode = 1;
    return;
  }

  const version = readVersion();
  console.log(`dsh-web-launcher ${version} 构建开始（平台：${process.platform}）`);

  if (skipBuild) {
    console.log("已指定 --skip-build：跳过前端与 cargo 构建，复用已有 release 产物");
  } else {
    buildWeb();
    run("cargo", ["build", "--release"]);
  }

  const zipPath = process.platform === "win32" ? packageWindows(version) : packageDarwin(version);
  if (!existsSync(zipPath)) throw new Error(`打包结束后未找到预期 zip：${path.relative(ROOT, zipPath)}`);

  console.log("\n构建完成：");
  console.log(`  ZIP:    ${path.relative(ROOT, zipPath)}`);
  console.log(`  SIZE:   ${statSync(zipPath).size} bytes`);
  console.log(`  SHA256: ${sha256(zipPath)}`);
}

// 仅作为脚本直接运行时执行主流程；被测试 import 时不触发构建。
const invokedPath = process.argv[1] ? path.resolve(process.argv[1]) : "";
if (invokedPath === fileURLToPath(import.meta.url)) {
  try {
    main();
  } catch (err) {
    console.error(`\n构建失败：${err instanceof Error ? err.message : String(err)}`);
    process.exitCode = 1;
  }
}
