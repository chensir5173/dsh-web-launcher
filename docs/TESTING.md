# 测试说明与历史验证记录

> 根目录 README 面向首次接触项目的开发者，只保留目的、环境、构建与使用说明。本文件收纳测试命令与历史测试/验证记录；历史记录保留当时的版本与环境，结果以实际运行当前代码为准。

## 自更新验证入口（CR-33）

仓库根执行统一入口（Node 24；不新增 npm 依赖）：

```bash
node scripts/run-update-tests.mjs          # 完整门禁：rust + node + browser + docs
node scripts/run-update-tests.mjs --list   # 只列出自动发现的测试，不执行
node scripts/run-update-tests.mjs --groups=node,docs              # 局部迭代，输出会标明不代表完整通过
node scripts/run-update-tests.mjs --groups=rust --rust-targets=update_api  # 仅一个 Rust 更新目标
npm --prefix web test                     # 仅 4 个前端测试文件（84 个 Node 用例），不启动浏览器
```

入口默认离线调用 cargo，不执行 `npm ci`、不下载工具、不忽略失败。任一组失败、工具缺失或浏览器不可用都会使退出码非零；`--groups` / `--rust-targets` 是局部迭代过滤，完整门禁不得带这些参数，局部通过不能写成完整门禁通过。

- **rust**：自动发现 `tests/update_*.rs` 顶层集成目标（以后新增的 `tests/update_dsh_integration.rs`、`tests/update_config_matrix.rs` 只要落盘就会自动纳入，无需改清单），逐个执行 `cargo test --offline --test <target> -- --test-threads=1`，并执行 `cargo test --offline --lib`、`cargo fmt --all -- --check`、`cargo clippy --offline --all-targets -- -D warnings`。`rustfmt` / `clippy` 缺失记 `ENV_GAP` 并非零退出，不联网安装、不声称已检查；Rust 输出中的既有 `#[ignore]` 单独列出为未执行、不计通过。
- **node**：自动发现 `tests/*.test.mjs`（不含独立浏览器集成文件），含既有发布脚本测试（validate/packaging/notes/publish/workflow）、构建预检、前端更新模型、窗口状态、插件/版本测试，以及新增的发布接线回归。Node 子进程以 `--test-isolation=none` 在当前进程顺序运行，以适应受限 Windows 会话对匿名管道的限制。
- **browser**：先用当前源码执行 `npm --prefix web run build`，再由 Node 24 内置 WebSocket 经 CDP 驱动真实无头 Chrome/Chromium/Edge 运行 `tests/update-ui-integration.test.mjs`。覆盖候选横幅、详情、检查/忽略/开始请求的宿主凭据与禁用态、下载→校验→成功结果、错误与中止后重试、真实 Tab/Shift+Tab/Escape 键盘焦点行为、SSE 断连/重连恢复。浏览器只访问本机 `web/dist` 静态资源，`fetch` 与 `EventSource` 是页面注入的契约替身；**不是**真实后端/真实 dsh/真实安装替换/真实 WebView/Cmd+Q 验收，也**不把**只扫 dist 的 `tests/ui-check.mjs` 当作浏览器测试。`CHROME_PATH` 可覆盖浏览器路径；缺 `web/node_modules`、未执行构建或浏览器不能启动时非零退出并标注环境缺口。
- **docs**：检查 README 与 docs 现有文档（共 6 个文件）的本地 Markdown 链接目标和代码围栏闭合，并检查约定门禁产物存在。

发布工作流接线（`.github/workflows/release.yml`）：

- macOS `test` job 在现有 Node/Rust 测试之后运行完整 `node scripts/run-update-tests.mjs`；Windows x64 的 `build` job 在架构断言之后、构建打包之前运行 `node scripts/run-update-tests.mjs --groups=rust`，覆盖 Windows 原生进程控制/替换类测试。`publish` 仍只依赖 `validate`、`test`、`build`，所以新增门禁失败时不会进入发布。
- `tests/release-gates.test.mjs` 锁定上述接线：真实 workflow 必须通过既有 `check-workflow.mjs`，删除步骤、把 macOS 全量入口改成局部 `--groups`、删除 Windows 输入或把门禁挪到打包后都被负例拒绝。workflow 静态通过不等于 GitHub Actions 已实跑；本轮未推送 tag，未验证 GitHub 托管 runner 的工具/浏览器预装或真实发布端到端。

### 尚未闭环的真实链路（不得计为通过）

- CR-26 的 Windows 真实 launcher/fake-dsh 进程集成（`tests/update_dsh_integration.rs` + `tests/update_self/`）与 CR-27 的冻结树配置矩阵（`tests/update_config_matrix.rs` + `tests/update_matrix/`）现已落盘；主执行者独立复跑 CR-26 目标为 7/7 通过（普通 stop/restart、保活接管、伪 dsh 自退，以及真实事务/handoff/supervisor 的成功健康提交、版本不一致首启回滚/接管、无监督者时下一 launcher 接管）；CR-27 矩阵 16/16 与取消/普通退出 4/4 的独立证据见下文与 对应测试目标（`tests/update_config_matrix.rs`、`tests/update_dsh_integration.rs`）。CR-26 旧/新/恢复均是同一测试构建副本、仅安装标识/事务不同，由夹具直接调用 handoff/启动监督者；不能用 fake-dsh、注入端口或测试夹具冒充真实 DSH 产品全流程、生产 HTTP/GitHub 下载或正式安装包端到端验收。生产安装端口接线状态以当前源码与测试为准，本入口的浏览器/发布门禁不能替代真实安装链路验收。
- 平台条件编译：Windows 上 `update_backup.rs`、`update_handoff_record.rs`、`update_health.rs`、`update_store.rs`、`update_supervisor_process.rs`、`update_switch.rs`、`update_transaction.rs` 顶层 `#![cfg(unix)]` 不运行，入口显式列 `NOT_APPLICABLE` 而不是 0 tests 通过；`update_recovery_supervisor_windows.rs` 仅在 Windows 运行。macOS/Unix 上须另验这些目标，Windows 原生进程/替换由 Windows 真机或 CI job 另跑；其余文件内局部平台条件（如 `update_boot` 的 unix 真进程分支）以实际执行计数为准，不据目标 PASS 推断每个平台分支都跑过。
- CR-34 macOS 真实 app bundle / ad-hoc 签名 / 真实监督者与 CR-35 Windows 真机进程控制、替换、WebView 原生验收仍需目标平台实跑。浏览器集成里的请求和事件是注入替身，不能替代这些验收，也不能验证真实 Cmd+Q 或用户中断磁盘上的安装。

### 本轮本地验证记录（2026-12-28，Windows x64，受限 DSH 会话）

- 当前会话受 DSH 文件/进程沙箱约束：Chrome 159 在临时 profile 启动后因 `OpenProcess` / `platform_channel.cc` 拒绝访问（0x5）退出，Node `--test` 默认子进程管道也会 `spawn EPERM`；因此无头 UI 浏览器测试在本会话只能记为 `ENV_GAP`（`--groups=browser` 退出 1，6 个用例在 before hook 即失败），不是通过。需在普通 Windows 终端或 CI runner 执行同一入口复核；本记录不覆盖正常主机结果。
- 另见的既有发布测试失败来自其 `spawnSync` 子进程/管道被本会话拒绝（git/CLI 子进程返回 null），属当前执行环境限制；不能写成这些测试在正常环境失败，也不能写成已通过。`--groups=node,docs` 退出 1：docs PASS，node ENV_GAP；`tests/release-gates.test.mjs` 单独实跑 3/3 通过，`tests/release-workflow.test.mjs` 20/21 通过（唯一失败为子进程 `EPERM`）。
- 已实跑且通过：`npm --prefix web run build`；`npm --prefix web test`（84/84）；`--groups=rust --rust-targets=update_links` 下的 `cargo test --offline --lib`（180 passed）与 `update_links`（8 passed），无 ignored。此 Rust 局部运行退出 1：`cargo fmt --all -- --check` 与 `cargo clippy --offline --all-targets -- -D warnings` 在当前工作树失败（格式化差异与既有/并发中的 lint、编译错误，不是本次 CR-33 改动引入）；不能宣称 Rust 门禁通过，也不在本入口中弱化断言或跳过。完整 Rust 套件、真实 dsh 全流程、配置矩阵、macOS/Windows CI 真机验收未在本会话完成。

### 生产安装端口接线后的补充验证（2026-12-28，主执行者独立复跑的相关子集）

- 该段记录晚于上面的 CR-33 局部门禁记录：此后生产组合根已注入 `RealInstallPort`，并新增真实状态机单测与清理集成测试；之前 `--lib` 的 180 条不包含这些新增用例，不能把旧总数当作当前代码完整套件结果。
- 已实跑且通过（Windows x64、离线串行，原始日志在本地被忽略的 `0-AI-WorkSpace/tmp/cr-install-lead-*.log`）：`cargo check --offline --tests` 退出 0（仅既有 warnings，lib 21 条）；`cargo test --offline --lib update::install_port:: -- --test-threads=1` **17 passed / 0 failed / 180 filtered out**（当前 lib 共 197 项，只跑端口过滤子集，未重跑其余 180 项）；`cargo test --offline --test update_install_port -- --test-threads=1` **4 passed / 0 failed**。
- 相关更新控制面回归也独立顺序实跑通过：`update_api` **8 passed**、`update_guard` **7 passed**、`update_commit` **8 passed**、`update_admission` **8 passed**，全为 0 failed / exit 0；计数以本次实际日志为准。
- 本段范围限制（3.9 端口接入时的快照）：端口单测主要用注入的运行时替身验证真实状态机/锁/取消/清理，不能用它们宣称真实网络下载、真实提交成功、Windows 健康通过或新版接管已端到端验收。该段写时 Windows 受监看健康尚未接入、后续已改变，见下节；macOS 仍不在本生产端口支持范围。该段没有重跑完整 Rust 套件、浏览器真实启动、发布工作流或真机窗口，不把上面的历史 `ENV_GAP`/fmt/clippy 红门改为通过。

### Windows 受监看健康与配置矩阵的冻结后验证（2026-12-28，主执行者独立复跑）

- `update_windows_health` 独立实跑 **12 passed / 0 failed / 2 ignored / 100.34s**（忽略项为 helper 与 decoy 角色入口），`update_recovery_supervisor_windows` **1 passed / 0 failed / 2 ignored / 3.60s**；日志 `0-AI-WorkSpace/tmp/win-health-lead-independent.log`。正例覆盖真实监督者启动安装根 helper、生产健康路由/TCP、继承匿名写端报告、挑战/身份/目标版本/PID 核验、持久提交、备份晋升、监督者退出后新版继续存活；负例含错事务/报告 PID/版本/健康 PID/挑战、畸形报告、提前关管道仍存活、提前退出、spawn 失败与 60 秒静默超时，核验受控终止、恢复、不重复启动旧版。helper 是测试 exe 的副角色，不是真实 CLI `cmd_serve`/正式包/dsh 产品全流程。
- `cargo test --offline --lib -- --test-threads=1` 独立实跑 **197 passed / 0 failed / 0 ignored / 12.64s**（`win-health-lead-lib-all.log`）；同时独立串行通过 `update_api` **8**、`update_guard` **7**、`update_commit` **8**、`update_admission` **8**、`update_install_port` **4**（`win-health-lead-regressions.log`）。Windows 的 Unix 条件编译健康/监督者旧测试仍为 0 tests，不计通过；Unix/macOS 原生分支本轮未实跑。
- CR-27 配置矩阵冻结版 **16/16 PASS / 79.12s**，取消/普通退出回归 **4/4 PASS / 2.35s**，证据日志在 `0-AI-WorkSpace/tmp/cr27-matrix-evidence/`；覆盖 keep=false/true × Running/Stopped × 准备失败/替换失败/健康失败/成功，以及 PendingPort 模型下取消/普通退出四格。真实进程是编译的 launcher、真实监督者及 `.cmd`/Node fake-dsh；不是真实 DSH 产品、真实联网下载或正式安装包端到端，且原生活动窗口/托盘/OS 信号路径不在该套件通过范围。
- CR-26 冻结后主执行者独立运行 `cargo test --offline --test update_dsh_integration -- --nocapture --test-threads=1`：**7 passed / 0 failed / 0 ignored / 34.74s / exit 0**，日志 `0-AI-WorkSpace/tmp/cr26-lead-independent.log`；核对三份测试文件哈希与实现者冻结值一致。普通生命周期 4 项 + 更新链 3 项：成功健康提交后新 launcher 接管同 dsh 根/子 PID、端口和持续日志并正确普通 restart/stop；实际健康 version 不一致失败完整恢复旧安装、旧记录与旧 launcher 接管（终态 RolledBackHealthFailed/FirstStartFailedRolledBack、非成功）；无监督者时不丢 Update 记录/活 dsh、下一 launcher 接管同 PID，普通 stop 清记录但不推进事务。全部是 Windows 真实 launcher/supervisor 和 `.cmd`/Node fake-dsh；旧/新/恢复 exe 为同一测试 `0.1.7` 构建副本，仅安装标识/事务不同；测试直接调用真实事务/handoff 并启动监督者，不经过 GitHub 下载/生产 HTTP 自动更新入口。健康失败仅覆盖版本不一致，不是其他健康/监督者故障矩阵；也不是实际 DSH 产品或正式发布包。
- 限制：观察器身份改变/不可读导致拒终止、终止调用失败、备份轮换失败和提交后 POST 失败尚无 Windows 故障注入通过记录；未新增 Job，强杀监督者不保证自动清理，退出仍受外层 Job 约束。完整 Rust 全集成、浏览器真实启动、发布 workflow、macOS 实机及正式包升级仍不得由上述局部通过推断为全绿。

## macOS 启动加载 zsh 导出环境（2026-12-28）

正常用户启动在创建 Tokio/窗口线程前调用一次交互式 `/bin/zsh`；实现主体是跨平台可编译的 `src/startup_env.rs`，macOS 包装和入口接线在 `src/macos.rs`、`src/main.rs`。自动化边界如下：

- **Windows x64（可移植核心）**：`cargo test --offline --lib startup_env -- --test-threads=1` 为 **14 passed / 0 failed / 197 filtered out**；之后 `cargo test --offline --lib -- --test-threads=1` 为 **211 passed / 0 failed / 0 ignored**。覆盖 NUL 环境块解析/无部分导入、非 UTF-8/换行/等号/空值、用户导出与 PATH、`DSH_LAUNCHER_*` 保护、Shell 瞬态过滤、未导出/启动器独有项保留、内部角色识别，以及 Windows 上真实有界子进程的输出上限与非零退出/超时回收；这些测试不验证 macOS 的 zsh 启动或原生窗口。
- **macOS arm64（SSH 真实主机，macOS 27.3，rustc 1.98.1）**：最终格式化源码以 `rustc --edition 2024 --test startup_env.rs` 单独编译运行 **11 passed / 0 failed**（Windows 专用的 3 个测试不编译）。另以隔离 `ZDOTDIR`、`env -i` 的独立 harness 加载真实 `/bin/zsh -i`，**6/6 场景通过**：成功导入导出变量/PATH/空值/等号/换行/非 UTF-8，同时保护配置变量、瞬态与启动器独有项，rc 只运行一次且不导入别名/函数；rc 非零时原环境不变地回退；超过 1 MiB 提前拒绝并保持原环境；5 秒超时及 zsh 已退出但后台子进程仍占 stdout 两种场景均回退且清理测试子进程组；内部角色标记存在时不启动 zsh。最终证据在本地被忽略目录 `0-AI-WorkSpace/tests/zsh-env/final-mac-probe.log`（源码 SHA-256 `ceee75525db217fb6df371270dcc753f42b4ab9de81454b52641afd4bbda2d5a`），harness 与 runner 同目录保存；仅使用临时目录和一次性清理，未读取真实用户 rc。
- **未验证边界**：上述 Mac 验证是独立模块测试和真实 loader harness，不是完整 `dsh-web-launcher.app` 的编译/签名/打包或 GUI 真机端到端。原远程检出依赖缓存与当前锁文件不匹配，离线完整 crate 构建报缺少 `reqwest`，未联网安装依赖，也未修改该远程原检出。Windows 不编译 `src/macos.rs`，因此没有用 Windows 测试代替 macOS 原生验证；macOS 实际 zsh/zshrc 副作用属用户环境行为。

## 测试命令

```bash
# 以下为历史命令，版本/平台条件见各条说明；自更新统一入口以上节为准。
# Rust 单元测试与集成测试（依赖已缓存时可加 --offline）
cargo test

# 前端纯函数单测（版本列表 / 插件导入清单）与 UI 静态检查
node tests/version-list.test.mjs
node tests/plugin-import.test.mjs
node tests/ui-check.mjs

# 一键构建脚本的构建环境预检（缺少 npm/cargo 等必需工具时的中文提示与退出行为）
node --test tests/build-release-preflight.test.mjs

# 仅运行 Rust 库单测（跨平台，含插件迁移与启动中停止的 unix 夹具测试）
cargo test --lib --offline

# 关闭行为与退出保留的定向回归（macOS 可执行；涉及真实子进程与信号，建议串行）
cargo test --test config_contract --test fixture_smoke --test window_state --test window_api \
  --test dsh_runtime --test exit_flow --test exit_signals --test relaunch \
  --test retention_handoff --test offline_cli --test retention_integration --offline -- --test-threads=1
node --test tests/window-state.test.mjs

# 隔离测试临时根（建议每次新建并在结束后删除；这些测试会启动真实启动器二进制和 fake dsh）
DSH_TEST_TMP_ROOT="$(mktemp -d)" cargo test --test retention_integration --offline -- --test-threads=1

# 黑盒端到端测试（假 dsh / 假 npm 夹具，33 项断言）
bash tests/run-e2e.sh

# GUI 冒烟（真实 WebView2 窗口 + 假 dsh / PowerShell 窗口助手，8 项断言）
# 需要在 Medium 及以上完整性环境运行；Low Integrity 下必须如实报告不支持并退出非零
bash tests/run-gui-smoke.sh

# 低完整性降级回归（受限 / Low Integrity 环境必跑）
bash tests/low-integrity-smoke.sh
```

关闭行为测试在 macOS 上直接运行；Windows 的托盘、原生关闭路由、信号和进程树终止需要在 Windows 真机另行验收，条件编译代码不能以 macOS 通过冒充。`tests/backend.rs` 中依赖 Windows `.cmd` 的既有用例在 macOS 上会因无法执行 `.cmd` 而失败（既有基线）；以上定向套件使用 fake-dsh 的跨平台脚本与真实启动器二进制。`exit_signals` 与 `retention_integration` 会发送 SIGINT/SIGTERM 并验证进程树和 retained-dsh 记录，运行后应确认无 fake-dsh 孤儿进程。

## 历史验证记录

- 0.1.7（macOS x64 本机）：Rust 库单测 84/84 通过（`cargo test --lib --offline`；新增 `install_parse_plan_and_serialization_contract`、`install_batch_export_and_registry_versions_flow_with_fake_tools`（unix 假 pnpm/dsh 全流程）与 `stop_during_starting_interrupts_process_and_converges_to_stopped`；`cargo test --no-run --offline` 全部测试目标编译通过）。前端：`node tests/plugin-import.test.mjs` 27/27、`node tests/version-list.test.mjs` 10/10、`node tests/build-release-preflight.test.mjs` 6/6、`node tests/ui-check.mjs` FAIL=0 WARN=0、`npm run typecheck` 与 `npm run build` 成功（dist JS `index-DXAw3wIG.js`、CSS `index-Cvp-7bov.css`）。一键发布：`node scripts/build-release.mjs` 成功，产物 `release/dsh-web-launcher-0.1.7-macos/DSH Web Launcher.app`（`--version` 输出 `dsh-web-launcher 0.1.7`）与 `release/dsh-web-launcher-0.1.7-macos-x64.zip`（2,851,748 字节，SHA-256 `5e50ff14f976f5bf542efc4fbf68b344eabaa81dcbf643e79f2a73bd3badcb3b`）。真实 release 二进制 HTTP 冒烟（隔离 `DSH_LAUNCHER_DSH_HOME`、假 pnpm/dsh 夹具、独立 config 与动态端口；脚本位于不随仓库分发的 `0-AI-WorkSpace/tmp/smoke-017/`）：27/27 PASS，覆盖 `/api/health`=0.1.7、导出（格式/字段/排除官方）、registry-versions（未安装可查、current/latest/降序）、install-batch（未发布版本 400 且不调用 dsh、非本机 Origin 403、默认 latest 安装、指定版本更新、同规格跳过、幂等重复全部 skipped、逐项结果与 GET /api/plugins 刷新）、以及 starting 阶段 POST /api/stop（6ms 内收敛 stopped、PID 已终止）。构建环境预检：受限 PATH/临时 HOME 下运行脚本打印 `[缺少构建环境]` 逐项中文提示（npm/cargo 等）并以 1 退出，不抛堆栈、不开始构建；已修复 macOS iconutil/plutil/ditto 不支持 `--version` 被误判缺失的问题。说明：本机为 macOS，Windows 专用集成/e2e/GUI 冒烟与低完整性套件（`.cmd`/PowerShell 夹具）与真实联网 DSH 插件安装未在本机执行，相关行为由 unix/单元/HTTP 冒烟与代码路径验证。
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
