# dsh-exit-retention Specification

## Purpose

规定启动器退出时 dsh 的停止或保留条件、保留记录的持久化与安全接管，以及启动器离线时对保留 dsh 的查询和停止。

## Requirements

### Requirement: `keepDshOnExit` 是默认关闭的布尔配置
系统 SHALL 在共享配置中提供布尔字段 `keepDshOnExit`，缺省值和恢复默认值均为 `false`，表示退出启动器时停止 dsh。`GET/PUT /api/config`、`config get/set keepDshOnExit` 与设置页 SHALL 保真读写同一字段并接受 `true`/`false`；非布尔值 MUST 被拒绝且不改变当前有效配置或磁盘原值。修改该字段 SHALL 对下一次退出立即生效，不得为了应用它而重启 dsh。旧配置不含该字段时 SHALL 按 `false` 处理。

#### Scenario: 读取旧配置
- **WHEN** 配置文件没有 `keepDshOnExit`
- **THEN** 有效配置、API、CLI 和设置页均显示 `false`（关闭）

#### Scenario: 开启后立即用于下一次退出
- **WHEN** dsh 正在运行，用户把 `keepDshOnExit` 从 `false` 改为 `true` 并保存成功
- **THEN** 当前 dsh PID、端口与 URL 不变，下一次满足条件的启动器退出会保留它，无需重启 dsh 或启动器

#### Scenario: 拒绝非布尔值
- **WHEN** 配置 API 或 CLI 尝试写入字符串 `"yes"`、数字 `1` 或 `null` 作为 `keepDshOnExit`
- **THEN** 操作返回验证错误，磁盘和内存中的有效 `keepDshOnExit` 保持之前的值

### Requirement: 设置页提供「退出启动器时保留 dsh」开关
设置页「窗口与退出」区 SHALL 在关闭行为三态控件之后提供开关「退出启动器时保留 dsh」，并说明开启后正在运行的 dsh 会在启动器退出后继续后台运行、下次启动自动接管；默认关闭。开关 SHALL 修改表单草稿并在保存成功后写入 `keepDshOnExit`，重置为默认值只是把草稿改为关闭，仍需保存。原生退出只读取已保存的有效配置，不读取未保存草稿。

#### Scenario: 开启并保存
- **WHEN** 用户打开「退出启动器时保留 dsh」并保存成功
- **THEN** 配置中 `keepDshOnExit=true`，成功反馈沿用设置页现有保存提示；切换本身不重启或停止 dsh

#### Scenario: 只切换不保存
- **WHEN** 用户把开关拨到开启或关闭但没有保存，随后退出启动器
- **THEN** 退出仍按上一次保存的值决定，未保存草稿不生效

#### Scenario: 重置默认值
- **WHEN** `keepDshOnExit` 原为 `true`，用户点击重置默认或选择默认配置
- **THEN** 表单恢复关闭状态，保存后配置写回 `false`，未保存前有效值不变

### Requirement: 正常退出统一按保留条件决定 dsh 去留
每一个正常退出启动器的路径——关闭弹框「退出启动器」、`closeWindowAction=quit`、托盘「退出」、应用菜单退出、macOS Cmd+Q、终端 Ctrl+C 及 SIGINT/SIGTERM——SHALL 经过同一个退出协调。仅当 `keepDshOnExit=true`、dsh 处于 `Running` 且已取得可访问的 URL 时才 SHALL 按保留流程处理；若配置为 `false`，或 dsh 处于 `Stopped`、启动中、停止中、出错等不满足条件的状态，协调器 SHALL 在启动器进程结束前停止并等待该 dsh 进程树结束且不提交保留记录。正在启动的 dsh 不得因为启动器退出而遗留为后台进程。

#### Scenario: 默认关闭
- **WHEN** `keepDshOnExit=false` 且 dsh 正在运行，用户通过任意正常路径退出启动器
- **THEN** 协调器终止 dsh 及其启动器所创建的子进程树，启动器随后退出；不留下可接管的保留记录

#### Scenario: 开启且 dsh 正在运行
- **WHEN** `keepDshOnExit=true`，dsh 状态为 `Running` 且已有 URL，用户从托盘退出且没有受保护操作
- **THEN** 协调器不停止 dsh，按保留流程提交记录后结束启动器；dsh 保持同一 PID 并在原 URL 提供服务

#### Scenario: 开启但 dsh 尚未就绪或已经停止
- **WHEN** `keepDshOnExit=true` 但退出发生时 dsh 正在启动或已处于 `Stopped`/错误状态
- **THEN** 启动中或仍在运行的进程被停止并等待，不提交新的保留记录，启动器不向用户声称 dsh 会继续运行

#### Scenario: 强杀与正常退出不同
- **WHEN** 启动器进程被 `kill -9`、任务管理器强制结束、崩溃或断电，而不是完成正常退出路径
- **THEN** 系统不承诺按设置停止或保留 dsh，也不将此异常情形视为已提交的保留记录；文档明确该限制且不引入守护进程来补偿

### Requirement: 停止 dsh 的用户操作永不退出启动器
UI 的停止 dsh 按钮、`POST /api/stop`、`dsh stop` 及 CLI `stop` 对在线启动器的调用 SHALL 始终只停止当前托管的 dsh 及其子进程树，不退出启动器、不隐藏窗口、不改变 `keepDshOnExit`，也不因 `keepDshOnExit=true` 而保留被显式停止的进程。停止后启动器状态变为 `Stopped`，相关保留记录被清除，后续 `start` 可重新启动。只有关闭主窗口并选择退出或显式退出启动器才执行退出协调。

#### Scenario: 开启保留时点击停止 dsh
- **WHEN** `keepDshOnExit=true`，dsh 正在运行，用户点击界面停止按钮
- **THEN** dsh 进程树结束，状态为 `Stopped`，启动器窗口和进程仍在并显示该状态；不写入保留记录

#### Scenario: 对已接管的 dsh 调用停止
- **WHEN** 启动器已自动接管一个保留的 dsh，用户通过在线 API 或界面停止 dsh
- **THEN** 接管进程及其子进程树被停止，`retained-dsh.json` 被清除，启动器继续运行

### Requirement: 保留前必须提交完整的运行记录
在保留并退出时，协调器 SHALL 先把保留记录原子地持久化为已提交状态，再让启动器进程结束。记录 SHALL 位于生效配置文件同目录的 `retained-dsh.json`，至少包含版本号、dsh PID、可用于校验同一进程的 OS 启动标识、原 URL、`startedAt`、运行日志路径和保留时间；临时文件加同目录原子重命名不得留下半写 JSON。只有所有保留前提（进程存活、URL 已就绪、持久日志可写、进程可脱离启动器生命周期、记录可写）都满足后才提交。任一步失败 SHALL 中止退出并报告错误，保留启动器和 dsh 原状；已写入的未提交/部分状态 MUST NOT 被下次启动当作可接管记录。

#### Scenario: 保留记录成功提交后退出
- **WHEN** 满足保留条件且配置目录可写
- **THEN** 退出前 `retained-dsh.json` 已是完整可解析的已提交记录，含该 dsh PID、启动身份、URL、启动时间、日志路径及保留时间；启动器随后退出，没有截断或半写文件

#### Scenario: 记录写入失败
- **WHEN** 保留时配置目录不可写或原子重命名失败
- **THEN** 启动器取消这次退出并提示原因，dsh 继续运行且不会被错误地停止，设置页/配置字段保持原值

#### Scenario: 记录存在不代表可以接管无关进程
- **WHEN** 记录中的 PID 已被操作系统复用，或当前进程的启动身份、可执行文件与记录不匹配
- **THEN** 系统不把它认作保留的 dsh，不向该 PID 发送终止信号，也不将其标记为已接管

### Requirement: 保留的 dsh 在启动器退出后继续运行并持续写日志
dsh 的输出 SHALL 从启动时起重定向到与内存日志分离的持久运行日志，不能依赖启动器仍在读取的匿名管道。启动器退出、其终端关闭或 API/SSE 连接断开后，保留的 dsh SHALL 继续以原 PID、端口和 URL 运行；stdout/stderr 的后续输出 SHALL 继续写入该运行日志，不得因读端消失收到 EPIPE/SIGPIPE 而终止。启动器的窗口、托盘与 HTTP 服务 SHALL 在退出收尾时关闭，但不作为 dsh 的父生命周期依赖。

#### Scenario: 退出后 dsh 与日志继续
- **WHEN** 保留成功且启动器已退出，外部客户端继续访问原 dsh URL 并触发会输出新日志的请求
- **THEN** dsh 仍以退出前记录的 PID 监听原 URL，离线期间的输出追加在持久日志中；下一任启动器可从该文件读到退出后的新行

#### Scenario: 关闭启动器控制台不直接终止保留进程
- **WHEN** 启动器从终端运行，配置允许保留 dsh，启动器完成正常退出后该终端关闭，或终端收到面向启动器的 SIGINT/SIGHUP
- **THEN** 面向启动器的控制信号不会直接送达已决定保留的 dsh 进程组，保留的 dsh 继续服务并写其日志文件

#### Scenario: 启动器托管的 dsh 退出后日志仍可供下次回填
- **WHEN** 启动器在 dsh 输出若干行后正常退出且保留成功
- **THEN** 持久日志仍含这些行，下次启动接管时可以通过日志文件恢复最近日志，不依赖上一进程的内存环形缓冲

### Requirement: 下次启动自动接管存活的保留 dsh
启动器启动时（包括自动启动 dsh 已配置开启的情况）SHALL 先检查 `retained-dsh.json`。若记录已提交、进程仍存活且 OS 启动标识与记录完全匹配，启动器 SHALL 直接把它接管为当前托管的 dsh：显示 `Running`、原 PID、原 URL 与 `startedAt`，不得再启动第二个 dsh，即使 `autoStart` 为真。接管后状态、日志、停止、重启等现有控制 SHALL 作用于这个进程。若记录已失效、进程已退出或身份不匹配，启动器 SHALL 清理/忽略该记录且不发送终止信号，然后按正常启动流程继续（必要时可启动新 dsh）。启动器不得扫描任意端口或按进程名接管未被明确提交的进程。

#### Scenario: 开启自动启动但已有保留进程
- **WHEN** 上次退出保留了存活的 dsh，当前配置 `autoStart=true`，用户再次启动启动器
- **THEN** 启动器校验记录并进入 `Running`，PID 和 URL 与上次保留的一致，不启动新的 dsh 子进程；打开 Web UI 使用原 URL

#### Scenario: 保留进程在启动器离线期间退出
- **WHEN** 保留的 dsh 在上次启动器退出后已经结束，之后用户启动启动器
- **THEN** 进程存活校验失败，失效记录被清理，不向已退出/复用 PID 发信号；启动器按正常启动流程处理，若开启自动启动则启动新 dsh

#### Scenario: 仅接管已提交记录
- **WHEN** 配置目录存在半写临时文件、版本不支持或上次是启动器崩溃留下的未提交信息，同时本机有外部启动且端口匹配的 dsh
- **THEN** 启动器不接管该外部进程或未提交状态，清理由其负责的无效临时文件，并按其自身正常流程启动/报告端口占用

### Requirement: 接管后的生命周期、重启与日志连续
对已接管的 dsh，启动器 SHALL 持续监测进程存活并正常提供停止、重启和状态操作；`Running` 时再次启动 SHALL 被拒绝而不是产生重复进程。接管时启动器 SHALL 从持久日志尾部读取最近至多 `logBufferSize` 行（不足则全部可用的非空行）填回当前会话日志，再从同一读取位置顺序跟随后续追加，做到不重复、不跳行；文件缺失或截断不阻止接管，只记录警告。若 dsh 在接管后自行退出，状态 SHALL 变为 `Stopped`（不伪造退出码），保留记录 SHALL 被清除；重启 SHALL 先停止旧进程树再启动新 dsh 并重新获取 URL，后续是否再次保留由下一次正常退出决定。

#### Scenario: 回填并继续跟随，遵守日志上限
- **WHEN** 保留日志已有超过 `logBufferSize` 行，接管时配置 `logBufferSize=N`，随后 dsh 再输出新行
- **THEN** 界面按顺序看到退出前最后不超过 N 行，之后只追加接管后的新行，不重复旧行；内存日志不超过 N 行，原日志文件不被截断

#### Scenario: 接管后 dsh 自己退出
- **WHEN** 接管后的 dsh 因自身原因结束，而启动器仍在运行
- **THEN** 进程监测将状态置为 `Stopped` 且不显示虚构的退出码，保留记录被移除；用户再次点击启动会创建新进程而不是复用旧 PID

#### Scenario: 重启已接管进程
- **WHEN** 接管后的 dsh 正在运行，用户点击重启
- **THEN** 启动器先结束旧进程树，再按现有重启流程启动新 dsh 并取得新 PID/URL；不会留下两个 dsh，也不会仅重启启动器 HTTP 服务

### Requirement: 启动器离线时 CLI 可查询并停止保留的 dsh
当启动器 HTTP API 不可达时，`dsh status` 与 `dsh stop` SHALL 读取与启动器相同的生效配置对应的保留记录来管理已保留的 dsh，且不得为了执行这两个命令而启动启动器或 dsh。`status` SHALL 校验身份：有效存活时报告保留运行中及 PID/URL/启动时间；无记录或已失效时报告没有存活的保留 dsh，绝不把不匹配的 PID 报为 dsh。`stop` SHALL 只在身份校验通过后终止该 dsh 及其启动器所创建的进程树，等待结束再删除记录；终止失败时报告错误并保留可验证的状态。记录失效或进程已死时 `stop` 只清理陈旧记录，绝不向复用 PID/其它进程发信号，也不触碰启动器配置。API 可达时两者 SHALL 继续走在线 API，从而看到已接管的 dsh 与启动器状态。

#### Scenario: 启动器退出后查询
- **WHEN** 启动器已退出并保留 dsh，本机没有运行中的启动器，用户执行 `dsh status`
- **THEN** CLI 不启动启动器或第二个 dsh，读取有效保留记录后报告 dsh 正在后台运行，并给出记录中的 PID、URL 与启动时间

#### Scenario: 启动器退出后停止
- **WHEN** 启动器已退出并保留 dsh，用户执行 `dsh stop`
- **THEN** CLI 校验原 PID 启动身份后终止 dsh 及其子进程树，等待其结束，移除保留记录并报告停止成功；启动器仍保持未运行，原 URL 不再提供服务

#### Scenario: 陈旧记录上的离线停止
- **WHEN** 保留记录存在但对应 dsh 已退出，或同 PID 现在是无关进程，用户执行 `dsh stop`
- **THEN** CLI 不发送任何终止信号给无关进程，仅清理陈旧记录并报告没有存活的保留 dsh

#### Scenario: 在线 API 优先
- **WHEN** 启动器在线且已自动接管保留的 dsh，用户执行 `dsh status` 或 `dsh stop`
- **THEN** CLI 使用在线 API 的结果，与界面显示一致的 `Running`/停止后状态，不绕过去重开一个离线管理路径

### Requirement: 退出相关提示必须反映实际可保留结果
关闭询问弹框和操作守卫弹框中关于 dsh 去留的提示 SHALL 根据有效配置以及退出发生时的 dsh 状态生成，不得只根据 `keepDshOnExit` 布尔值承诺后台驻留。仅当本次退出条件确实满足保留（开启且 dsh 正在运行并已取得 URL）时才显示「dsh 将继续在后台运行」类表述；开启但 dsh 未运行或未就绪时 MUST 明示当前没有可保留的运行中 dsh、退出会停止/不保留它。`keepDshOnExit=false` 时 SHALL 明示 dsh 将随启动器停止（若它正在运行）。提示为只读；两个弹框都不提供修改该设置的控件。设置页的开关说明表达的是设置意图，不代替弹框的运行时结果。

#### Scenario: 开启且可保留
- **WHEN** 退出询问或守卫显示时 `keepDshOnExit=true`，dsh 为 `Running` 且已有 URL
- **THEN** 提示说明 dsh 将继续在后台运行；若同时涉及操作守卫，该提示仅描述 dsh，不承诺正在进行的操作继续

#### Scenario: 开启但实际没有可保留的 dsh
- **WHEN** `keepDshOnExit=true`，但 dsh 已停止、正在启动或正在停止时显示退出询问或守卫
- **THEN** 提示明确当前没有可保留的运行中 dsh，退出不会留下后台 dsh；不得出现「dsh 将继续在后台运行」的承诺

#### Scenario: 关闭时禁用保留的说明
- **WHEN** `keepDshOnExit=false` 时显示退出询问或操作守卫
- **THEN** 提示退出后 dsh 将随启动器停止，弹框中没有可直接开启或关闭该策略的开关；要修改必须到设置页、配置 API 或 CLI
*** End Patch
