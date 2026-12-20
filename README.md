# DSH Web Launcher

Windows 桌面启动器：把 DeepSeek Harness 的 `dsh web` 封装成可视化管理工具。

- **后端**：Rust（单一可执行文件，提供 CLI + 本地 HTTP API/SSE + 静态托管前端）
- **前端**：React 19 + TypeScript + Vite（`web/`），生产构建产物 `web/dist` 在编译期嵌入 exe，运行时无需附带前端目录
- **界面**：单窗口多页（服务概览 / 启动设置 / 插件管理 / 版本与升级）+ 底部可收起/展开的日志抽屉；使用 Windows 原生内嵌 WebView2 桌面窗口承载启动器界面与 DSH Web UI（不依赖外部浏览器）；处于低完整性（Low Integrity）等 Windows 限制环境时明确提示并改为手动在浏览器打开（不尝试创建 WebView2 或启动浏览器）

## 功能对照

| 需求 | 实现 |
| --- | --- |
| 封装 `dsh web` 命令 | 解析 `dsh.cmd`/`dshPath`，按配置拼装参数启动；支持启动/停止/重启、状态与版本探测 |
| 醒目显示 http:// 前端 URL | 概览页大号显示 DSH Web URL（含 token），操作区为「打开 Web UI」主按钮 + 「复制链接」；打开方式由「启动设置」的 windowMode（内嵌桌面窗口 / 默认浏览器）决定；URL 从 dsh 启动日志中解析，不再怕日志刷屏 |
| 重启 / 选择版本升级 | 「版本与升级」页按语义化版本降序列出 latest/预发布/当前版本（最新在最上方、默认选中 latest，缺 tags 时以最高版本号兜底），可切换版本执行升级（npm 全局安装）；默认升级前先停止运行中或启动中的 dsh 并确认退出，安装期间禁止启动/重启 dsh，成功后自动启动新版本并刷新入口，安装失败则自动恢复运行原版本 dsh（均写入日志）；关闭自动重启时保留运行中的 dsh，不主动停止/重启；版本列表默认只展示最新 5 个，可「展开全部 / 收起」 |
| 插件管理 | 「插件管理」页列出当前 profile 的第三方插件（仅 `package.json` 的 `dependencies`，排除 `@deepseek-ai/*` 官方随附插件），显示版本、来源与启用状态；支持搜索/筛选、单个启停、批量关闭/启用/删除（删除需确认）；仅 npm registry 来源的插件可升级，版本列表默认最新 5 个并可展开/收起，默认选中 latest，也可指定任意已发布版本升级；写操作前如 DSH 在运行会先停止，操作后自动重启并提示结果 |
| 单文件发行（内嵌前端） | 构建时把 `web/dist` 的全部静态资源编入 exe，运行时从内存响应 GET/HEAD，支持 SPA 路由回退与路径穿越拒绝；外部 `web/dist` 可用于开发覆盖（见「前端资源内嵌与外部覆盖」） |
| 独立日志窗口，可收起/展开 | 底部日志抽屉：全局收起/点击展开，实时 SSE 日志流、按来源过滤（stdout/stderr/system/upgrade）、搜索、清空、自动滚动 |
| `--host` / `--trusted-host` 等做成设置并透传 | 「启动设置」页支持 profile、dshPath、host、port、publicUrl、trustedHosts、noOpen、tlsCert/tlsKey、extraArgs、autoStart、windowMode、日志缓冲大小；`--host` 提供本机 IP 下拉框，自动获取当前系统可用地址并在候选中标注推荐地址（默认路由 / 有网关的局域网 IPv4 优先）；打开/刷新设置页始终按上次保存的选择显示（含留空与手动输入），不会自动填入或覆盖。可按网卡切换、选择「手动输入…」或留空使用 dsh 默认值；右侧实时显示最终命令预览，保存后透传给 dsh 实际执行 |
| 先设计稿审核再开发 | 设计稿在 `design/`（方向 A：专业科技·冷灰蓝浅色），三页 1280×800 设计机检通过；实现 UI 与设计稿一致 |
| 图标复用 DeepSeek Harness 桌面版 | 标题栏品牌图标、页面 favicon 与 Windows 可执行文件图标均取自本机 DeepSeek Harness 桌面版的 `resources/icon.png`（鲸鱼图标），不再是占位的字母 D |
| 桌面版应用（内嵌 WebView2） | 启动后直接以原生 WebView2 窗口打开启动器界面，双击启动时自动隐藏独占控制台；概览页点击「打开 Web UI」按「启动设置」中选择的方式打开（默认内嵌 WebView2 桌面窗口，可切换为默认浏览器），也提供「复制链接」；关闭全部窗口后启动器优雅退出并停止 dsh |
| 低完整性环境降级 | 进程完整性级别为 Low/Untrusted 时 Windows 无法创建 WebView2（`msedgewebview2.exe` 会崩溃），也无法从低完整性进程启动 Chrome/Edge（Mojo/命名管道拒绝访问）：启动器不尝试创建内嵌窗口或自动打开浏览器，保持控制台可见并输出含启动器 URL 的中文提示（stderr + 系统日志），请复制 URL 到普通浏览器手动打开，或从资源管理器/普通终端（中完整性）运行；`openWindowOnLaunch=true` 同样仅提示手动打开；`POST /api/open` 在低完整性下对任意 mode 返回 409 中文错误并写日志（不返回成功） |

## 快速使用（发行包）

发行包位于按版本隔离的 `release/dsh-web-launcher-<版本>/`（当前为 `release/dsh-web-launcher-0.1.5/`），只需分发一个可执行文件；前端已编译进 exe，不再附带 `web/` 目录：

```
release/dsh-web-launcher-0.1.5/
├─ dsh-web-launcher.exe     # 单文件主程序（release 构建，内含前端静态资源）
└─ README.md
```

> 打包脚本只操作与 `Cargo.toml` 版本匹配的 `release/dsh-web-launcher-<版本>` 目录，不会覆盖或删除旧的未版本化 `release/dsh-web-launcher/` 目录或历史 zip。若该版本启动器正在运行，请先退出再重新打包；不要停止用户正在使用的旧进程。

1. 双击 `dsh-web-launcher.exe`（或命令行运行）：等价于 `serve`，会启动本地 API（默认 `http://127.0.0.1:17800`）、自动启动 dsh，并用内嵌 WebView2 桌面窗口打开启动器界面（独占控制台会自动隐藏）。若当前进程处于低完整性（如受限沙箱），不会创建桌面窗口或启动浏览器，请按控制台/日志提示的 `http://127.0.0.1:<apiPort>/` 地址在普通浏览器中手动打开。
2. 若 dsh 启动成功，概览页会显示 `http://127.0.0.1:<port>/?token=...`，点击「打开 Web UI」会按「启动设置 → 打开 Web UI 的方式」打开（默认「内嵌桌面窗口」，可切换为「默认浏览器」；低完整性环境按上文提示手动打开），或点击「复制链接」；也可在设置中关闭 `--no-open` 让 dsh 自行打开。
3. 关闭全部启动器/Web UI 窗口后启动器会优雅退出并停止 dsh；从终端启动时 Ctrl+C 同样有效。
4. 首次运行生成的配置在 `%APPDATA%\dsh-web-launcher\config.json`。

### 前端资源内嵌与外部覆盖

- exe 内置编译时的 `web/dist`（`index.html`、带哈希的 JS/CSS、图标等），启动和提供页面不依赖磁盘上的前端目录；SPA 路由回退到内嵌 `index.html`。
- 开发调试或临时替换界面时，可用外部目录覆盖内嵌资源：
  1. `DSH_LAUNCHER_WEB_DIR` 环境变量：设置后只检查该目录（须包含 `index.html`）；目录无效时直接回退内嵌资源，不再搜索其它外部位置。
  2. 未设置该变量时，按顺序检查 `exe目录\web\dist`、`exe目录\..\..\web\dist`、`exe目录\..\web\dist`、当前工作目录的 `web\dist`、以及项目根目录的 `web\dist`（最后一项供开发构建使用）；取第一个包含 `index.html` 的目录。
- 有效外部目录会整体替代内嵌资源；正式单 exe 发行时不附带 `web/`。修改前端后若使用内嵌版，需重新构建 exe；Windows 上运行中的旧 exe 无法被覆盖，请先退出旧启动器。

### 插件管理

- 「插件管理」页只列出当前 profile 的第三方插件：读取 profile 的 `package.json` 的 `dependencies`，并排除 `@deepseek-ai/*` 官方包；启用状态来自 `dsh.profile.bundles`。
- 来源分类：本地路径（file/link/portal/workspace）、Git（github/gitlab/bitbucket/git+/git@/.git）、URL（http/https）与 npm registry（其余）；**只有 registry 来源可以升级**，其它来源仍可启停或删除。
- 启用/关闭：一次原子写回 profile 的 `package.json`（保留其它字段，2 空格缩进、末尾换行）；批量操作一次写盘，幂等无变化不写盘。
- 升级：先通过 `pnpm view <name> versions dist-tags --json` 查询版本，未指定版本时取 `dist-tags.latest`，指定版本必须存在；随后执行 `dsh plugin --profile <profile> add <name>@<版本> --save-exact`。删除执行 `dsh plugin --profile <profile> remove <name...>`。
- 安全与互斥：插件写操作串行执行；若 DSH 正在运行会先停止，操作完成（无论成败）后自动重启并在响应/界面中提示重启失败警告；DSH 升级进行中时插件管理接口返回 409，插件写操作进行中时也不能启动 DSH 升级；写接口校验 `Origin`，仅接受本机 HTTP 来源（无 `Origin` 的本机 CLI 放行）。

> 依赖：内嵌窗口需要系统已安装 **Microsoft Edge WebView2 Runtime**（Windows 11 通常自带；缺失时启动会弹出中文提示并退出）。WebView2Loader.dll 已内嵌在 exe 中，首次运行释放到 `%LOCALAPPDATA%\dsh-web-launcher\WebView2Loader.dll`。dsh 和 npm 需在 PATH 中或已全局安装（默认会查找 `%APPDATA%\npm\dsh.cmd`）。
>
> 说明：`dsh-web-launcher.exe` 是控制台子系统程序；双击启动时若为独占控制台会调用 `FreeConsole` 脱离黑窗，从命令行/共享终端运行仍可看到启动输出（`--no-window` 强制不创建 GUI 窗口，仅提供 API 并通过浏览器打开）。
>
> 低完整性（Low Integrity）环境（例如受限沙箱会话）：`msedgewebview2.exe` 会崩溃并导致控制器创建失败（`HRESULT 0x8000FFFF`）；同时低完整性进程启动 Chrome/Edge 会因 Mojo/命名管道访问被拒（`0x5`）而退出，`ShellExecuteW` 也可能返回成功但浏览器立即结束。启动器通过进程令牌的 `TokenIntegrityLevel` 检测完整性，处于 Low/Untrusted 时不尝试创建 WebView2，也不尝试自动打开浏览器：stderr 与系统日志给出中文提示和启动器 URL，保持控制台可见并继续提供 API，请复制 URL 到普通浏览器手动打开（例如从资源管理器/普通终端以中完整性运行启动器，或手动访问提示的地址）。`openWindowOnLaunch=true/false` 都不再自动打开浏览器；`POST /api/open` 任意 mode 均返回 409 中文错误。若需要内嵌桌面窗口，请在资源管理器或普通终端（中完整性）中启动 `dsh-web-launcher.exe`。
>
> Windows 安全提示（“无法验证发布者”/“打开文件 - 安全警告”）：自编译未签名的 exe/zip 从网络/压缩包复制后可能带有 Mark-of-the-Web（`Zone.Identifier`），Windows 附件管理器会显示未知发布者警告。建议优先对发行包执行 **右键 → 属性 → 解除锁定**，或在解压目录运行 `Get-ChildItem -Recurse | Unblock-File` / 对 zip 运行 `Unblock-File release\dsh-web-launcher-0.1.5-win-x64.zip`；仓库的 `scripts/package-release.ps1` 在打包时自动清理 `Zone.Identifier` 并校验。启动器不会也无需关闭系统 SmartScreen/安全策略，也不会修改全局系统设置。

## 命令行（CLI）

```bash
dsh-web-launcher                                      # 等价 serve
dsh-web-launcher serve [--api-port <port>] [--no-window] [--no-autostart] [--config <path>]
dsh-web-launcher status                               # 查看运行状态（无实例时输出 not running，退出码 0）
dsh-web-launcher start | stop | restart               # 启动 / 停止 / 重启 dsh
dsh-web-launcher open                                 # 在当前 DSH Web URL 打开窗口（GUI 模式用内嵌 WebView2）
dsh-web-launcher logs [-f] [--lines N]                # 查看日志（-f 跟随）
dsh-web-launcher config path | get [key] | set <key> <value|json>
dsh-web-launcher versions [--refresh]                 # 列出 npm 上的 dsh 版本与 dist-tags
dsh-web-launcher upgrade <version> [--no-restart]     # 升级并等待完成
dsh-web-launcher --version | --help
```

全局选项：`--api-port <port>`（默认 17800，或 `DSH_LAUNCHER_API_PORT`）、`--config <path>`（或 `DSH_LAUNCHER_CONFIG`）。

环境变量：`DSH_LAUNCHER_API_PORT`、`DSH_LAUNCHER_CONFIG`、`DSH_LAUNCHER_NPM`、`DSH_LAUNCHER_WEB_DIR`、`DSH_LAUNCHER_PNPM`（插件版本查询使用的 pnpm 程序，默认 `pnpm.cmd`）、`DSH_LAUNCHER_DSH_HOME`（覆盖 DSH home，优先于 `DSH_HOME`，用于测试隔离）（另有测试用 `DSH_LAUNCHER_APPDATA`）。

## 配置

路径：`%APPDATA%\dsh-web-launcher\config.json`（不存在时使用默认值并自动落盘）。字段：

```json
{
  "profile": "web",
  "dshPath": null,
  "host": null,
  "port": null,
  "noOpen": true,
  "publicUrl": null,
  "trustedHosts": [],
  "tlsCert": null,
  "tlsKey": null,
  "extraArgs": [],
  "autoStart": true,
  "openWindowOnLaunch": true,
  "windowMode": "app",
  "logBufferSize": 5000
}
```

- `dshPath`：dsh 可执行文件路径；`null` 时按 PATH → `%APPDATA%\npm\dsh.cmd` 解析。
- `host`：传给 dsh 的 `--host` 绑定地址；`null` 表示不传（使用 dsh 默认值）。「启动设置」页通过 `GET /api/local-ips` 自动探测本机可用 IPv4/IPv6 地址并在候选中标注推荐地址（默认路由 / 有网关的局域网 IPv4 优先）；设置页始终按已保存配置回显，不会自动填入或覆盖：`null` 显示「留空（使用 dsh 默认值）」，已保存的地址或手动输入在重新打开/刷新后保持选中，支持按网卡下拉切换、「手动输入…」填写任意 IP/主机名或选择「留空（使用 dsh 默认值）」。
- `port`：`null` 不传，`0` 为随机端口，其余 0–65535。
- `tlsCert` / `tlsKey`：必须成对填写。
- `publicUrl`：必须 `http://` 或 `https://` 开头。
- `trustedHosts`：每项生成一个 `--trusted-host <authority>`，自动去空去重。
- `windowMode`：`"app"`（内嵌 WebView2 桌面窗口；`--no-window` 或 WebView2 不可用时回退 Edge/Chrome `--app` 独立窗口，再回退默认浏览器）或 `"browser"`（默认浏览器；通过 `ShellExecuteW` 调用系统默认浏览器打开）。低完整性环境不自动打开任何窗口/浏览器，`POST /api/open` 返回 409，请手动在浏览器访问提示的 URL。
- `extraArgs`：原样追加到 dsh 命令末尾，用于透传未在表单列出的参数。

实际传给 dsh 的参数顺序：
```
<dshPath> --profile <profile> [--host <host>] [--port <port>] [--public-url <url>]
[每个 trustedHost 一个 --trusted-host <h>] [--no-open]
[--tls-cert <c> --tls-key <k>] [extraArgs...]
```
保存设置后若 dsh 正在运行，不会自动重启（日志会提示需重启后生效）。

## HTTP API（默认 127.0.0.1:17800）

- `GET /api/health` → `{ ok, version }`
- `GET /api/status`；`POST /api/start | /api/stop | /api/restart`（dsh 升级进行中时，`start` 与 `restart` 返回 409 中文错误，不启动新进程；`stop` 仍可用于中止运行）
- `GET /api/config` / `PUT /api/config`
- `GET /api/command-preview` → `{ program, args, commandLine }`
- `GET /api/local-ips` → `{ ips: [{ address, interface, family: "ipv4" | "ipv6", recommended }], recommended, error? }`（枚举本机 OperStatus=Up 的非环回/非链路本地单播地址，推荐默认路由 IPv4；自动探测失败时 ips 为空并带中文 error）
- `GET /api/logs?after=<seq>&limit=<n>` → `{ lines, nextSeq, total }`
- `GET /api/events`（SSE：`status` / `log` / `upgrade` 事件，15s 心跳）
- `GET /api/versions[?refresh=1]` → `{ current, tags, versions, error? }`
- `POST /api/upgrade { version, restart? }` → 202；`GET /api/upgrade/status`（`restart` 默认 `true`）。升级任务在安装前先停止初始状态为 `starting`/`running` 的 dsh 并等待 `stopped`，停止未确认则取消 npm 安装并返回 `phase=error`；安装期间 `phase=running`，`/api/start` 与 `/api/restart` 返回 409。安装成功后若 `restart=true` 自动启动新版本；若 npm 安装失败，已停止的原 dsh 会自动恢复运行，`message` 保留 npm 失败原因并追加恢复结果（`restart=false` 不主动停止或重启运行中的 dsh）
- `GET /api/plugins` → `{ profile, profileDir, plugins, error? }`（插件项含 `name/version/spec/enabled/source/upgradable`）
- `GET /api/plugins/versions?name=<pkg>` → `{ name, current, latest, tags, versions, error? }`（仅 registry 来源；`pnpm view` 失败时 `error` 有中文说明、`versions` 为空）
- `POST /api/plugins/enable` / `POST /api/plugins/disable` `{ names: [...] }` → `{ changed, unchanged, restarted, warning, plugins }`
- `POST /api/plugins/remove` `{ names: [...] }` → `{ removed, restarted, warning, plugins }`
- `POST /api/plugins/upgrade` `{ name, version? }` → `{ name, from, version, restarted, warning, plugins }`（缺省取 `dist-tags.latest`，`version` 必须已发布）
- 插件写接口错误返回 `{ error }`（中文）；DSH 升级进行中或插件操作进行中冲突返回 409，非本机 `Origin` 返回 403。
- `POST /api/open`（可选 JSON 体 `{ "mode": "browser" | "webview" }`）→ `{ ok, mode, url }`（不传 mode 沿用配置 windowMode；显式 `browser` 强制系统默认浏览器（低完整性下不调用）；显式 `webview` 强制内嵌 WebView2 窗口；返回 mode 为 `webview`/`app`/`browser`/`none`；无 URL 时 409；非法 mode 时 400 中文错误；低完整性（Low Integrity）时任意 mode（webview/browser/未指定）均返回 409 中文错误「无法创建内嵌 WebView2 桌面窗口或启动浏览器；请在浏览器中手动打开：<url>」并写 system 日志，不启动窗口/浏览器）
- `POST /api/logs/clear`

## 开发与构建

前置要求：Node 20+/npm、Rust 1.98（edition 2024）。全新克隆首次构建需要联网下载 npm 与 Cargo 依赖（`npm ci` 按 `web/package-lock.json` 安装，`cargo build/test` 按 `Cargo.lock` 拉取）；本机已有可用缓存时可给 cargo 命令加 `--offline`。仓库仅跟踪源码、构建脚本、测试与文档；`target/`、`release/`、`0-AI-WorkSpace/`、`.vscode/`、`web/node_modules/`、`web/dist/` 均由 `.gitignore` 忽略。

```bash
# 干净克隆后从源码编译并运行
cd web
npm ci                   # 首次/干净克隆必须：按 package-lock.json 安装前端依赖
npm run build            # tsc --noEmit && vite build，输出 web/dist
cd ..

cargo build              # 读取并内嵌 web/dist；依赖已缓存时可加 --offline
cargo run -- --no-window --no-autostart --api-port 17800   # 仅本地 API/内嵌前端，不弹窗、不自动启动 dsh
# 或运行默认桌面模式：cargo run

# 前端可单独做类型检查
cd web && npm run typecheck && cd ..

# 后端其它命令（依赖已缓存时可加 --offline）
cargo build --release
cargo test
# 说明：build.rs 在编译期递归扫描 web/dist 生成内嵌资源表，资源变更会触发重建；
# 缺少 web/dist/index.html 时构建失败，并提示先在 web/ 执行 npm ci && npm run build。
# build.rs 还会查找 Windows SDK 的 rc.exe，把 assets/app.ico 编入 exe 图标资源；
# 找不到时仅打印 cargo:warning 并跳过（可用环境变量 RC_EXE 指定 rc.exe 路径）

# 黑盒端到端测试（假 dsh / 假 npm 夹具，33 项断言）与前端静态检查
bash tests/run-e2e.sh
node tests/version-list.test.mjs
node tests/ui-check.mjs

# GUI 冒烟（真实 WebView2 窗口 + 假 dsh / PowerShell 窗口助手，8 项断言）
# 需要在 Medium 及以上完整性环境运行；Low Integrity 下必须如实报告不支持并退出非零（不假通过）
bash tests/run-gui-smoke.sh

# 低完整性降级回归（受限/Low Integrity 环境必跑）
bash tests/low-integrity-smoke.sh

# 发行包打包（Windows PowerShell；版本取自 Cargo.toml，仅处理 release/dsh-web-launcher-<版本>，校验 exe 版本并清理该目录旧 web/、清除 debug.log/Zone.Identifier 后生成/校验单文件发行 zip）
powershell -ExecutionPolicy Bypass -File scripts/package-release.ps1
```

源码结构：
- `src/`：`config.rs`、`args.rs`、`logbuf.rs`、`process.rs`（进程与 Job Object 进程树管理）、`runner.rs`、`upgrade.rs`、`plugins.rs`（第三方插件清单/启停/删除/升级与写互斥）、`open.rs`、`webview.rs`（原生 COM 手写 WebView2 桌面窗口宿主，含窗口线程、完成回调、内嵌 Loader 释放）、`netinfo.rs`（本机网卡 IP 枚举与推荐逻辑，Windows `GetAdaptersAddresses`）、`api.rs`（Axum 路由/SSE/静态托管）、`cli.rs`、`http_client.rs`、`main.rs`
- `web/src/`：`App.tsx`、`state/LauncherContext.tsx`、`pages/{Overview,Settings,Plugins,Upgrade}Page.tsx`、`components/{Shell,LogDock,Icon,Switch}.tsx`、`lib/`（含 `versionList.ts`：版本列表前 5 / 展开收起）、`styles/`
- `design/`：用户审核通过的设计稿（`tokens.css`、`app.css`、`home.html`、`settings.html`、`upgrade.html`、`brand-icon.png`）
- `assets/` 与 `build.rs`：Windows 应用图标 `app.ico`、资源脚本 `app.rc` （编译期扫描 `web/dist` 生成内嵌资源表并追踪变更）及编译期 rc.exe 图标嵌入逻辑；`assets/WebView2Loader.dll`（x64，来自 VS 私有程序集 1.0.3967.48，编译期 `include_bytes!` 内嵌）
- `web/public/brand-icon.png`：复用 DeepSeek Harness 桌面版图标（1024×1024 PNG），用于标题栏与 favicon
- `tests/`：`fake-dsh/`、`fake-npm/`、`backend.rs`（Rust 集成测试）、`version-list.test.mjs`（可见版本前 5/展开收起纯函数单测）、`e2e.mjs`、`run-e2e.sh`、`ui-check.mjs`、`gui-smoke.mjs`、`run-gui-smoke.sh`、`low-integrity-smoke.mjs`、`low-integrity-smoke.sh`、`win-gui-helper.ps1`
- `scripts/package-release.ps1`：单文件发行包打包脚本（从 `Cargo.toml` 读取版本，只定位版本隔离目录 `release/dsh-web-launcher-<版本>`、不触碰旧的未版本化目录，校验 exe 版本匹配、清理该版本目录内历史 `web/` 残留并校验 zip 不含 `web/` 条目、删除 debug.log 杂项、递归 `Unblock-File` 清除 `Zone.Identifier`、生成并校验版本化 zip）
- `0-AI-WorkSpace/`：本地计划与进度草稿目录（已由 `.gitignore` 忽略，不随仓库分发）

## 测试与验证记录

- 后端单元测试 74/74（含 WebView2、低完整性判定、开窗请求解析、npm 11/12 输出解析、本机 IP 过滤与推荐逻辑等）、集成测试 4/4 全过（`cargo test --offline`）。
- 黑盒 e2e 33/33 PASS（H1、H2、CLI1–3、S0、C1–7、O1–3、S1–3、L1–4、R1–2、V1–2、U1–3、T1、F1、Z1；新增 H2 校验 `GET /api/local-ips` 的结构与推荐项），含停止后进程树退出、SSE、升级成功/失败、受限环境无孤儿进程等；耗时约 11 秒。
- 前端静态检查 21 项全 PASS（0 FAIL / 0 WARN）。
- 真实后端 + 无头 Edge 交互联调：设置页 TLS 成对校验、trustedHosts chip 保存、日志抽屉展开/过滤/收起、hash 路由、视觉对照 1280×800/1024×768 均已验证（使用假 dsh 夹具）。
- 图标复用：`web/public/brand-icon.png` 取自 DeepSeek Harness 桌面版 `resources/icon.png`（128,820 字节）；`assets/app.ico` 经 `build.rs` 由 Windows SDK `rc.exe` 嵌入 exe，`ExtractAssociatedIcon` 提取复核为鲸鱼图标；`preview_page` 1280×800 确认标题栏与 favicon 生效。
- 低完整性降级冒烟（`bash tests/low-integrity-smoke.sh`，release 二进制，当前 Low Mandatory Level / rid 4096）：6/6 PASS（约 4.6 秒）—— A0 低完整性环境与端口检查；A1 不带 `--no-window`、`openWindowOnLaunch=true`、`autoStart=true` 启动后 `/api/health` 正常且 `status=running`/URL 含 token；A2 `/api/logs` 的 system 行与 stderr 含「低完整性/WebView2/手动打开」提示、无自动打开浏览器声明且未尝试创建 WebView2（webviewCreationTrace=0）；A3 `POST /api/open`（webview/browser/未指定 mode）均返回 409 中文错误含「低完整性」「手动打开」、无 msedge/chrome/WebView2 后代进程、服务继续 running；A4 无新 `msedgewebview2.exe` 进程/启动器可见窗口/新崩溃事件（Application 1000/1001）；A5 清理后无残留进程与窗口、17998/31998 端口释放。
- 桌面 GUI 冒烟（`bash tests/run-gui-smoke.sh`）已在当前低完整性环境验证拒绝假通过：直接附加运行的 `gui-report.json` 为 `lowIntegrityAbort=true`、ENV SKIP（原因「低完整性环境不支持 WebView2 桌面窗口，请使用 low-integrity-smoke」），wrapper 返回退出码 3 且不启动 launcher/WebView2。早期阶段记录的 8/8 PASS 已确认是**假阳性**（旧 B2 仅检查子窗口/`msedgewebview2.exe` 进程存在，未断言 WebView2 控制器创建成功；当时日志实际只有「环境已创建」随后崩溃 `HRESULT 0x8000FFFF`）。脚本已强化为必须看到系统日志「WebView2 控制器已创建并请求导航」且不得出现 `WebView2 错误`/`创建 WebView2 控制器失败`；真实 WebView2 内嵌窗口创建需在 Medium 及以上完整性的普通桌面会话验证。
- 真实 dsh 启动日志捕获实测（隔离 `DSH_HOME` 到工作区，绕过沙箱禁止写 `~/.dsh`）：以 release 二进制 `serve --no-window` 托管真实 dsh 0.2.2-rc.5，从 `POST /api/start` 到 running 后 `GET /api/logs` 完整收到启动器 system 日志（启动、就绪、停止）、真实 dsh 的 stdout（`dsh web: http://127.0.0.1:31989/?token=...`）及从日志解析出的 URL；完整日志序列 seq1–7（启动/就绪/停止退出）；`POST /api/open {"mode":"safari"}` 返回 400 中文错误；`preview_page`/`look_design` 1280×800 确认概览页三按钮顺序为「浏览器打开」「桌面 WebView 打开」「复制链接」且布局正常（该轮为当时布局；后续 m02094 已回退为「打开 Web UI」+「复制链接」两按钮，见下一条）。
- 浏览器打开修复与安全提示处理：`src/open.rs` 的 `open_default_browser` 改用 `ShellExecuteW("open")` 直接打开 URL，修复旧 `cmd.exe /D /S /C start "" "<url>"` 经 Rust 参数转义后命令畸形、弹出 Windows「找不到 \\ 文件」错误框的问题；低完整性下 CLI/API 不再自动打开浏览器也不虚报成功（手动访问提示 URL）。真实低完整性 Chrome/Edge 探测确认浏览器无法启动（Chrome 日志 OpenProcess/Mojo `0x5` 拒绝访问、退出码 `0xFFFF7001`）；`scripts/package-release.ps1` 自动删除 `debug.log`、递归 `Unblock-File` 清除 `Zone.Identifier` 并校验发行包与 zip 无 MOTW。
- 版本列表排序与红色报错修复：`GET /api/versions` 改用单次 `npm view @deepseek-ai/dsh versions dist-tags --json`（`parse_npm_view_info` 同时解析 versions 与 dist-tags；dist-tags 缺失/格式异常时 tags 为空且不再返回整页错误）；前端 `sortVersionsDesc` 按语义化版本降序展示、`latestVersion` 在无 latest 时取最高版本。真实 npm 53 个版本联调：最新 0.3.0-rc.2 在最上方并默认选中、当前 0.2.2-rc.5 标「当前」、无红色错误横幅；`preview_page`/`look_design` 1280×800 截图确认。e2e 32/32 PASS、UI 静态检查 0 FAIL/0 WARN。
- 概览页按钮回退与本机 IP 自动填入（m02094）：概览页操作区恢复为「打开 Web UI」主按钮 + 「复制链接」两按钮，点击主按钮不再显式指定 mode，由「启动设置」的 windowMode 决定（内嵌桌面窗口 / 默认浏览器）；「--host 绑定地址」改为下拉框，调用 `GET /api/local-ips` 自动探测并默认填入推荐 IP（本机实测 6 个地址，推荐 `192.168.31.187 · 以太网`，其余为 Tailscale/VMware/vEthernet IPv4 与 Tailscale IPv6），支持按网卡切换、「留空（使用 dsh 默认值）」与「手动输入…」任意地址；配置 host 为 null 时重新打开设置页自动填入推荐项（`preview_page`/`look_design` 1280×800 截图确认），命令预览实时显示所选 `--host`。回归：cargo test 73/73 + 集成 4/4、e2e 33/33 PASS（新增 H2 /api/local-ips 结构断言）、UI 静态检查 21 项全 PASS、低完整性冒烟 6/6 PASS（release 二进制）；发行包与 zip 已重打包并冒烟。

- npm 12 版本查询兼容性修复（m02485）：npm 12.0.2 起 `npm view @deepseek-ai/dsh versions dist-tags --json` 多字段输出由顶层对象变为单元素数组 `[{"versions":[...],"dist-tags":{...}}]`（npm/cli #9160、#9745）；`src/upgrade.rs` 的 `parse_npm_view_info` 先解包该数组再复用 versions/dist-tags 解析逻辑，保留 npm 11 顶层对象与旧数组/字符串格式兼容。新增单测 `parse_npm_view_info_npm12_wrapped_array`；以真实 npm@12.0.2（临时 npx 缓存 + `DSH_LAUNCHER_NPM` 包装脚本）启动新 release 进程（17996）实测 `GET /api/versions?refresh=1` 返回 `current=0.2.2-rc.5`、`tags.latest=0.3.0-rc.2`、53 个版本、`error=null`；npm 11.19.1/11.11.0 对象输出仍正常。回归：cargo test 74/74 + 集成 4/4、e2e 33/33 PASS；发行包已重打包。

- 启动设置 --host 保留上次保存的选择（0.1.5，m01832）：移除 `web/src/pages/SettingsPage.tsx` 中在 host 为空时自动填入推荐 IP 的 effect 与相关 ref；表单始终由已保存配置派生，`host=null` 显示「留空（使用 dsh 默认值）」，已保存的非推荐地址/手动输入/留空在保存并刷新重开后原样回显；`GET /api/local-ips` 仍用于下拉候选项，推荐地址仅标注「（推荐）」，提示明确「不会自动填入或覆盖」「始终按上次保存的选择显示」。后端配置语义不变（`host` 为 `null` 不传 `--host`）。验证：`cargo test --offline` 单测 91/91、集成 16/16；`node tests/version-list.test.mjs` 10/10；`node tests/ui-check.mjs` FAIL=0/WARN=0（新增 UI22 静态回归）；`npm run build` 生成 `web/dist/assets/index-C5x-CmpK.js` 297,274 字节。真实浏览器前后对照：由于低完整性 shell 无法启动 Edge，使用 Medium 完整性 PowerShell ISE 启动无头 Edge 159 + CDP（隔离用户目录），低完整性 Node 脚本经 CDP 驱动真实页面——旧 `release/dsh-web-launcher-0.1.4/dsh-web-launcher.exe` 内嵌前端在 host=null 时自动填入 `192.168.31.187 · 以太网（推荐）`（LEGACY-1 PASS，复现原问题）；0.1.5 新前端 FIXED-1~4 全 PASS：host=null 显示留空且候选数 6；选非推荐 `100.66.212.21 · Tailscale` 保存后刷新重开仍回显；保存留空后刷新重开仍为留空；手动输入 `10.1.2.3` 保存后刷新重开仍显示手动输入（每步 `GET /api/config` 校验实际写入值）。发行物：`release/dsh-web-launcher-0.1.5/`（仅 `dsh-web-launcher.exe` 4,047,360 字节，SHA-256 `7cd1d2da7c49a5a01caec89dbad0c90d8e64a031d297f61e5c6502f65b09753a` 与 `README.md`，无 `web/`）及 `release/dsh-web-launcher-0.1.5-win-x64.zip`；未触碰旧 `release/dsh-web-launcher/`、0.1.3/0.1.4 目录、历史 zip 或旧运行进程。隔离 HTTP 冒烟（0.1.5 release exe，`--no-window --no-autostart`，独立工作目录/配置/动态端口，仅启动并清理本次测试 PID）：14/14 PASS——`health` 版本 0.1.5；设置无效 `DSH_LAUNCHER_WEB_DIR` 强制回退内嵌，GET 首页引用新 `assets/index-C5x-CmpK.js`，GET 新 JS 297,274 字节且含“不会自动填入或覆盖/始终按上次保存的选择显示”；HEAD/SPA/未知 API 404 与 5 种原始路径穿越 404（`/../Cargo.toml`、`/assets/../../Cargo.toml`、`/assets/%2e%2e/%2e%2e/Cargo.toml`、`/..%5cCargo.toml`、`/%2e%2e%2fCargo.toml`）；有效外部目录覆盖首页/脚本/SPA。限制：真实内嵌桌面 WebView2 窗口与用户默认浏览器自动打开仍需在普通桌面环境人工验收；本机用户级配置未改动。

- 干净克隆构建与运行验证（0.1.5）：在 `target/clone-verify` 以 `git archive HEAD` 提取仅仓库文件（82 个 tracked 文件；不含 `target/`、`release/`、`web/node_modules/`、`web/dist/`、`0-AI-WorkSpace/`、`.vscode/`）。按本节步骤验证：`npm ci`（低完整性沙箱默认全局 npm 缓存路径不可写，改用工作区 `npm_config_cache` 后成功，added 82 packages）→ `npm run build`（tsc + vite，生成 `web/dist/assets/index-C5x-CmpK.js` 297,274 字节）→ `cargo build --offline`（依赖已缓存，Finished dev）。另运行 `cargo test --offline` 全过（91 单元 + 16 集成）。生成的 `target/debug/dsh-web-launcher.exe --version` 输出 `dsh-web-launcher 0.1.5`；以 `--no-window --no-autostart` 和隔离配置/端口 17994 启动后 `GET /api/health` 返回 200 `{"ok":true,"version":"0.1.5"}`，`GET /` 返回内嵌页面并引用新 JS。普通联网环境可直接运行 `npm ci` 与 `cargo build`（无需 `--offline`）；本次低完整性沙箱仅验证本地缓存路径，测试进程已清理。
- 升级前停止 dsh 与失败自动恢复（0.1.4）：修复 DSH 0.3.0-rc 升级时运行/启动中的 dsh 占用原生模块导致 `npm install` 报 `EBUSY`/`exit -4082` 的问题。`start_upgrade` 在同一把升级锁内读取初始状态并标记升级中；`restart=true`（默认）且 dsh 为 `starting`/`running` 时先 `stop_process` 并确认 `stopped`（停止失败/等待收敛失败则取消 npm，返回 `phase=error`），安装期间 `start`/`restart` 均由后端锁拒绝返回 409 中文错误（不依赖前端禁用）；成功后自动启动新版本并刷新入口，安装失败则自动恢复运行原版本并将恢复结果追加到日志与 `message`；`restart=false` 仍保留运行中的 dsh、不主动停止/重启。前端升级页文案与 README/API 说明同步。验证：`cargo test --offline` 单测 91/91、集成 16/16（新增 2 项停服/恢复与安装期启动门禁回归，覆盖 Running/Starting、EBUSY 场景）；黑盒 e2e 33/33 PASS（U2 升级成功自动重启新 pid，U3 失败先停后恢复新 pid 且原版本不变；因低完整性限制改用 `--prepare`/`--attach` 跑 fake dsh/fake npm 夹具）；`node tests/version-list.test.mjs` 10/10、`node tests/ui-check.mjs` FAIL=0/WARN=0、`npm run build` 成功。发行物：`release/dsh-web-launcher-0.1.4/`（仅 `dsh-web-launcher.exe` 4,047,872 字节，SHA-256 `222eb054dfc7372b5b9a44c4a67c2054b311001cb6729433183e9a96c7af6a14` 与 `README.md`，无 `web/`）及 `release/dsh-web-launcher-0.1.4-win-x64.zip`（仅 exe/README，脚本校验版本、清 MOTW 且无 `Zone.Identifier`）；未触碰旧 `release/dsh-web-launcher/`、历史 zip 或旧运行进程。隔离 HTTP 冒烟（release 单 exe，`--no-window --no-autostart`，独立工作目录/配置/动态端口，仅启动并清理本次测试 PID）：三阶段合计 30/30 检查通过（`health` 版本 0.1.4；5 个内嵌前端文件逐字节与 MIME、GET/HEAD、3 条 SPA 回退、未知 API 404、5 种路径穿越拒绝；无效 `DSH_LAUNCHER_WEB_DIR` 回退内嵌；有效外部目录覆盖首页/SPA 且不返回内嵌 JS）。限制：真实 npm 全局升级 `@deepseek-ai/dsh@0.3.0-rc.x` 与真实桌面 WebView2 交互未在本低完整性沙箱实测，升级停服/恢复行为由 fake dsh/fake npm 夹具与单元/集成/e2e 回归覆盖，请在中/高完整性桌面环境实测真实升级。
- 单文件发行与前端内嵌（0.1.3）：`build.rs` 在编译期递归扫描 `web/dist` 生成内嵌资源表，追踪目录及每个文件变更，缺少 `web/dist/index.html` 时以中文构建错误提示先执行 `npm run build`；静态服务支持 GET/HEAD、统一 MIME/缓存/Content-Length、SPA 回退和路径穿越拒绝。发行包不再附带 `web/` 目录，仅需单个 exe；仍可用 `DSH_LAUNCHER_WEB_DIR` 或 exe 旁/工作目录 `web/dist` 覆盖内嵌前端，`DSH_LAUNCHER_WEB_DIR` 无效时直接回退内嵌。`scripts/package-release.ps1` 从 `Cargo.toml` 读取版本、校验待打包 exe 版本并清理/拒绝 `web/` 残留；发行产物使用版本化目录 `release/dsh-web-launcher-0.1.3/`，打包脚本不触碰旧的未版本化目录或历史 zip。验证：`cargo test --offline` 通过单元测试 91/91、集成测试 14/14（含内嵌资源字节、SPA 路由回退、GET/HEAD、目录穿越拒绝、外部覆盖与无外部目录时内嵌兜底）。最终发行物位于版本隔离目录 `release/dsh-web-launcher-0.1.3/`（仅有 `dsh-web-launcher.exe` 4,042,752 字节与 `README.md`，无 `web/`）；未触碰旧 `release/dsh-web-launcher/` 目录、历史 zip 或其中运行中的 0.1.2 进程。另以编译产物 exe 在独立工作目录、独立配置/`DSH_HOME` 与动态端口上做隔离 HTTP 冒烟（`--no-window --no-autostart`，仅启动并强制清理本次测试子进程）：26/26 检查通过，`/api/health` 报告版本 `0.1.3`；单文件从内嵌资源提供 5 个前端文件（含 297,423 字节的 JS、CSS、图标），逐一核对字节与 MIME、支持 GET/HEAD、SPA 路由回退至 `index.html`、未知 API 返回 404，5 种原始/URL 编码路径穿越均返回 404；无效 `DSH_LAUNCHER_WEB_DIR` 直接回退内嵌资源，有效外部覆盖目录可替换内嵌首页与脚本。该冒烟仅验证单文件 HTTP 托管与隔离打包；真实桌面 WebView2 窗口交互仍需在 Medium 及以上完整性的普通桌面会话人工验收。
- 插件管理与版本列表折叠（0.1.2）：新增第三方插件清单/启停/批量删除/升级（默认 `dist-tags.latest`，可指定精确版本，仅 registry 来源可升级，仅管理 profile `dependencies` 中非 `@deepseek-ai/*` 插件）与「插件管理」页；DSH 与插件版本列表默认最多显示最新 5 个，可「展开更多」/「收起」。验证：`cargo test --offline` 单测 90/90（含插件模块 16 项）+ 集成测试 14/14（含插件 HTTP 集成 10 项：清单与来源分类、批量启停幂等、非法请求不写盘、批量删除、版本查询与软错误、升级默认最新与指定版本、升级失败保留已安装版本、Origin 校验、DSH 运行中先停后重启）；`node tests/version-list.test.mjs` 10/10；`node tests/ui-check.mjs` FAIL=0 WARN=0；`npm run build` 与 release 构建成功。另以真实 `dsh plugin --help` 确认参数转发给 profile 的 pnpm（`add <pkg> --save-exact`、`remove <pkg...>`）。真实 pnpm 联网查询/安装与真实 DSH 进程内的插件启停升级未在本沙箱实测（均以隔离 `DSH_LAUNCHER_DSH_HOME` 的 fake dsh / fake pnpm 夹具验证）。

### 已知限制

- 本机 AI 沙箱进程为低完整性（Low Mandatory Level，S-1-16-4096），禁止写 `~/.dsh` 与全局 npm 安装；「真实 dsh 启动」已通过将 `DSH_HOME` 隔离到工作区实测，「真实 npm 升级」仍仅通过夹具验证。低完整性下 Windows 不允许创建 WebView2：`msedgewebview2.exe` 158.0.4370.61 在 `msedge.dll` 中崩溃（异常 `0x80000003`，偏移 `0x8f52a64`，Fault bucket 1348126485873275506），控制器回调返回 `0x8000FFFF`；低完整性进程也无法启动 Chrome/Edge（OpenProcess/Mojo `0x5` 拒绝访问）。启动器现检测进程令牌完整性级别，低完整性时不尝试创建 WebView2、不自动打开浏览器，输出含 URL 的中文手动打开提示并继续提供 API，API 所有 open 请求返回 409 中文错误。真实内嵌 WebView2 桌面窗口与普通桌面 ShellExecuteW 浏览器打开尚未在完整桌面环境验收，首次在普通桌面使用时请人工冒烟（启动、打开 Web UI、升级、关闭）。
- 内嵌显式桌面窗口依赖 Microsoft Edge WebView2 Runtime；`--no-window` 或回退模式下仍使用 Edge/Chrome `--app` 或默认浏览器。
- 版本列表来自 npm 公开 registry，需要网络；一次 `npm view` 同时查询 versions 与 dist-tags，已兼容 npm 11 的顶层对象输出与 npm 12 的多字段单元素数组包装输出；dist-tags 缺失时前端自动用最高版本号兜底且不显示整页错误，查询失败时版本页显示错误并支持重试，不影响已安装 dsh 的使用。
- 若 WebView2 Runtime 缺失，GUI 模式启动会弹窗提示并退出；可使用 `--no-window`（此时 `windowMode=app` 回退到 Edge/Chrome `--app`，找不到则回退默认浏览器）。
- 插件管理需要本机可用的 `dsh` 与 `pnpm`（可用 `DSH_LAUNCHER_PNPM` 指定 pnpm）；插件版本查询走 `pnpm view <name> versions dist-tags --json`，升级/删除走 `dsh plugin --profile <profile> add|remove`，均需要网络或对应 registry 可达。插件写操作会先停止正在运行的 DSH、完成后尝试重启（响应含 `restarted`/`warning`），请避免在插件执行关键任务时操作；`dsh plugin` 与 `pnpm view` 默认超时分别为 600 秒与 10 秒。
