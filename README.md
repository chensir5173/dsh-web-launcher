# DSH Web Launcher

跨平台桌面启动器（Windows / macOS）：把 DeepSeek Harness 的 `dsh web` 封装成可视化管理工具。

- **后端**：Rust（单一可执行文件，提供 CLI + 本地 HTTP API/SSE + 静态托管前端）
- **前端**：React 19 + TypeScript + Vite（`web/`），生产构建产物 `web/dist` 在编译期嵌入 exe，运行时无需附带前端目录
- **界面**：单窗口多页（服务概览 / 启动设置 / 插件管理 / 版本与升级）+ 底部可收起/展开的日志抽屉；使用 Windows 原生内嵌 WebView2 桌面窗口承载启动器界面与 DSH Web UI（不依赖外部浏览器）；处于低完整性（Low Integrity）等 Windows 限制环境时明确提示并改为手动在浏览器打开（不尝试创建 WebView2 或启动浏览器）

> macOS 使用独立的 `.app` 与原生 WKWebView 窗口（不需要 WebView2 或 Chrome），见下文「macOS 桌面版（.app）」。

## 功能对照

| 需求 | 实现 |
| --- | --- |
| 封装 `dsh web` 命令 | 解析 `dsh.cmd`/`dshPath`，按配置拼装参数启动；支持启动/停止/重启、状态与版本探测 |
| 启动中可停止 | dsh 处于「启动中」（尚未输出 Web 入口地址）时概览页「停止」按钮保持可点：点击后立即终止正在启动的进程（Windows 终止 Job Object 整棵进程树，macOS/Linux 立即发送 SIGTERM 并在兜底时再次终止），打断启动并收敛为「已停止」，无需等启动完成 |
| 醒目显示 http:// 前端 URL | 概览页大号显示 DSH Web URL（含 token），操作区为「打开 Web UI」主按钮 + 「复制链接」；打开方式由「启动设置」的 windowMode（内嵌桌面窗口 / 默认浏览器）决定；URL 从 dsh 启动日志中解析，不再怕日志刷屏 |
| 重启 / 选择版本升级 | 「版本与升级」页按语义化版本降序列出 latest/预发布/当前版本（最新在最上方、默认选中 latest，缺 tags 时以最高版本号兜底），可切换版本执行升级（npm 全局安装）；默认升级前先停止运行中或启动中的 dsh 并确认退出，安装期间禁止启动/重启 dsh，成功后自动启动新版本并刷新入口，安装失败则自动恢复运行原版本 dsh（均写入日志）；关闭自动重启时保留运行中的 dsh，不主动停止/重启；版本列表默认只展示最新 5 个，可「展开全部 / 收起」 |
| 插件管理 | 「插件管理」页列出当前 profile 的第三方插件（仅 `package.json` 的 `dependencies`，排除 `@deepseek-ai/*` 官方随附插件），显示版本、来源与启用状态；支持搜索/筛选、单个启停、批量关闭/启用/删除（删除需确认）；仅 npm registry 来源的插件可升级，版本列表默认最新 5 个并可展开/收起，默认选中 latest，也可指定任意已发布版本升级；写操作前如 DSH 在运行会先停止，操作后自动重启并提示结果；支持插件导出/导入迁移：导出当前 profile 的第三方插件清单 JSON（来源、规格、已安装版本与启用状态），导入只生成待处理清单、不会自动安装或更新，registry 插件默认目标版本为 latest 且可在清单内手动改选任意已发布版本（清单持久化，可稍后继续处理），用户主动点击「立即安装」/「立即更新」后才按目标主机现状执行安装或更新（已满足项自动跳过），完成后按需重启一次 |
| 构建环境提示 | 一键构建脚本启动时预检 Node.js 20+、npm、cargo 与平台打包工具（macOS：sips/iconutil/plutil/ditto，Windows：PowerShell）；缺失时逐项打印中文安装提示与 PATH 建议后退出，不抛异常堆栈，也不执行任何前端构建、cargo 编译或打包；`--skip-build` 仅要求平台打包工具；macOS 双击入口与构建脚本会自动补充常见工具链目录（`~/.cargo/bin`、Homebrew、nvm 等） |
| 前端内嵌发行 | 构建时把 `web/dist` 的全部静态资源编入主程序 exe，运行时从内存响应 GET/HEAD，支持 SPA 路由回退与路径穿越拒绝；外部 `web/dist` 可用于开发覆盖（见「前端资源内嵌与外部覆盖」）。当前 Windows 发行 zip 另含 README 与安装标记，不再是仅一个 exe 的目录 |
| 独立日志窗口，可收起/展开 | 底部日志抽屉：全局收起/点击展开，实时 SSE 日志流、按来源过滤（stdout/stderr/system/upgrade）、搜索、清空、自动滚动 |
| `--host` / `--trusted-host` 等做成设置并透传 | 「启动设置」页支持 profile、dshPath、host、port、publicUrl、trustedHosts、noOpen、tlsCert/tlsKey、extraArgs、autoStart、windowMode、日志缓冲大小；`--host` 提供本机 IP 下拉框，自动获取当前系统可用地址并在候选中标注推荐地址（默认路由 / 有网关的局域网 IPv4 优先）；打开/刷新设置页始终按上次保存的选择显示（含留空与手动输入），不会自动填入或覆盖。可按网卡切换、选择「手动输入…」或留空使用 dsh 默认值；右侧实时显示最终命令预览，保存后透传给 dsh 实际执行 |
| 先设计稿审核再开发 | 设计稿在 `design/`（方向 A：专业科技·冷灰蓝浅色），三页 1280×800 设计机检通过；实现 UI 与设计稿一致 |
| 图标复用 DeepSeek Harness 桌面版 | 标题栏品牌图标、页面 favicon 与 Windows 可执行文件图标均取自本机 DeepSeek Harness 桌面版的 `resources/icon.png`（鲸鱼图标），不再是占位的字母 D |
| 桌面版应用（内嵌 WebView2） | 启动后直接以原生 WebView2 窗口打开启动器界面，双击启动时自动隐藏独占控制台；概览页点击「打开 Web UI」按「启动设置」中选择的方式打开（默认内嵌 WebView2 桌面窗口，可切换为默认浏览器），也提供「复制链接」；关闭全部窗口后启动器优雅退出并停止 dsh |
| 低完整性环境降级 | 进程完整性级别为 Low/Untrusted 时 Windows 无法创建 WebView2（`msedgewebview2.exe` 会崩溃），也无法从低完整性进程启动 Chrome/Edge（Mojo/命名管道拒绝访问）：启动器不尝试创建内嵌窗口或自动打开浏览器，保持控制台可见并输出含启动器 URL 的中文提示（stderr + 系统日志），请复制 URL 到普通浏览器手动打开，或从资源管理器/普通终端（中完整性）运行；`openWindowOnLaunch=true` 同样仅提示手动打开；`POST /api/open` 在低完整性下对任意 mode 返回 409 中文错误并写日志（不返回成功） |

## 快速使用（发行包）

发行包位于按版本隔离的 `release/dsh-web-launcher-<版本>/`（版本号当前为 `0.1.8`）。按当前源码的打包脚本出包时，Windows zip 的标准受管布局为（前端已编译进 exe，不再附带 `web/` 目录）：

```
release/dsh-web-launcher-0.1.8/
├─ dsh-web-launcher.exe     # 单文件主程序（release 构建，内含前端静态资源）
├─ README.md
└─ launcher-install.json   # 安装标记，含版本/平台/架构/入口；不是数字签名
```

请分发并解压整个 zip，保留这三个文件；只拷贝 exe 不满足受管安装布局。仓库当前的 `release/` 可能仍留有较早的 0.1.7 构建（仅 exe 与 README，不含安装标记），它不是自更新的受管安装；请重新运行打包或一律以正式 Release 资产为准。启动器自身如何更新、当前原位安装的受管条件与平台边界，见下文「启动器自更新」及 [docs/SELF_UPDATE.md](docs/SELF_UPDATE.md)。

> 打包脚本只操作与 `Cargo.toml` 版本匹配的 `release/dsh-web-launcher-<版本>` 目录，不会覆盖或删除旧的未版本化 `release/dsh-web-launcher/` 目录或历史 zip。若该版本启动器正在运行，请先退出再重新打包；不要停止用户正在使用的旧进程。

> 想自己出包：Windows 双击根目录 `build-release.bat`，macOS 双击根目录 `build-release.command`（等价于 `node scripts/build-release.mjs`），产物为 `release/dsh-web-launcher-<版本>-windows-x64.zip` 或 `release/dsh-web-launcher-<版本>-macos-<arch>.zip`，详见「开发与构建」。

1. 双击 `dsh-web-launcher.exe`（或命令行运行）：等价于 `serve`，会启动本地 API（默认 `http://127.0.0.1:17800`）、自动启动 dsh，并用内嵌 WebView2 桌面窗口打开启动器界面（独占控制台会自动隐藏）。若当前进程处于低完整性（如受限沙箱），不会创建桌面窗口或启动浏览器，请按控制台/日志提示的 `http://127.0.0.1:<apiPort>/` 地址在普通浏览器中手动打开。
2. 若 dsh 启动成功，概览页会显示 `http://127.0.0.1:<port>/?token=...`，点击「打开 Web UI」会按「启动设置 → 打开 Web UI 的方式」打开（默认「内嵌桌面窗口」，可切换为「默认浏览器」；低完整性环境按上文提示手动打开），或点击「复制链接」；也可在设置中关闭 `--no-open` 让 dsh 自行打开。
3. 关闭全部启动器/Web UI 窗口后启动器会优雅退出并停止 dsh；从终端启动时 Ctrl+C 同样有效。
4. 首次运行生成的配置在 `%APPDATA%\dsh-web-launcher\config.json`。

### macOS 桌面版（.app）

macOS 版使用 `tao` + `wry`（WKWebView）+ `muda` 菜单，窗口由启动器进程自己持有，不再借助 Chrome 的 `--app` 模式：
- 没有终端窗口：双击 `.app` 或 `open` 启动，Dock 显示鲸鱼图标；初始窗口由 WKWebView 承载启动器界面。
- 菜单栏提供「DSH Web Launcher / 编辑 / 窗口」菜单（Cmd+Q、Cmd+C/V、最小化等）；关闭最后一个窗口会优雅退出并停止 dsh，Cmd+Q 会向 dsh 发送 SIGTERM。
- 从 Finder/Dock 启动时 PATH 很短（通常只有 `/usr/bin:/bin:/usr/sbin:/sbin`）：启动器会在启动时把 `/opt/homebrew/bin`、`~/.local/bin`、nvm 各版本 `bin`、volta/asdf/mise/fnm/pnpm 等实际存在的常见目录追加到 PATH，再从其中解析 dsh。若 dsh 装在别处，可在配置里设置 `dshPath`。
- 每次正常用户启动时，启动器会在创建 Tokio/窗口线程前运行一次交互式 `/bin/zsh` 读取启动文件（`~/.zshrc`，路径遵循 `ZDOTDIR` 与 zsh 自身规则），把其中**已导出**的环境变量合并到启动器进程，再自然传给 dsh、插件和升级子进程。导出的同名变量覆盖启动器原值，空值也按值传递；未导出的 Shell 变量、别名、函数和 shell 选项不会导入。`PWD`、`OLDPWD`、`SHLVL`、`RANDOM`、`_` 等 Shell 瞬态以及所有 `DSH_LAUNCHER_*`（含内部配置/角色）不会被覆盖。导出的 `PATH` 先生效，随后才由上面的常见目录补齐缺失项。
- 读取 zsh 环境有 **5 秒**超时和 **1 MiB** 输出上限，捕获值只在内存中用于合并，不写入日志或配置。失败、超时或输出异常时丢弃整批结果，仅在日志提示静态原因并继续使用启动器现有环境。这是真实执行 zsh/zshrc（其中的命令与可能的后台副作用会运行），不是静态解析文件；每次启动都会运行一次，内部监督者/受监看等带 `DSH_LAUNCHER_INTERNAL_*` 角色的进程会跳过。Windows 不加载 zsh 环境。
- 「打开 Web UI」仍由设置里的 `windowMode` 决定：`app`（「内嵌桌面窗口」）在 macOS 上走原生 WKWebView 窗口，`browser`（「默认浏览器」）走系统默认浏览器（`open <url>`）。旧版本留下的 `browser` 配置不会被改写——想要内嵌窗口请在「启动设置 → 打开 Web UI 的方式」里选「内嵌桌面窗口」并保存。
- 需要无窗口/仅 API 时，可在终端里直接运行 `DSH Web Launcher.app/Contents/MacOS/dsh-web-launcher --no-window`。

构建与打包（需在 macOS 上执行，依赖 Node 20+、Rust、`sips`、`iconutil`、`plutil`、`ditto`）：

```bash
# 一键构建（前端 + cargo release + .app + zip）；也可在访达中双击根目录 build-release.command：
node scripts/build-release.mjs
# 复用已有 release 产物，只重新生成 .app 与 zip：
node scripts/build-release.mjs --skip-build

# 只打 .app + zip（web/dist 需已构建；SKIP_BUILD=1 可复用已有 cargo build --release）：
./scripts/package-macos.sh
SKIP_BUILD=1 ./scripts/package-macos.sh
```

产物为 `release/dsh-web-launcher-<版本>-macos/DSH Web Launcher.app`（可拖进「应用程序」）和 `release/dsh-web-launcher-<版本>-macos-<arch>.zip`（zip 根为 `DSH Web Launcher.app/` 与 `README.md`，arch 为 arm64 或 x64）。受管安装标记位于 `DSH Web Launcher.app/Contents/Resources/launcher-install.json`，随 `.app` 一并保留。脚本会从 `design/brand-icon.png` 生成 `AppIcon.icns`、写 `Info.plist`、执行 ad-hoc `codesign` 校验、核对二进制 `--version` 并生成发行 zip。当前只构建本机架构，未做 Developer ID 签名与 Apple 公证；下载来的副本可能被 Gatekeeper 拦截，可用右键 → 打开。

### 前端资源内嵌与外部覆盖

- exe 内置编译时的 `web/dist`（`index.html`、带哈希的 JS/CSS、图标等），启动和提供页面不依赖磁盘上的前端目录；SPA 路由回退到内嵌 `index.html`。
- 开发调试或临时替换界面时，可用外部目录覆盖内嵌资源：
  1. `DSH_LAUNCHER_WEB_DIR` 环境变量：设置后只检查该目录（须包含 `index.html`）；目录无效时直接回退内嵌资源，不再搜索其它外部位置。
  2. 未设置该变量时，按顺序检查 `exe目录\web\dist`、`exe目录\..\..\web\dist`、`exe目录\..\web\dist`、当前工作目录的 `web\dist`、以及项目根目录的 `web\dist`（最后一项供开发构建使用）；取第一个包含 `index.html` 的目录。
- 有效外部目录会整体替代内嵌资源；正式发行时不附带 `web/`。修改前端后若使用内嵌版，需重新构建 exe；Windows 上运行中的旧 exe 无法被覆盖，请先退出旧启动器。

### 插件管理

- 「插件管理」页只列出当前 profile 的第三方插件：读取 profile 的 `package.json` 的 `dependencies`，并排除 `@deepseek-ai/*` 官方包；启用状态来自 `dsh.profile.bundles`。
- 来源分类：本地路径（file/link/portal/workspace）、Git（github/gitlab/bitbucket/git+/git@/.git）、URL（http/https）与 npm registry（其余）；**只有 registry 来源可以升级**，其它来源仍可启停或删除。
- 启用/关闭：一次原子写回 profile 的 `package.json`（保留其它字段，2 空格缩进、末尾换行）；批量操作一次写盘，幂等无变化不写盘。
- 升级：先通过 `pnpm view <name> versions dist-tags --json` 查询版本，未指定版本时取 `dist-tags.latest`，指定版本必须存在；随后执行 `dsh plugin --profile <profile> add <name>@<版本> --save-exact`。删除执行 `dsh plugin --profile <profile> remove <name...>`。
- 导出/导入迁移（`GET /api/plugins/export`、`GET /api/plugins/registry-versions?name=<pkg>`、`POST /api/plugins/install-batch`）：导出当前 profile 的第三方插件为 `dsh-web-launcher.plugins` v1 JSON 文档（含 name/spec/version/enabled/source，不含官方 `@deepseek-ai/*`）；「插件管理」页的「导出插件」可预览/复制/下载该 JSON。导入文件只在客户端校验并生成待处理清单（持久化到 localStorage，刷新或稍后继续处理不丢），不会调用安装/更新接口；registry 项默认目标为 `latest`（缺失时用版本列表最高版本），可逐项从版本列表手动改选任意已发布版本；非 registry 项按导出规格原样迁移（目标主机需能访问对应路径/仓库/URL），已安装相同规格时跳过。用户点击「立即安装」/「立即更新」后才调用 `install-batch`：registry 缺省取 `dist-tags.latest`、显式版本必须已发布；目标主机未安装→安装，已安装且目标不同→更新/切换，已安装且目标相同（或非 registry 规格相同）→跳过；仅存在待执行项时才停止 DSH，全部执行完只重启一次；部分失败仍返回 200 并逐项报告，成功的项退出待处理清单，失败项保留可重试。
- 安全与互斥：插件写操作（含 `install-batch`）串行执行；若 DSH 正在运行会先停止，操作完成（无论成败）后自动重启并在响应/界面中提示重启失败警告；DSH 升级进行中时插件管理接口返回 409，插件写操作进行中时也不能启动 DSH 升级；写接口校验 `Origin`，仅接受本机 HTTP 来源（无 `Origin` 的本机 CLI 放行）。

> 依赖：内嵌窗口需要系统已安装 **Microsoft Edge WebView2 Runtime**（Windows 11 通常自带；缺失时启动会弹出中文提示并退出）。WebView2Loader.dll 已内嵌在 exe 中，首次运行释放到 `%LOCALAPPDATA%\dsh-web-launcher\WebView2Loader.dll`。dsh 和 npm 需在 PATH 中或已全局安装（默认会查找 `%APPDATA%\npm\dsh.cmd`）。
>
> 说明：`dsh-web-launcher.exe` 是控制台子系统程序；双击启动时若为独占控制台会调用 `FreeConsole` 脱离黑窗，从命令行/共享终端运行仍可看到启动输出（`--no-window` 强制不创建 GUI 窗口，仅提供 API 并通过浏览器打开）。
>
> 低完整性（Low Integrity）环境（例如受限沙箱会话）：`msedgewebview2.exe` 会崩溃并导致控制器创建失败（`HRESULT 0x8000FFFF`）；同时低完整性进程启动 Chrome/Edge 会因 Mojo/命名管道访问被拒（`0x5`）而退出，`ShellExecuteW` 也可能返回成功但浏览器立即结束。启动器通过进程令牌的 `TokenIntegrityLevel` 检测完整性，处于 Low/Untrusted 时不尝试创建 WebView2，也不尝试自动打开浏览器：stderr 与系统日志给出中文提示和启动器 URL，保持控制台可见并继续提供 API，请复制 URL 到普通浏览器手动打开（例如从资源管理器/普通终端以中完整性运行启动器，或手动访问提示的地址）。`openWindowOnLaunch=true/false` 都不再自动打开浏览器；`POST /api/open` 任意 mode 均返回 409 中文错误。若需要内嵌桌面窗口，请在资源管理器或普通终端（中完整性）中启动 `dsh-web-launcher.exe`。
>
> Windows 安全提示（“无法验证发布者”/“打开文件 - 安全警告”）：自编译未签名的 exe/zip 从网络/压缩包复制后可能带有 Mark-of-the-Web（`Zone.Identifier`），Windows 附件管理器会显示未知发布者警告。建议优先对发行包执行 **右键 → 属性 → 解除锁定**，或在解压目录运行 `Get-ChildItem -Recurse | Unblock-File` / 对 zip 运行 `Unblock-File release\dsh-web-launcher-0.1.8-windows-x64.zip`；仓库的 `scripts/package-release.ps1` 在打包时自动清理 `Zone.Identifier` 并校验。启动器不会也无需关闭系统 SmartScreen/安全策略，也不会修改全局系统设置。

## 启动器自更新

启动器自身的更新与 DSH 版本升级、插件升级是不同的通道。完整的使用者/发布者说明见 [docs/SELF_UPDATE.md](docs/SELF_UPDATE.md)，人工定版本、CHANGELOG、正式 tag 与发布流程见 [docs/RELEASING.md](docs/RELEASING.md)。

- **首个带自更新能力的版本仍需手动装一次**：从正式 GitHub Release 下载对应平台 zip，先退出旧启动器，再按「快速使用」解压整个包并启动。旧的手工 exe、开发构建、缺安装标记或布局不完整的副本不是受管安装，不能原地自更新。
- **原位安装端口与 Windows 健康门控已接线，但仍未完成真实安装包的端到端验收**：生产组合根 `cmd_serve` 在 HTTP 服务与后台调度之前注入 `RealInstallPort`。它只在当前平台为 `windows-x64`，且安装通过严格受管布局、版本和安装根写探测时开放；macOS、其他平台、开发树、旧布局和写探测失败都会在创建事务前被拒绝。Windows 受监看首启已接入匿名继承管道报告、临时回环健康端点、挑战/身份核验、成功提交与失败回滚，并通过真实监督者健康正负例和真实 launcher/fake-dsh 配置矩阵的离线验证；CR-26 另以同一测试构建的受管安装副本、真实 launcher/事务/handoff/监督者验证成功提交、版本不一致回滚、普通 stop/restart 及无人接管时下次启动接管原 fake-dsh（不是实际 DSH 产品，测试直接写交接/启动监督者，不经真实下载入口）。但真实联网下载正式包到用户退出后成功切换、接管新版的整条生产流程尚无端到端实测，macOS 端口未接。因此仍建议手动下载并安装正式发行包。
- **检测入口**：「版本与升级 → 启动器更新」提供「检查更新／查看更新／打开发布页」等入口；「启动设置 → 启动器更新」的「自动检查启动器更新」默认开启，启动后与每 24 小时检查一次 GitHub Releases 的最新正式版，只检查、不自动安装，关闭后仍可手动检查。设置项见下文 `autoCheckLauncherUpdates`。
- **已实现并接入受管 Windows 入口的机制（平台与真机验收边界见下）**：受管安装的原位更新以事务进行；提交前退出守卫可取消并等待清理确认，监督者确认持锁后不可取消，提交后的退出合并为更新重启；仍运行的专用 dsh 同一 PID 由新实例接管或按记录保持 Stopped，不启第二个 dsh；失败按阶段中止或逆序回滚。上一版备份位于配置目录的 `updater/previous-version/install-root`，**没有 GUI 恢复按钮或自更新 CLI**；先正常退出后手动恢复的逐平台步骤、签名/摘要边界、断电与真机验证边界均在手册中列明。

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

`status` 与 `stop` 优先调用本机 API；只有连接失败（输出「无法连接启动器 API」）才读取配置同目录的 `retained-dsh.json` 做离线回退，HTTP 错误不触发回退。离线 `status` 只在按 OS 启动身份校验通过时报告 `state: retained` 及 PID/URL 等，不启动服务；已死或身份不匹配时只清理记录、不发信号。离线 `stop` 只终止经身份校验的保留 dsh 进程树（Unix 为独立进程组，Windows 为验证后的后代树），成功后清除记录及日志；身份无法验证或终止失败则保留记录/日志并以非零退出，可重试。

环境变量：`DSH_LAUNCHER_API_PORT`、`DSH_LAUNCHER_CONFIG`、`DSH_LAUNCHER_NPM`、`DSH_LAUNCHER_WEB_DIR`、`DSH_LAUNCHER_PNPM`（插件版本查询使用的 pnpm 程序，默认 `pnpm.cmd`）、`DSH_LAUNCHER_DSH_HOME`（覆盖 DSH home，优先于 `DSH_HOME`，用于测试隔离）（另有测试用 `DSH_LAUNCHER_APPDATA`）。

## 配置

路径：Windows 为 `%APPDATA%\dsh-web-launcher\config.json`，macOS / Linux 为 `~/.config/dsh-web-launcher/config.json`（不存在时使用默认值并自动落盘）。字段：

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
  "logBufferSize": 5000,
  "closeWindowAction": "ask",
  "keepDshOnExit": false,
  "autoCheckLauncherUpdates": true
}
```

- `dshPath`：dsh 可执行文件路径；`null` 时按 PATH → `%APPDATA%\npm\dsh.cmd` 解析。
- `host`：传给 dsh 的 `--host` 绑定地址；`null` 表示不传（使用 dsh 默认值）。「启动设置」页通过 `GET /api/local-ips` 自动探测本机可用 IPv4/IPv6 地址并在候选中标注推荐地址（默认路由 / 有网关的局域网 IPv4 优先）；设置页始终按已保存配置回显，不会自动填入或覆盖：`null` 显示「留空（使用 dsh 默认值）」，已保存的地址或手动输入在重新打开/刷新后保持选中，支持按网卡下拉切换、「手动输入…」填写任意 IP/主机名或选择「留空（使用 dsh 默认值）」。
- `port`：`null` 不传，`0` 为随机端口，其余 0–65535。
- `tlsCert` / `tlsKey`：必须成对填写。
- `publicUrl`：必须 `http://` 或 `https://` 开头。
- `trustedHosts`：每项生成一个 `--trusted-host <authority>`，自动去空去重。
- `windowMode`：`"app"`（Windows：内嵌 WebView2 桌面窗口；`--no-window` 或 WebView2 不可用时回退 Edge/Chrome `--app` 独立窗口，再回退默认浏览器。macOS：原生 WKWebView 窗口）或 `"browser"`（默认浏览器；Windows 通过 `ShellExecuteW`，macOS 通过 `open <url>`）。低完整性限制只针对 Windows：不自动打开任何窗口/浏览器，`POST /api/open` 返回 409，请手动在浏览器访问提示的 URL。
- `extraArgs`：原样追加到 dsh 命令末尾，用于透传未在表单列出的参数。

- `closeWindowAction`：普通关闭启动器主窗口时的行为，可选 `"ask"`（默认，每次弹框选择）、`"minimize"`（最小化到托盘）、`"quit"`（直接退出启动器）。可在设置页「窗口与退出」或 `dsh-web-launcher config set closeWindowAction ask` 修改；重启 dsh 不需要，下一次关闭主窗口即生效。
- `keepDshOnExit`：退出启动器时是否保留正在运行的 dsh，默认 `false`。可在设置页「窗口与退出」或 `dsh-web-launcher config set keepDshOnExit true` 修改，下一次退出启动器即生效。仅当退出时 dsh 状态为 `running` 且已取得 URL 才保留；`starting` / `stopping` / `stopped` / 出错时仍正常停止，不写保留记录。
- `autoCheckLauncherUpdates`：是否自动检查启动器自身的正式版更新，默认 `true`；开启时启动后检查一次并每 24 小时检查，可在「启动设置 → 启动器更新」修改。它只控制自动检查，不控制下载或安装；关闭后「检查更新」仍可手动检查。该通道与 DSH 升级设置、`keepDshOnExit` 无关；原位安装的平台、受管条件与当前限制见 [docs/SELF_UPDATE.md](docs/SELF_UPDATE.md)。


### 窗口关闭、托盘与退出保留

- 普通关闭只指启动器主窗口（标题栏关闭按钮、macOS `Cmd+W`、Windows `Alt+F4` 或窗口菜单关闭），由 `closeWindowAction` 决定。内嵌 DSH WebUI 窗口关闭是普通窗口关闭，不退出启动器，也不隐藏主窗口。
- `closeWindowAction="ask"` 时，应用内弹框提供「最小化到托盘」「退出启动器」「取消」，并可勾选「不再询问」把本次选择写回 `closeWindowAction`；不勾选则只执行本次选择。取消、Esc、点击遮罩不改状态。
- 选择最小化后主窗口隐藏到系统托盘，启动器、API 与 dsh 继续在后台运行；托盘菜单有「显示启动器」「打开 Web UI」「退出」，macOS 保留 Dock 图标。隐藏后再次启动程序只唤醒已有窗口，不重复启动服务。
- 显式退出（菜单/托盘的「退出」、macOS `Cmd+Q`、`Ctrl+C`、`SIGINT`、`SIGTERM` 等）不走普通关闭选择框，但统一经过退出协调器和退出守卫。若退出时存在进行中的 DSH 升级或插件写操作，会弹出退出守卫；确认后立即开始收尾并**中断**这些操作，不会让它们在后台继续，可能留下部分写入、需重做；取消则留在应用。
- `keepDshOnExit=false`（默认）在正常退出时停止 dsh 进程树；为 `true` 且 dsh `running` 有 URL 时，退出前先原子写入 `<配置目录>/retained-dsh.json`，dsh 继续在后台运行并继续追加日志，下次启动（包括 `autoStart=true`）自动接管同一进程，不启动第二个 dsh；记录身份不匹配或进程已死时只清理记录，不误杀。异常终止（崩溃、断电、`kill -9`）不保证保留或清理，也不承诺下次一定接管。
- 保留期间的日志在 `<配置目录>/runs/<runId>.log`（Unix 权限 0600），从启动起持续追加，**不轮转、不自动截断**；`POST /api/logs/clear` 只清内存日志环，不截该文件。下次启动从该文件回填最后不超过 `logBufferSize` 条完整行并继续跟随。外部启动的 dsh 或无有效 `retained-dsh.json` 的进程不会被接管，也不按端口猜测身份。

实际传给 dsh 的参数顺序：
```
<dshPath> --profile <profile> [--host <host>] [--port <port>] [--public-url <url>]
[每个 trustedHost 一个 --trusted-host <h>] [--no-open]
[--tls-cert <c> --tls-key <k>] [extraArgs...]
```
保存设置后若 dsh 正在运行，不会自动重启；`closeWindowAction` 与 `keepDshOnExit` 在下一次关窗/退出立即生效，其余字段在下次重启 dsh 后生效（日志会提示）。

## HTTP API（默认 127.0.0.1:17800）

- `GET /api/health` → `{ ok, version }`
- 启动器自更新（快照、检测与受管 Windows 原位端口已接线；`start` 仍按平台、受管布局与写探测决定是否开放，详见 [docs/SELF_UPDATE.md](docs/SELF_UPDATE.md)）：`GET /api/launcher-update` 读取快照（不触发检查，前端也监听 SSE `launcher-update` 后重新读取该快照）；`POST /api/launcher-update/check`（空体或 `{}`，手动检查不受自动检查开关限制）；`POST /api/launcher-update/ignore` `{ version }`（忽略已确认的候选版本，持久化成功才生效）；`POST /api/launcher-update/start` `{ version, transactionId? }`（不排队，冲突或候选失效返回 409；准入后仍会检查安装端口）。三个 POST 必须带主 WebView 的 `X-Launcher-Host-Token`，缺失或错误返回 401；请求体上限 8KB，非法输入返回 422。
- `GET /api/status`；`POST /api/start | /api/stop | /api/restart`（dsh 升级进行中时，`start` 与 `restart` 返回 409 中文错误，不启动新进程；`stop` 仍可用于中止运行，也支持在 `starting` 阶段打断启动并终止进程，返回收敛后的 `stopped` 状态）
- `GET /api/config` / `PUT /api/config`
- `GET /api/command-preview` → `{ program, args, commandLine }`
- `GET /api/local-ips` → `{ ips: [{ address, interface, family: "ipv4" | "ipv6", recommended }], recommended, error? }`（枚举本机 OperStatus=Up 的非环回/非链路本地单播地址，推荐默认路由 IPv4；自动探测失败时 ips 为空并带中文 error）
- `GET /api/logs?after=<seq>&limit=<n>` → `{ lines, nextSeq, total }`
- `GET /api/events`（SSE：`status` / `log` / `upgrade` / `window-state` 事件，15s 心跳）
- `GET /api/window/state`（仅宿主主 WebView；需请求头 `X-Launcher-Host-Token`，缺失或错误返回 401）→ `{ visibility, closePrompt, exitGuard, effectiveConfig, dsh }` 完整窗口快照；`POST /api/window/close-response { promptId, action, remember }`（`action` 为 `cancel` / `minimize` / `quit`）与 `POST /api/window/exit-response { guardId, confirm }` 同样需要该请求头；`POST /api/window/show` 无需凭据，只恢复/前置已有主窗口，无主窗口时 409 `window_unavailable`。宿主凭据每进程随机、仅注入主 WebView 初始脚本，不写进 URL/日志/配置；普通浏览器标签不能调用关闭/确认操作。窗口状态变化经 SSE 的 `window-state` 通知，前端加载/重连后以 `GET /api/window/state` 对账并按 `promptId` / `guardId` 去重。
- `GET /api/versions[?refresh=1]` → `{ current, tags, versions, error? }`
- `POST /api/upgrade { version, restart? }` → 202；`GET /api/upgrade/status`（`restart` 默认 `true`）。升级任务在安装前先停止初始状态为 `starting`/`running` 的 dsh 并等待 `stopped`，停止未确认则取消 npm 安装并返回 `phase=error`；安装期间 `phase=running`，`/api/start` 与 `/api/restart` 返回 409。安装成功后若 `restart=true` 自动启动新版本；若 npm 安装失败，已停止的原 dsh 会自动恢复运行，`message` 保留 npm 失败原因并追加恢复结果（`restart=false` 不主动停止或重启运行中的 dsh）
- `GET /api/plugins` → `{ profile, profileDir, plugins, error? }`（插件项含 `name/version/spec/enabled/source/upgradable`）
- `GET /api/plugins/versions?name=<pkg>` → `{ name, current, latest, tags, versions, error? }`（仅 registry 来源；`pnpm view` 失败时 `error` 有中文说明、`versions` 为空）
- `GET /api/plugins/registry-versions?name=<pkg>` → 与上同形；允许按安全包名查询目标主机尚未安装的 registry 插件（导入清单用），`current` 为已安装版本或 `null`，版本列表降序
- `GET /api/plugins/export` → `{ format: "dsh-web-launcher.plugins", version: 1, exportedAt, launcherVersion, profile, plugins: [{ name, spec, version, enabled, source }] }`（只读；升级进行中返回 409，清单缺失/损坏返回 500 中文错误）
- `POST /api/plugins/enable` / `POST /api/plugins/disable` `{ names: [...] }` → `{ changed, unchanged, restarted, warning, plugins }`
- `POST /api/plugins/remove` `{ names: [...] }` → `{ removed, restarted, warning, plugins }`
- `POST /api/plugins/upgrade` `{ name, version? }` → `{ name, from, version, restarted, warning, plugins }`（缺省取 `dist-tags.latest`，`version` 必须已发布）
- `POST /api/plugins/install-batch` `{ items: [{ name, source, spec, version? }] }` → `{ results: [{ name, action: "installed" | "updated" | "skipped" | "failed", from, version, message }], restarted, warning, plugins }`（导入后「立即安装 / 立即更新」使用；单次最多 200 项、不允许重复包名与官方包；registry 项按 `version`/`latest` 解析并校验已发布，非 registry 项必须提供与来源匹配的 `spec`；所有校验与版本解析在停止 DSH 前完成，全部跳过时不停止/不重启；部分失败仍返回 200 逐项报告）
- 插件写接口错误返回 `{ error }`（中文）；DSH 升级进行中或插件操作进行中冲突返回 409，非本机 `Origin` 返回 403。
- `POST /api/open`（可选 JSON 体 `{ "mode": "browser" | "webview" }`）→ `{ ok, mode, url }`（不传 mode 沿用配置 windowMode；显式 `browser` 强制系统默认浏览器（低完整性下不调用）；显式 `webview` 强制内嵌 WebView2 窗口；返回 mode 为 `webview`/`app`/`browser`/`none`；无 URL 时 409；非法 mode 时 400 中文错误；低完整性（Low Integrity）时任意 mode（webview/browser/未指定）均返回 409 中文错误「无法创建内嵌 WebView2 桌面窗口或启动浏览器；请在浏览器中手动打开：`<url>`」并写 system 日志，不启动窗口/浏览器）
- `POST /api/logs/clear`

## 开发与构建

前置要求：Node 20+/npm、Rust 1.98（edition 2024）。一键构建脚本 `scripts/build-release.mjs` 会在任何构建/打包动作前预检 Node 20+、npm、cargo 与平台打包工具（macOS：sips/iconutil/plutil/ditto，Windows：PowerShell）；缺失时逐项打印中文安装提示与 PATH 建议后以退出码 1 正常退出（不抛异常堆栈、不改动任何文件），`--skip-build` 不要求 npm/cargo；macOS 的 `build-release.command` 与脚本会自动把 `~/.cargo/bin`、Homebrew、nvm 等常见工具链目录补进当前进程 PATH（仅本次运行生效）。全新克隆首次构建需要联网下载 npm 与 Cargo 依赖（`npm ci` 按 `web/package-lock.json` 安装，`cargo build/test` 按 `Cargo.lock` 拉取）；本机已有可用缓存时可给 cargo 命令加 `--offline`。仓库仅跟踪源码、构建脚本、测试与文档；`target/`、`release/`、`0-AI-WorkSpace/`、`.vscode/`、`web/node_modules/`、`web/dist/` 均由 `.gitignore` 忽略。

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

# 发布构建（依赖已缓存时可加 --offline）
cargo build --release
# 说明：build.rs 在编译期递归扫描 web/dist 生成内嵌资源表，资源变更会触发重建；
# 缺少 web/dist/index.html 时构建失败，并提示先在 web/ 执行 npm ci && npm run build。
# build.rs 还会查找 Windows SDK 的 rc.exe，把 assets/app.ico 编入 exe 图标资源；
# 找不到时仅打印 cargo:warning 并跳过（可用环境变量 RC_EXE 指定 rc.exe 路径）

# 发行包打包（Windows PowerShell；版本取自 Cargo.toml，仅处理 release/dsh-web-launcher-<版本>，校验 exe 版本并清理该目录旧 web/、清除 debug.log/Zone.Identifier，写入安装标记后生成/校验前端内嵌发行 zip）
powershell -ExecutionPolicy Bypass -File scripts/package-release.ps1

# macOS 发行包打包（生成 .app + zip，详见上文「macOS 桌面版（.app）」；SKIP_BUILD=1 可复用已有 release 构建）
./scripts/package-macos.sh

# 一键构建并生成发行 zip（跨平台，Node 20+）：
#   Windows 可双击根目录 build-release.bat；macOS 可双击根目录 build-release.command
node scripts/build-release.mjs
# 跳过编译，复用已有 release 产物只重新打包：
node scripts/build-release.mjs --skip-build
# 产物：release/dsh-web-launcher-<版本>-windows-x64.zip（Windows）
#       release/dsh-web-launcher-<版本>-macos-<arch>.zip（macOS，arch 为 arm64 或 x64）
```

测试命令（Rust 单元/集成、前端单测与静态检查、黑盒 e2e、GUI 冒烟及低完整性回归）与历史验证记录见 [docs/TESTING.md](docs/TESTING.md)；历史记录保留当时的版本与环境。

新增纯函数/脚本单测：`node tests/plugin-import.test.mjs`（导入校验、默认 latest、版本调整、动作与 install-batch 载荷构造）、`node tests/build-release-preflight.test.mjs`（缺少 npm/cargo 等环境时的中文提示与退出行为）、`node tests/version-list.test.mjs`。

源码结构：
- `src/`：`config.rs`、`args.rs`、`logbuf.rs`、`process.rs`（进程与 Job Object 进程树管理）、`runner.rs`、`upgrade.rs`、`plugins.rs`（第三方插件清单/启停/删除/升级与写互斥）、`open.rs`、`webview.rs`（原生 COM 手写 WebView2 桌面窗口宿主，含窗口线程、完成回调、内嵌 Loader 释放）、`macos.rs`（macOS 原生窗口宿主：tao 事件循环 + wry/WKWebView + 菜单 + GUI PATH 补齐）、`startup_env.rs`（macOS 启动时一次性读取 zsh 导出环境，策略过滤、限时/限量与失败回退）、`netinfo.rs`（本机网卡 IP 枚举与推荐逻辑，Windows `GetAdaptersAddresses`）、`api.rs`（Axum 路由/SSE/静态托管）、`cli.rs`、`http_client.rs`、`main.rs`
- `web/src/`：`App.tsx`、`state/LauncherContext.tsx`、`pages/{Overview,Settings,Plugins,Upgrade}Page.tsx`、`components/{Shell,LogDock,Icon,Switch}.tsx`、`lib/`（含 `versionList.ts`：版本列表前 5 / 展开收起）、`styles/`
- `design/`：用户审核通过的设计稿（`tokens.css`、`app.css`、`home.html`、`settings.html`、`upgrade.html`、`brand-icon.png`）
- `assets/` 与 `build.rs`：Windows 应用图标 `app.ico`、资源脚本 `app.rc` （编译期扫描 `web/dist` 生成内嵌资源表并追踪变更）及编译期 rc.exe 图标嵌入逻辑；`assets/WebView2Loader.dll`（x64，来自 VS 私有程序集 1.0.3967.48，编译期 `include_bytes!` 内嵌）
- `web/public/brand-icon.png`：复用 DeepSeek Harness 桌面版图标（1024×1024 PNG），用于标题栏与 favicon
- `tests/`：`fake-dsh/`、`fake-npm/`、`backend.rs`（Rust 集成测试）、`version-list.test.mjs`（可见版本前 5/展开收起纯函数单测）、`e2e.mjs`、`run-e2e.sh`、`ui-check.mjs`、`gui-smoke.mjs`、`run-gui-smoke.sh`、`low-integrity-smoke.mjs`、`low-integrity-smoke.sh`、`win-gui-helper.ps1`
- `scripts/package-release.ps1`：Windows 发行包打包脚本（从 `Cargo.toml` 读取版本，只定位版本隔离目录 `release/dsh-web-launcher-<版本>`、不触碰旧的未版本化目录，校验 exe 版本匹配、清理该版本目录内历史 `web/` 残留并校验 zip 不含 `web/` 条目、删除 debug.log 杂项、递归 `Unblock-File` 清除 `Zone.Identifier`、写入并校验安装标记后生成并校验版本化 zip）
- `scripts/package-macos.sh`：macOS `.app` 打包脚本（从 `Cargo.toml` 读版本 → `cargo build --release`，`SKIP_BUILD=1` 可跳过且不要求 cargo → 由 `design/brand-icon.png` 经 `sips`/`iconutil` 生成 `AppIcon.icns` → 写 `Info.plist` → ad-hoc `codesign` 并校验 → 输出 `release/dsh-web-launcher-<版本>-macos/DSH Web Launcher.app`，并用 `ditto` 生成 `release/dsh-web-launcher-<版本>-macos-<arch>.zip`；只构建当前机器架构）
- `scripts/build-release.mjs`：跨平台一键构建脚本（Node 20+，仅 Windows/macOS：预检 npm/cargo/平台打包工具并逐项提示 → 按需 `npm ci` + `npm run build` → `cargo build --release` → 调 `package-release.ps1` 或 `package-macos.sh` 打包；`--skip-build` 复用已有 release 产物只重新打包且不要求 npm/cargo；最后打印 zip 路径/大小/SHA-256）
- `build-release.bat` / `build-release.command`：根目录双击入口（Windows / macOS），转调 `scripts/build-release.mjs`，结束后暂停显示结果并透传退出码
- `docs/TESTING.md`：测试命令与历史测试/验证记录（保留当时的版本与环境；结果以实际运行当前代码为准）
- `0-AI-WorkSpace/`：本地计划与进度草稿目录（已由 `.gitignore` 忽略，不随仓库分发）

## 已知限制

- **启动器自更新尚未通过真实安装包的端到端验收，当前请手动安装正式 Release 包**：生产组合根已注入只支持 `windows-x64` 严格受管可写安装的原位端口，Windows 受监看健康、身份校验、回滚和一次性恢复也已接通，并在离线真实监督者/真实 launcher 进程中使用 helper、fake-dsh 验证；这不等同于真实联网下载、正式包完整切换与新版接管已端到端通过。macOS、未受管安装、开发树和受写保护的安装会在创建事务前被拒绝。首装门槛、受管布局、退出守卫、回滚、备份恢复与各平台验证边界统一见 [docs/SELF_UPDATE.md](docs/SELF_UPDATE.md)。不要期待后台静默安装、自动重试、自更新 CLI、恢复按钮或自动提权。
- 自更新包未签名（Windows）或仅 ad-hoc 签名（macOS），分发清单与 SHA-256 只是完整性校验，不是可信数字签名；信任根是 HTTPS 与 GitHub 仓库/发布账号权限。macOS 的 Gatekeeper、Windows 的 SmartScreen 不会被启动器关闭或绕过。失败回滚只覆盖受监督的提交/首启阶段，运行期故障不自动回滚；SIGKILL/断电/磁盘损坏/强杀监督者不保证事务原子，详见手册。Windows 健康与失败恢复目前是在离线 helper/真实 launcher/fake-dsh 范围内验证；macOS 真机与 Windows 真机的窗口/恢复及正式安装包升级验收尚待完成，不能把接口测试、临时文件系统或夹具测试当作真实发布与真机端到端通过。
- 退出保留仅覆盖正常退出路径；崩溃、断电或强制结束（如 `kill -9`）不保证 dsh 保留、日志完整性或保留记录清理。保留 dsh 的日志文件不轮转，长期运行会持续增长。确认退出守卫时会中断进行中的 DSH 升级或插件写操作，不保证其完成，可能留下部分文件需重做；`keepDshOnExit` 不改变这一点。
- macOS 版由 `scripts/package-macos.sh` 打包：只产出当前机器架构的 `.app` 与 `-macos-<arch>.zip`，使用 ad-hoc 签名、未做 Developer ID 签名与 Apple 公证（经网络下载的副本可能被 Gatekeeper 拦截）。`windowMode=app` 在 macOS 才使用原生 WKWebView 窗口；旧配置里的 `browser` 仍打开系统默认浏览器。
- 本机 AI 沙箱进程为低完整性（Low Mandatory Level，S-1-16-4096），禁止写 `~/.dsh` 与全局 npm 安装；「真实 dsh 启动」已通过将 `DSH_HOME` 隔离到工作区实测，「真实 npm 升级」仍仅通过夹具验证。低完整性下 Windows 不允许创建 WebView2：`msedgewebview2.exe` 158.0.4370.61 在 `msedge.dll` 中崩溃（异常 `0x80000003`，偏移 `0x8f52a64`，Fault bucket 1348126485873275506），控制器回调返回 `0x8000FFFF`；低完整性进程也无法启动 Chrome/Edge（OpenProcess/Mojo `0x5` 拒绝访问）。启动器现检测进程令牌完整性级别，低完整性时不尝试创建 WebView2、不自动打开浏览器，输出含 URL 的中文手动打开提示并继续提供 API，API 所有 open 请求返回 409 中文错误。真实内嵌 WebView2 桌面窗口与普通桌面 ShellExecuteW 浏览器打开尚未在完整桌面环境验收，首次在普通桌面使用时请人工冒烟（启动、打开 Web UI、升级、关闭）。
- 内嵌显式桌面窗口依赖 Microsoft Edge WebView2 Runtime；`--no-window` 或回退模式下仍使用 Edge/Chrome `--app` 或默认浏览器。
- 版本列表来自 npm 公开 registry，需要网络；一次 `npm view` 同时查询 versions 与 dist-tags，已兼容 npm 11 的顶层对象输出与 npm 12 的多字段单元素数组包装输出；dist-tags 缺失时前端自动用最高版本号兜底且不显示整页错误，查询失败时版本页显示错误并支持重试，不影响已安装 dsh 的使用。
- 若 WebView2 Runtime 缺失，GUI 模式启动会弹窗提示并退出；可使用 `--no-window`（此时 `windowMode=app` 回退到 Edge/Chrome `--app`，找不到则回退默认浏览器）。
- 插件管理需要本机可用的 `dsh` 与 `pnpm`（可用 `DSH_LAUNCHER_PNPM` 指定 pnpm）；插件版本查询走 `pnpm view <name> versions dist-tags --json`，升级/删除/导入安装走 `dsh plugin --profile <profile> add|remove`，均需要网络或对应 registry 可达。导入的导出文件只包含插件元数据（不打包插件代码或本地文件）：registry 插件安装时重新从 registry 拉取所选版本，本地路径/Git/URL 插件按导出规格在目标主机重新安装，因此本地路径需在目标主机同样可访问；导入清单的启用状态仅作展示参考，不会覆盖目标主机已有插件的启停状态（新安装插件的启用状态由 DSH 自身决定）。插件写操作会先停止正在运行的 DSH、完成后尝试重启（响应含 `restarted`/`warning`），请避免在插件执行关键任务时操作；`dsh plugin` 与 `pnpm view` 默认超时分别为 600 秒与 10 秒。
