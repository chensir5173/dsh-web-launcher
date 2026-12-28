# 启动器自更新：使用者与发布者说明

> 本文只说明 **DSH Web Launcher 自身**的更新。DSH 的 npm 版本升级、插件安装/升级与启动器自更新是不同通道，操作和回滚互不替代。
>
> **当前状态（2026-12-28 核对源码时）**：生产组合根 `cmd_serve` 已在 HTTP 服务与后台调度前注入 `RealInstallPort`，只对 `windows-x64` 上通过严格受管布局、版本和安装根写探测的安装开放；macOS、其他平台、开发树、旧布局和写探测失败会在创建事务前被拒绝。Windows 代码已接入真实下载、校验解包、更新交接与提交阶段，受监看首启的继承管道报告、临时回环健康端点、挑战/身份核验、成功提交与失败回滚也已接通，并通过真实监督者健康正负例及真实 launcher/fake-dsh 配置矩阵的离线验证；CR-26 还以同一测试构建的受管安装副本、真实 launcher/事务/handoff/监督者验证成功健康提交、版本不一致回滚、普通 stop/restart 及无人接管时下次启动接管原 fake-dsh（不是实际 DSH 产品，也不经真实下载/自动更新 HTTP 入口）。**当前构建仍未完成真实安装包从联网下载、用户退出到成功切换并接管新版的端到端验收**；请继续手动下载正式发行包。库消费者和测试默认的 `UnwiredInstall` 不再代表生产组合根的选择。

## 1. 使用者：现在怎样安装和检查更新

1. **首次手动安装**：从 GitHub 仓库 `chensir5173/dsh-web-launcher` 的正式 Release 下载与平台匹配的 zip，先正常退出旧启动器，再解压整包并启动。Windows 用 `dsh-web-launcher-<version>-windows-x64.zip`；macOS 按架构选 `-macos-x64.zip` 或 `-macos-arm64.zip`。
2. **Windows 保留整个解压目录**：`dsh-web-launcher.exe`、`README.md`、`launcher-install.json` 要放在同一安装根。`launcher-install.json` 是安装标记（`schemaVersion`、`version`、`platform`、`arch`、`entrypoint`、`managed: true`），不是签名。只拷贝 exe、旧手工副本、开发构建、自拼布局都不满足受管条件。
3. **macOS 保留完整 `.app`**：正式 zip 解压后包含 `DSH Web Launcher.app/`（可拖入「应用程序」）与包外说明 `README.md`。受管标记在 `DSH Web Launcher.app/Contents/Resources/launcher-install.json`，入口为 `Contents/MacOS/dsh-web-launcher`；`.app` 是安装根，包外 `README.md` 不属于它。
4. **检查更新**：「版本与升级 → 启动器更新」可「检查更新／查看更新／打开发布页」。「启动设置 → 启动器更新」的「自动检查启动器更新」默认开启：启动后检查一次，此后每 24 小时检查 GitHub Releases 的正式版；它只控制自动检查，不自动下载或安装。关闭后仍可手动「检查更新」。
5. **现在要升级版本**：仍从正式 Release 手动下载并替换；若 Windows 旧 exe 或 macOS 旧 `.app` 正在运行，先正常退出。不要期待当前构建的「立即更新」能把文件换好。

检查只会把严格稳定版 tag `v<major>.<minor>.<patch>` 的已发布正式 Release 作为候选；草稿和预发布不作为候选。「稍后」只对当前启动器进程本次运行隐藏提示，不写忽略记录；「忽略此版本」经后端确认后持久化。界面上的「重试」是用户再次点按，不是自动重试定时器；入口可展示不代表后端一定能够开始安装，实际是否放行取决于第 2 节的生产平台、受管布局与写入条件。

## 2. 受管安装、手动交付与当前生产接入范围

- 更新器要求标准受管布局与当前版本一致的安装标记；缺少标记、标记不一致或布局不完整时不是受管安装。受管判定检查标记与必要布局，不会仅因安装根多出普通文件改为不受管。
- 对受管且安装根可写的位置，接线后的流程是在事务中替换并验证新版本。若不受管，或受管但安装根写探测失败，设计为**只交付、不原位覆盖、不提权**：验证后把 zip 写到用户下载目录 `Downloads/dsh-web-launcher-update/<version>/<platform>/dsh-web-launcher-<version>-<platform>.zip`，同目录写 `launcher-delivery.json`（`schemaVersion: 1`、`version`、`platform`、`package: { file, size, sha256 }`），再由使用者手动安装。它不改旧安装、共享配置或 dsh 数据。
- **交付分支尚未接入当前生产端口，不能把上述交付当现成功能**：当前组合根的 `RealInstallPort` 只做受管 Windows 原位更新；对不受管布局或写入探测失败，在创建事务、下载或写交付清单之前直接拒绝。库消费者与测试默认的 `UnwiredInstall` 仍返回 `unavailable`。旧布局 exe、未标记副本、macOS `.app` 及写探测失败的安装目前都请手动安装正式 zip；不要期待自动交付文件或原地覆盖。

## 3. 当前已接线的原位更新流程（受管 Windows 限定）

下面说明生产组合根接到真实端口后的协议；只有满足第 2 节受管/可写条件的 `windows-x64` 安装能通过端口预检。Windows 的受监看健康门控已接通并有离线真实进程验证；但真实生产联网下载、正式安装包、用户退出与成功切换/新版接管尚未作为一条完整流程端到端实测，下面是已实现协议与验证范围，不是“开箱自动升级已验收”的承诺。

1. 后端确认候选、本平台包、未被忽略、未受互斥阻塞且安装端口可用后才启动。活动启动器更新与 DSH 升级、插件写操作、dsh 启停过渡互斥；冲突返回 409 固定原因，**不排队、不自动重试**。更新期间新的 DSH 升级、插件写或启停请求也被拒绝；终态释放后仍需使用者显式再操作。
2. 下载、校验、解包与准备事务都在提交边界之前。此阶段失败只中止本次事务：旧安装与 dsh 不改动，旧启动器不退出。
3. 提交前退出守卫可取消；一旦监督者确认已持有事务锁并进入 `committing`，安装提交即不可取消（见下一节）。服务成功只到“监督者已确认持锁，等待使用者关闭”，不会自行退出旧实例；此后使用者从正常入口退出时，旧启动器合入一次专用 `UpdateRestart`，交出内部监督者切换文件并拉起新版本，而不是再走普通退出收尾。
4. 新版本先完成入口校验/交接判定；需要受监看首启时，在显示正常窗口和控制面之前只绑定 `127.0.0.1` 临时端口，并提供带一次性随机挑战的健康端点，挑战只走继承管道（Unix 为继承 fd，Windows 为仅写端可继承的匿名 HANDLE），不进命令行、磁盘、日志、快照或 UI。监督者核对目标版本、事务号、PID/身份与存活，预算不复位；健康通过后才持久记为成功并晋升上一版备份，随后新版本结束受监看启动。Windows 已实跑，Unix/macOS 本轮未在原生主机复验，具体证据与边界见第 9 节。
5. **健康通过就是自动责任的终点**。此后启动器运行期出现故障不自动回滚上一版；如需回退，按第 7 节手动恢复。

### 3.1 退出守卫与不可取消分界

- 活动更新仍可取消时，退出影响提示为「退出将中止正在进行的启动器更新」。确认退出后，守卫先走安装端口的提交前取消清理协议：确认下载、安装、监督者准备已停止且临时候选已清理，等待在途服务任务收尾（等待上限 5 秒），再持久记录提交前中止/取消结果。取消按钮只关闭守卫，不取消更新。
- 若端口未实现取消协议、不能确认清理完成、服务任务未收尾或状态无法持久化，退出会被阻止并报错；不会谎报已取消，也不会继续停 dsh。只有确认取消成功后，才按使用者当时的配置与运行状态走普通退出规则（是否保留 dsh 仍由当时设置决定）。
- 监督者确认持锁后 `cancellable=false`，提示改为退出不会中止更新。此后从菜单、托盘、窗口关闭或信号等入口退出都合并为**一次专用的更新重启**，不显示可取消守卫，不走普通关闭对话框，不写关闭设置，也不按 `keepDshOnExit` 停掉已交接的 dsh。
- 生产组合根已接入 `RealInstallPort`：仍在提交前准备阶段时可调用其取消协议，端口确认自身清理完成并恢复交接前 `retained-dsh.json` 后，服务才持久中止并返回可退出；监督者持锁确认后端口拒绝取消，真正的不可取消边界由提交门与退出守卫共同保证。CR-31 已接入专用重启宿主与持久结果显示并通过 Windows fake-host/fake-dsh 集成测试；真实下载与提交的联合取消/完成尚未端到端实测，上面的窗口、菜单与信号行为也不是所有真实入口均已真机验收通过的证明。

### 3.2 失败回滚与不保证的边界

- **提交前失败/取消**：只中止事务，不改旧安装、不退出旧版；取消成功时旧启动器按普通退出处理。
- **文件切换失败或新版本首启健康失败**：逆序恢复旧版。macOS 以完整备份经暂存恢复旧 `.app`；Windows 预检旧受管文件后经唯一临时路径逆序恢复并校验，不把半切换状态当成成功。
- **回滚动作本身失败**：如实报告回滚失败，保留备份与现场诊断，不谎报成功也不自动重试。完整回滚后，监督者才以一次性标记启动旧版一次；该次启动即使失败也消耗标记，不再循环拉起。
- **SIGKILL、断电、磁盘损坏、强杀监督者等**不在事务硬原子保证内。实现使用 `changes.log` 写前日志、原子替换 `state.json` 与 OS 锁，但多个文件并非跨文件硬原子，现场可能成为 `Unknown`；不承诺自动修复或恢复。第 7 节的人工复制只适用于已确认的上一版备份与已正常退出的当前启动器，不适用于这种现场。
- 没有任何后台自动重试、重启循环重试或静默安装承诺；所有重试都须由使用者显式发起，且仍须通过平台、受管布局、写入和当前状态门禁。

## 4. 专用 dsh 的保留、Stopped 与入口阻塞

- 提交时仍在运行的专用 dsh 不由退出设置决定去留：更新交接写入同一 `<配置目录>/retained-dsh.json`，带 `purpose: "update"`、`transactionId`、`targetVersion`，保留原 PID、URL、日志与记录，不创建第二条记录。新版本验证后可接管这同一个 dsh；即使 `autoStart=true` 也不得启动第二个。
- 交接缺失、无效、仍是普通保留记录、事务/版本不符、PID 已死、身份无法核验或日志不可用，或核验后原进程已不在，则进入 `KeepStopped`：新实例可在后续控制面中显示 Stopped，但不自动启动、不向无法核验的 PID 发信号。普通 `stop`/`restart` 仍按正常流程清记录。更新期间 dsh 自己退出不会触发启动器回滚或重启 dsh。
- 更新重启入口先取得 OS 启动器单实例租约并全程持有，再严格只读校验更新重启标记与事务，决定接管原 dsh 或保持 Stopped；需要受监看首启时，之后才开健康门禁，最后才绑定正常 HTTP/控制面。有更新标记时，不拿普通 `/api/health` 唤醒或冒充接管旧进程。坏标记、事务损坏、提交中止或回滚失败等不允许被当成成功启动；保留现场并拒绝启动。
- 失败回滚恢复旧版也遵守同一规则：只接管核验有效的原 dsh 或保留记录/保持 Stopped，不另起一个。这里的 dsh 保留是更新交接，不是普通退出的 `keepDshOnExit` 路径。

## 5. 数据根、事务与上一版备份

更新器根为 `<配置目录>/updater`。默认配置目录：Windows `%APPDATA%\dsh-web-launcher`，macOS `~/.config/dsh-web-launcher`；若用 `--config <path>` 或 `DSH_LAUNCHER_CONFIG`，则以所选配置文件所在目录为准。因此默认 `updater`：

| 平台 | 默认 `updater` 根 | 上一版备份默认位置（`previous.backupRoot`） |
| --- | --- | --- |
| Windows | `%APPDATA%\dsh-web-launcher\updater` | `%APPDATA%\dsh-web-launcher\updater\previous-version\install-root` |
| macOS | `~/.config/dsh-web-launcher/updater` | `~/.config/dsh-web-launcher/updater/previous-version/install-root` |

- 根下 `candidate.json`、`last-check.json`、`ignored-versions.json` 是检查/候选/忽略状态；`transactions/<id>/`（`id` 形如 `upd-<32位十六进制>`）保存 `package/`、`unpacked/`、`backup/`、`state.json`、`changes.log`、`switch.log`、`supervisor.log`、`supervisor.json`、`lock` 等事务现场。它们不是人工恢复入口。
- **上一版备份**是 `updater/previous-version/`；`install-root/` 是旧版安装根副本，索引是 `updater/backup-index.json`。只有已持久记为成功提交的最近版本才会晋升；只保留最近上一版，失败、回滚和取消不会顶掉上次成功备份，下一次成功更新才晋升新的上一版。
- `backup-index.json` 的 `previous` 记录字段：`version`、`sourceTransactionId`、`installRoot`（被替换旧版的原始安装位置，也是人工恢复目标）、`backupRoot`（备份绝对路径）、`entrypoint`（相对备份根的平台入口）、`platform`、`promotedAt`（UTC RFC3339）。若文件不存在、损坏或无 `previous`，不要凭猜测路径恢复，保留现场并找维护者；绝不要先删除唯一备份。
- 备份只包含启动器受管安装文件，**不是用户配置、dsh 运行数据或插件备份**。恢复不迁移数据、不改配置、不替代对 dsh 的停止/重启操作；macOS 备份不含 zip 顶层包外 `README.md`，手动恢复也不会改动它。

## 6. 安全边界：未签名与摘要校验

- 更新源固定为 `chensir5173/dsh-web-launcher` 的 GitHub Releases；只接受正式版本，下载地址按规范资产名构造，不采用 Release 正文里的任意链接。清单校验 `schemaVersion: 1`、版本/tag、平台资产名、大小与 `sha256`；包内容还校验大小、SHA-256、文件/字节数与平台允许布局。
- **清单和 SHA-256 是完整性与损坏检测，不是数字签名，也不是独立信任根**。信任根是 HTTPS 与 GitHub 账号/仓库/Release 管理权限；若仓库或发布账号被整体替换/攻破，现实现不能证明发布者身份。没有新增可信签名密钥。
- **Windows 发行物未签名**；**macOS 仅 ad-hoc 签名**，只证明包自身一致，不是 Developer ID，也未公证。SmartScreen、Mark-of-the-Web、Gatekeeper 可能警告或拦截；启动器和更新器不会关闭安全策略、绕过检查或提权，也不承诺所有受限/低完整性环境可完成更新。请按现有 README 的安全说明处理下载提示，并只从正式 Release 下载。
- 更新操作是本地受信任主界面动作：修改状态或开始更新的 POST 需要主 WebView 的 `X-Launcher-Host-Token`；GET 快照只读。没有自更新 CLI、恢复端点或远程更新管理承诺。

## 7. 手动恢复上一版（先正常退出；逐平台）

没有 GUI「恢复上一版」按钮，也没有产品内置的手动恢复命令或自更新 CLI。人工恢复由使用者做文件操作；内部监督者角色不是公开 CLI。下列命令不会自动提权：若安装目录对当前账户不可写，请使用有 OS 权限的账户或原本就可由该用户写入的安装位置，不要期待产品替你提权。

**前置条件**：当前更新已结束，或你已确认是启动器运行期故障；先通过应用菜单/托盘正常完全退出当前启动器（不要用 `kill -9`、不要强杀正在更新的监督者）。正常退出时 dsh 去留遵循当时的 `keepDshOnExit` 普通设置，而不是更新交接；人工恢复只换启动器受管文件，不会回退或另行结束 dsh、配置或数据。恢复完成后备份仍保留，确认新版/旧版使用正常前不要删除。对仍在更新、现场 `Unknown`、断电后状态不明的进程不要套用本节。

### 7.1 Windows（zip 安装目录）

1. 正常退出后，用普通 PowerShell 读取实际索引，确认 `version`、`installRoot`、`backupRoot`、`entrypoint` 及路径都在预期位置：

```powershell
$updater = Join-Path $env:APPDATA 'dsh-web-launcher\updater'
# 使用 --config/DSH_LAUNCHER_CONFIG 时，把上一行改成实际 config.json 所在目录下的 updater
$index = Get-Content -Raw -Encoding UTF8 (Join-Path $updater 'backup-index.json') | ConvertFrom-Json
$previous = $index.previous
if (-not $previous) { throw '没有 previous 备份记录，停止恢复并保留现场。' }
$previous | Format-List version,sourceTransactionId,installRoot,backupRoot,entrypoint,platform,promotedAt
```

2. 备份根 `previous-version\install-root` 内直接是上一版受管文件；将以下三件覆盖回索引中的 `installRoot`（不要只复制 exe）：

```powershell
$files = @('dsh-web-launcher.exe', 'README.md', 'launcher-install.json')
foreach ($name in $files) {
  Copy-Item -LiteralPath (Join-Path $previous.backupRoot $name) -Destination (Join-Path $previous.installRoot $name) -Force
}
```

3. 核对恢复出的版本，然后启动或直接双击 `installRoot\dsh-web-launcher.exe`：

```powershell
& (Join-Path $previous.installRoot $previous.entrypoint) --version
Start-Process -FilePath (Join-Path $previous.installRoot 'dsh-web-launcher.exe')
```

`--version` 应输出 `dsh-web-launcher <version>`，版本与索引的 `previous.version` 相同。若复制被拒绝、文件缺失或版本不符，停止并保留索引、备份与现场；不要手工伪造安装标记。

### 7.2 macOS（整个 `.app`）

1. 正常退出当前启动器。打开 `~/.config/dsh-web-launcher/updater/backup-index.json`（自定义配置目录则取实际 `config.json` 同目录的 `updater`），读出 `previous.version`、`previous.installRoot`、`previous.backupRoot` 与 `entrypoint`；`backupRoot` 通常为 `~/.config/dsh-web-launcher/updater/previous-version/install-root`。该目录内直接是 `Contents/…`，而 `installRoot` 是实际安装的 `DSH Web Launcher.app`（常见是 `/Applications/DSH Web Launcher.app`）。
2. 在「终端」中按索引设置真实值（下方是默认安装示例；路径含空格，保留双引号），先把旧 `.app` 改名留存，再用系统 `ditto` 把备份内容恢复为一个完整 `.app`：

```sh
# 示例路径；必须用 backup-index.json 的 previous.backupRoot / previous.installRoot 核对
backupRoot="$HOME/.config/dsh-web-launcher/updater/previous-version/install-root"
installRoot="/Applications/DSH Web Launcher.app"

# 需对 installRoot 所在目录有 OS 写权限；失败就停止，不要删除备份
mv "$installRoot" "$installRoot.failed-$(date +%Y%m%d-%H%M%S)"
/usr/bin/ditto "$backupRoot" "$installRoot"
"$installRoot/Contents/MacOS/dsh-web-launcher" --version
open "$installRoot"
```

`ditto` 的目标是 `installRoot` 本身，恢复后应存在 `installRoot/Contents/MacOS/dsh-web-launcher`、`Contents/Info.plist` 与 `Contents/Resources/launcher-install.json`；版本应与 `previous.version` 一致。不要恢复 zip 顶层 `README.md` 到 `.app` 内。若当前 `.app` 不在 `/Applications`，以索引的 `installRoot` 为准；若 `mv`/`ditto` 被权限拒绝，停下来保留现场，不改为无权限写入或绕过系统保护。

## 8. 发布者：人工版本、CHANGELOG 与正式 tag

**发布步骤以 [RELEASING.md](RELEASING.md) 为准**；这里只列与更新器直接相关的约定：

- 版本全部人工决定，不自动递增。`Cargo.toml` 的 `package.version` 是版本真源；同次人工提交令 `Cargo.lock`、`web/package.json`、`web/package-lock.json` 跟随。正式 tag 严格为 `v<major>.<minor>.<patch>` 的稳定版（无预发布、构建元数据或前导零），按 RELEASING 推送并走 GitHub 发布工作流。
- `CHANGELOG.md` 仅用 `## [v<version>] - YYYY-MM-DD` 小节；正文到下一个同级标题为止，去首尾空白必须非空、中文，并与该正式 Release 的发布正文一致。没有对应正式小节就不应发布该更新版本；历史已发布内容不覆盖。
- 按 RELEASING 完成本地测试/发布前置校验，让原生 runner 构建并验证各自架构，固定资产为三平台 zip：`dsh-web-launcher-<version>-windows-x64.zip`、`dsh-web-launcher-<version>-macos-x64.zip`、`dsh-web-launcher-<version>-macos-arm64.zip`，外加 `launcher-update-manifest.json`。工作流先上传草稿供核对，再由独立 publish job 一次性公开；同一版本已发布后重跑不得覆盖，发新版本才重新人工定版本。
- 清单 `schemaVersion` 为 `1`，含 `version`、`tag`、`packages` 映射；键只能是 `windows-x64`、`macos-x64`、`macos-arm64`，每项 `{ file, size, sha256 }`（SHA-256 为 64 位小写十六进制）。`version`/`tag` 与 Release 对齐，每份 Release 只能有一个清单，文件名必须是 `dsh-web-launcher-<version>-<platform>.zip`，大小与资产一致；所有平台条目都须匹配资产。清单由发布流程生成，不要手写或把 `win-x64` 当键。
- Windows 标准 zip 受管文件是 `dsh-web-launcher.exe`、`README.md`、`launcher-install.json`；macOS zip 根是 `DSH Web Launcher.app/` 与 `README.md`，标记位于 app 内 `Contents/Resources/`。这些标记由当前打包流程写入，手工拼包/漏标记不会被识别为受管安装。当前仓库中可能仍有较早的 0.1.7 旧布局构建产物，不能把它冒充接线后的自更新发行包。
- 把清单/SHA-256 当摘要，不要宣传为数字签名或身份认证；不要在文档或发行说明中承诺未签名绕过、免 Gatekeeper、管理员自动提权或后台自动安装。

## 9. 当前验证的真实边界（不要越界宣称）

详细进度与测试记录由维护者在 [UPDATE_PROGRESS.md](UPDATE_PROGRESS.md) 更新；截至本文核对时：

| 范围 | 已有事实与不能宣称的事 |
| --- | --- |
| 生产组合根 | `cmd_serve` 注入 `RealInstallPort`，只对严格受管、可写的 `windows-x64` 通过预检；macOS、开发树、不受管布局在创建事务前拒绝。库/测试默认仍是 `UnwiredInstall`。端口状态机有注入运行时替身与清理测试；Windows 监督者健康/恢复、配置矩阵已有独立真实进程验证。没有真实联网下载正式包、用户退出到成功切换并接管新版的整条生产流程端到端通过记录，不能作为已验证的开箱即用升级承诺。 |
| macOS / Windows 原生真机 | macOS 真机验收与 Windows 真机验收（含退出存活、窗口/重启宿主、恢复操作）仍待完成；CR-31 的重启宿主与新实例展示已接线并有 Windows fake-host/真实 fake-dsh 集成测试，但真实 WebView2/托盘窗口线程与 macOS AppKit 原生路径未真机验收。已有接口/夹具/局部文件系统测试不等于真实窗口与真实安装验收。 |
| Windows 受监看健康 | 已接入仅写端可继承的匿名管道报告与回环健康探测。冻结版独立实跑：`update_windows_health` 12 passed / 2 ignored（helper/decoy 角色）、真实失败恢复 1 passed / 2 ignored；正例核验提交/备份/新版存活，负例核验受控终止、完整恢复和旧版一次启动。配置矩阵冻结版 16/16 含真实监督者/真实新旧 launcher 成功与回滚。助手程序为测试 exe、dsh 为 fake 服务，不是正式安装包/真实 dsh 全流程；未加入 Job，强杀监督者自动清理、Unix/macOS 原生分支未验证，详见进度 3.10。 |
| 监督者进程存活 | Windows 仅在 Job 限额允许时请求 breakaway；外层 Job 不允许时子进程会继承 Job，生存由外层 Job 决定，不能保证脱离。该真机存活边界待验收。 |
| macOS 恢复与退出 | macOS 的切换/恢复分支仅由使用临时文件系统与注入开关的测试覆盖，未在 macOS 原生 `.app` 上实跑；Windows 上 POSIX 门控的监督者、信号和退出测试不运行，不能计作已通过。真实 Cmd+Q/菜单退出守卫与 `.app` 整包恢复待真机按本文步骤验证。 |
| 真实 GitHub 发布 | 发布工作流与真实正式 GitHub Release 清单的 G5 验收未因此完成；文档约定不是发布成功的证据。 |

## 10. 明确不提供的能力

- 不提供自更新 CLI、恢复 CLI、GUI「恢复上一版」按钮或恢复端点；人工恢复只有先正常退出后的文件操作。
- 不提供提权/管理员自动授权、安全策略绕过、可信签名或新密钥；不提供后台无人值守安装、定时静默升级或失败自动重试承诺。
- 不在 DSH 升级/插件写/启停与启动器更新冲突时排队重放，不做运行期故障自动回滚，也不为 SIGKILL/断电/磁盘损坏/强杀监督者提供事务原子或自动修复保证。
