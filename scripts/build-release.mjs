#!/usr/bin/env node
// 跨平台的一键构建脚本（Node 20+，仅支持 Windows / macOS）：
//   前端（npm ci + npm run build）→ cargo build --release → 生成版本化发行 zip。
// 用法：node scripts/build-release.mjs [--skip-build]
// 也可在 Windows 双击根目录 build-release.bat，或在 macOS 双击 build-release.command。

import { spawnSync } from "node:child_process";
import { createHash } from "node:crypto";
import { copyFileSync, existsSync, mkdirSync, readFileSync, statSync } from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

const ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const RELEASE_DIR = path.join(ROOT, "release");

/** 打印命令行帮助。 */
function printHelp() {
  console.log("用法：node scripts/build-release.mjs [--skip-build]");
  console.log("  --skip-build  跳过前端与 cargo 构建，直接复用已有的 release 产物重新打包");
  console.log("产物：");
  console.log("  Windows: release/dsh-web-launcher-<版本>-win-x64.zip");
  console.log("  macOS:   release/dsh-web-launcher-<版本>-macos-<arch>.zip（arch 为 arm64 或 x64）");
}

/** 从 Cargo.toml 读取 [package] 的 version。 */
function readVersion() {
  const manifest = readFileSync(path.join(ROOT, "Cargo.toml"), "utf8");
  const match = manifest.match(/^version\s*=\s*"([^"]+)"/m);
  if (!match) throw new Error("无法从 Cargo.toml 读取版本号");
  return match[1];
}

/** 同步执行子命令（继承标准输入输出），非零退出或启动失败时抛错。 */
function run(command, args, options = {}) {
  console.log(`\n> ${command} ${args.join(" ")}`);
  const result = spawnSync(command, args, { cwd: ROOT, stdio: "inherit", ...options });
  if (result.error) throw new Error(`无法启动命令 ${command}：${result.error.message}`);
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
  if (result.error) throw new Error(`无法启动命令 ${line}：${result.error.message}`);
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

/** 打包 Windows 发行 zip：暂存 exe + README 到版本目录，再调用 PowerShell 打包脚本。 */
function packageWindows(version) {
  const exeSource = path.join(ROOT, "target", "release", "dsh-web-launcher.exe");
  if (!existsSync(exeSource)) {
    throw new Error(`缺少 release 可执行文件：${path.relative(ROOT, exeSource)}（请去掉 --skip-build 重新构建）`);
  }
  const stagingDir = path.join(RELEASE_DIR, `dsh-web-launcher-${version}`);
  mkdirSync(stagingDir, { recursive: true });
  console.log(`\n暂存发行文件到 ${path.relative(ROOT, stagingDir)} ...`);
  copyFileSync(exeSource, path.join(stagingDir, "dsh-web-launcher.exe"));
  copyFileSync(path.join(ROOT, "README.md"), path.join(stagingDir, "README.md"));

  run("powershell.exe", [
    "-NoProfile",
    "-ExecutionPolicy",
    "Bypass",
    "-File",
    path.join(ROOT, "scripts", "package-release.ps1"),
  ]);
  return path.join(RELEASE_DIR, `dsh-web-launcher-${version}-win-x64.zip`);
}

/** 归一化 macOS 架构名：x64 保持 x64，arm64 保持 arm64（与 package-macos.sh 的 uname -m 映射一致）。 */
function macArchName() {
  return process.arch === "x64" ? "x64" : process.arch;
}

/** 打包 macOS .app 与 zip：复用已构建的 release 二进制，调用 package-macos.sh 并设置 SKIP_BUILD=1。 */
function packageDarwin(version) {
  run("bash", [path.join(ROOT, "scripts", "package-macos.sh")], {
    env: { ...process.env, SKIP_BUILD: "1" },
  });
  return path.join(RELEASE_DIR, `dsh-web-launcher-${version}-macos-${macArchName()}.zip`);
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
  const unknown = args.filter((arg) => arg !== "--skip-build");
  if (unknown.length > 0) throw new Error(`未知参数：${unknown.join(" ")}（使用 --help 查看用法）`);
  const skipBuild = args.includes("--skip-build");

  if (process.platform !== "win32" && process.platform !== "darwin") {
    throw new Error(`当前平台 ${process.platform} 不受支持：只支持 Windows 与 macOS`);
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

try {
  main();
} catch (err) {
  console.error(`\n构建失败：${err instanceof Error ? err.message : String(err)}`);
  process.exitCode = 1;
}
