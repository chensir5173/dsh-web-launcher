//! 生命周期协调器：窗口关闭提示、受保护操作的退出守卫、收尾与已退出的唯一状态机。
//!
//! 状态迁移（design.md §4.1）：
//! ```text
//! Normal ── CloseRequested(ask) ──> ClosePrompt{promptId}
//! ClosePrompt ── minimize / cancel ──> Normal
//! ClosePrompt ── quit ──> try_admit_exit(intent)
//! Normal | ClosePrompt ── try_admit_exit(intent) ──> Finalizing（登记表为空）
//! Normal | ClosePrompt ── try_admit_exit(intent) ──> GuardPending{guardId, intent, ops}（非空）
//! GuardPending ── cancel ──> Normal
//! GuardPending ── confirm ──> Finalizing（一次性消费 id；记住退出先落盘）
//! Finalizing ── 清理/记录完成 ──> Exited
//! ```
//!
//! 并发约定：
//! - 所有状态迁移都在 `state` 互斥锁内完成；回调 `persist` 也在锁内执行，保证「先落盘、再迁移」
//!   的线性化，且不会出现新的操作登记窗口。回调只能做同步的配置原子保存，**不得重入协调器**。
//! - 锁顺序固定为「协调器状态锁 → 操作登记表锁」；`OperationHandle::drop` 只取登记表锁。
//! - 默认 `ui_available = true`（视为有可呈现弹框的主页面）。`--no-window`、WebView 尚不可用或
//!   损坏的集成必须在首次退出请求前调用 `set_ui_available(false)`，这样带活动操作的退出会停在
//!   `GuardPending` 并记录 `BlockedNoUi` 原因；不会自动确认或绕过守卫。

use crate::operations::{
    NewOperation, OperationHandle, OperationInfo, OperationKind, OperationRegistry,
};
use crate::process::RunState;
use crate::update::service::UpdateBlockedReason;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;
#[cfg(unix)]
use std::time::Instant;

/// 无可用主页面时的诊断消息（记录在守卫的 `blocked_reason` 中）。
pub const BLOCKED_NO_UI_MESSAGE: &str =
    "无法呈现退出确认：当前没有可用的主窗口或宿主页面（BlockedNoUi）";

/// 协调器对外可见的阶段。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum LifecyclePhase {
    Normal,
    ClosePrompt,
    GuardPending,
    Finalizing,
    Exited,
}

impl LifecyclePhase {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Normal => "normal",
            Self::ClosePrompt => "closePrompt",
            Self::GuardPending => "guardPending",
            Self::Finalizing => "finalizing",
            Self::Exited => "exited",
        }
    }
}

/// 退出请求来源。除关闭弹框的「退出启动器」外，其余来源都不带 rememberQuit。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ExitSource {
    /// 关闭询问弹框里选择「退出启动器」
    CloseDialog,
    /// 托盘菜单「退出」
    Tray,
    /// 应用菜单退出
    Menu,
    /// 平台退出快捷键（Cmd+Q 等）
    Shortcut,
    /// SIGINT / SIGTERM / Ctrl+C
    Signal,
    /// `closeWindowAction = quit` 时的主窗口普通关闭
    PolicyQuit,
}

/// 退出意图：来源 + 是否需要在收尾前持久化 `closeWindowAction = quit`。
/// `remember_quit` 只能由关闭弹框路径（`close_response(Quit, remember = true)`）构造。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ExitIntent {
    source: ExitSource,
    remember_quit: bool,
}

impl ExitIntent {
    /// 显式退出入口（托盘/菜单/快捷键/信号/策略=quit）：永不记住退出。
    pub fn explicit(source: ExitSource) -> Self {
        Self {
            source,
            remember_quit: false,
        }
    }

    pub fn source(&self) -> ExitSource {
        self.source
    }

    /// 仅关闭弹框勾选「不再询问」并选择退出时为 true。
    pub fn remember_quit(&self) -> bool {
        self.remember_quit
    }
}

/// 主窗口普通关闭时读取到的有效策略（与配置三态 `ask | minimize | quit` 对应）。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MainCloseAction {
    Ask,
    Minimize,
    Quit,
}

/// 关闭弹框的三个响应动作。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CloseAction {
    Cancel,
    Minimize,
    Quit,
}

/// `request_main_close` 的结果：宿主据此显示/隐藏窗口或展示弹框。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MainCloseOutcome {
    /// 策略=minimize：宿主应把主窗口隐藏到托盘，不显示弹框；不经过退出准入。
    Minimize,
    /// 策略=ask：主窗口保持打开并显示关闭弹框；created=false 表示复用未处理的 prompt。
    Prompt { prompt_id: String, created: bool },
    /// 策略=quit：已进入或合并到统一退出流程。
    Exit(ExitAdmission),
    /// 策略=ask，但已在守卫/收尾/已退出阶段：不新建 prompt，也不产生任何新动作。
    AlreadyExiting,
}

/// 退出准入结果。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ExitAdmission {
    /// 有活动操作：停在待确认守卫；created=false 表示合并到已有守卫（同一个 guard id）。
    GuardPending { guard_id: String, created: bool },
    /// 登记表为空（或此前已进入收尾/已退出）：无需显示守卫，调用方执行收尾。
    /// 若状态早已是 Finalizing/Exited，本次调用没有产生第二次收尾。
    Finalizing,
    /// CR-30：更新已经提交且不可取消。旧退出请求不进入 GuardPending/Finalizing，
    /// 只合并到更新重启（restartCoalesced={coalesced}，重复请求为 true）。
    UpdateRestart { coalesced: bool },
}

impl ExitAdmission {
    pub fn guard_id(&self) -> Option<&str> {
        match self {
            Self::GuardPending { guard_id, .. } => Some(guard_id),
            Self::Finalizing | Self::UpdateRestart { .. } => None,
        }
    }

    /// 本次调用是否新建了守卫（合并到已有守卫或直接收尾时为 false）。
    pub fn created(&self) -> bool {
        matches!(
            self,
            Self::GuardPending { created: true, .. } | Self::UpdateRestart { coalesced: false }
        )
    }
}

/// CR-30：更新提交与旧退出竞争用的同锁闸门。预备态不是不可取消的提交；
/// 只有监督者持锁确认后回到同一把状态锁内发布的 Committed 才是不可逆边界。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UpdateCommitStage {
    /// 已登记提交准备占位（写前准备/监督者确认进行中），尚未不可取消；退出先确认仍可拒绝提交。
    AwaitingAck,
    /// 监督者已确认持锁；更新不可取消、不可被退出取消，旧退出请求合并到更新重启。
    Committed,
    /// 提交后已有旧退出入口到达；只合并一次，不新增普通 finalization。
    RestartRequested,
    /// 专用 UpdateRestart 已被唯一驱动者认领，正在做宿主清理。
    RestartRunning,
    /// 专用 UpdateRestart 已完成宿主清理并标记退出；不会再重复运行。
    RestartExited,
}

impl UpdateCommitStage {
    pub fn is_committed(&self) -> bool {
        !matches!(self, Self::AwaitingAck)
    }
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::AwaitingAck => "awaitingAck",
            Self::Committed => "committed",
            Self::RestartRequested => "restartRequested",
            Self::RestartRunning => "restartRunning",
            Self::RestartExited => "restartExited",
        }
    }
}

/// 当前提交/重启闸门的只读视图。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UpdateCommitView {
    pub transaction_id: String,
    pub stage: UpdateCommitStage,
}

impl UpdateCommitView {
    pub fn is_committed(&self) -> bool {
        self.stage.is_committed()
    }
    pub fn restart_requested(&self) -> bool {
        matches!(
            self.stage,
            UpdateCommitStage::RestartRequested
                | UpdateCommitStage::RestartRunning
                | UpdateCommitStage::RestartExited
        )
    }
    pub fn restart_running(&self) -> bool {
        matches!(self.stage, UpdateCommitStage::RestartRunning)
    }
    pub fn restart_exited(&self) -> bool {
        matches!(self.stage, UpdateCommitStage::RestartExited)
    }
}

/// 预备提交/发布提交失败的机器可读原因。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CommitGateReject {
    /// 退出已先确认（GuardPending/Finalizing/Exited）或已有普通收尾；更新不得提交。
    ExitInProgress(LifecyclePhase),
    /// 同一事务已在等待监督者确认。
    PrepareInProgress(String),
    /// 已提交（含其后重启阶段），不可再次抢占或重复提交。
    AlreadyCommitted(String),
    /// 没有匹配的待确认预备态（例如已回滚或被其它尝试取代）。
    NotPreparing(String),
}

impl fmt::Display for CommitGateReject {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ExitInProgress(phase) => {
                write!(f, "退出已先确认（当前阶段 {}），更新不提交", phase.as_str())
            }
            Self::PrepareInProgress(tx) => {
                write!(f, "事务 {tx} 的提交正在等待监督者确认，不能重复开始")
            }
            Self::AlreadyCommitted(tx) => {
                write!(f, "事务 {tx} 已提交且不可取消，不能再次提交或撤销")
            }
            Self::NotPreparing(tx) => write!(f, "事务 {tx} 没有匹配的待确认提交预备态"),
        }
    }
}

/// 持锁确认后返回的提交凭据；仅证明调用者通过同一协调器完成发布，不授予取消权。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UpdateCommitLease {
    transaction_id: String,
}

impl UpdateCommitLease {
    pub fn transaction_id(&self) -> &str {
        &self.transaction_id
    }
    /// 仅供提交协议在 `finish_update_commit` 成功发布后构造凭据。
    pub(crate) fn from_published(transaction_id: String) -> Self {
        Self { transaction_id }
    }
}

struct UpdateCommitState {
    transaction_id: String,
    stage: UpdateCommitStage,
}

/// 专用 UpdateRestart 的单次认领结果。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UpdateRestartStart {
    /// 更新已提交但尚无旧退出请求；不得主动启动旧退出或重启。
    NotRequested,
    /// 本次调用把 RestartRequested 原子地迁移为 RestartRunning，是唯一驱动者。
    Started { transaction_id: String },
    /// 已有驱动者在清理，重复调用只能等待同一结果。
    InProgress,
    /// 已清理并标记退出完成，不会再运行一次。
    Exited,
}

/// 关闭弹框响应的结果。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CloseOutcome {
    /// 取消：回到 Normal；不保存选择、不隐藏窗口、不退出。
    Cancelled,
    /// CR-30：更新已提交，旧关闭弹框的响应只并入 UpdateRestart；不保存选择、不隐藏、不普通退出。
    UpdateRestart { coalesced: bool },
    /// 最小化：弹框已清除；remember=true 时配置已先落盘成功。宿主应隐藏主窗口到托盘。
    Minimize { remembered: bool },
    /// 退出且无活动操作：持久化（如需）已成功后进入 Finalizing。
    Finalizing,
    /// 退出且有活动操作：弹框已清除并进入 GuardPending；此刻不写配置，等守卫确认时再落盘。
    GuardPending { guard_id: String },
}

/// 操作守卫确认/取消的结果。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ExitResponseOutcome {
    Cancelled,
    Finalizing,
}

/// 协调器错误。无效/过期/重放 id 为冲突（409）；落盘失败不改状态，可重试。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LifecycleError {
    /// promptId 不存在、已被消费或当前不在 ClosePrompt 阶段。
    InvalidPromptId,
    /// guardId 不存在、已消费、已取消或当前不在 GuardPending 阶段。
    InvalidGuardId,
    /// remember 持久化失败；状态、id 与配置保持调用前原样，可重试。
    PersistFailed(String),
    /// 当前不在 Finalizing，不能中止或标记已退出。
    NotFinalizing,
}

impl LifecycleError {
    /// 给 HTTP 层复用的状态码：冲突状态 409，持久化失败 500。
    pub fn http_status(&self) -> u16 {
        match self {
            Self::InvalidPromptId | Self::InvalidGuardId | Self::NotFinalizing => 409,
            Self::PersistFailed(_) => 500,
        }
    }
}

impl fmt::Display for LifecycleError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidPromptId => f.write_str("关闭提示已失效，请重新关闭主窗口"),
            Self::InvalidGuardId => f.write_str("退出确认已失效或已处理"),
            Self::PersistFailed(message) => write!(f, "保存退出选项失败：{message}"),
            Self::NotFinalizing => f.write_str("启动器当前不在退出收尾阶段"),
        }
    }
}

impl std::error::Error for LifecycleError {}

/// 拒绝登记新操作的原因（HTTP 层映射为 409）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RegisterError {
    /// 已登记独立启动器更新：到提交前拒绝新的 DSH 升级或插件写操作。
    LauncherUpdateActive,
    /// 存在待确认的退出守卫：确认期间禁止开始新操作，取消后恢复。
    GuardPending,
    /// 已确认退出并在收尾中。
    Finalizing,
    /// 已退出。
    Exited,
}

impl RegisterError {
    pub fn http_status(self) -> u16 {
        409
    }

    pub fn message(self) -> &'static str {
        match self {
            Self::LauncherUpdateActive => {
                "启动器更新正在进行，暂时不能开始 DSH 升级或插件写操作，请等待更新完成"
            }
            Self::GuardPending => "正在等待退出确认，暂时不能开始新操作",
            Self::Finalizing => "启动器正在退出，不能开始新操作",
            Self::Exited => "启动器已退出，不能开始新操作",
        }
    }
}

impl fmt::Display for RegisterError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.message())
    }
}

impl std::error::Error for RegisterError {}

/// 无法呈现退出确认的诊断代码。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ExitBlockCode {
    BlockedNoUi,
}

/// 无法呈现退出确认的原因记录（随守卫快照返回，便于日志与诊断）。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExitBlockReason {
    pub code: ExitBlockCode,
    pub message: String,
}

impl ExitBlockReason {
    pub fn blocked_no_ui() -> Self {
        Self {
            code: ExitBlockCode::BlockedNoUi,
            message: BLOCKED_NO_UI_MESSAGE.to_string(),
        }
    }
}

/// 待处理的关闭弹框（窗口状态接口的 `closePrompt`）。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClosePromptView {
    pub id: String,
}

/// 待确认的退出守卫（窗口状态接口的 `exitGuard`）。
/// `operations` 是进入守卫时快照到的操作集合的实时视图：进度更新可见，已完成的条目移除，
/// 但守卫本身不会因操作结束而自动取消或确认。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExitGuardView {
    pub id: String,
    pub operations: Vec<OperationInfo>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocked_reason: Option<ExitBlockReason>,
    /// 守卫中包含活动启动器更新时：确认退出是否会中止该更新；普通操作守卫为 None。
    /// 进入不可取消/提交阶段后实时变为 false，不沿用进入守卫时的旧判断。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub update_will_abort: Option<bool>,
    /// 退出对更新的真实影响说明（含当前阶段）；不得借用更新期间保留 dsh 的承诺。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// 一次加锁取得的生命周期快照，供 `window/state` 与 SSE 广播使用。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LifecycleSnapshot {
    pub phase: LifecyclePhase,
    pub close_prompt: Option<ClosePromptView>,
    pub exit_guard: Option<ExitGuardView>,
}

impl LifecycleSnapshot {
    pub fn prompt_id(&self) -> Option<&str> {
        self.close_prompt.as_ref().map(|p| p.id.as_str())
    }

    pub fn guard_id(&self) -> Option<&str> {
        self.exit_guard.as_ref().map(|g| g.id.as_str())
    }
}

struct GuardState {
    guard_id: String,
    intent: ExitIntent,
    /// 进入守卫时在状态锁内快照到的操作登记顺序；之后新登记一律拒绝。
    operation_ids: Vec<String>,
    blocked_reason: Option<ExitBlockReason>,
}

enum PhaseState {
    Normal,
    ClosePrompt { prompt_id: String },
    GuardPending(GuardState),
    Finalizing,
    Exited,
}

struct State {
    phase: PhaseState,
    next_prompt_seq: u64,
    next_guard_seq: u64,
    ui_available: bool,
    /// 已取得但尚未释放的外部 dsh 启停/重启控制权。与生命周期状态共用一把锁。
    active_process_controls: u32,
    /// CR-30：更新提交/重启闸门；与退出阶段共用下面同一把 state Mutex。
    update_commit: Option<UpdateCommitState>,
}

/// 统一生命周期协调器。所有关闭/退出/守卫入口都只通过它迁移状态。
pub struct LifecycleCoordinator {
    state: Mutex<State>,
    registry: Arc<OperationRegistry>,
    /// 活动操作各自拥有的子进程/后台任务取消域（按 operation id 索引）。
    operation_scopes: Mutex<HashMap<String, Arc<OperationScope>>>,
    /// 状态迁移后的只读观察者；永远在释放状态锁之后调用，避免回调回锁死锁。
    change_observer: Mutex<Option<Arc<dyn Fn() + Send + Sync + 'static>>>,
}

impl Default for LifecycleCoordinator {
    fn default() -> Self {
        Self::new()
    }
}

impl LifecycleCoordinator {
    /// 创建默认协调器（假设有可呈现弹框的主页面）。
    pub fn new() -> Self {
        Self::with_ui_available(true)
    }

    /// 创建并显式指定初始是否有可用的宿主页面（`--no-window` / 无头模式传 false）。
    pub fn with_ui_available(ui_available: bool) -> Self {
        Self {
            state: Mutex::new(State {
                phase: PhaseState::Normal,
                next_prompt_seq: 0,
                next_guard_seq: 0,
                ui_available,
                active_process_controls: 0,
                update_commit: None,
            }),
            registry: Arc::new(OperationRegistry::new()),
            operation_scopes: Mutex::new(HashMap::new()),
            change_observer: Mutex::new(None),
        }
    }

    /// 注册宿主状态变化观察者（例如窗口状态 SSE 广播）。设置/替换观察者不会触发通知。
    pub fn set_change_observer<F>(&self, observer: F)
    where
        F: Fn() + Send + Sync + 'static,
    {
        *self
            .change_observer
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(Arc::new(observer));
    }

    fn notify_changed(&self) {
        let observer = self
            .change_observer
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        if let Some(observer) = observer {
            observer();
        }
    }

    /// 活动操作登记表（`is_upgrading` / `is_plugin_write_active` 均由此派生）。
    pub fn registry(&self) -> &Arc<OperationRegistry> {
        &self.registry
    }

    /// 读取与启动器更新相同的统一阻止原因。此方法只读、不登记、不改进程状态。
    /// `runtime` 是调用方在取锁前读取的运行状态；启停过渡互斥由同一锁内的
    /// `active_process_controls` 计数保证，不在本锁内回调读取进程状态。
    pub fn launcher_update_blocker(&self, runtime: RunState) -> Option<UpdateBlockedReason> {
        let inner = self.lock_state();
        crate::update::admission::blocked_reason(
            Self::phase_of(&inner),
            &self.registry.snapshot(),
            inner.active_process_controls > 0,
            runtime,
        )
    }

    /// 在唯一生命周期状态锁内重算全部准入条件并登记启动器更新。
    /// 与启停控制、退出迁移和升级/插件写登记互斥；被拒绝不留下登记条目。
    /// `runtime` 同样为锁外读取的状态；与受许可的启动/停止/重启并发时由许可计数阻断。
    pub fn admit_launcher_update(
        &self,
        runtime: RunState,
        spec: NewOperation,
    ) -> Result<OperationHandle, UpdateBlockedReason> {
        if spec.kind != OperationKind::LauncherUpdate {
            return Err(UpdateBlockedReason::operation("无效的启动器更新登记"));
        }
        let inner = self.lock_state();
        if let Some(blocked) = crate::update::admission::blocked_reason(
            Self::phase_of(&inner),
            &self.registry.snapshot(),
            inner.active_process_controls > 0,
            runtime,
        ) {
            return Err(blocked);
        }
        Ok(self.registry.insert(spec))
    }

    /// 取得一次 dsh 启停/重启的统一控制权。只要持有许可，启动器更新不能登记；
    /// 已登记的启动器更新则在此拒绝，返回 409 的固定原因，不进入队列、不改状态。
    pub fn acquire_process_control(
        self: &Arc<Self>,
    ) -> Result<ProcessControlPermit, RegisterError> {
        let mut inner = self.lock_state();
        if self.registry.has_kind(OperationKind::LauncherUpdate) {
            return Err(RegisterError::LauncherUpdateActive);
        }
        inner.active_process_controls = inner.active_process_controls.saturating_add(1);
        Ok(ProcessControlPermit {
            coordinator: Arc::downgrade(self),
        })
    }

    fn lock_state(&self) -> MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn phase_of(inner: &State) -> LifecyclePhase {
        match inner.phase {
            PhaseState::Normal => LifecyclePhase::Normal,
            PhaseState::ClosePrompt { .. } => LifecyclePhase::ClosePrompt,
            PhaseState::GuardPending(_) => LifecyclePhase::GuardPending,
            PhaseState::Finalizing => LifecyclePhase::Finalizing,
            PhaseState::Exited => LifecyclePhase::Exited,
        }
    }

    /// 更新宿主页面是否可用（主 WebView 建立/重载成功为 true；无头、崩溃或凭据不可用时 false）。
    /// 守卫待确认期间：不可用会记录/保留 `BlockedNoUi` 原因；恢复可用只清除阻断原因，
    /// 守卫仍是同一个 id，等待用户明确确认或取消。返回是否有状态变化。
    pub fn set_ui_available(&self, available: bool) -> bool {
        let changed = {
            let mut inner = self.lock_state();
            let changed = inner.ui_available != available;
            inner.ui_available = available;
            if let PhaseState::GuardPending(guard) = &mut inner.phase {
                if available {
                    // 页面恢复只清除阻断记录，不改变守卫 id 或意图。
                    guard.blocked_reason = None;
                } else if guard.blocked_reason.is_none() {
                    guard.blocked_reason = Some(ExitBlockReason::blocked_no_ui());
                }
            }
            changed
        };
        if changed {
            self.notify_changed();
        }
        changed
    }

    pub fn ui_available(&self) -> bool {
        self.lock_state().ui_available
    }

    pub fn phase(&self) -> LifecyclePhase {
        match self.lock_state().phase {
            PhaseState::Normal => LifecyclePhase::Normal,
            PhaseState::ClosePrompt { .. } => LifecyclePhase::ClosePrompt,
            PhaseState::GuardPending(_) => LifecyclePhase::GuardPending,
            PhaseState::Finalizing => LifecyclePhase::Finalizing,
            PhaseState::Exited => LifecyclePhase::Exited,
        }
    }

    /// 当前待确认守卫的阻断原因（只在 GuardPending 且无法呈现确认时存在）。
    pub fn blocked_reason(&self) -> Option<ExitBlockReason> {
        match &self.lock_state().phase {
            PhaseState::GuardPending(guard) => guard.blocked_reason.clone(),
            _ => None,
        }
    }

    /// 当前快照：阶段、待处理关闭弹框、待确认守卫（及守卫内操作的实时条目）。
    /// 状态锁内同时读取登记表，保证守卫条目与准入快照一致。
    pub fn snapshot(&self) -> LifecycleSnapshot {
        let inner = self.lock_state();
        match &inner.phase {
            PhaseState::Normal => LifecycleSnapshot {
                phase: LifecyclePhase::Normal,
                close_prompt: None,
                exit_guard: None,
            },
            PhaseState::ClosePrompt { prompt_id } => LifecycleSnapshot {
                phase: LifecyclePhase::ClosePrompt,
                close_prompt: Some(ClosePromptView {
                    id: prompt_id.clone(),
                }),
                exit_guard: None,
            },
            PhaseState::GuardPending(guard) => {
                let operations = self.registry.filter_ids(&guard.operation_ids);
                let impact = crate::update::guard::update_exit_impact(&operations);
                LifecycleSnapshot {
                    phase: LifecyclePhase::GuardPending,
                    close_prompt: None,
                    exit_guard: Some(ExitGuardView {
                        id: guard.guard_id.clone(),
                        operations,
                        blocked_reason: guard.blocked_reason.clone(),
                        update_will_abort: impact.as_ref().map(|impact| impact.will_abort),
                        reason: impact.map(|impact| impact.reason),
                    }),
                }
            }
            PhaseState::Finalizing => LifecycleSnapshot {
                phase: LifecyclePhase::Finalizing,
                close_prompt: None,
                exit_guard: None,
            },
            PhaseState::Exited => LifecycleSnapshot {
                phase: LifecyclePhase::Exited,
                close_prompt: None,
                exit_guard: None,
            },
        }
    }

    /// 操作准入 + 登记：与退出准入共用状态锁。
    /// 只有 Normal / ClosePrompt 允许登记；GuardPending / Finalizing / Exited 一律拒绝且不留下条目。
    pub fn begin_operation(&self, spec: NewOperation) -> Result<OperationHandle, RegisterError> {
        let inner = self.lock_state();
        if matches!(
            spec.kind,
            OperationKind::Upgrade | OperationKind::PluginWrite
        ) && self.registry.has_kind(OperationKind::LauncherUpdate)
        {
            return Err(RegisterError::LauncherUpdateActive);
        }
        match inner.phase {
            PhaseState::Normal | PhaseState::ClosePrompt { .. } => Ok(self.registry.insert(spec)),
            PhaseState::GuardPending(_) => Err(RegisterError::GuardPending),
            PhaseState::Finalizing => Err(RegisterError::Finalizing),
            PhaseState::Exited => Err(RegisterError::Exited),
        }
    }

    /// 操作准入 + 登记 + 建立取消域。生产路径的 `ActiveOperation` 用此入口，
    /// 使收尾能在不等待业务逻辑完成的情况下取消任务并终止操作拥有的子进程树。
    pub fn begin_operation_scoped(
        &self,
        spec: NewOperation,
    ) -> Result<(OperationHandle, Arc<OperationScope>), RegisterError> {
        let inner = self.lock_state();
        if matches!(
            spec.kind,
            OperationKind::Upgrade | OperationKind::PluginWrite
        ) && self.registry.has_kind(OperationKind::LauncherUpdate)
        {
            return Err(RegisterError::LauncherUpdateActive);
        }
        match inner.phase {
            PhaseState::Normal | PhaseState::ClosePrompt { .. } => {
                let handle = self.registry.insert(spec);
                let scope = Arc::new(OperationScope::new(handle.id().to_string()));
                self.operation_scopes
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .insert(handle.id().to_string(), Arc::clone(&scope));
                Ok((handle, scope))
            }
            PhaseState::GuardPending(_) => Err(RegisterError::GuardPending),
            PhaseState::Finalizing => Err(RegisterError::Finalizing),
            PhaseState::Exited => Err(RegisterError::Exited),
        }
    }

    /// 操作结束（含 panic 展开）时注销它名下的取消域。只移除仍是同一 scope 的条目，
    /// 避免旧句柄误删后续同 id 对象。
    pub fn release_operation_scope(&self, op_id: &str, scope: &Arc<OperationScope>) {
        let mut scopes = self
            .operation_scopes
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if scopes
            .get(op_id)
            .is_some_and(|current| Arc::ptr_eq(current, scope))
        {
            scopes.remove(op_id);
        }
    }

    /// 退出收尾第 1 步：取消全部活动操作的后台任务，并终止它们登记的子进程树。
    /// 不等待业务操作完成；只等待进程终止（有界），返回非致命诊断信息；
    /// 终止失败则返回错误并保留 scope 以便后续如实报告/重试。
    pub async fn cancel_and_terminate_operations(&self) -> Result<Vec<String>, String> {
        let active = self.registry.snapshot();
        let mut scoped = Vec::new();
        let mut missing = Vec::new();
        {
            let scopes = self
                .operation_scopes
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            for op in &active {
                match scopes.get(&op.id).cloned() {
                    Some(scope) => scoped.push((op.id.clone(), scope)),
                    None => missing.push(op.id.clone()),
                }
            }
        }
        if !missing.is_empty() {
            // 仅当该操作在快照之后已经自行结束时才允许缺失；否则是未接入取消域的活动操作。
            let lingering: Vec<String> = missing
                .into_iter()
                .filter(|id| self.registry.get(id).is_some())
                .collect();
            if !lingering.is_empty() {
                return Err(format!(
                    "无法终止未接入取消域的活动操作：{}",
                    lingering.join(", ")
                ));
            }
        }
        let mut warnings = Vec::new();
        let mut errors = Vec::new();
        for (id, scope) in &scoped {
            match scope.cancel_and_terminate().await {
                Ok(notes) => warnings.extend(notes),
                Err(error) => errors.push(format!("操作 {id} 子进程清理失败：{error}")),
            }
        }
        if errors.is_empty() {
            Ok(warnings)
        } else {
            Err(errors.join("；"))
        }
    }

    /// 主窗口普通关闭：按有效策略分流。最小化不经过退出准入，也不被操作守卫拦截。
    pub fn request_main_close(&self, action: MainCloseAction) -> MainCloseOutcome {
        let (outcome, changed) = {
            let mut inner = self.lock_state();
            let mut changed = false;
            let outcome = match action {
                MainCloseAction::Minimize => {
                    // 更新已提交或正在重启时，任何旧关闭入口都只并入 UpdateRestart；
                    // 不隐藏窗口、不改 ClosePrompt、不启动普通退出收尾。
                    if inner
                        .update_commit
                        .as_ref()
                        .is_some_and(|c| c.stage.is_committed())
                    {
                        MainCloseOutcome::Exit(Self::coalesce_restart_locked(&mut inner))
                    } else {
                        // 从询问改为直接最小化时，旧的关闭弹框不再适用；最小化本身不产生配置或退出副作用。
                        if matches!(inner.phase, PhaseState::ClosePrompt { .. }) {
                            inner.phase = PhaseState::Normal;
                            changed = true;
                        }
                        MainCloseOutcome::Minimize
                    }
                }
                MainCloseAction::Quit => {
                    let before = Self::phase_of(&inner);
                    let admission = Self::admit_exit_locked(
                        &mut inner,
                        &self.registry,
                        ExitIntent::explicit(ExitSource::PolicyQuit),
                    );
                    changed = before != Self::phase_of(&inner);
                    MainCloseOutcome::Exit(admission)
                }
                MainCloseAction::Ask => match &inner.phase {
                    _ if inner
                        .update_commit
                        .as_ref()
                        .is_some_and(|c| c.stage.is_committed()) =>
                    {
                        MainCloseOutcome::Exit(Self::coalesce_restart_locked(&mut inner))
                    }
                    PhaseState::Normal => {
                        inner.next_prompt_seq += 1;
                        let prompt_id = format!("prompt-{}", inner.next_prompt_seq);
                        inner.phase = PhaseState::ClosePrompt {
                            prompt_id: prompt_id.clone(),
                        };
                        changed = true;
                        MainCloseOutcome::Prompt {
                            prompt_id,
                            created: true,
                        }
                    }
                    PhaseState::ClosePrompt { prompt_id } => MainCloseOutcome::Prompt {
                        prompt_id: prompt_id.clone(),
                        created: false,
                    },
                    PhaseState::GuardPending(_) | PhaseState::Finalizing | PhaseState::Exited => {
                        MainCloseOutcome::AlreadyExiting
                    }
                },
            };
            let changed = changed
                || matches!(
                    &outcome,
                    MainCloseOutcome::Exit(ExitAdmission::UpdateRestart { coalesced: false })
                );
            (outcome, changed)
        };
        if changed {
            self.notify_changed();
        }
        outcome
    }

    /// 统一退出准入（托盘/菜单/快捷键/信号/策略=quit 等显式入口）。
    /// 不写配置；`rememberQuit` 只能经 `close_response(Quit, remember=true)` 进入守卫。
    /// 已有守卫时返回同一个 id；已 Finalizing/Exited 时合并为已受理、不重复收尾。
    pub fn try_admit_exit(&self, source: ExitSource) -> ExitAdmission {
        let (admission, changed) = {
            let mut inner = self.lock_state();
            let before = Self::phase_of(&inner);
            let admission =
                Self::admit_exit_locked(&mut inner, &self.registry, ExitIntent::explicit(source));
            let changed = before != Self::phase_of(&inner)
                || matches!(
                    &admission,
                    ExitAdmission::UpdateRestart { coalesced: false }
                );
            (admission, changed)
        };
        if changed {
            self.notify_changed();
        }
        admission
    }

    fn admit_exit_locked(
        inner: &mut State,
        registry: &OperationRegistry,
        intent: ExitIntent,
    ) -> ExitAdmission {
        if inner
            .update_commit
            .as_ref()
            .is_some_and(|c| c.stage.is_committed())
        {
            return Self::coalesce_restart_locked(inner);
        }
        match &inner.phase {
            PhaseState::GuardPending(guard) => {
                return ExitAdmission::GuardPending {
                    guard_id: guard.guard_id.clone(),
                    created: false,
                };
            }
            PhaseState::Finalizing | PhaseState::Exited => return ExitAdmission::Finalizing,
            PhaseState::Normal | PhaseState::ClosePrompt { .. } => {}
        }
        // 关键临界区：状态读取、登记表快照与置位都在同一把状态锁内完成。
        let operations = registry.snapshot();
        if operations.is_empty() {
            // 空指令：读取快照后、置位前不存在可插入登记的窗口（登记也要先拿这把锁）。
            inner.phase = PhaseState::Finalizing;
            ExitAdmission::Finalizing
        } else {
            inner.next_guard_seq += 1;
            let guard_id = format!("guard-{}", inner.next_guard_seq);
            let blocked_reason = if inner.ui_available {
                None
            } else {
                Some(ExitBlockReason::blocked_no_ui())
            };
            let operation_ids = operations.into_iter().map(|op| op.id).collect();
            inner.phase = PhaseState::GuardPending(GuardState {
                guard_id: guard_id.clone(),
                intent,
                operation_ids,
                blocked_reason,
            });
            ExitAdmission::GuardPending {
                guard_id,
                created: true,
            }
        }
    }

    /// 仅在提交态合并旧退出：一次请求只置 RestartRequested，重复/重入返回 coalesced=true。
    /// 不写 phase（保持 Normal/ClosePrompt 等原值，绝不冒用 Finalizing/Exited），不取消更新。
    fn coalesce_restart_locked(inner: &mut State) -> ExitAdmission {
        let commit = inner
            .update_commit
            .as_mut()
            .expect("committed gate must exist");
        let coalesced = commit.stage != UpdateCommitStage::Committed;
        if !coalesced {
            commit.stage = UpdateCommitStage::RestartRequested;
        }
        ExitAdmission::UpdateRestart { coalesced }
    }

    /// 关闭弹框响应（POST /api/window/close-response 的核心）。
    ///
    /// `persist` 只在真正需要记住选择时被调用：最小化且 remember=true；退出且 remember=true。
    /// 退出且存在活动操作时不立刻调用 persist（守卫确认时才保存 quit）；守卫被取消则不保存。
    /// `persist` 在协调器状态锁内运行，保证成功后立即迁移、失败则状态与 promptId 原样保留可重试；
    /// 它只能做同步配置保存，不得调用协调器方法。
    pub fn close_response<F>(
        &self,
        prompt_id: &str,
        action: CloseAction,
        remember: bool,
        persist: F,
    ) -> Result<CloseOutcome, LifecycleError>
    where
        F: FnOnce() -> Result<(), String>,
    {
        let result = {
            let mut inner = self.lock_state();
            if inner
                .update_commit
                .as_ref()
                .is_some_and(|c| c.stage.is_committed())
            {
                let admission = Self::coalesce_restart_locked(&mut inner);
                drop(inner);
                self.notify_changed();
                return Ok(match admission {
                    ExitAdmission::UpdateRestart { coalesced } => {
                        CloseOutcome::UpdateRestart { coalesced }
                    }
                    _ => unreachable!(),
                });
            }
            let matches = match &inner.phase {
                PhaseState::ClosePrompt { prompt_id: current } => current == prompt_id,
                _ => false,
            };
            if !matches {
                return Err(LifecycleError::InvalidPromptId);
            }
            match action {
                CloseAction::Cancel => {
                    inner.phase = PhaseState::Normal;
                    Ok(CloseOutcome::Cancelled)
                }
                CloseAction::Minimize => {
                    if remember {
                        // 保存失败时保留同一 prompt，不修改状态、不广播。
                        if let Err(message) = persist() {
                            return Err(LifecycleError::PersistFailed(message));
                        }
                    }
                    inner.phase = PhaseState::Normal;
                    Ok(CloseOutcome::Minimize {
                        remembered: remember,
                    })
                }
                CloseAction::Quit => {
                    let intent = ExitIntent {
                        source: ExitSource::CloseDialog,
                        remember_quit: remember,
                    };
                    // 无活动操作会直接收尾：记住退出必须在 Finalizing 前落盘；失败则弹框保持可重试。
                    // 有活动操作时此刻不写配置，留给 confirm_guard。
                    if remember
                        && self.registry.is_empty()
                        && let Err(message) = persist()
                    {
                        return Err(LifecycleError::PersistFailed(message));
                    }
                    match Self::admit_exit_locked(&mut inner, &self.registry, intent) {
                        ExitAdmission::Finalizing => Ok(CloseOutcome::Finalizing),
                        ExitAdmission::GuardPending { guard_id, .. } => {
                            Ok(CloseOutcome::GuardPending { guard_id })
                        }
                        ExitAdmission::UpdateRestart { .. } => {
                            Ok(CloseOutcome::UpdateRestart { coalesced: true })
                        }
                    }
                }
            }
        };
        self.notify_changed();
        result
    }

    /// 取消操作守卫：只做 GuardPending → Normal，清掉守卫 id 与本次退出意向。
    /// 不写配置、不取消正在进行的操作、不改宿主窗口可见性（主窗口保持可见）。
    /// 无效/过期/已确认的 id 返回 `InvalidGuardId`，不产生任何动作。
    pub fn cancel_guard(&self, guard_id: &str) -> Result<(), LifecycleError> {
        let result = {
            let mut inner = self.lock_state();
            let matches = match &inner.phase {
                PhaseState::GuardPending(guard) => guard.guard_id == guard_id,
                _ => false,
            };
            if !matches {
                return Err(LifecycleError::InvalidGuardId);
            }
            inner.phase = PhaseState::Normal;
            Ok(())
        };
        self.notify_changed();
        result
    }

    /// 确认操作守卫：一次性消费有效 guardId 并进入 Finalizing，不等待业务操作完成。
    ///
    /// 若该守卫来自关闭弹框且 rememberQuit=true，先在状态锁内执行 `persist_remembered_quit`
    /// 持久化 `closeWindowAction = quit`：失败返回 `PersistFailed`，仍停在 GuardPending、
    /// 同一个 guardId 可重试；成功后立即置 Finalizing。其余来源从不调用该回调。
    pub fn confirm_guard<F>(
        &self,
        guard_id: &str,
        persist_remembered_quit: F,
    ) -> Result<(), LifecycleError>
    where
        F: FnOnce() -> Result<(), String>,
    {
        {
            let mut inner = self.lock_state();
            let (matches, remember_quit) = match &inner.phase {
                PhaseState::GuardPending(guard) => {
                    (guard.guard_id == guard_id, guard.intent.remember_quit)
                }
                _ => (false, false),
            };
            if !matches {
                return Err(LifecycleError::InvalidGuardId);
            }
            if remember_quit {
                // 保存失败时保留同一个 GuardPending 与可重试的 guard id，不广播。
                persist_remembered_quit().map_err(LifecycleError::PersistFailed)?;
            }
            inner.phase = PhaseState::Finalizing;
        }
        self.notify_changed();
        Ok(())
    }

    /// 守卫弹框的确认/取消（POST /api/window/exit-response 的核心）。
    pub fn exit_response<F>(
        &self,
        guard_id: &str,
        confirm: bool,
        persist_remembered_quit: F,
    ) -> Result<ExitResponseOutcome, LifecycleError>
    where
        F: FnOnce() -> Result<(), String>,
    {
        if confirm {
            self.confirm_guard(guard_id, persist_remembered_quit)?;
            Ok(ExitResponseOutcome::Finalizing)
        } else {
            self.cancel_guard(guard_id)?;
            Ok(ExitResponseOutcome::Cancelled)
        }
    }

    /// 收尾失败（例如终止 dsh 失败或保留记录写盘失败）时，在进程真正结束前中止退出：
    /// Finalizing → Normal。已消费的守卫 id 不恢复；调用方负责恢复窗口并如实报告错误。
    pub fn abort_finalizing(&self) -> Result<(), LifecycleError> {
        {
            let mut inner = self.lock_state();
            if !matches!(inner.phase, PhaseState::Finalizing) {
                return Err(LifecycleError::NotFinalizing);
            }
            inner.phase = PhaseState::Normal;
        }
        self.notify_changed();
        Ok(())
    }

    /// 收尾清理完成：Finalizing → Exited。重复调用或其它阶段调用不产生迁移并返回 false。
    pub fn mark_exited(&self) -> bool {
        {
            let mut inner = self.lock_state();
            if !matches!(inner.phase, PhaseState::Finalizing) {
                return false;
            }
            inner.phase = PhaseState::Exited;
        }
        self.notify_changed();
        true
    }

    /// 当前更新提交/重启闸门快照（不修改状态）。
    pub fn update_commit_view(&self) -> Option<UpdateCommitView> {
        let inner = self.lock_state();
        inner.update_commit.as_ref().map(|c| UpdateCommitView {
            transaction_id: c.transaction_id.clone(),
            stage: c.stage.clone(),
        })
    }

    /// 第一步（锁内）：在写前准备开始前登记等待监督者确认的预备态。
    /// 只有 Normal/ClosePrompt 且没有任何提交/重启登记时才能继续；GuardPending/Finalizing/Exited
    /// 均说明退出先被受理，更新拒绝提交且不改变事务成功态。
    /// 登记后在准备/确认期间仍然不是不可取消提交，退出请求可以正常受理；失败必须回滚此预备态。
    fn check_update_commit_entry_locked(inner: &State) -> Result<(), CommitGateReject> {
        if let Some(existing) = &inner.update_commit {
            return Err(if existing.stage.is_committed() {
                CommitGateReject::AlreadyCommitted(existing.transaction_id.clone())
            } else {
                CommitGateReject::PrepareInProgress(existing.transaction_id.clone())
            });
        }
        if !matches!(
            inner.phase,
            PhaseState::Normal | PhaseState::ClosePrompt { .. }
        ) {
            return Err(CommitGateReject::ExitInProgress(Self::phase_of(inner)));
        }
        Ok(())
    }

    pub fn begin_update_commit(&self, transaction_id: &str) -> Result<(), CommitGateReject> {
        let mut inner = self.lock_state();
        Self::check_update_commit_entry_locked(&inner)?;
        inner.update_commit = Some(UpdateCommitState {
            transaction_id: transaction_id.to_string(),
            stage: UpdateCommitStage::AwaitingAck,
        });
        Ok(())
    }

    /// 准备完成后、启动监督者前回同一把锁复核：只有本事务仍处于待确认准备态，
    /// 且退出仍停在 Normal/ClosePrompt 才允许继续等待持锁确认。不修改状态。
    pub fn verify_update_commit_prepared(
        &self,
        transaction_id: &str,
    ) -> Result<(), CommitGateReject> {
        let inner = self.lock_state();
        match &inner.update_commit {
            None => return Err(CommitGateReject::NotPreparing(transaction_id.to_string())),
            Some(existing) if existing.stage.is_committed() => {
                return Err(CommitGateReject::AlreadyCommitted(
                    existing.transaction_id.clone(),
                ));
            }
            Some(existing) if existing.transaction_id != transaction_id => {
                return Err(CommitGateReject::NotPreparing(transaction_id.to_string()));
            }
            Some(_) => {}
        }
        if !matches!(
            inner.phase,
            PhaseState::Normal | PhaseState::ClosePrompt { .. }
        ) {
            return Err(CommitGateReject::ExitInProgress(Self::phase_of(&inner)));
        }
        Ok(())
    }

    /// 第二步（回到同一把锁）：监督者已确认持锁，重新验证退出没有抢先；通过才发布
    /// 不可取消的提交态。若期间退出已进入 GuardPending/Finalizing 等，则拒绝且保持预备态
    /// 由调用方回滚（本方法不替调用方清除，便于把失败连同事务回滚一起报告）。
    pub fn finish_update_commit(
        &self,
        transaction_id: &str,
    ) -> Result<UpdateCommitLease, CommitGateReject> {
        let mut inner = self.lock_state();
        match &inner.update_commit {
            None => return Err(CommitGateReject::NotPreparing(transaction_id.to_string())),
            Some(existing) if existing.stage.is_committed() => {
                return Err(CommitGateReject::AlreadyCommitted(
                    existing.transaction_id.clone(),
                ));
            }
            Some(existing) if existing.transaction_id != transaction_id => {
                return Err(CommitGateReject::NotPreparing(transaction_id.to_string()));
            }
            Some(_) => {}
        }
        let phase = Self::phase_of(&inner);
        if !matches!(
            inner.phase,
            PhaseState::Normal | PhaseState::ClosePrompt { .. }
        ) {
            return Err(CommitGateReject::ExitInProgress(phase));
        }
        // 提交态与普通退出阶段正交：关闭弹框随提交发布一并失效，phase 回到 Normal，
        // 不进入 GuardPending/Finalizing/Exited。
        inner.phase = PhaseState::Normal;
        let commit = inner
            .update_commit
            .as_mut()
            .expect("awaiting ack gate must exist");
        commit.stage = UpdateCommitStage::Committed;
        drop(inner);
        self.notify_changed();
        Ok(UpdateCommitLease {
            transaction_id: transaction_id.to_string(),
        })
    }

    /// 监督者确认或发布失败时回滚内存预备态。已提交/重启态永不清除，返回 false。
    pub fn rollback_update_commit(&self, transaction_id: &str) -> bool {
        let mut inner = self.lock_state();
        let matches = inner.update_commit.as_ref().is_some_and(|c| {
            c.transaction_id == transaction_id && c.stage == UpdateCommitStage::AwaitingAck
        });
        if matches {
            inner.update_commit = None;
        }
        matches
    }

    /// 提交后所有退出入口的唯一合流结果；coalesced=false 只代表第一次请求。
    pub fn update_restart_admission(&self) -> Option<ExitAdmission> {
        let mut inner = self.lock_state();
        if inner
            .update_commit
            .as_ref()
            .is_some_and(|c| c.stage.is_committed())
        {
            Some(Self::coalesce_restart_locked(&mut inner))
        } else {
            None
        }
    }

    /// 专用 UpdateRestart 的一次性认领；一个提交最多迁移到 RestartRunning 一次。
    pub fn begin_update_restart(&self) -> UpdateRestartStart {
        let start = {
            let mut inner = self.lock_state();
            match inner.update_commit.as_mut() {
                Some(c) if c.stage == UpdateCommitStage::RestartRequested => {
                    c.stage = UpdateCommitStage::RestartRunning;
                    UpdateRestartStart::Started {
                        transaction_id: c.transaction_id.clone(),
                    }
                }
                Some(c) if c.stage == UpdateCommitStage::RestartRunning => {
                    UpdateRestartStart::InProgress
                }
                Some(c) if c.stage == UpdateCommitStage::RestartExited => {
                    UpdateRestartStart::Exited
                }
                _ => return UpdateRestartStart::NotRequested,
            }
        };
        if matches!(start, UpdateRestartStart::Started { .. }) {
            self.notify_changed();
        }
        start
    }

    /// 专用 UpdateRestart 的终态：仅 RestartRunning 可迁移一次；重复/错误事务返回 false。
    /// 这是更新重启的宿主清理标记，不是普通 mark_exited：phase 保持非 Finalizing/Exited。
    pub fn mark_update_restart_exited(&self, transaction_id: &str) -> bool {
        let updated = {
            let mut inner = self.lock_state();
            match inner.update_commit.as_mut() {
                Some(c)
                    if c.transaction_id == transaction_id
                        && c.stage == UpdateCommitStage::RestartRunning =>
                {
                    c.stage = UpdateCommitStage::RestartExited;
                    true
                }
                _ => false,
            }
        };
        if updated {
            self.notify_changed();
        }
        updated
    }
}

#[cfg(unix)]
const SCOPE_TERM_GRACE: Duration = Duration::from_millis(600);

/// dsh 启停/重启的临时控制权。仅随实际控制流程存活；异步取消时随 future 释放，
/// 不授予操作取消域，不能解冻退出守卫或篡改更新登记。
pub struct ProcessControlPermit {
    coordinator: std::sync::Weak<LifecycleCoordinator>,
}

impl Drop for ProcessControlPermit {
    fn drop(&mut self) {
        if let Some(coordinator) = self.coordinator.upgrade() {
            let mut inner = coordinator.lock_state();
            inner.active_process_controls = inner.active_process_controls.saturating_sub(1);
        }
    }
}
#[cfg(unix)]
const SCOPE_KILL_WAIT: Duration = Duration::from_millis(1000);

#[derive(Clone, Debug)]
struct TrackedChildProcess {
    tracking_id: u64,
    pid: u32,
    #[cfg(unix)]
    process_group: Option<u32>,
    /// Windows：在挂起状态下打开并保留的进程句柄，终止时先核创建时间/路径再枚举其后代。
    #[cfg(windows)]
    guard: Option<Arc<crate::wintree::ProcessGuard>>,
}

struct ScopeState {
    cancelled: bool,
    next_child_id: u64,
    children: Vec<TrackedChildProcess>,
    tasks: Vec<tokio::task::AbortHandle>,
}

/// 一个活动操作拥有的取消域：后台任务取消信号、任务句柄和它启动的进程树。
///
/// 进程在 `spawn_child` 与登记之间不会出现可被收尾漏掉的窗口：两者在同一把锁内完成，
/// 已取消的 scope 不会再允许启动子进程。命令必须在独立进程组中启动（POSIX `setpgid(0,0)`），
/// 因此收尾终止子进程树不会波及启动器或独立运行的 dsh。
pub struct OperationScope {
    operation_id: String,
    state: Mutex<ScopeState>,
    cancel_tx: tokio::sync::watch::Sender<bool>,
}

/// 由 `OperationScope` 启动并登记的子进程。等待完成后会注销；直接 drop（任务被 abort）
/// 则保留登记，交给收尾继续终止进程树。
pub struct OperationChild {
    child: Option<tokio::process::Child>,
    scope: Arc<OperationScope>,
    tracking_id: Option<u64>,
    pid: u32,
    #[cfg(unix)]
    process_group: Option<u32>,
    #[cfg(windows)]
    guard: Option<Arc<crate::wintree::ProcessGuard>>,
}

#[cfg(unix)]
mod scope_signals {
    unsafe extern "C" {
        #[link_name = "kill"]
        fn sys_kill(pid: i32, sig: i32) -> i32;
        fn getpgrp() -> i32;
    }

    fn target(pid: u32, process_group: Option<u32>) -> Option<i32> {
        let own_group = unsafe { getpgrp() };
        if let Some(group) = process_group {
            if let Ok(group) = i32::try_from(group) {
                // 绝不向启动器自己的进程组发信号。
                if group > 0 && group != own_group {
                    return Some(-group);
                }
            }
        }
        i32::try_from(pid).ok().filter(|pid| *pid > 0)
    }

    /// 向登记进程的进程组发信号；返回 syscall 是否成功（目标已不存在时为 false）。
    pub fn signal(pid: u32, process_group: Option<u32>, sig: i32) -> bool {
        let Some(target) = target(pid, process_group) else {
            return false;
        };
        unsafe { sys_kill(target, sig) == 0 }
    }

    /// 进程组（无独立进程组时退回单个 pid）是否仍存在。EPERM 仍视为存活。
    pub fn alive(pid: u32, process_group: Option<u32>) -> bool {
        let Some(target) = target(pid, process_group) else {
            return false;
        };
        let rc = unsafe { sys_kill(target, 0) };
        rc == 0 || std::io::Error::last_os_error().raw_os_error() == Some(1)
    }
}

impl OperationScope {
    fn new(operation_id: String) -> Self {
        let (cancel_tx, _) = tokio::sync::watch::channel(false);
        Self {
            operation_id,
            state: Mutex::new(ScopeState {
                cancelled: false,
                next_child_id: 0,
                children: Vec::new(),
                tasks: Vec::new(),
            }),
            cancel_tx,
        }
    }

    pub fn operation_id(&self) -> &str {
        &self.operation_id
    }

    pub fn is_cancelled(&self) -> bool {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .cancelled
    }

    /// 订阅取消信号；收尾可在不等待业务操作的情况下唤醒等待中的任务。
    pub fn cancellation(&self) -> tokio::sync::watch::Receiver<bool> {
        self.cancel_tx.subscribe()
    }

    /// 标记取消并立即 abort 已登记的后台任务（不等它完成）；幂等。
    pub fn cancel(&self) -> bool {
        let (first, tasks) = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let first = !state.cancelled;
            state.cancelled = true;
            let tasks = std::mem::take(&mut state.tasks);
            (first, tasks)
        };
        self.cancel_tx.send_replace(true);
        for task in tasks {
            task.abort();
        }
        first
    }

    /// 登记后台任务；若 scope 已取消，新任务会立即被 abort。
    pub fn register_task<T>(&self, handle: &tokio::task::JoinHandle<T>) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if state.cancelled {
            drop(state);
            handle.abort();
        } else {
            state.tasks.push(handle.abort_handle());
        }
    }

    /// 受控启动：在同一把锁内检查取消、设置独立进程组并登记 pid，避免收尾漏掉刚启动的子进程。
    pub fn spawn_child(
        self: &Arc<Self>,
        command: &mut tokio::process::Command,
    ) -> std::io::Result<OperationChild> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if state.cancelled {
            return Err(std::io::Error::new(
                std::io::ErrorKind::Interrupted,
                "操作已取消，不能启动子进程",
            ));
        }
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            command.as_std_mut().process_group(0);
        }
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            // CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP，并以挂起状态创建：
            // 先取得进程句柄，再恢复运行，收尾只终止有句柄/身份证明的后代树。
            command.as_std_mut().creation_flags(
                crate::args::CREATE_NO_WINDOW | 0x0000_0200 | crate::wintree::CREATE_SUSPENDED,
            );
        }
        // Windows 在取得身份句柄失败/恢复线程失败时需 start_kill 刚创建的子进程。
        #[allow(unused_mut)]
        let mut child = command.spawn()?;
        let pid = child
            .id()
            .ok_or_else(|| std::io::Error::other("子进程缺少 PID"))?;
        #[cfg(windows)]
        let guard = {
            let guard = match crate::wintree::ProcessGuard::open(pid) {
                Ok(guard) => guard,
                Err(error) => {
                    let _ = child.start_kill();
                    return Err(std::io::Error::other(format!(
                        "无法取得操作子进程 {pid} 的身份句柄：{error}"
                    )));
                }
            };
            if let Err(error) = crate::wintree::resume_suspended_process(pid) {
                let _ = child.start_kill();
                return Err(std::io::Error::other(format!(
                    "恢复挂起的操作子进程 {pid} 失败：{error}"
                )));
            }
            Some(Arc::new(guard))
        };
        state.next_child_id += 1;
        let tracking_id = state.next_child_id;
        #[cfg(unix)]
        let process_group = Some(pid);
        state.children.push(TrackedChildProcess {
            tracking_id,
            pid,
            #[cfg(unix)]
            process_group,
            #[cfg(windows)]
            guard: guard.clone(),
        });
        Ok(OperationChild {
            child: Some(child),
            scope: Arc::clone(self),
            tracking_id: Some(tracking_id),
            pid,
            #[cfg(unix)]
            process_group,
            #[cfg(windows)]
            guard,
        })
    }

    fn untrack(&self, tracking_id: u64) {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .children
            .retain(|child| child.tracking_id != tracking_id);
    }

    pub fn has_tracked_children(&self) -> bool {
        !self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .children
            .is_empty()
    }

    fn snapshot_children(&self) -> Vec<TrackedChildProcess> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .children
            .clone()
    }

    #[cfg(unix)]
    fn is_tracked(&self, tracking_id: u64) -> bool {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .children
            .iter()
            .any(|child| child.tracking_id == tracking_id)
    }

    #[cfg(unix)]
    fn tracking_group_alive(&self, tracking_id: u64) -> bool {
        let state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state
            .children
            .iter()
            .find(|child| child.tracking_id == tracking_id)
            .is_some_and(|child| scope_signals::alive(child.pid, child.process_group))
    }

    #[cfg(unix)]
    fn signal_tracking(&self, tracking_id: u64, signal: i32) -> bool {
        let state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state
            .children
            .iter()
            .find(|child| child.tracking_id == tracking_id)
            .is_some_and(|child| scope_signals::signal(child.pid, child.process_group, signal))
    }

    #[cfg(unix)]
    fn survivors(&self, children: &[TrackedChildProcess]) -> Vec<TrackedChildProcess> {
        let tracked: Vec<u64> = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .children
            .iter()
            .map(|child| child.tracking_id)
            .collect();
        children
            .iter()
            .filter(|child| {
                tracked.contains(&child.tracking_id)
                    && scope_signals::alive(child.pid, child.process_group)
            })
            .cloned()
            .collect()
    }

    /// 取消 scope 并终止它登记的全部子进程树（POSIX：SIGTERM → 宽限 → SIGKILL；
    /// Windows：用启动时挂起取得的进程句柄核验后代身份并终止整棵树）。
    /// 只发信号并等待进程消失，不 await 业务任务本身结束。
    pub async fn cancel_and_terminate(&self) -> Result<Vec<String>, String> {
        self.cancel();
        let children = self.snapshot_children();
        if children.is_empty() {
            return Ok(Vec::new());
        }
        #[cfg(unix)]
        {
            for child in &children {
                scope_signals::signal(child.pid, child.process_group, 15);
            }
            let grace = Instant::now() + SCOPE_TERM_GRACE;
            while Instant::now() < grace && !self.survivors(&children).is_empty() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            for child in self.survivors(&children) {
                scope_signals::signal(child.pid, child.process_group, 9);
            }
            let kill_deadline = Instant::now() + SCOPE_KILL_WAIT;
            while Instant::now() < kill_deadline && !self.survivors(&children).is_empty() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            let alive = self.survivors(&children);
            if alive.is_empty() {
                for child in &children {
                    self.untrack(child.tracking_id);
                }
                return Ok(Vec::new());
            }
            let pids = alive
                .iter()
                .map(|child| child.pid.to_string())
                .collect::<Vec<_>>()
                .join(", ");
            Err(format!("以下操作子进程在超时后仍存活：{pids}"))
        }
        #[cfg(windows)]
        {
            let mut errors = Vec::new();
            let mut terminated = Vec::new();
            for child in &children {
                let outcome = match child.guard.as_ref() {
                    Some(guard) => {
                        let guard = Arc::clone(guard);
                        tokio::task::spawn_blocking(move || guard.terminate_tree("操作子进程"))
                            .await
                    }
                    None => {
                        errors.push(format!("{}：没有可核验的进程句柄", child.pid));
                        continue;
                    }
                };
                match outcome {
                    Ok(Ok(())) => terminated.push(child.tracking_id),
                    Ok(Err(error)) => {
                        errors.push(format!("{}：{error}", child.pid));
                    }
                    Err(error) => {
                        errors.push(format!("{}：终止任务异常：{error}", child.pid));
                    }
                }
            }
            for tracking_id in terminated {
                self.untrack(tracking_id);
            }
            if errors.is_empty() {
                Ok(vec![
                    "Windows 操作子进程已通过核验的身份句柄终止".to_string(),
                ])
            } else {
                Err(format!("未能终止操作子进程：{}", errors.join("；")))
            }
        }
        #[cfg(all(not(unix), not(windows)))]
        {
            Err("当前平台不能终止操作子进程树".to_string())
        }
    }
}

impl OperationChild {
    pub fn child_mut(&mut self) -> &mut tokio::process::Child {
        self.child.as_mut().expect("operation child")
    }

    pub fn pid(&self) -> u32 {
        self.pid
    }

    fn untrack(&mut self) {
        if let Some(tracking_id) = self.tracking_id.take() {
            self.scope.untrack(tracking_id);
        }
    }

    /// 等子进程退出并回收；正常退出完成后注销跟踪。
    pub async fn wait(&mut self) -> std::io::Result<std::process::ExitStatus> {
        let result = self.child.as_mut().expect("operation child").wait().await;
        self.untrack();
        result
    }

    pub async fn wait_with_output(mut self) -> std::io::Result<std::process::Output> {
        let child = self.child.take().expect("operation child");
        let result = child.wait_with_output().await;
        self.untrack();
        result
    }

    /// 命令超时/取消时终止该命令自己的整棵进程树并回收根进程。
    /// 失败时保留 scope 登记，后续操作收尾还能继续尝试终止。
    pub async fn terminate_tree(&mut self) -> Result<(), String> {
        let Some(tracking_id) = self.tracking_id else {
            return Ok(());
        };
        #[cfg(not(unix))]
        let _ = tracking_id;
        #[cfg(unix)]
        {
            self.scope.signal_tracking(tracking_id, 15);
            let mut reaped = false;
            let grace = Instant::now() + SCOPE_TERM_GRACE;
            loop {
                if !reaped {
                    match self.child.as_mut().expect("operation child").try_wait() {
                        Ok(Some(_)) | Err(_) => reaped = true,
                        Ok(None) => {}
                    }
                }
                if reaped && !self.scope.tracking_group_alive(tracking_id) {
                    self.untrack();
                    return Ok(());
                }
                if Instant::now() >= grace {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            self.scope.signal_tracking(tracking_id, 9);
            let kill_deadline = Instant::now() + SCOPE_KILL_WAIT;
            loop {
                if !reaped {
                    match self.child.as_mut().expect("operation child").try_wait() {
                        Ok(Some(_)) | Err(_) => reaped = true,
                        Ok(None) => {}
                    }
                }
                if reaped && !self.scope.tracking_group_alive(tracking_id) {
                    self.untrack();
                    return Ok(());
                }
                if Instant::now() >= kill_deadline {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            Err(format!("终止操作子进程 {} 超时", self.pid))
        }
        #[cfg(windows)]
        {
            let guard = match self.guard.clone() {
                Some(guard) => guard,
                None => {
                    return Err(format!("操作子进程 {} 没有可核验的进程句柄", self.pid));
                }
            };
            let outcome =
                tokio::task::spawn_blocking(move || guard.terminate_tree("操作子进程")).await;
            match outcome {
                Ok(Ok(())) => {
                    // 句柄已确认根进程与全部后代终止；回收 tokio 子进程状态。
                    let _ = tokio::time::timeout(Duration::from_secs(1), self.wait()).await;
                    self.untrack();
                    self.guard = None;
                    Ok(())
                }
                Ok(Err(error)) => Err(format!("未能终止操作子进程 {}：{error}", self.pid)),
                Err(error) => Err(format!("终止操作子进程 {} 的任务异常：{error}", self.pid)),
            }
        }
        #[cfg(all(not(unix), not(windows)))]
        {
            Err(format!("当前平台不能终止操作子进程 {}", self.pid))
        }
    }
}

impl fmt::Debug for LifecycleCoordinator {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LifecycleCoordinator")
            .field("snapshot", &self.snapshot())
            .field("ui_available", &self.ui_available())
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::operations::OperationKind;
    use std::cell::Cell;
    use std::sync::Barrier;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::thread;

    fn persist_ok() -> Result<(), String> {
        Ok(())
    }

    fn persist_err() -> Result<(), String> {
        Err("disk full".to_string())
    }

    fn upgrade_op(title: &str) -> NewOperation {
        NewOperation::upgrade(title, "details")
    }

    #[test]
    fn prompt_ids_are_unique_and_reused_only_while_pending() {
        let coord = LifecycleCoordinator::new();
        assert_eq!(coord.phase(), LifecyclePhase::Normal);

        let first = coord.request_main_close(MainCloseAction::Ask);
        assert_eq!(
            first,
            MainCloseOutcome::Prompt {
                prompt_id: "prompt-1".to_string(),
                created: true,
            }
        );
        assert_eq!(coord.phase(), LifecyclePhase::ClosePrompt);
        assert_eq!(coord.snapshot().prompt_id(), Some("prompt-1"));

        // 已有待处理弹框：再次 ask 复用同一 id，不新建。
        let repeated = coord.request_main_close(MainCloseAction::Ask);
        assert_eq!(
            repeated,
            MainCloseOutcome::Prompt {
                prompt_id: "prompt-1".to_string(),
                created: false,
            }
        );

        let closed = coord.close_response("prompt-1", CloseAction::Cancel, false, persist_ok);
        assert_eq!(closed, Ok(CloseOutcome::Cancelled));
        assert_eq!(coord.phase(), LifecyclePhase::Normal);
        assert_eq!(coord.snapshot().prompt_id(), None);

        // 取消后的下一次询问是新 id，旧 promptId 已失效。
        let second = coord.request_main_close(MainCloseAction::Ask);
        assert_eq!(
            second,
            MainCloseOutcome::Prompt {
                prompt_id: "prompt-2".to_string(),
                created: true,
            }
        );
        assert_eq!(
            coord.close_response("prompt-1", CloseAction::Cancel, false, persist_ok),
            Err(LifecycleError::InvalidPromptId)
        );
        assert_eq!(coord.phase(), LifecyclePhase::ClosePrompt);
    }

    #[test]
    fn operations_register_only_while_not_guarded() {
        let coord = LifecycleCoordinator::new();
        let normal_op = coord.begin_operation(upgrade_op("a")).expect("normal");
        assert_eq!(normal_op.id(), "op-1");
        coord.request_main_close(MainCloseAction::Ask);
        let prompt_op = coord
            .begin_operation(upgrade_op("b"))
            .expect("close prompt");
        assert_eq!(prompt_op.id(), "op-2");
        assert!(coord.registry().is_upgrading());

        let admission = coord.try_admit_exit(ExitSource::Tray);
        let guard_id = match admission {
            ExitAdmission::GuardPending { guard_id, created } => {
                assert!(created);
                guard_id
            }
            other => panic!("expected guard, got {other:?}"),
        };

        // 守卫期拒绝登记，且不会留下任何条目或消耗 id 之外的副作用。
        assert_eq!(
            coord.begin_operation(upgrade_op("rejected")).err(),
            Some(RegisterError::GuardPending)
        );
        assert_eq!(coord.registry().len(), 2);
        assert_eq!(RegisterError::GuardPending.http_status(), 409);
        assert!(!RegisterError::GuardPending.message().is_empty());

        // 取消守卫回到 Normal 后恢复登记。
        assert_eq!(coord.cancel_guard(&guard_id), Ok(()));
        assert_eq!(coord.phase(), LifecyclePhase::Normal);
        let after_cancel = coord
            .begin_operation(upgrade_op("c"))
            .expect("normal again");
        assert_eq!(after_cancel.id(), "op-3");

        // 确认守卫后 Finalizing / Exited 均拒绝。
        let guard = match coord.try_admit_exit(ExitSource::Menu) {
            ExitAdmission::GuardPending {
                guard_id,
                created: true,
            } => guard_id,
            other => panic!("expected new guard, got {other:?}"),
        };
        assert_eq!(coord.confirm_guard(&guard, persist_ok), Ok(()));
        assert_eq!(coord.phase(), LifecyclePhase::Finalizing);
        assert_eq!(
            coord.begin_operation(upgrade_op("late")).err(),
            Some(RegisterError::Finalizing)
        );
        assert!(coord.mark_exited());
        assert_eq!(
            coord.begin_operation(upgrade_op("later")).err(),
            Some(RegisterError::Exited)
        );
        assert_eq!(RegisterError::Exited.http_status(), 409);
        assert!(!RegisterError::Exited.message().is_empty());
        drop((normal_op, prompt_op, after_cancel));
    }

    #[test]
    fn repeated_exit_requests_merge_into_same_guard() {
        let coord = LifecycleCoordinator::new();
        let op = coord.begin_operation(upgrade_op("up")).unwrap();

        let first = coord.try_admit_exit(ExitSource::Tray);
        assert_eq!(
            first,
            ExitAdmission::GuardPending {
                guard_id: "guard-1".to_string(),
                created: true,
            }
        );
        assert_eq!(first.guard_id(), Some("guard-1"));
        assert!(first.created());

        for source in [
            ExitSource::Tray,
            ExitSource::Menu,
            ExitSource::Shortcut,
            ExitSource::Signal,
            ExitSource::PolicyQuit,
        ] {
            let merged = coord.try_admit_exit(source);
            assert_eq!(
                merged,
                ExitAdmission::GuardPending {
                    guard_id: "guard-1".to_string(),
                    created: false,
                }
            );
            assert!(!merged.created());
        }
        assert_eq!(coord.snapshot().guard_id(), Some("guard-1"));
        drop(op);
    }

    #[test]
    fn quit_from_close_prompt_with_operation_waits_for_guard_without_persisting() {
        let coord = LifecycleCoordinator::new();
        let _op = coord.begin_operation(upgrade_op("up")).unwrap();
        coord.request_main_close(MainCloseAction::Ask);
        let calls = Cell::new(0);

        let outcome = coord.close_response("prompt-1", CloseAction::Quit, true, || {
            calls.set(calls.get() + 1);
            Ok(())
        });
        // 有活动操作：此刻绝不写配置；守卫确认时才写入 rememberQuit。
        assert_eq!(
            outcome,
            Ok(CloseOutcome::GuardPending {
                guard_id: "guard-1".to_string(),
            })
        );
        assert_eq!(calls.get(), 0);
        assert_eq!(coord.phase(), LifecyclePhase::GuardPending);
        let snap = coord.snapshot();
        assert_eq!(snap.prompt_id(), None);
        let guard = snap.exit_guard.expect("guard view");
        assert_eq!(guard.id, "guard-1");
        assert_eq!(guard.operations.len(), 1);
        assert_eq!(guard.operations[0].id, "op-1");
        assert!(guard.blocked_reason.is_none());
    }

    #[test]
    fn quit_without_operations_persists_remember_only_when_requested() {
        let coord = LifecycleCoordinator::new();
        coord.request_main_close(MainCloseAction::Ask);
        let calls = Cell::new(0);
        let outcome = coord.close_response("prompt-1", CloseAction::Quit, true, || {
            calls.set(calls.get() + 1);
            Ok(())
        });
        assert_eq!(outcome, Ok(CloseOutcome::Finalizing));
        assert_eq!(calls.get(), 1);
        assert_eq!(coord.phase(), LifecyclePhase::Finalizing);

        // 再次退出请求被合并，不产生第二次收尾。
        assert_eq!(
            coord.try_admit_exit(ExitSource::Signal),
            ExitAdmission::Finalizing
        );
        assert_eq!(
            coord.request_main_close(MainCloseAction::Quit),
            MainCloseOutcome::Exit(ExitAdmission::Finalizing)
        );
        assert_eq!(
            coord.request_main_close(MainCloseAction::Ask),
            MainCloseOutcome::AlreadyExiting
        );
        assert_eq!(coord.phase(), LifecyclePhase::Finalizing);
    }

    #[test]
    fn quit_without_remember_does_not_persist() {
        let coord = LifecycleCoordinator::new();
        coord.request_main_close(MainCloseAction::Ask);
        let outcome = coord.close_response("prompt-1", CloseAction::Quit, false, || {
            panic!("persist must not run when remember=false");
        });
        assert_eq!(outcome, Ok(CloseOutcome::Finalizing));
        assert_eq!(coord.phase(), LifecyclePhase::Finalizing);
    }

    #[test]
    fn minimize_clears_prompt_and_persists_only_with_remember() {
        let coord = LifecycleCoordinator::new();
        let op = coord.begin_operation(upgrade_op("up")).unwrap();
        coord.request_main_close(MainCloseAction::Ask);
        let calls = Cell::new(0);

        let outcome = coord.close_response("prompt-1", CloseAction::Minimize, true, || {
            calls.set(calls.get() + 1);
            Ok(())
        });
        assert_eq!(outcome, Ok(CloseOutcome::Minimize { remembered: true }));
        assert_eq!(calls.get(), 1);
        // 最小化不进入退出守卫、不影响活动操作。
        assert_eq!(coord.phase(), LifecyclePhase::Normal);
        assert_eq!(coord.snapshot().exit_guard, None);
        assert!(coord.registry().is_upgrading());

        coord.request_main_close(MainCloseAction::Ask);
        let no_remember = coord.close_response("prompt-2", CloseAction::Minimize, false, || {
            panic!("persist must not run when remember=false");
        });
        assert_eq!(
            no_remember,
            Ok(CloseOutcome::Minimize { remembered: false })
        );
        assert_eq!(coord.phase(), LifecyclePhase::Normal);
        drop(op);
    }

    #[test]
    fn persist_failure_keeps_prompt_and_state_for_retry() {
        let coord = LifecycleCoordinator::new();
        coord.request_main_close(MainCloseAction::Ask);
        let err = coord.close_response("prompt-1", CloseAction::Minimize, true, persist_err);
        assert_eq!(
            err,
            Err(LifecycleError::PersistFailed("disk full".to_string()))
        );
        assert_eq!(err.as_ref().unwrap_err().http_status(), 500);
        assert_eq!(coord.phase(), LifecyclePhase::ClosePrompt);
        assert_eq!(coord.snapshot().prompt_id(), Some("prompt-1"));

        // 同一 promptId 可重试成功。
        assert_eq!(
            coord.close_response("prompt-1", CloseAction::Minimize, true, persist_ok),
            Ok(CloseOutcome::Minimize { remembered: true })
        );
        assert_eq!(coord.phase(), LifecyclePhase::Normal);

        // 无操作选择退出且记住：保存失败保持 ClosePrompt，可重试，之后才 Finalizing。
        coord.request_main_close(MainCloseAction::Ask);
        let err = coord.close_response("prompt-2", CloseAction::Quit, true, persist_err);
        assert_eq!(
            err,
            Err(LifecycleError::PersistFailed("disk full".to_string()))
        );
        assert_eq!(coord.phase(), LifecyclePhase::ClosePrompt);
        assert_eq!(coord.snapshot().prompt_id(), Some("prompt-2"));
        assert_eq!(
            coord.close_response("prompt-2", CloseAction::Quit, true, persist_ok),
            Ok(CloseOutcome::Finalizing)
        );
        assert_eq!(coord.phase(), LifecyclePhase::Finalizing);
    }

    #[test]
    fn guard_confirm_consumes_id_once_and_retries_persist_failure() {
        let coord = LifecycleCoordinator::new();
        let _op = coord.begin_operation(upgrade_op("up")).unwrap();
        coord.request_main_close(MainCloseAction::Ask);
        assert_eq!(
            coord.close_response("prompt-1", CloseAction::Quit, true, || panic!(
                "early persist"
            )),
            Ok(CloseOutcome::GuardPending {
                guard_id: "guard-1".to_string(),
            })
        );

        // 无效 id 不触发持久化。
        assert_eq!(
            coord.confirm_guard("guard-0", || panic!("invalid id persist")),
            Err(LifecycleError::InvalidGuardId)
        );
        assert_eq!(coord.phase(), LifecyclePhase::GuardPending);

        // 保存失败：保持同一守卫、同一 id，可重试。
        assert_eq!(
            coord.confirm_guard("guard-1", persist_err),
            Err(LifecycleError::PersistFailed("disk full".to_string()))
        );
        assert_eq!(coord.phase(), LifecyclePhase::GuardPending);
        assert_eq!(coord.snapshot().guard_id(), Some("guard-1"));

        let calls = Cell::new(0);
        assert_eq!(
            coord.confirm_guard("guard-1", || {
                calls.set(calls.get() + 1);
                Ok(())
            }),
            Ok(())
        );
        assert_eq!(calls.get(), 1);
        assert_eq!(coord.phase(), LifecyclePhase::Finalizing);

        // 确认后旧 id 不可重放、取消或再次确认（包括 exit_response 包装）。
        assert_eq!(
            coord.confirm_guard("guard-1", persist_ok),
            Err(LifecycleError::InvalidGuardId)
        );
        assert_eq!(
            coord.cancel_guard("guard-1"),
            Err(LifecycleError::InvalidGuardId)
        );
        assert_eq!(
            coord.exit_response("guard-1", true, persist_ok),
            Err(LifecycleError::InvalidGuardId)
        );
        assert_eq!(
            coord.exit_response("guard-1", false, persist_ok),
            Err(LifecycleError::InvalidGuardId)
        );
        assert_eq!(coord.phase(), LifecyclePhase::Finalizing);
        assert_eq!(LifecycleError::InvalidGuardId.http_status(), 409);
        assert!(!LifecycleError::InvalidGuardId.to_string().is_empty());
    }

    #[test]
    fn guard_cancel_discards_guard_without_persisting_or_cancelling_work() {
        let coord = LifecycleCoordinator::new();
        let op = coord.begin_operation(upgrade_op("up")).unwrap();
        let admission = coord.try_admit_exit(ExitSource::Signal);
        let guard_id = admission.guard_id().unwrap().to_string();

        assert_eq!(
            coord.cancel_guard("guard-x"),
            Err(LifecycleError::InvalidGuardId)
        );
        assert_eq!(coord.phase(), LifecyclePhase::GuardPending);
        assert_eq!(
            coord.exit_response(&guard_id, false, || panic!("cancel must not persist")),
            Ok(ExitResponseOutcome::Cancelled)
        );
        assert_eq!(coord.phase(), LifecyclePhase::Normal);
        assert_eq!(coord.snapshot().guard_id(), None);

        // 已取消的守卫 id 不能重放确认或取消。
        assert_eq!(
            coord.cancel_guard(&guard_id),
            Err(LifecycleError::InvalidGuardId)
        );
        assert_eq!(
            coord.confirm_guard(&guard_id, || panic!("consumed id")),
            Err(LifecycleError::InvalidGuardId)
        );

        // 正在进行的操作仍然存活，可继续登记新操作，也可再次发起退出并得到新守卫。
        assert_eq!(coord.registry().len(), 1);
        let second = coord.begin_operation(upgrade_op("next")).unwrap();
        assert_eq!(second.id(), "op-2");
        let again = coord.try_admit_exit(ExitSource::PolicyQuit);
        assert_eq!(
            again,
            ExitAdmission::GuardPending {
                guard_id: "guard-2".to_string(),
                created: true,
            }
        );
        drop((op, second));
    }

    #[test]
    fn explicit_sources_never_remember_quit() {
        for source in [
            ExitSource::CloseDialog,
            ExitSource::Tray,
            ExitSource::Menu,
            ExitSource::Shortcut,
            ExitSource::Signal,
            ExitSource::PolicyQuit,
        ] {
            let intent = ExitIntent::explicit(source);
            assert_eq!(intent.source(), source);
            assert!(!intent.remember_quit());
        }

        let coord = LifecycleCoordinator::new();
        let _op = coord.begin_operation(upgrade_op("up")).unwrap();
        // 策略=quit 的主窗口关闭路径：即使有活动操作也不得记住退出。
        assert_eq!(
            coord.request_main_close(MainCloseAction::Quit),
            MainCloseOutcome::Exit(ExitAdmission::GuardPending {
                guard_id: "guard-1".to_string(),
                created: true,
            })
        );
        assert_eq!(
            coord.confirm_guard("guard-1", || panic!("explicit quit must not persist")),
            Ok(())
        );
        let json = serde_json::to_string(&coord.snapshot()).unwrap();
        assert!(json.contains("\"phase\":\"finalizing\""));
    }

    #[test]
    fn operations_finishing_during_guard_do_not_auto_resolve_it() {
        let coord = LifecycleCoordinator::new();
        let first = coord.begin_operation(upgrade_op("first")).unwrap();
        let second = coord
            .begin_operation(NewOperation::plugin_write("second", "d"))
            .unwrap();
        let admission = coord.try_admit_exit(ExitSource::Tray);
        assert_eq!(admission.guard_id(), Some("guard-1"));
        assert_eq!(coord.snapshot().exit_guard.unwrap().operations.len(), 2);

        drop(first);
        assert_eq!(coord.phase(), LifecyclePhase::GuardPending);
        let guard = coord.snapshot().exit_guard.expect("guard still pending");
        assert_eq!(guard.id, "guard-1");
        assert_eq!(guard.operations.len(), 1);
        assert_eq!(guard.operations[0].id, "op-2");

        drop(second);
        assert_eq!(coord.phase(), LifecyclePhase::GuardPending);
        let guard = coord.snapshot().exit_guard.expect("guard still pending");
        assert_eq!(guard.id, "guard-1");
        assert!(guard.operations.is_empty());
        assert_eq!(
            coord.begin_operation(upgrade_op("late")).err(),
            Some(RegisterError::GuardPending)
        );
        assert_eq!(
            coord.try_admit_exit(ExitSource::Menu),
            ExitAdmission::GuardPending {
                guard_id: "guard-1".to_string(),
                created: false,
            }
        );

        // 仍需明确确认，且显式路径不持久化。
        assert_eq!(
            coord.exit_response("guard-1", true, || panic!(
                "explicit guard must not persist"
            )),
            Ok(ExitResponseOutcome::Finalizing)
        );
        assert_eq!(coord.phase(), LifecyclePhase::Finalizing);
    }

    #[test]
    fn no_ui_with_active_operation_records_blocked_reason_and_waits() {
        let coord = LifecycleCoordinator::with_ui_available(false);
        assert!(!coord.ui_available());
        let _op = coord.begin_operation(upgrade_op("up")).unwrap();

        let admission = coord.try_admit_exit(ExitSource::Signal);
        assert_eq!(
            admission,
            ExitAdmission::GuardPending {
                guard_id: "guard-1".to_string(),
                created: true,
            }
        );
        let reason = coord.blocked_reason().expect("blocked reason");
        assert_eq!(reason.code, ExitBlockCode::BlockedNoUi);
        assert_eq!(reason.message, BLOCKED_NO_UI_MESSAGE);
        assert_eq!(
            coord.snapshot().exit_guard.unwrap().blocked_reason,
            Some(reason)
        );

        // 重复退出/信号合并同一守卫，绝不当成确认。
        for _ in 0..3 {
            assert_eq!(
                coord.try_admit_exit(ExitSource::Signal),
                ExitAdmission::GuardPending {
                    guard_id: "guard-1".to_string(),
                    created: false,
                }
            );
        }
        assert_eq!(coord.phase(), LifecyclePhase::GuardPending);

        // 页面恢复：只清除阻断原因，守卫 id 不变，仍等待明确选择。
        assert!(coord.set_ui_available(true));
        assert!(coord.ui_available());
        let guard = coord.snapshot().exit_guard.expect("guard still pending");
        assert_eq!(guard.id, "guard-1");
        assert!(guard.blocked_reason.is_none());
        assert!(coord.blocked_reason().is_none());
        assert_eq!(coord.phase(), LifecyclePhase::GuardPending);

        // 再次失去页面会重新记录原因；仍不自动确认。
        assert!(coord.set_ui_available(false));
        assert_eq!(
            coord.blocked_reason(),
            Some(ExitBlockReason::blocked_no_ui())
        );
        assert!(!coord.set_ui_available(false));
        assert_eq!(coord.phase(), LifecyclePhase::GuardPending);

        assert_eq!(
            coord.exit_response("guard-1", false, persist_ok),
            Ok(ExitResponseOutcome::Cancelled)
        );
        assert_eq!(coord.phase(), LifecyclePhase::Normal);
        assert!(coord.blocked_reason().is_none());
    }

    #[test]
    fn no_ui_without_operations_finalizes_and_ui_flag_updates_before_guard() {
        let coord = LifecycleCoordinator::with_ui_available(false);
        assert_eq!(
            coord.try_admit_exit(ExitSource::Tray),
            ExitAdmission::Finalizing
        );
        assert_eq!(coord.phase(), LifecyclePhase::Finalizing);

        let coord = LifecycleCoordinator::new();
        assert!(coord.ui_available());
        let _op = coord.begin_operation(upgrade_op("up")).unwrap();
        assert!(coord.set_ui_available(false));
        assert!(!coord.set_ui_available(false));
        assert_eq!(
            coord.try_admit_exit(ExitSource::Menu),
            ExitAdmission::GuardPending {
                guard_id: "guard-1".to_string(),
                created: true,
            }
        );
        assert!(coord.blocked_reason().is_some());
    }

    #[test]
    fn request_main_close_routes_by_policy_and_phase() {
        // Normal + Minimize：仅返回 Minimize，不经过退出准入，不被活动操作拦截。
        let coord = LifecycleCoordinator::new();
        let op = coord.begin_operation(upgrade_op("up")).unwrap();
        assert_eq!(
            coord.request_main_close(MainCloseAction::Minimize),
            MainCloseOutcome::Minimize
        );
        assert_eq!(coord.phase(), LifecyclePhase::Normal);
        assert_eq!(coord.snapshot().prompt_id(), None);

        // ClosePrompt + Minimize：清掉待处理弹框后最小化。
        coord.request_main_close(MainCloseAction::Ask);
        assert_eq!(coord.phase(), LifecyclePhase::ClosePrompt);
        assert_eq!(
            coord.request_main_close(MainCloseAction::Minimize),
            MainCloseOutcome::Minimize
        );
        assert_eq!(coord.phase(), LifecyclePhase::Normal);
        assert_eq!(
            coord.close_response("prompt-1", CloseAction::Quit, false, persist_ok),
            Err(LifecycleError::InvalidPromptId)
        );

        // 有活动操作时策略=quit 进入守卫（不写配置）。
        assert_eq!(
            coord.request_main_close(MainCloseAction::Quit),
            MainCloseOutcome::Exit(ExitAdmission::GuardPending {
                guard_id: "guard-1".to_string(),
                created: true,
            })
        );
        assert_eq!(coord.phase(), LifecyclePhase::GuardPending);
        // 守卫待确认期间 Ask 不新建弹框，Minimize 也不动守卫。
        assert_eq!(
            coord.request_main_close(MainCloseAction::Ask),
            MainCloseOutcome::AlreadyExiting
        );
        assert_eq!(
            coord.request_main_close(MainCloseAction::Minimize),
            MainCloseOutcome::Minimize
        );
        assert_eq!(coord.phase(), LifecyclePhase::GuardPending);
        assert_eq!(coord.snapshot().guard_id(), Some("guard-1"));
        assert_eq!(
            coord.request_main_close(MainCloseAction::Quit),
            MainCloseOutcome::Exit(ExitAdmission::GuardPending {
                guard_id: "guard-1".to_string(),
                created: false,
            })
        );
        drop(op);

        // 空登记表确认后：重复 quit 合并为 Finalizing，不产生第二次收尾。
        assert_eq!(coord.confirm_guard("guard-1", persist_ok), Ok(()));
        assert_eq!(coord.phase(), LifecyclePhase::Finalizing);
        assert_eq!(
            coord.request_main_close(MainCloseAction::Quit),
            MainCloseOutcome::Exit(ExitAdmission::Finalizing)
        );
        assert_eq!(
            coord.request_main_close(MainCloseAction::Ask),
            MainCloseOutcome::AlreadyExiting
        );
        assert!(coord.mark_exited());
        assert_eq!(
            coord.request_main_close(MainCloseAction::Ask),
            MainCloseOutcome::AlreadyExiting
        );
        assert_eq!(
            coord.try_admit_exit(ExitSource::Signal),
            ExitAdmission::Finalizing
        );
        assert_eq!(
            coord.request_main_close(MainCloseAction::Minimize),
            MainCloseOutcome::Minimize
        );
        assert_eq!(coord.phase(), LifecyclePhase::Exited);
    }

    #[test]
    fn abort_finalizing_returns_to_normal_and_consumed_guard_is_not_restored() {
        let coord = LifecycleCoordinator::new();
        let _op = coord.begin_operation(upgrade_op("up")).unwrap();
        assert_eq!(
            coord.try_admit_exit(ExitSource::Tray),
            ExitAdmission::GuardPending {
                guard_id: "guard-1".to_string(),
                created: true,
            }
        );
        assert_eq!(coord.confirm_guard("guard-1", persist_ok), Ok(()));
        assert_eq!(coord.phase(), LifecyclePhase::Finalizing);

        assert_eq!(coord.abort_finalizing(), Ok(()));
        assert_eq!(coord.phase(), LifecyclePhase::Normal);
        assert_eq!(coord.snapshot().guard_id(), None);
        assert_eq!(
            coord.cancel_guard("guard-1"),
            Err(LifecycleError::InvalidGuardId)
        );
        assert_eq!(coord.abort_finalizing(), Err(LifecycleError::NotFinalizing));
        assert_eq!(LifecycleError::NotFinalizing.http_status(), 409);
        assert!(!LifecycleError::NotFinalizing.to_string().is_empty());
        assert!(!coord.mark_exited());

        // 操作仍在：再次退出需要新守卫，不复用已消费的 guard-1。
        assert_eq!(
            coord.try_admit_exit(ExitSource::Tray),
            ExitAdmission::GuardPending {
                guard_id: "guard-2".to_string(),
                created: true,
            }
        );
        assert_eq!(coord.confirm_guard("guard-2", persist_ok), Ok(()));
        assert!(coord.mark_exited());
        assert_eq!(coord.phase(), LifecyclePhase::Exited);
        assert!(!coord.mark_exited());
        assert_eq!(coord.abort_finalizing(), Err(LifecycleError::NotFinalizing));
        assert_eq!(
            coord.try_admit_exit(ExitSource::Signal),
            ExitAdmission::Finalizing
        );
        assert_eq!(
            coord.exit_response("guard-2", true, persist_ok),
            Err(LifecycleError::InvalidGuardId)
        );
        assert_eq!(
            coord.close_response("prompt-1", CloseAction::Cancel, false, persist_ok),
            Err(LifecycleError::InvalidPromptId)
        );
    }

    #[test]
    fn stale_prompt_ids_are_rejected_without_side_effects() {
        let coord = LifecycleCoordinator::new();
        assert_eq!(
            coord.close_response("prompt-1", CloseAction::Cancel, false, persist_ok),
            Err(LifecycleError::InvalidPromptId)
        );
        assert_eq!(LifecycleError::InvalidPromptId.http_status(), 409);
        assert!(!LifecycleError::InvalidPromptId.to_string().is_empty());

        coord.request_main_close(MainCloseAction::Ask);
        assert_eq!(
            coord.close_response("prompt-99", CloseAction::Quit, true, || panic!("stale id")),
            Err(LifecycleError::InvalidPromptId)
        );
        assert_eq!(coord.phase(), LifecyclePhase::ClosePrompt);
        assert_eq!(coord.snapshot().prompt_id(), Some("prompt-1"));

        assert_eq!(
            coord.close_response("prompt-1", CloseAction::Cancel, true, || panic!(
                "cancel has no persist"
            )),
            Ok(CloseOutcome::Cancelled)
        );
        assert_eq!(coord.phase(), LifecyclePhase::Normal);
        // 取消后重放同一 id 与重放其它动作都无效。
        for action in [
            CloseAction::Cancel,
            CloseAction::Minimize,
            CloseAction::Quit,
        ] {
            assert_eq!(
                coord.close_response("prompt-1", action, false, persist_ok),
                Err(LifecycleError::InvalidPromptId)
            );
        }
        assert_eq!(coord.phase(), LifecyclePhase::Normal);

        // 守卫期旧 prompt 也无效。
        let _op = coord.begin_operation(upgrade_op("up")).unwrap();
        coord.try_admit_exit(ExitSource::Tray);
        assert_eq!(
            coord.close_response("prompt-1", CloseAction::Quit, true, || panic!("no prompt")),
            Err(LifecycleError::InvalidPromptId)
        );
        // 有效 prompt 与守卫冲突场景：已经在 GuardPending，prompt 已清除。
        assert_eq!(coord.phase(), LifecyclePhase::GuardPending);
    }

    #[test]
    fn snapshot_reflects_live_operation_progress_during_guard() {
        let coord = LifecycleCoordinator::new();
        let handle = coord
            .begin_operation(NewOperation::plugin_write("写入插件", "安装").with_progress(0, 4))
            .unwrap();
        let admission = coord.try_admit_exit(ExitSource::Menu);
        assert_eq!(admission.guard_id(), Some("guard-1"));
        let before = coord.snapshot().exit_guard.unwrap();
        assert_eq!(before.operations.len(), 1);
        assert_eq!(before.operations[0].kind, OperationKind::PluginWrite);
        assert_eq!(
            before.operations[0].status,
            crate::operations::OperationStatus::Running
        );
        assert_eq!(before.operations[0].completed, Some(0));
        assert_eq!(before.operations[0].total, Some(4));

        assert!(handle.update("安装 2/4", 2, 4));
        let during = coord.snapshot().exit_guard.unwrap();
        assert_eq!(during.id, "guard-1");
        assert_eq!(during.operations[0].detail, "安装 2/4");
        assert_eq!(during.operations[0].completed, Some(2));
        assert!(!coord.registry().is_upgrading());
        assert!(coord.registry().is_plugin_write_active());
        assert_eq!(coord.phase(), LifecyclePhase::GuardPending);

        // 人工从登记表移除后，守卫快照也不再包含它，但守卫仍待确认。
        drop(handle);
        let after = coord.snapshot().exit_guard.unwrap();
        assert!(after.operations.is_empty());
        assert_eq!(coord.phase(), LifecyclePhase::GuardPending);
    }

    #[test]
    fn snapshot_serialization_shape() {
        let coord = LifecycleCoordinator::new();
        let normal = serde_json::to_value(coord.snapshot()).unwrap();
        assert_eq!(
            normal,
            serde_json::json!({"phase": "normal", "closePrompt": null, "exitGuard": null})
        );

        coord.request_main_close(MainCloseAction::Ask);
        let prompt = serde_json::to_value(coord.snapshot()).unwrap();
        assert_eq!(
            prompt,
            serde_json::json!({
                "phase": "closePrompt",
                "closePrompt": {"id": "prompt-1"},
                "exitGuard": null
            })
        );

        let _op = coord
            .begin_operation(NewOperation::upgrade("升级启动器", "下载中"))
            .unwrap();
        coord.try_admit_exit(ExitSource::Tray);
        let guard = serde_json::to_value(coord.snapshot()).unwrap();
        assert_eq!(
            guard,
            serde_json::json!({
                "phase": "guardPending",
                "closePrompt": null,
                "exitGuard": {
                    "id": "guard-1",
                    "operations": [{
                        "id": "op-1",
                        "kind": "upgrade",
                        "title": "升级启动器",
                        "detail": "下载中",
                        "status": "running"
                    }]
                }
            })
        );
        let restored: LifecycleSnapshot = serde_json::from_value(guard).unwrap();
        assert_eq!(restored, coord.snapshot());

        coord.set_ui_available(false);
        let blocked = serde_json::to_value(coord.snapshot()).unwrap();
        assert_eq!(
            blocked["exitGuard"]["blockedReason"],
            serde_json::json!({"code": "blockedNoUi", "message": BLOCKED_NO_UI_MESSAGE})
        );

        coord.set_ui_available(true);
        coord.confirm_guard("guard-1", persist_ok).unwrap();
        let finalizing = serde_json::to_value(coord.snapshot()).unwrap();
        assert_eq!(
            finalizing,
            serde_json::json!({"phase": "finalizing", "closePrompt": null, "exitGuard": null})
        );
        assert!(coord.mark_exited());
        let exited = serde_json::to_value(coord.snapshot()).unwrap();
        assert_eq!(exited["phase"], "exited");

        // 错误状态码与显示文本可被上层直接使用。
        let errors = [
            LifecycleError::InvalidPromptId,
            LifecycleError::InvalidGuardId,
            LifecycleError::PersistFailed("x".into()),
            LifecycleError::NotFinalizing,
        ];
        assert_eq!(
            errors.iter().map(|e| e.http_status()).collect::<Vec<_>>(),
            vec![409, 409, 500, 409]
        );
        for err in &errors {
            assert!(!err.to_string().is_empty());
        }
        let _: &dyn std::error::Error = &errors[0];
    }

    #[test]
    fn concurrent_registration_and_exit_have_no_gap() {
        // 不变式：退出准入拿到的快照与置位在同一状态锁内。任一登记成功 ⇔ 它发生在守卫快照之前
        // 且必然出现在守卫 operations 中；Finalizing 时不可能有任何成功登记存活。
        for round in 0..25 {
            let coord = Arc::new(LifecycleCoordinator::new());
            let threads = 4usize;
            let per_thread = 8usize;
            let barrier = Arc::new(Barrier::new(threads + 1));
            let registered = Arc::new(AtomicUsize::new(0));
            let mut handles = Vec::new();
            for t in 0..threads {
                let coord = Arc::clone(&coord);
                let barrier = Arc::clone(&barrier);
                let registered = Arc::clone(&registered);
                handles.push(thread::spawn(move || {
                    let mut kept = Vec::new();
                    barrier.wait();
                    for i in 0..per_thread {
                        match coord.begin_operation(NewOperation::upgrade(format!("t{t}-{i}"), "d"))
                        {
                            Ok(handle) => {
                                registered.fetch_add(1, Ordering::SeqCst);
                                kept.push(handle);
                            }
                            Err(RegisterError::GuardPending | RegisterError::Finalizing) => {}
                            Err(other) => panic!("unexpected register error: {other:?}"),
                        }
                    }
                    kept
                }));
            }
            barrier.wait();
            // 退出线程与登记线程同时竞争状态锁。
            let admission = coord.try_admit_exit(ExitSource::Signal);
            let mut all_handles = Vec::new();
            for handle in handles {
                all_handles.extend(handle.join().unwrap());
            }
            let total = registered.load(Ordering::SeqCst);
            assert_eq!(total, all_handles.len());
            match admission {
                ExitAdmission::UpdateRestart { .. } => {
                    panic!(
                        "round {round}: ordinary exit admission without a committed update must not request UpdateRestart"
                    );
                }
                ExitAdmission::Finalizing => {
                    // 空表才允许直接收尾：不能有任何并发登记在其后“漏进”登记表。
                    assert_eq!(
                        total, 0,
                        "round {round}: registered {total} ops yet finalized"
                    );
                    assert_eq!(
                        coord.begin_operation(upgrade_op("x")).err(),
                        Some(RegisterError::Finalizing)
                    );
                    assert!(coord.mark_exited());
                }
                ExitAdmission::GuardPending { guard_id, created } => {
                    assert!(created);
                    let guard = coord.snapshot().exit_guard.expect("guard view");
                    assert_eq!(guard.id, guard_id);
                    // 所有成功登记都在守卫快照里，且登记表长度与成功次数一致。
                    assert_eq!(guard.operations.len(), total);
                    assert_eq!(coord.registry().len(), total);
                    // 守卫期任何新登记被拒。
                    assert_eq!(
                        coord.begin_operation(upgrade_op("late")).err(),
                        Some(RegisterError::GuardPending)
                    );
                    // 守卫不因句柄释放自动解除。
                    all_handles.clear();
                    assert_eq!(coord.phase(), LifecyclePhase::GuardPending);
                    assert_eq!(coord.snapshot().exit_guard.unwrap().operations.len(), 0);
                    assert_eq!(coord.cancel_guard(&guard_id), Ok(()));
                    let recovered = coord.begin_operation(upgrade_op("recovered")).unwrap();
                    drop(recovered);
                }
            }
            all_handles.clear();
        }
    }
}
