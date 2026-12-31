//! 进程管理、状态、日志广播与 URL 解析（核心运行时）。

use crate::args::{
    apply_dsh_process_isolation, command_preview, launch_spec, parse_version_output,
};
use crate::config::{CloseWindowAction, Config, normalize, save_config, validate};
use crate::hosttoken::HostToken;
use crate::lifecycle::{
    CloseAction, CloseOutcome, ClosePromptView, ExitAdmission, ExitGuardView, ExitResponseOutcome,
    LifecycleCoordinator, LifecycleError, MainCloseAction, MainCloseOutcome, OperationScope,
    ProcessControlPermit, RegisterError,
};
use crate::logbuf::{LogBuffer, LogLine, strip_ansi};
use crate::operations::{NewOperation, OperationHandle, OperationInfo};
use crate::retention::{self, ProcessIdentity, RetainedRecord};
use crate::runlog::{LogFollower, RunLogFile, backfill_and_follow, new_run_id, remove_log_file};
use crate::timefmt::now_rfc3339;
use crate::update::service::{
    LauncherUpdateSnapshot, UpdateActionError, UpdateBlockedReason, UpdateService,
};
use crate::upgrade::VersionsResponse;
use serde::{Deserialize, Serialize};
use std::fs::OpenOptions;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{broadcast, watch};

#[cfg(windows)]
mod winjob {
    use std::ffi::c_void;
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
        JobObjectExtendedLimitInformation, SetInformationJobObject, TerminateJobObject,
    };
    use windows_sys::Win32::System::Threading::{
        OpenProcess, PROCESS_SET_QUOTA, PROCESS_TERMINATE,
    };

    /// 拥有所有权的 Job Object 句柄；Drop 只关闭句柄，不终止作业内进程（保留 dsh 时语义）。
    pub struct JobHandle(HANDLE);

    // HANDLE 是裸指针，这里明确保证跨线程共享安全（仅通过 Win32 原子 API 使用）。
    unsafe impl Send for JobHandle {}
    unsafe impl Sync for JobHandle {}

    impl Drop for JobHandle {
        fn drop(&mut self) {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }

    impl JobHandle {
        /// 终止 Job 内的全部进程（cmd 及其派生的 node 等）。
        pub fn kill(&self) {
            unsafe {
                let _ = TerminateJobObject(self.0, 1);
            }
        }
    }

    /// 新建不带 `KILL_ON_JOB_CLOSE` 的 Job Object：关闭句柄不会杀掉正在运行的 dsh。
    pub fn create_job() -> Option<JobHandle> {
        unsafe {
            let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
            if job.is_null() {
                return None;
            }
            let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
            // 显式写入零限制位，确保绝不启用 JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE。
            // 停止时由 stop_process 显式调用 TerminateJobObject；保留时仅 CloseHandle。
            info.BasicLimitInformation.LimitFlags = 0;
            let ok = SetInformationJobObject(
                job,
                JobObjectExtendedLimitInformation,
                &info as *const _ as *const c_void,
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            );
            if ok == 0 {
                let _ = CloseHandle(job);
                return None;
            }
            Some(JobHandle(job))
        }
    }

    /// 把指定 pid 加入 Job；必须在 spawn 后尽快调用，之后由该进程派生的子进程会自动继承 Job。
    pub fn assign_pid(job: &JobHandle, pid: u32) -> bool {
        unsafe {
            let h = OpenProcess(PROCESS_SET_QUOTA | PROCESS_TERMINATE, 0, pid);
            if h.is_null() {
                return false;
            }
            let ok = AssignProcessToJobObject(job.0, h);
            let _ = CloseHandle(h);
            ok != 0
        }
    }
}

/// 运行状态（JSON 小写）。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RunState {
    Stopped,
    Starting,
    Running,
    Stopping,
    Error,
}

impl RunState {
    pub fn as_str(&self) -> &'static str {
        match self {
            RunState::Stopped => "stopped",
            RunState::Starting => "starting",
            RunState::Running => "running",
            RunState::Stopping => "stopping",
            RunState::Error => "error",
        }
    }
}

/// 升级状态。
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct UpgradeStatus {
    pub running: bool,
    pub target: Option<String>,
    pub phase: String,
    pub message: Option<String>,
    pub finished_at: Option<String>,
}

impl Default for UpgradeStatus {
    fn default() -> Self {
        Self {
            running: false,
            target: None,
            phase: "idle".to_string(),
            message: None,
            finished_at: None,
        }
    }
}

/// GET /api/status 的返回结构。
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Status {
    pub state: RunState,
    pub pid: Option<u32>,
    pub url: Option<String>,
    pub started_at: Option<String>,
    pub exit_code: Option<i32>,
    pub error: Option<String>,
    pub version: Option<String>,
    pub profile: String,
    pub config: Config,
    pub upgrading: bool,
    pub upgrade: UpgradeStatus,
    pub api_port: u16,
}

/// 广播事件（SSE 事件名：status / log / upgrade）。
#[derive(Clone, Debug)]
pub enum AppEvent {
    Status(Status),
    Log(LogLine),
    Upgrade(UpgradeStatus),
    WindowState(WindowState),
    /// 原生窗口宿主专用的显式显示请求；不对浏览器端 SSE 广播。
    HostShowRequested,
    /// 启动器更新检查/进度/结果变化的通知；详情凭宿主要求 GET 快照重新对账。
    LauncherUpdate,
}

/// 宿主主窗口可见性（与前端 `WindowVisibility` 一致）。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum WindowVisibility {
    #[default]
    Visible,
    HiddenToTray,
    Unavailable,
}

/// dsh 进程此刻的真实状态；关闭文案只能据此承诺保留。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WindowDshState {
    pub state: RunState,
    pub url: Option<String>,
}

/// `GET /api/window/state` 与 SSE `window-state` 的完整快照。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WindowState {
    pub visibility: WindowVisibility,
    pub close_prompt: Option<ClosePromptView>,
    pub exit_guard: Option<ExitGuardView>,
    pub effective_config: Config,
    pub dsh: WindowDshState,
}

/// 已登记操作的宿主 RAII 包装：持有句柄即占用退出守卫，销毁即注销并通知窗口状态。
/// 进度/内容更新会广播新的 `window-state`，供守卫列表刷新。
pub struct ActiveOperation {
    inner: std::sync::Weak<Inner>,
    operation: Option<OperationHandle>,
    scope: Arc<OperationScope>,
}

impl ActiveOperation {
    pub fn id(&self) -> &str {
        self.operation
            .as_ref()
            .expect("active operation handle")
            .id()
    }

    /// 该操作拥有的子进程/任务取消域。
    pub fn scope(&self) -> &Arc<OperationScope> {
        &self.scope
    }

    pub fn is_cancelled(&self) -> bool {
        self.scope.is_cancelled()
    }

    pub fn snapshot(&self) -> Option<OperationInfo> {
        self.operation.as_ref()?.snapshot()
    }

    fn notify_if(&self, updated: bool) -> bool {
        if updated && let Some(inner) = self.inner.upgrade() {
            inner.broadcast_window_state();
        }
        updated
    }

    pub fn update_detail(&self, detail: impl Into<String>) -> bool {
        let updated = self
            .operation
            .as_ref()
            .is_some_and(|op| op.update_detail(detail));
        self.notify_if(updated)
    }

    pub fn set_progress(&self, completed: u64, total: u64) -> bool {
        let updated = self
            .operation
            .as_ref()
            .is_some_and(|op| op.set_progress(completed, total));
        self.notify_if(updated)
    }

    pub fn update(&self, detail: impl Into<String>, completed: u64, total: u64) -> bool {
        let updated = self
            .operation
            .as_ref()
            .is_some_and(|op| op.update(detail, completed, total));
        self.notify_if(updated)
    }
}

impl Drop for ActiveOperation {
    fn drop(&mut self) {
        // 先注销登记，再广播移除后的守卫列表；panic 展开也走同一路径。
        let op_id = self.operation.as_ref().map(|op| op.id().to_string());
        let _ = self.operation.take();
        if let Some(inner) = self.inner.upgrade() {
            if let Some(op_id) = op_id {
                inner.lifecycle.release_operation_scope(&op_id, &self.scope);
            }
            // 正常完成时通常已无登记子进程；若失败路径留下存活子进程，取消并兜底清理。
            self.scope.cancel();
            if self.scope.has_tracked_children()
                && let Ok(handle) = tokio::runtime::Handle::try_current()
            {
                let scope = Arc::clone(&self.scope);
                handle.spawn(async move {
                    let _ = scope.cancel_and_terminate().await;
                });
            }
            inner.broadcast_window_state();
        }
    }
}

/// 业务错误（HTTP status code + 中文信息）。
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct StartError {
    pub code: u16,
    pub message: String,
}

impl StartError {
    pub fn new(code: u16, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

/// 进程内部状态。
#[derive(Clone, Debug)]
pub struct ProcessInfo {
    pub state: RunState,
    pub pid: Option<u32>,
    pub url: Option<String>,
    pub started_at: Option<String>,
    pub exit_code: Option<i32>,
    pub error: Option<String>,
    pub stop_requested: bool,
}

impl Default for ProcessInfo {
    fn default() -> Self {
        Self {
            state: RunState::Stopped,
            pid: None,
            url: None,
            started_at: None,
            exit_code: None,
            error: None,
            stop_requested: false,
        }
    }
}

/// 当前运行对象的来源；本模块只创建 managed，adopted 留给接管流程。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DshRunOrigin {
    Managed,
    Adopted,
}

/// 当前 dsh 运行对象快照：持久日志与进程组/Job、跟随位置和来源。
/// 日志路径为配置目录下 `runs/<runId>.log` 的绝对路径。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DshRun {
    pub run_id: String,
    pub pid: u32,
    pub identity: Option<ProcessIdentity>,
    pub url: Option<String>,
    pub started_at: String,
    pub log_path: PathBuf,
    pub origin: DshRunOrigin,
    /// POSIX 独立会话/进程组 id（setsid 后等于 pid）；Windows 为 None。
    pub process_group: Option<u32>,
    /// Windows 是否已成功把该进程树放入不带 KILL_ON_JOB_CLOSE 的 Job。
    pub job_assigned: bool,
    /// 跟随器最近一次 poll 后的读取位置（字节偏移）。
    pub log_position: u64,
}

/// 显式退出收尾的最终落点；由宿主在收到任一结果后负责其平台级退出动作。
#[derive(Clone, Debug, PartialEq, Eq)]
#[allow(clippy::large_enum_variant)]
pub enum ExitCompletion {
    /// keepDshOnExit=true：保留记录已原子落盘，dsh 未被发信号且仍在运行。
    Retained {
        record: RetainedRecord,
        record_path: PathBuf,
    },
    /// 未保留：dsh 已停止（或此前已无可终止进程），状态保留真实结果。
    Stopped { pid: Option<u32>, state: RunState },
}

/// 一次显式退出收尾的结果。Err 表示生命周期已恢复 Normal、宿主窗口需恢复，
/// 进程（若仍运行）绝未被误杀；可修正原因后重新发起退出。
#[derive(Clone, Debug)]
pub struct ExitReport {
    pub outcome: Result<ExitCompletion, String>,
    pub warnings: Vec<String>,
}

struct ExitFinalizeState {
    running: bool,
    receiver: Option<watch::Receiver<Option<ExitReport>>>,
    report: Option<ExitReport>,
}

/// CR-30：提交成功后旧退出的专用 UpdateRestart 槽，和普通退出收尾完全独立。
struct UpdateRestartState {
    running: bool,
    receiver: Option<watch::Receiver<Option<crate::update::restart::UpdateRestartReport>>>,
    report: Option<crate::update::restart::UpdateRestartReport>,
}

/// 宿主清理结果：Err 表示窗口线程未能确认完成清理（超时/失败），由调用方按路径处理：
/// 普通退出记录诊断后继续退出；专用 UpdateRestart 如实报告失败且不标记退出完成。
type ExitHostCleanup = Box<dyn FnOnce() -> Result<(), String> + Send + 'static>;

impl DshRun {
    /// 当前运行是否拥有独立进程组或 Job；用于停止整树时区分是否可按组发信号。
    pub fn is_group_isolated(&self) -> bool {
        self.process_group == Some(self.pid) || self.job_assigned
    }
}

/// 全局共享运行时（axum State 与后台线程共享）。
pub struct Inner {
    pub config_path: PathBuf,
    pub config: Mutex<Config>,
    pub logs: Mutex<LogBuffer>,
    pub events: broadcast::Sender<AppEvent>,
    pub proc_info: Mutex<ProcessInfo>,
    pub version: Mutex<Option<String>>,
    pub upgrade: Mutex<UpgradeStatus>,
    pub versions_cache: Mutex<Option<(u64, VersionsResponse)>>,
    pub api_port: u16,
    /// 外部 web/dist 覆盖目录；Some 且含 index.html 时优先于编译期内嵌前端。
    pub web_dist: Option<PathBuf>,
    /// 统一生命周期状态机；操作准入、退出守卫与窗口状态共享。
    pub lifecycle: Arc<LifecycleCoordinator>,
    /// 当前运行对象（状态停在 Starting/Running/Stopping 时存在）。
    run: Mutex<Option<DshRun>>,
    /// 仅注入主 WebView 的一次性宿主鉴权凭据（不进入 URL、日志或配置）。
    host_token: HostToken,
    /// 启动器自更新：每用户状态、检查调度与安装控制面的唯一内存权威。
    update_service: Arc<UpdateService>,
    window_visibility: Mutex<WindowVisibility>,
    /// 只串行化宿主可见性写入；observer 在协调器状态锁外同步广播。
    visibility_control_lock: Mutex<()>,
    /// 串行化 status/window-state 事件的快照与发送，保证同一事件流顺序。
    window_state_emit_lock: Mutex<()>,
    /// 串行化配置文件的保存与内存替换，供普通更新和退出记忆共用。
    config_write_lock: Mutex<()>,
    /// 显式退出收尾任务状态（每次 Finalizing 只运行一个）。
    exit_finalize: Mutex<ExitFinalizeState>,
    /// 收尾提交前执行的宿主清理（停 HTTP/托盘/窗口等），中止退出时不调用。
    exit_host_cleanup: Mutex<Option<ExitHostCleanup>>,
    /// 仅由已提交更新合并后的旧退出使用的专用收尾槽；不复用 exit_finalize。
    update_restart: Mutex<UpdateRestartState>,
    /// 当前 dsh 进程树所在的 Windows Job Object（停止/退出时终止整棵树）。
    #[cfg(windows)]
    pub job: Mutex<Option<winjob::JobHandle>>,
}

impl Inner {
    pub fn new(
        config_path: PathBuf,
        config: Config,
        api_port: u16,
        web_dist: Option<PathBuf>,
    ) -> Arc<Self> {
        Self::new_with_instance_id(config_path, config, api_port, web_dist, None)
    }

    /// 受监看启动使用：固定更新实例标识，使其与继承管道中已报告给监督者的标识一致。
    pub fn new_with_instance_id(
        config_path: PathBuf,
        config: Config,
        api_port: u16,
        web_dist: Option<PathBuf>,
        instance_id: Option<String>,
    ) -> Arc<Self> {
        let (events, _) = broadcast::channel(2048);
        let capacity = config.log_buffer_size;
        let lifecycle = Arc::new(LifecycleCoordinator::new());
        let host_token = HostToken::generate().expect("生成宿主鉴权凭据失败");
        let update_service = match instance_id {
            Some(instance_id) => UpdateService::new_with_instance_id(
                config_path.clone(),
                events.clone(),
                config.auto_check_launcher_updates,
                instance_id,
            ),
            None => UpdateService::new(
                config_path.clone(),
                events.clone(),
                config.auto_check_launcher_updates,
            ),
        };
        let inner = Arc::new(Self {
            config_path,
            config: Mutex::new(config),
            logs: Mutex::new(LogBuffer::new(capacity)),
            events,
            proc_info: Mutex::new(ProcessInfo::default()),
            version: Mutex::new(None),
            upgrade: Mutex::new(UpgradeStatus::default()),
            versions_cache: Mutex::new(None),
            api_port,
            web_dist,
            lifecycle: Arc::clone(&lifecycle),
            run: Mutex::new(None),
            host_token,
            update_service: Arc::clone(&update_service),
            window_visibility: Mutex::new(WindowVisibility::Visible),
            visibility_control_lock: Mutex::new(()),
            window_state_emit_lock: Mutex::new(()),
            config_write_lock: Mutex::new(()),
            exit_finalize: Mutex::new(ExitFinalizeState {
                running: false,
                receiver: None,
                report: None,
            }),
            exit_host_cleanup: Mutex::new(None),
            update_restart: Mutex::new(UpdateRestartState {
                running: false,
                receiver: None,
                report: None,
            }),
            #[cfg(windows)]
            job: Mutex::new(None),
        });
        let weak = Arc::downgrade(&inner);
        lifecycle.set_change_observer(move || {
            if let Some(inner) = weak.upgrade() {
                inner.broadcast_window_state();
            }
        });
        let weak_update = Arc::downgrade(&inner);
        update_service.set_log_sink(Arc::new(move |stream, message| {
            if let Some(inner) = weak_update.upgrade() {
                inner.add_log(stream, message);
            }
        }));
        update_service.attach_lifecycle(Arc::downgrade(&lifecycle));
        inner
    }

    /// 宿主凭据只供主 WebView 初始化脚本与受保护接口校验使用，调用方不得记录明文。
    pub fn host_token(&self) -> &HostToken {
        &self.host_token
    }

    /// 自更新控制面；只有组合根（cmd_serve）负责启动后台自动检查，库调用不联网。
    pub fn update_service(&self) -> &Arc<UpdateService> {
        &self.update_service
    }

    /// 启动器更新开始前的统一阻止原因；只读检查与快照不改变该状态。
    pub fn launcher_update_blocker(&self) -> Option<UpdateBlockedReason> {
        let runtime = self.status().state;
        self.lifecycle.launcher_update_blocker(runtime)
    }

    /// 统一启动器更新入口：在服务状态锁内验证候选并登记独立操作，登记失败不留状态。
    pub fn start_launcher_update(
        self: &Arc<Self>,
        version: &str,
        transaction_id: Option<&str>,
    ) -> Result<LauncherUpdateSnapshot, UpdateActionError> {
        let runtime = self.status().state;
        let lifecycle = Arc::clone(&self.lifecycle);
        let update = Arc::clone(&self.update_service);
        update.start_install_admitted(version, transaction_id, |transaction_id, version, total| {
            lifecycle
                .admit_launcher_update(
                    runtime,
                    NewOperation::launcher_update(
                        transaction_id,
                        version,
                        "starting",
                        "正在准备启动器更新",
                    )
                    .with_progress(0, total),
                )
                .map(Some)
        })
    }

    /// 完整启动器更新快照：服务数据加统一状态阻止原因，不触发任何网络或文件写入。
    pub fn launcher_update_snapshot(&self) -> LauncherUpdateSnapshot {
        let mut snapshot = self.update_service.snapshot();
        snapshot.blocked_reason = self.launcher_update_blocker();
        snapshot
    }

    /// 当前 dsh 运行对象快照；无运行进程（Stopped/Error 或启动前）时为 None。
    pub fn dsh_run(&self) -> Option<DshRun> {
        self.run.lock().unwrap().clone()
    }

    /// `dsh_run` 的语义别名，便于状态调用方按 current_* 命名读取。
    pub fn current_run(&self) -> Option<DshRun> {
        self.dsh_run()
    }

    pub fn window_visibility(&self) -> WindowVisibility {
        *self
            .window_visibility
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// 更新宿主页面状态并同步协调器的 `ui_available`；不可用时守卫记录 `BlockedNoUi`。
    /// 返回可见性/可用性是否有变化；实际迁移经 observer 或本方法广播一次 `window-state`。
    pub fn set_window_visibility(&self, visibility: WindowVisibility) -> bool {
        let _control = self
            .visibility_control_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let changed = {
            let mut current = self
                .window_visibility
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let changed = *current != visibility;
            *current = visibility;
            changed
        };
        let ui_changed = self
            .lifecycle
            .set_ui_available(visibility != WindowVisibility::Unavailable);
        // 可用性变化已由协调器 observer 广播；仅可见性变化时补一次。
        if changed && !ui_changed {
            self.broadcast_window_state();
        }
        changed || ui_changed
    }

    /// 当前窗口状态快照：生命周期提示/守卫、有效配置与 dsh 实际去留实况。
    pub fn window_state(&self) -> WindowState {
        let lifecycle = self.lifecycle.snapshot();
        let effective_config = self.current_config();
        let (state, url) = {
            let info = self.proc_info.lock().unwrap();
            (info.state, info.url.clone())
        };
        WindowState {
            visibility: self.window_visibility(),
            close_prompt: lifecycle.close_prompt,
            exit_guard: lifecycle.exit_guard,
            effective_config,
            dsh: WindowDshState { state, url },
        }
    }

    /// 广播完整窗口状态（供生命周期变化、操作进度/注销与可见性更新使用）。
    pub fn broadcast_window_state(&self) {
        let _emit = self
            .window_state_emit_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let state = self.window_state();
        let _ = self.events.send(AppEvent::WindowState(state));
    }

    /// 请求原生宿主显示/前置已有主窗口。与状态迁移广播不同，即使可见性已是
    /// `Visible` 也每次都投递，供宿主恢复被系统最小化或被其它窗口遮挡的窗口。
    /// 没有主窗口能力时不发送；本方法不改变可见性、配置或 dsh 状态。
    pub fn request_host_show(&self) -> bool {
        if self.window_visibility() == WindowVisibility::Unavailable {
            return false;
        }
        let _ = self.events.send(AppEvent::HostShowRequested);
        true
    }

    /// 当前配置快照。
    pub fn current_config(&self) -> Config {
        self.config.lock().unwrap().clone()
    }

    /// 当前状态快照（每次加锁单独获取，不嵌套加锁）。
    pub fn status(&self) -> Status {
        let info = self.proc_info.lock().unwrap().clone();
        let cfg = self.config.lock().unwrap().clone();
        let version = self.version.lock().unwrap().clone();
        let upgrade = self.upgrade.lock().unwrap().clone();
        Status {
            state: info.state,
            pid: info.pid,
            url: info.url,
            started_at: info.started_at,
            exit_code: info.exit_code,
            error: info.error,
            version,
            profile: cfg.profile.clone(),
            config: cfg,
            upgrading: upgrade.running,
            upgrade,
            api_port: self.api_port,
        }
    }

    /// 当前配置生成的命令预览。
    pub fn config_preview(&self) -> crate::args::CommandPreview {
        command_preview(&self.current_config())
    }

    /// 追加一条日志并广播 log 事件。
    pub fn add_log(&self, stream: &str, text: impl Into<String>) -> LogLine {
        let line = {
            let mut logs = self.logs.lock().unwrap();
            logs.push(now_rfc3339(), stream, text.into())
        };
        let _ = self.events.send(AppEvent::Log(line.clone()));
        line
    }

    /// 广播当前 status，并紧随同一事件流推送完整窗口状态。
    pub fn broadcast_status(&self) {
        let status = self.status();
        let _emit = self
            .window_state_emit_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let _ = self.events.send(AppEvent::Status(status));
        let window_state = self.window_state();
        let _ = self.events.send(AppEvent::WindowState(window_state));
    }

    /// 广播当前 upgrade 状态。
    pub fn broadcast_upgrade(&self) {
        let status = self.upgrade.lock().unwrap().clone();
        let _ = self.events.send(AppEvent::Upgrade(status));
    }

    pub fn upgrade_status(&self) -> UpgradeStatus {
        self.upgrade.lock().unwrap().clone()
    }

    /// PUT /api/config：规范化 → 校验 → 写盘 → 更新内存。
    /// 仅当正在运行的 dsh 的启动参数发生变化时才提示需要重启；窗口行为等热生效字段不误导。
    pub fn update_config(&self, cfg: Config) -> Result<Config, StartError> {
        let cfg = normalize(cfg);
        validate(&cfg).map_err(|m| StartError::new(400, m))?;
        let _write = self
            .config_write_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        save_config(&self.config_path, &cfg).map_err(|m| StartError::new(500, m))?;
        let was_running = {
            let info = self.proc_info.lock().unwrap();
            matches!(
                info.state,
                RunState::Starting | RunState::Running | RunState::Stopping
            )
        };
        let (launch_changed, auto_check_changed) = {
            let mut current = self.config.lock().unwrap();
            let old_auto_check = current.auto_check_launcher_updates;
            let changed = requires_dsh_restart(&current, &cfg);
            *current = cfg.clone();
            (changed, old_auto_check != cfg.auto_check_launcher_updates)
        };
        {
            let mut logs = self.logs.lock().unwrap();
            logs.set_capacity(cfg.log_buffer_size);
        }
        drop(_write);
        if was_running {
            if launch_changed {
                self.add_log(
                    "system",
                    "配置已更新；正在运行的 dsh 需要重启后才会应用新的启动配置",
                );
            } else {
                self.add_log("system", "配置已更新并保存；无需重启正在运行的 dsh");
            }
        }
        // 一次广播同时推送 status 与 window-state，避免窗口快照缺项或重复。
        self.broadcast_status();
        if auto_check_changed {
            self.update_service
                .configure_auto(cfg.auto_check_launcher_updates);
        }
        Ok(cfg)
    }

    /// 在 HTTP 服务启动和 autoStart 之前尝试接管上次保留的 dsh。
    ///
    /// 只有结构与配置绑定完整、平台进程身份完全匹配的保留记录才会被接管；
    /// 接管后直接呈 Running 并使用原 PID/URL/startedAt，不调用 `start_process`。
    /// 无效、已死或不匹配时只清理记录及其预期日志（绝不发信号），返回 false
    /// 让启动流程继续正常分支。本函数不扫描端口，也不按进程名或命令行猜测。
    pub fn adopt_retained_dsh(self: &Arc<Self>) -> bool {
        {
            let info = self.proc_info.lock().unwrap();
            if !matches!(info.state, RunState::Stopped | RunState::Error) {
                return false;
            }
        }

        // 启动时还没有受管运行对象：保留记录引用的日志会被保留，其余旧日志和
        // 上次中断留下的临时记录文件在接管/启动分支之前清理。
        self.cleanup_orphan_artifacts();

        let config_path = self.config_path.clone();
        let candidate = retention::inspect_retained_system(&config_path);
        let (record, observed) = match candidate {
            retention::RetainedCandidate::Absent => return false,
            retention::RetainedCandidate::Matched { record, observed } => (record, observed),
            retention::RetainedCandidate::Invalid { reason } => {
                self.discard_invalid_retained(&reason);
                return false;
            }
            retention::RetainedCandidate::Mismatched { record, .. } => {
                self.discard_unusable_retained(
                    &record,
                    &format!("PID {} 的进程身份与保留记录不匹配", record.pid),
                );
                return false;
            }
            retention::RetainedCandidate::Dead { record } => {
                self.discard_unusable_retained(
                    &record,
                    &format!("保留记录中的 PID {} 已不存在", record.pid),
                );
                return false;
            }
            retention::RetainedCandidate::Unverifiable { record, reason } => {
                self.discard_unusable_retained(
                    &record,
                    &format!("无法确认 PID {} 的进程身份：{reason}", record.pid),
                );
                return false;
            }
        };
        // 校验已通过；接管尾部（含日志回填与身份跟随）与更新交接共用，
        // 不改变普通冷启动 legacy 接管的行为。
        self.adopt_verified_dsh(record, observed)
    }

    /// 仅接管已经由更新交接规则核验的原 dsh：保留其 PID/URL/日志与跟随。
    /// 这里不清理或停止任何其它进程；失败只返回 false，由启动组合根决定保持 Stopped。
    pub(crate) fn adopt_verified_update_handoff(
        self: &Arc<Self>,
        record: RetainedRecord,
        observed: ProcessIdentity,
    ) -> bool {
        if !record.is_update() {
            self.add_log("system", "拒绝按更新交接接管非 update 用途的记录");
            return false;
        }
        if let Err(error) = record.validate_for_config(&self.config_path) {
            self.add_log("system", format!("拒绝不安全地接管更新交接：{error}"));
            return false;
        }
        {
            let info = self.proc_info.lock().unwrap();
            if !matches!(info.state, RunState::Stopped | RunState::Error) {
                return false;
            }
        }
        // 与普通保留接管一样只清理不属于此交接的旧运行产物；不触碰原 dsh。
        self.cleanup_orphan_artifacts();
        self.adopt_verified_dsh(record, observed)
    }

    /// 更新上下文下已拒绝但结构可读的记录：只清理记录及其预期日志，不发信号。
    pub(crate) fn discard_unusable_update_handoff(&self, record: &RetainedRecord, reason: &str) {
        self.discard_unusable_retained(record, reason);
    }

    /// 更新上下文下不可解析的交接：只尽力清理本配置目录的旧日志/记录/临时文件。
    pub(crate) fn discard_invalid_update_handoff(&self, reason: &str) {
        self.discard_invalid_retained(reason);
    }

    fn adopt_verified_dsh(
        self: &Arc<Self>,
        record: RetainedRecord,
        observed: ProcessIdentity,
    ) -> bool {
        let pid = record.pid;
        let run_id = record.run_id.clone();
        let url = record.url.clone();
        let started_at = record.started_at.clone();
        let log_path = PathBuf::from(&record.log_path);
        let capacity = self.current_config().log_buffer_size;
        // 先只读回填尾部完整行，并创建从该完整行边界开始的跟随器。
        let start = backfill_and_follow(&log_path, capacity);
        let follow_offset = start.follow_offset;

        #[cfg(unix)]
        let process_group = Some(pid);
        #[cfg(not(unix))]
        let process_group = None;
        let adopted_run = DshRun {
            run_id: run_id.clone(),
            pid,
            identity: Some(observed),
            url: Some(url.clone()),
            started_at: started_at.clone(),
            log_path,
            origin: DshRunOrigin::Adopted,
            process_group,
            // Windows 旧 Job 句柄无法跨进程恢复；不能声称 job_assigned。
            job_assigned: false,
            log_position: follow_offset,
        };

        {
            let mut info = self.proc_info.lock().unwrap();
            if !matches!(info.state, RunState::Stopped | RunState::Error) {
                return false;
            }
            info.state = RunState::Running;
            info.pid = Some(pid);
            info.url = Some(url.clone());
            info.started_at = Some(started_at.clone());
            info.exit_code = None;
            info.error = None;
            info.stop_requested = false;
            *self.run.lock().unwrap() = Some(adopted_run);
        }

        self.add_log(
            "system",
            format!("已接管保留的 dsh（PID {pid}，runId {run_id}）：{url}"),
        );
        let warnings = start.warnings;
        let lines = start.lines;
        for warning in warnings {
            self.add_log("system", format!("运行日志回填警告：{warning}"));
        }
        // 回填的旧行只进入内存环，不重新解析 URL 覆盖保留记录里已验证的 URL。
        for line in lines {
            if let Some(text) = normalize_run_log_line(&line) {
                self.add_log(RUN_LOG_STREAM, text);
            }
        }
        self.broadcast_status();

        let follower = start.follower;
        let inner = Arc::clone(self);
        std::thread::spawn(move || {
            monitor_adopted_dsh(inner, pid, &run_id, follower);
        });
        true
    }

    /// Invalid 记录没有可信的 RetainedRecord，只能尽力从原始 JSON 取合法 runId，
    /// 在配置目录自己的 runs/ 下删除对应旧日志，再删记录和本进程清理过的临时文件。
    fn discard_invalid_retained(&self, reason: &str) {
        self.add_log(
            "system",
            format!("未接管保留的 dsh：{reason}；清理旧记录和本启动器负责的旧日志，不会向任何进程发送信号"),
        );
        let config_path = self.config_path.clone();
        let run_id = std::fs::read(retention::record_path(&config_path))
            .ok()
            .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
            .and_then(|value| {
                value
                    .get("runId")
                    .and_then(|value| value.as_str())
                    .map(str::to_owned)
            });
        if let Some(run_id) = run_id
            && let Err(error) = remove_log_file(&config_path, &run_id)
        {
            self.add_log("system", format!("清理无效保留记录的旧日志失败：{error}"));
        }
        if let Err(error) = retention::delete_record(&config_path) {
            self.add_log("system", format!("清理无效保留记录失败：{error}"));
        }
        if let Err(error) = retention::cleanup_stale_tmp(&config_path) {
            self.add_log("system", format!("清理保留记录临时文件失败：{error}"));
        }
    }

    fn discard_unusable_retained(&self, record: &RetainedRecord, reason: &str) {
        self.add_log(
            "system",
            format!("未接管保留的 dsh：{reason}；只清理旧记录及其运行日志，不会向该进程发送信号"),
        );
        if let Err(error) = retention::delete_record_and_log(&self.config_path, record) {
            self.add_log("system", format!("清理保留记录失败：{error}"));
        }
    }

    /// 启动 dsh。冲突/升级中返回 409，配置无效返回 400；spawn 失败返回 200（state=error）Status。
    pub fn start_process(self: &Arc<Self>) -> Result<Status, StartError> {
        let control = self
            .lifecycle
            .acquire_process_control()
            .map_err(|error| StartError::new(error.http_status(), error.message()))?;
        let upgrade_guard = {
            let upgrade = self.upgrade.lock().unwrap();
            if upgrade.running {
                return Err(StartError::new(
                    409,
                    "dsh 升级进行中，暂不能启动 dsh，请等待升级完成",
                ));
            }
            upgrade
        };
        self.start_process_with_guard(Some(upgrade_guard), &control)
    }

    /// 仅供升级任务在停止旧 dsh 后自动恢复/重启时调用。升级状态此时仍为 running，
    /// 对外 API/CLI 的 start/restart 继续被拦截，直到升级任务完成。
    pub(crate) fn start_process_for_upgrade(self: &Arc<Self>) -> Result<Status, StartError> {
        let control = self
            .lifecycle
            .acquire_process_control()
            .map_err(|error| StartError::new(error.http_status(), error.message()))?;
        self.start_process_with_guard(None, &control)
    }

    /// 可选 upgrade 守卫：对外启动时持有到 spawn 与状态提交完成，
    /// 防止升级在检查状态后、真正 spawn 前插入；必须早于日志/广播释放。
    /// 可选 upgrade 守卫：对外启动时持有到 spawn 与状态提交完成，
    /// 防止升级在检查状态后、真正 spawn 前插入；必须早于日志/广播释放。
    fn start_process_with_guard(
        self: &Arc<Self>,
        upgrade_guard: Option<std::sync::MutexGuard<'_, UpgradeStatus>>,
        _control: &ProcessControlPermit,
    ) -> Result<Status, StartError> {
        let cfg = normalize(self.current_config());
        validate(&cfg).map_err(|m| StartError::new(400, m))?;
        let preview = command_preview(&cfg);
        let spec = launch_spec(&preview.program, &preview.args);

        let mut cmd = Command::new(&spec.program);
        crate::args::apply_std_launch(&mut cmd, &spec);
        // 只给 dsh 主进程设置独立会话/进程组（POSIX setsid / Windows 新进程组）。
        apply_dsh_process_isolation(&mut cmd);
        // Windows：先挂起创建，取得 PID 并加入 Job 后才恢复执行，消除可被停止/退出漏掉的窗口。
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            // creation_flags 是替换窗口设置：这里明确带上隔离标志，不能只写挂起标志而覆盖它们。
            cmd.creation_flags(
                crate::args::CREATE_NO_WINDOW
                    | crate::args::CREATE_NEW_PROCESS_GROUP
                    | crate::wintree::CREATE_SUSPENDED,
            );
        }
        cmd.stdin(Stdio::null());

        let mut info = self.proc_info.lock().unwrap();
        match info.state {
            RunState::Starting | RunState::Running => {
                return Err(StartError::new(409, "dsh 已经在运行"));
            }
            RunState::Stopping => {
                return Err(StartError::new(409, "dsh 正在停止中，请稍后再试"));
            }
            RunState::Stopped | RunState::Error => {}
        }

        // 在 spawn 前创建持久日志：失败则进入 Error，绝不退回匿名管道。
        let run_id = new_run_id();
        let log_setup = (|| -> Result<(RunLogFile, std::fs::File, std::fs::File), String> {
            let log = RunLogFile::create(&self.config_path, &run_id)?;
            let stdout = log
                .writer()
                .map_err(|err| format!("复制运行日志 stdout 写句柄失败：{err}"))?;
            let stderr = log
                .writer()
                .map_err(|err| format!("复制运行日志 stderr 写句柄失败：{err}"))?;
            Ok((log, stdout, stderr))
        })();
        let (run_log, stdout_writer, stderr_writer) = match log_setup {
            Ok(parts) => parts,
            Err(err) => {
                let msg = format!("无法创建 dsh 持久运行日志：{err}");
                info.state = RunState::Error;
                info.pid = None;
                info.url = None;
                info.started_at = None;
                info.exit_code = None;
                info.error = Some(msg.clone());
                info.stop_requested = false;
                *self.run.lock().unwrap() = None;
                drop(info);
                drop(upgrade_guard);
                let _ = remove_log_file(&self.config_path, &run_id);
                self.add_log("system", format!("启动失败：{msg}"));
                self.broadcast_status();
                return Ok(self.status());
            }
        };
        let log_path = run_log.path().to_path_buf();
        // stdout 与 stderr 共享同一个持久日志写句柄（不是跟随器读取的匿名管道）。
        cmd.stdout(Stdio::from(stdout_writer));
        cmd.stderr(Stdio::from(stderr_writer));

        let spawn_result = cmd.spawn();
        // spawn 尝试结束后立刻关掉父进程侧写句柄；子进程继续持有自己的副本。
        drop(cmd);
        match spawn_result {
            Ok(mut child) => {
                let pid = child.id();
                let started_at = now_rfc3339();
                #[cfg(not(windows))]
                let job_assigned = false;
                // Windows：子进程以挂起态创建。先创建并分配无 KILL_ON_JOB_CLOSE 的 Job，
                // 成功后再恢复线程；任何一步失败都不暴露半启动、未隔离的 dsh。
                #[cfg(windows)]
                let job = {
                    let setup = (|| -> Result<winjob::JobHandle, String> {
                        let job = winjob::create_job()
                            .ok_or_else(|| "无法创建 Windows Job Object".to_string())?;
                        if !winjob::assign_pid(&job, pid) {
                            return Err(format!("无法把 dsh（PID {pid}）加入 Windows Job Object"));
                        }
                        if let Err(error) = crate::wintree::resume_suspended_process(pid) {
                            job.kill();
                            return Err(format!("恢复挂起的 dsh（PID {pid}）失败：{error}"));
                        }
                        Ok(job)
                    })();
                    match setup {
                        Ok(job) => job,
                        Err(message) => {
                            let _ = child.kill();
                            drop(child);
                            info.state = RunState::Error;
                            info.pid = None;
                            info.url = None;
                            info.started_at = None;
                            info.exit_code = None;
                            info.error = Some(message.clone());
                            info.stop_requested = false;
                            drop(info);
                            drop(upgrade_guard);
                            drop(run_log);
                            let _ = remove_log_file(&self.config_path, &run_id);
                            self.add_log("system", format!("启动失败：{message}"));
                            self.broadcast_status();
                            return Ok(self.status());
                        }
                    }
                };
                #[cfg(windows)]
                let job_assigned = true;
                #[cfg(windows)]
                {
                    let mut slot = self.job.lock().unwrap();
                    if let Some(old) = slot.take() {
                        old.kill();
                    }
                    *slot = Some(job);
                }
                #[cfg(unix)]
                let process_group = Some(pid);
                #[cfg(not(unix))]
                let process_group = None;
                // 身份仅作当前运行元数据；后续保留提交前仍须由平台重新校验。
                let identity = crate::retention::read_process_identity(pid).ok();

                info.state = RunState::Starting;
                info.pid = Some(pid);
                info.url = None;
                info.started_at = Some(started_at.clone());
                info.exit_code = None;
                info.error = None;
                info.stop_requested = false;
                *self.run.lock().unwrap() = Some(DshRun {
                    run_id: run_id.clone(),
                    pid,
                    identity,
                    url: None,
                    started_at,
                    log_path: log_path.clone(),
                    origin: DshRunOrigin::Managed,
                    process_group,
                    job_assigned,
                    log_position: 0,
                });
                drop(info);
                drop(upgrade_guard);
                // 父进程的写句柄已交给子进程；自己只读跟随同一日志路径。
                drop(run_log);

                self.add_log(
                    "system",
                    format!("正在启动 dsh（PID {}）：{}", pid, preview.command_line),
                );
                self.broadcast_status();

                let (follow_stop_tx, follow_stop_rx) = std::sync::mpsc::channel::<()>();
                let (follow_done_tx, follow_done_rx) = std::sync::mpsc::channel::<()>();
                let inner_follow = Arc::clone(self);
                let follow_path = log_path.clone();
                let follow_run_id = run_id.clone();
                std::thread::spawn(move || {
                    follow_persistent_log(
                        inner_follow,
                        pid,
                        &follow_run_id,
                        &follow_path,
                        &follow_stop_rx,
                    );
                    let _ = follow_done_tx.send(());
                });
                let inner_wait = Arc::clone(self);
                std::thread::spawn(move || {
                    let status = child.wait();
                    // 子进程退出后通知跟随器把文件尾部完整行读完再收敛；
                    // 最多等 500ms，不让日志跟随阻塞停止/状态收敛。
                    let _ = follow_stop_tx.send(());
                    let _ = follow_done_rx.recv_timeout(Duration::from_millis(500));
                    finish_process(&inner_wait, pid, status);
                });
                Ok(self.status())
            }
            Err(e) => {
                let msg = format!("无法启动 dsh（{}）：{}", preview.program, e);
                info.state = RunState::Error;
                info.pid = None;
                info.url = None;
                info.started_at = None;
                info.exit_code = None;
                info.error = Some(msg.clone());
                info.stop_requested = false;
                *self.run.lock().unwrap() = None;
                drop(info);
                drop(upgrade_guard);
                drop(run_log);
                // dsh 未启动：清掉本次空日志，不留下无主 runs 文件。
                let _ = remove_log_file(&self.config_path, &run_id);
                self.add_log("system", format!("启动失败：{msg}"));
                self.broadcast_status();
                Ok(self.status())
            }
        }
    }

    /// 停止 dsh：显式终止其独立进程组（POSIX）或 Job（Windows），最多等待 5s。
    /// 这是用户停止/重启/操作前停止共用的入口，永不触发启动器退出或写保留记录。
    pub async fn stop_process(self: &Arc<Self>) -> Status {
        let Ok(control) = self.lifecycle.acquire_process_control() else {
            return self.status();
        };
        self.stop_process_permitted(control).await
    }

    /// 用户控制面停止：被统一准入拒绝时返回 409，不改写 dsh 状态或错误字段。
    pub async fn stop_process_request(self: &Arc<Self>) -> Result<Status, StartError> {
        let control = self
            .lifecycle
            .acquire_process_control()
            .map_err(|error| StartError::new(error.http_status(), error.message()))?;
        Ok(self.stop_process_permitted(control).await)
    }

    async fn stop_process_permitted(self: &Arc<Self>, _control: ProcessControlPermit) -> Status {
        if let Err(error) = self.stop_process_checked_permitted(&_control).await {
            let changed = {
                let mut info = self.proc_info.lock().unwrap();
                let already_reported = info.error.as_deref() == Some(error.as_str());
                if !already_reported {
                    info.error = Some(error.clone());
                }
                !already_reported
            };
            if changed {
                self.add_log("system", format!("停止 dsh 失败：{error}"));
                self.broadcast_status();
            }
        }
        self.status()
    }

    /// 停止 dsh 并返回可判定的失败：超时/仍存活，或已停止进程的旧保留记录删除失败。
    async fn stop_process_checked(self: &Arc<Self>) -> Result<(), String> {
        let _control = self
            .lifecycle
            .acquire_process_control()
            .map_err(|error| error.message().to_string())?;
        self.stop_process_checked_permitted(&_control).await
    }

    async fn stop_process_checked_permitted(
        self: &Arc<Self>,
        _control: &ProcessControlPermit,
    ) -> Result<(), String> {
        let (pid, managed_run) = {
            let mut info = self.proc_info.lock().unwrap();
            let pid = match info.state {
                RunState::Starting | RunState::Running => {
                    info.state = RunState::Stopping;
                    info.stop_requested = true;
                    info.pid
                }
                RunState::Stopping => info.pid,
                // 超时后可能停留在 Error 且仍保留真实 PID；再次 stop 允许重试。
                RunState::Error if info.pid.is_some() => {
                    info.state = RunState::Stopping;
                    info.stop_requested = true;
                    info.pid
                }
                RunState::Stopped | RunState::Error => {
                    drop(info);
                    return Ok(());
                }
            };
            // 与 PID 在同一把状态锁内固定本次要清理的运行对象，避免 waiter/monitor
            // 刚清掉 run 后只剩旧记录或旧日志无主。
            let managed_run = pid.and_then(|pid| {
                self.run
                    .lock()
                    .unwrap()
                    .clone()
                    .filter(|run| run.pid == pid)
            });
            (pid, managed_run)
        };
        self.broadcast_status();

        match pid {
            Some(pid) => {
                self.add_log("system", format!("正在停止 dsh（PID {}）…", pid));
                #[cfg(unix)]
                let process_group = managed_run.as_ref().and_then(|run| run.process_group);
                // POSIX：向本次运行所在的独立进程组发 SIGTERM，覆盖 dsh 的子进程树。
                #[cfg(unix)]
                {
                    kill_process_tree(pid, process_group).await;
                }
                // Windows：受管 dsh 由自己的 Job 终止；接管来的（或没有 Job 的）进程
                // 必须先按 OS 身份核验，再持句柄终止验证过的后代树，绝不按孤立 PID 裸 taskkill。
                #[cfg(windows)]
                let windows_job = {
                    let job = if managed_run.as_ref().is_some_and(|run| run.job_assigned) {
                        self.job.lock().unwrap().take()
                    } else {
                        None
                    };
                    if let Some(job) = job {
                        job.kill();
                        Some(job)
                    } else {
                        None
                    }
                };
                #[cfg(windows)]
                if windows_job.is_none() {
                    let failure = match managed_run
                        .as_ref()
                        .and_then(|run| run.identity.clone())
                        .filter(|identity| identity.is_complete())
                    {
                        None => Some("无法验证 dsh 进程身份，未终止任何进程".to_string()),
                        Some(identity) => {
                            match tokio::task::spawn_blocking(move || {
                                crate::wintree::terminate_verified(pid, &identity, "dsh")
                            })
                            .await
                            {
                                Ok(Ok(())) => None,
                                Ok(Err(error)) => Some(error),
                                Err(error) => Some(format!("终止 dsh 任务异常：{error}")),
                            }
                        }
                    };
                    if let Some(error) = failure {
                        let mut info = self.proc_info.lock().unwrap();
                        info.state = RunState::Error;
                        info.error = Some(error.clone());
                        drop(info);
                        self.add_log("system", format!("停止 dsh 失败：{error}"));
                        self.broadcast_status();
                        return Err(error);
                    }
                }
                let overall_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
                // 2) 等待 wait 线程收敛（finish_process 不被读线程 join 阻塞，正常在几十毫秒内完成）。
                let first_deadline = tokio::time::Instant::now() + Duration::from_millis(1200);
                loop {
                    {
                        let info = self.proc_info.lock().unwrap();
                        if info.pid != Some(pid) {
                            break;
                        }
                    }
                    if tokio::time::Instant::now() >= first_deadline {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                // 3) POSIX 再设一次兜底；Windows 的 Job/已核验句柄终止已处理，不按 PID 裸杀。
                let still_alive = { self.proc_info.lock().unwrap().pid == Some(pid) };
                if still_alive {
                    #[cfg(unix)]
                    kill_process_tree(pid, process_group).await;
                    #[cfg(windows)]
                    if let Some(job) = windows_job.as_ref() {
                        job.kill();
                    }
                }
                loop {
                    {
                        let info = self.proc_info.lock().unwrap();
                        if info.pid != Some(pid) {
                            break;
                        }
                    }
                    if tokio::time::Instant::now() >= overall_deadline {
                        let mut info = self.proc_info.lock().unwrap();
                        if info.pid == Some(pid) {
                            // 进程可能仍存活：不得清掉 PID/URL/运行对象来伪装 Stopped，
                            // 保留 stop_requested 让 wait 线程稍后收敛时能如实记为 Stopped。
                            info.state = RunState::Error;
                            info.error = Some("停止 dsh 超时（进程可能仍在运行）".to_string());
                            drop(info);
                            #[cfg(windows)]
                            {
                                if let Some(job) = windows_job.as_ref() {
                                    job.kill();
                                }
                            }
                            self.add_log("system", "停止 dsh 超时（进程可能仍在运行）");
                            self.broadcast_status();
                        }
                        return Err("停止 dsh 超时（进程可能仍在运行）".to_string());
                    }
                    tokio::time::sleep(Duration::from_millis(25)).await;
                }
                // 等待线程/monitor 已把 PID 清掉：现在可安全清理属于本次运行的记录与日志。
                // 仅删除能证明归属本运行对象的记录，不误删其它仍存活 dsh 的记录。
                let cleanup_result = match managed_run.as_ref() {
                    Some(run) => self.cleanup_run_artifacts(run),
                    None => Ok(()),
                };
                self.cleanup_orphan_artifacts();
                cleanup_result?;
                Ok(())
            }
            None => {
                let mut info = self.proc_info.lock().unwrap();
                if info.state == RunState::Stopping {
                    info.state = RunState::Stopped;
                    info.stop_requested = false;
                }
                drop(info);
                self.broadcast_status();
                Ok(())
            }
        }
    }

    /// 删除确实指向本受管运行对象的旧保留记录；不存在或属于其它进程则不动。
    fn clear_owned_retained_record(&self, managed_run: Option<&DshRun>) -> Result<(), String> {
        let record = match retention::load_record(&self.config_path) {
            Ok(Some(record)) => record,
            Ok(None) => return Ok(()),
            Err(error) => {
                // 非法/不可读记录无法证明归属：若它占着保留记录路径，删除失败需如实报告。
                return retention::delete_record(&self.config_path)
                    .map_err(|del| format!("清理旧保留记录失败：{error}；{del}"));
            }
        };
        let belongs_to_current_run = managed_run.is_some_and(|run| {
            record.pid == run.pid
                && record.run_id == run.run_id
                && run
                    .identity
                    .as_ref()
                    .is_some_and(|identity| record.identity.matches(identity))
        });
        if belongs_to_current_run {
            retention::delete_record(&self.config_path)
                .map_err(|error| format!("删除旧保留记录失败：{error}"))?;
        }
        Ok(())
    }

    /// 清理已停止运行对象自己的持久日志：先删可证明归属的保留记录，再删该 run 的日志。
    /// 记录删除失败时不删仍被它引用的日志；日志缺失视为已清理。
    fn cleanup_run_artifacts(&self, run: &DshRun) -> Result<(), String> {
        self.clear_owned_retained_record(Some(run))?;
        remove_log_file(&self.config_path, &run.run_id)
    }

    /// 清理 runs/ 下既不被当前运行对象、也不被保留记录引用的旧日志。
    fn cleanup_unreferenced_run_logs(&self) -> Result<Vec<PathBuf>, String> {
        let mut keep = Vec::new();
        if let Some(run) = self.dsh_run() {
            keep.push(run.log_path);
        }
        if let Ok(Some(record)) = retention::load_record(&self.config_path) {
            keep.push(PathBuf::from(record.log_path));
        }
        prune_run_logs(&self.config_path, &keep)
    }

    /// 尽力清理陈旧临时文件与无引用旧日志；失败只记诊断，不影响当前运行对象。
    fn cleanup_orphan_artifacts(&self) {
        match self.cleanup_unreferenced_run_logs() {
            Ok(removed) if !removed.is_empty() => {
                self.add_log(
                    "system",
                    format!("已清理 {} 个不再被管理的旧运行日志", removed.len()),
                );
            }
            Ok(_) => {}
            Err(error) => {
                self.add_log("system", format!("清理无引用运行日志失败：{error}"));
            }
        }
        if let Err(error) = retention::cleanup_stale_tmp(&self.config_path) {
            self.add_log("system", format!("清理保留记录临时文件失败：{error}"));
        }
    }

    /// 登记收尾提交前要调用一次的宿主清理（停止 HTTP/托盘/窗口等）。
    pub fn set_exit_host_cleanup<F>(&self, cleanup: F)
    where
        F: FnOnce() -> Result<(), String> + Send + 'static,
    {
        *self.exit_host_cleanup.lock().unwrap() = Some(Box::new(cleanup));
    }

    /// CR-30：提交成功后由宿主退出入口驱动专用 UpdateRestart。只有提交已发布并把
    /// 旧退出合并到 RestartRequested 才启动；它只消费一次宿主清理并标记专用退出完成，
    /// 不调用普通退出收尾、不改 dsh、不取消更新。重复/重入返回同一轮结果通道。
    pub fn start_update_restart(
        self: &Arc<Self>,
    ) -> Option<watch::Receiver<Option<crate::update::restart::UpdateRestartReport>>> {
        use crate::lifecycle::UpdateRestartStart;
        // CR-31：先持有专用结果槽锁再向协调器认领。Started 的驱动者会在同一槽锁内
        // 建好本轮 watch 通道后才释放，因此并发的 InProgress/Exited 调用者不可能
        // 观察到“已认领但 receiver 尚为 None”的窗口；CLI 轮询拿不到 None 也就不会
        // 在下一 tick 把同一轮认领当成漏领，更不会重复启动第二个驱动者。
        let mut slot = self.update_restart.lock().unwrap();
        match self.lifecycle.begin_update_restart() {
            UpdateRestartStart::Started { transaction_id } => {
                if slot.running {
                    return slot.receiver.clone();
                }
                let (tx, rx) = watch::channel(None);
                slot.running = true;
                slot.report = None;
                slot.receiver = Some(rx.clone());
                drop(slot);
                let inner = Arc::clone(self);
                tokio::spawn(async move {
                    let cleanup = inner.exit_host_cleanup.lock().unwrap().take();
                    let report = crate::update::restart::perform_update_restart(
                        &inner.lifecycle,
                        &transaction_id,
                        || match cleanup {
                            Some(cleanup) => cleanup(),
                            None => Ok(()),
                        },
                    );
                    {
                        let mut slot = inner.update_restart.lock().unwrap();
                        slot.running = false;
                        slot.report = Some(report.clone());
                    }
                    let _ = tx.send(Some(report));
                });
                Some(rx)
            }
            UpdateRestartStart::InProgress | UpdateRestartStart::Exited => slot.receiver.clone(),
            UpdateRestartStart::NotRequested => None,
        }
    }

    /// 最近一次专用 UpdateRestart 结果；尚未启动或仍在执行为 None。
    pub fn update_restart_report(&self) -> Option<crate::update::restart::UpdateRestartReport> {
        self.update_restart.lock().unwrap().report.clone()
    }

    /// 等待当前/最近一轮专用 UpdateRestart；不会启动普通退出收尾。
    pub async fn wait_update_restart(&self) -> Option<crate::update::restart::UpdateRestartReport> {
        let mut receiver = self.update_restart.lock().unwrap().receiver.clone()?;
        let value = receiver.wait_for(|value| value.is_some()).await.ok()?;
        value.clone()
    }

    /// 实际服务提交入口（生产默认端口）：交接/事务准备 -> 真实监督者持锁确认 -> 同锁发布。
    pub async fn commit_prepared_update(
        &self,
        transaction_id: &str,
        target_version: &str,
    ) -> Result<crate::lifecycle::UpdateCommitLease, crate::update::service::UpdateActionError>
    {
        self.update_service
            .commit_prepared_update(transaction_id, target_version)
            .await
    }

    /// 可注入端口提交入口：与生产路径共用同一服务/生命周期/事务接线。
    pub async fn commit_prepared_update_with_ports(
        &self,
        transaction_id: &str,
        target_version: &str,
        preparation: Arc<dyn crate::update::commit::UpdateCommitPreparation>,
        supervisor: Arc<dyn crate::update::commit::UpdateCommitSupervisor>,
    ) -> Result<crate::lifecycle::UpdateCommitLease, crate::update::service::UpdateActionError>
    {
        self.update_service
            .commit_prepared_update_with_ports(
                transaction_id,
                target_version,
                preparation,
                supervisor,
            )
            .await
    }

    /// 启动显式退出收尾（仅在确认守卫/显式退出准入把生命周期置为 Finalizing 后由宿主调用）。
    /// 同一轮收尾只启动一个任务，返回同一条结果通道；非 Finalizing 阶段返回 None。
    pub fn start_exit_finalization(
        self: &Arc<Self>,
    ) -> Option<watch::Receiver<Option<ExitReport>>> {
        // 提交成功后的旧退出只能走专用 UpdateRestart；即使有迟到的 Finalizing 驱动也不得
        // 启动普通收尾去取消更新/保留或停止 dsh/产生第二 finalization。
        if self
            .lifecycle
            .update_commit_view()
            .is_some_and(|view| view.is_committed())
        {
            return None;
        }
        let phase = self.lifecycle.snapshot().phase;
        let mut slot = self.exit_finalize.lock().unwrap();
        if slot.running {
            return slot.receiver.clone();
        }
        if phase == crate::lifecycle::LifecyclePhase::Exited {
            return slot.receiver.clone();
        }
        if phase != crate::lifecycle::LifecyclePhase::Finalizing {
            return None;
        }
        let (tx, rx) = watch::channel(None);
        slot.running = true;
        slot.report = None;
        slot.receiver = Some(rx.clone());
        drop(slot);

        let inner = Arc::clone(self);
        tokio::spawn(async move {
            let report = inner.run_exit_finalization().await;
            {
                let mut slot = inner.exit_finalize.lock().unwrap();
                slot.running = false;
                slot.report = Some(report.clone());
            }
            let _ = tx.send(Some(report));
        });
        Some(rx)
    }

    /// 最近一次收尾结果（正在收尾或尚未启动时为 None）。
    pub fn exit_report(&self) -> Option<ExitReport> {
        self.exit_finalize.lock().unwrap().report.clone()
    }

    /// 等待当前/最近一轮收尾结果；通道被关闭且无结果时返回 None。
    pub async fn wait_exit_finalization(&self) -> Option<ExitReport> {
        let mut receiver = self.exit_finalize.lock().unwrap().receiver.clone()?;
        let value = receiver.wait_for(|value| value.is_some()).await.ok()?;
        value.clone()
    }

    async fn run_exit_finalization(self: &Arc<Self>) -> ExitReport {
        let mut warnings = Vec::new();
        // CR-30：若退出确认时更新只处于待监督者确认的准备态（AwaitingAck），尚未发布不可取消。
        // 先等待同一提交决定收口：提交回锁看到 Finalizing 会拒绝、先将监督者终止并清预备态；
        // 在此之前绝不执行取消更新/停留 dsh/宿主义务清理或 mark_exited，避免旧进程先消失
        // 让仍未被回滚的监督者抢到切换窗口。已 Committed 则普通收尾让位并返回失败，不重复收尾。
        loop {
            match self.lifecycle.update_commit_view() {
                Some(view) if view.stage == crate::lifecycle::UpdateCommitStage::AwaitingAck => {
                    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                }
                Some(view) if view.is_committed() => {
                    return ExitReport {
                        outcome: Err("更新已提交为不可取消，普通退出收尾不再执行".to_string()),
                        warnings,
                    };
                }
                _ => break,
            }
        }
        let outcome = match self.finalize_exit_once(&mut warnings).await {
            Ok(completion) => {
                let cleanup = self.exit_host_cleanup.lock().unwrap().take();
                if let Some(cleanup) = cleanup
                    && let Err(error) = cleanup()
                {
                    // 普通退出沿用既有语义：宿主清理失败只留诊断，不阻塞最终化。
                    self.add_log("system", format!("宿主清理失败，继续退出：{error}"));
                }
                if self.lifecycle.mark_exited() {
                    Ok(completion)
                } else {
                    Err("退出收尾状态已变化，无法标记退出完成".to_string())
                }
            }
            Err(error) => {
                // 中止退出只发生在不可逆清理之前/报告失败时；恢复 Normal，已消费守卫不恢复。
                let _ = self.lifecycle.abort_finalizing();
                Err(error)
            }
        };
        ExitReport { outcome, warnings }
    }

    async fn finalize_exit_once(
        self: &Arc<Self>,
        warnings: &mut Vec<String>,
    ) -> Result<ExitCompletion, String> {
        // 0) 退出确认先取消仍可取消的启动器更新：必须等安装端口确认任务停止/清理，
        //    并已写入提交前中止结果，才允许继续普通操作清理与 dsh 停/留。端口未确认、
        //    更新已不可取消或结果无法落盘时直接中止退出，不碰 dsh，也不错误释放更新登记。
        if let Err(error) = self
            .update_service
            .cancel_for_exit(crate::update::guard::EXIT_CANCEL_REASON)
            .await
        {
            return Err(format!("取消启动器更新失败，退出已中止：{}", error.message));
        }

        // 1) 取消活动操作任务并终止它们拥有的外部子进程树；不等业务操作自然完成。
        let notes = self.lifecycle.cancel_and_terminate_operations().await?;
        warnings.extend(notes);

        // 2) 重读生效配置与真实 dsh 状态（进程锁内取同一份快照，避免半旧半新）。
        let cfg = self.current_config();
        let (state, pid, url) = {
            let info = self.proc_info.lock().unwrap();
            (info.state, info.pid, info.url.clone())
        };
        let run = self
            .run
            .lock()
            .unwrap()
            .clone()
            .filter(|run| Some(run.pid) == pid);

        let completion = match url {
            Some(url) if cfg.keep_dsh_on_exit && state == RunState::Running => {
                self.retain_live_dsh(pid, &url, run.as_ref())?
            }
            _ => {
                let prior_pid = pid;
                self.stop_process_checked().await?;
                let after = self.status();
                if after.pid.is_some() {
                    return Err(format!(
                        "dsh 尚未停止（PID {}），无法完成退出",
                        after.pid.unwrap_or_default()
                    ));
                }
                ExitCompletion::Stopped {
                    pid: prior_pid,
                    state: after.state,
                }
            }
        };

        // 3) 清理本次启动器收尾遗留的临时文件；失败只作为诊断，不推翻已确认的进程结论。
        if let Err(error) = retention::cleanup_stale_tmp(&self.config_path) {
            warnings.push(format!("清理临时保留记录失败：{error}"));
        }
        // 收尾后保留记录（若有）仍引用其日志；其余无人引用的旧日志可以清理。
        if let Err(error) = self.cleanup_unreferenced_run_logs() {
            warnings.push(format!("清理无引用旧运行日志失败：{error}"));
        }
        Ok(completion)
    }

    /// 保留分支：只验证并原子落盘记录，绝不向 dsh 发信号；任一步失败都中止退出、保持 dsh 运行。
    fn retain_live_dsh(
        &self,
        pid: Option<u32>,
        url: &str,
        run: Option<&DshRun>,
    ) -> Result<ExitCompletion, String> {
        let pid = pid.ok_or_else(|| "缺少 dsh PID，无法保留".to_string())?;
        let run = run.ok_or_else(|| "缺少与 PID 匹配的运行对象，无法保留".to_string())?;
        if !run.is_group_isolated() && run.origin != DshRunOrigin::Adopted {
            return Err("当前 dsh 没有独立进程组/Job，无法保证脱离启动器后继续运行".to_string());
        }
        let identity = retention::read_process_identity(pid)
            .map_err(|error| format!("无法读取 dsh 进程身份：{error}"))?;
        let known = run
            .identity
            .as_ref()
            .ok_or_else(|| "启动时未记录 dsh 进程身份，无法验证保留目标".to_string())?;
        if !identity.is_complete() || !identity.matches(known) {
            return Err(format!("dsh 进程身份校验失败（PID {}）", pid));
        }
        // 验证持久日志仍可追加写入；不截断、不写内容，也不干扰正在运行进程的重定向。
        OpenOptions::new()
            .append(true)
            .open(&run.log_path)
            .map_err(|error| {
                format!("dsh 持久运行日志不可写 {}：{error}", run.log_path.display())
            })?;
        let record = RetainedRecord::new_retained(
            &self.config_path,
            &run.run_id,
            pid,
            identity,
            url,
            run.started_at.clone(),
        )?;
        record.validate_for_config(&self.config_path)?;
        if Path::new(&record.log_path) != run.log_path.as_path() {
            return Err(format!(
                "当前运行日志 {} 与配置目录约定路径 {} 不一致，拒绝保留",
                run.log_path.display(),
                record.log_path
            ));
        }
        let record_path = retention::save_record(&self.config_path, &record)?;
        Ok(ExitCompletion::Retained {
            record,
            record_path,
        })
    }

    /// 重启：先停后启；升级进行中直接拒绝，避免误停正在升级的 dsh。
    pub async fn restart_process(self: &Arc<Self>) -> Result<Status, StartError> {
        let control = self
            .lifecycle
            .acquire_process_control()
            .map_err(|error| StartError::new(error.http_status(), error.message()))?;
        if self.upgrade.lock().unwrap().running {
            return Err(StartError::new(
                409,
                "dsh 升级进行中，暂不能重启 dsh，请等待升级完成",
            ));
        }
        self.stop_process_checked_permitted(&control)
            .await
            .map_err(|error| {
                StartError::new(500, format!("无法停止旧 dsh，未启动新的 dsh：{error}"))
            })?;
        let upgrade_guard = {
            let upgrade = self.upgrade.lock().unwrap();
            if upgrade.running {
                return Err(StartError::new(
                    409,
                    "dsh 升级进行中，暂不能重启 dsh，请等待升级完成",
                ));
            }
            upgrade
        };
        self.start_process_with_guard(Some(upgrade_guard), &control)
    }

    /// 登记活动操作；返回 RAII 句柄。被退出守卫/收尾拒绝时不留下登记。
    pub fn begin_operation(
        self: &Arc<Self>,
        spec: NewOperation,
    ) -> Result<ActiveOperation, RegisterError> {
        let (operation, scope) = self.lifecycle.begin_operation_scoped(spec)?;
        Ok(ActiveOperation {
            inner: Arc::downgrade(self),
            operation: Some(operation),
            scope,
        })
    }

    /// 持久化关闭窗口记忆（不广播/不调用协调器，由协调器在状态锁内调用）。
    fn persist_close_window_action(&self, action: CloseWindowAction) -> Result<(), String> {
        let _write = self
            .config_write_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut candidate = self.current_config();
        candidate.close_window_action = action;
        let candidate = normalize(candidate);
        validate(&candidate)?;
        save_config(&self.config_path, &candidate)?;
        // 只有原子保存成功后才替换内存配置；失败时保留原配置和原生命周期状态。
        let mut current = self.config.lock().unwrap();
        *current = candidate;
        Ok(())
    }

    /// 主窗口普通关闭：委托统一生命周期协调器，由 observer 推送弹框/守卫变化。
    pub fn request_main_close(&self, action: MainCloseAction) -> MainCloseOutcome {
        let outcome = self.lifecycle.request_main_close(action);
        // 重复的关闭请求复用同一弹框；无状态变化不会广播，仍须显式要求宿主聚焦主窗口。
        if matches!(&outcome, MainCloseOutcome::Prompt { created: false, .. }) {
            let _ = self.request_host_show();
        }
        outcome
    }

    /// 显式退出准入（托盘/菜单/快捷键/信号/策略退出）。
    pub fn try_admit_exit(&self, source: crate::lifecycle::ExitSource) -> ExitAdmission {
        let admission = self.lifecycle.try_admit_exit(source);
        // 已有守卫时再次退出只合并到同一弹框，不再广播状态；仍须聚焦已有守卫。
        if matches!(
            &admission,
            ExitAdmission::GuardPending { created: false, .. }
        ) {
            let _ = self.request_host_show();
        }
        admission
    }

    /// 关闭弹框响应；最小化/退出且勾选记住时才落盘对应选择。
    pub fn close_response(
        &self,
        prompt_id: &str,
        action: CloseAction,
        remember: bool,
    ) -> Result<CloseOutcome, LifecycleError> {
        self.lifecycle
            .close_response(prompt_id, action, remember, || match action {
                CloseAction::Cancel => Ok(()),
                CloseAction::Minimize => {
                    self.persist_close_window_action(CloseWindowAction::Minimize)
                }
                CloseAction::Quit => self.persist_close_window_action(CloseWindowAction::Quit),
            })
    }

    pub fn cancel_guard(&self, guard_id: &str) -> Result<(), LifecycleError> {
        self.lifecycle.cancel_guard(guard_id)
    }

    /// 确认待处理守卫（一次性 id）；来自关闭弹框的 rememberQuit 在此刻落盘。
    pub fn confirm_guard(&self, guard_id: &str) -> Result<(), LifecycleError> {
        self.lifecycle.confirm_guard(guard_id, || {
            self.persist_close_window_action(CloseWindowAction::Quit)
        })
    }

    /// 退出确认弹框响应。
    pub fn exit_response(
        &self,
        guard_id: &str,
        confirm: bool,
    ) -> Result<ExitResponseOutcome, LifecycleError> {
        self.lifecycle.exit_response(guard_id, confirm, || {
            self.persist_close_window_action(CloseWindowAction::Quit)
        })
    }

    pub fn abort_finalizing(&self) -> Result<(), LifecycleError> {
        self.lifecycle.abort_finalizing()
    }

    pub fn mark_exited(&self) -> bool {
        self.lifecycle.mark_exited()
    }

    /// 异步刷新 dsh 版本（dsh --version），失败置 null。
    pub async fn refresh_version(self: &Arc<Self>) {
        let cfg = normalize(self.current_config());
        let preview = command_preview(&cfg);
        let args = vec!["--version".to_string()];
        let version = match crate::runner::run_capture(
            &preview.program,
            &args,
            Duration::from_secs(10),
        )
        .await
        {
            Ok(out) if out.success => {
                parse_version_output(&out.stdout).or_else(|| parse_version_output(&out.stderr))
            }
            _ => None,
        };
        {
            let mut v = self.version.lock().unwrap();
            *v = version;
        }
        self.broadcast_status();
    }
}

/// 正在运行的 dsh 是否需要重启才能应用新旧配置的差异（只比较启动子进程相关字段）。
fn requires_dsh_restart(old: &Config, new: &Config) -> bool {
    old.profile != new.profile
        || old.dsh_path != new.dsh_path
        || old.host != new.host
        || old.port != new.port
        || old.no_open != new.no_open
        || old.public_url != new.public_url
        || old.trusted_hosts != new.trusted_hosts
        || old.tls_cert != new.tls_cert
        || old.tls_key != new.tls_key
        || old.extra_args != new.extra_args
}

const RUN_LOG_POLL_INTERVAL: Duration = Duration::from_millis(20);
/// stdout/stderr 合写同一个持久文件，没有可靠的逐行来源；日志环沿用 stdout 流标签，
/// 保持既有 UI 过滤与导出兼容。合并流里的所有完整行都按同一标签广播。
const RUN_LOG_STREAM: &str = "stdout";

fn update_run_log_position(inner: &Inner, pid: u32, run_id: &str, position: u64) {
    let mut slot = inner.run.lock().unwrap();
    if let Some(run) = slot.as_mut()
        && run.pid == pid
        && run.run_id == run_id
    {
        run.log_position = position;
    }
}

/// 持续跟随只读日志：每轮按块读完，再短暂等待；收到停止信号（子进程已退出）
/// 后做最后一次排空，把退出前写入的完整行送回日志环/SSE。
fn follow_persistent_log(
    inner: Arc<Inner>,
    pid: u32,
    run_id: &str,
    path: &std::path::Path,
    stop_rx: &std::sync::mpsc::Receiver<()>,
) {
    let mut follower = LogFollower::from_start(path);
    loop {
        drain_followed_log(&inner, pid, run_id, &mut follower);
        match stop_rx.recv_timeout(RUN_LOG_POLL_INTERVAL) {
            Ok(()) | Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                drain_followed_log(&inner, pid, run_id, &mut follower);
                break;
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
        }
    }
}

/// 接管场景没有子进程 waiter：一边跟随新增日志，一边按保留记录里已校验的
/// 进程身份探活。进程消失或 PID 被复用时只收敛状态并清理，绝不发送信号。
fn monitor_adopted_dsh(inner: Arc<Inner>, pid: u32, run_id: &str, mut follower: LogFollower) {
    let mut inaccessible_reported = false;
    while let Some(run) = inner
        .dsh_run()
        .filter(|run| run.pid == pid && run.run_id == run_id)
    {
        let Some(identity) = run.identity.clone() else {
            inner.add_log(
                "system",
                format!("无法监测接管的 dsh（PID {pid}）：缺少已校验的进程身份"),
            );
            break;
        };
        drain_followed_log(&inner, pid, run_id, &mut follower);
        // drain 可能触发 URL 更新；若期间运行对象已被停止/替换，立刻退出。
        if inner
            .dsh_run()
            .is_none_or(|run| run.pid != pid || run.run_id != run_id)
        {
            break;
        }
        match retention::read_process_identity(pid) {
            Ok(observed) if observed.matches(&identity) => {
                inaccessible_reported = false;
                std::thread::sleep(RUN_LOG_POLL_INTERVAL);
            }
            Ok(_) => {
                // PID 还在但已不是接管时的进程（PID 复用）：当作原进程已退出，不发信号。
                drain_followed_log(&inner, pid, run_id, &mut follower);
                finish_adopted_dsh(&inner, pid, run_id);
                break;
            }
            Err(retention::ProcessObserveError::NotFound) => {
                drain_followed_log(&inner, pid, run_id, &mut follower);
                finish_adopted_dsh(&inner, pid, run_id);
                break;
            }
            Err(retention::ProcessObserveError::Inaccessible(reason)) => {
                if !inaccessible_reported {
                    inner.add_log(
                        "system",
                        format!("无法确认接管 dsh（PID {pid}）是否存活：{reason}"),
                    );
                    inaccessible_reported = true;
                }
                std::thread::sleep(RUN_LOG_POLL_INTERVAL);
            }
        }
    }
}

/// 接管的 dsh 自行退出（或已被停止）后的收敛：Stopped、不伪造 exitCode，
/// 清理属于它的保留记录和持久日志，并条件清掉仍指向该 run 的运行对象。
fn finish_adopted_dsh(inner: &Arc<Inner>, pid: u32, run_id: &str) {
    let (run, stopped_by_user) = {
        let mut info = inner.proc_info.lock().unwrap();
        if info.pid != Some(pid) {
            return;
        }
        let run = {
            let slot = inner.run.lock().unwrap();
            slot.as_ref()
                .filter(|run| run.pid == pid && run.run_id == run_id)
                .cloned()
        };
        let Some(run) = run else {
            return;
        };
        let stopped_by_user = info.stop_requested;
        info.state = RunState::Stopped;
        info.pid = None;
        info.url = None;
        info.started_at = None;
        info.exit_code = None;
        info.error = None;
        info.stop_requested = false;
        (run, stopped_by_user)
    };

    let cleanup_result = inner.cleanup_run_artifacts(&run);
    {
        let mut slot = inner.run.lock().unwrap();
        if slot
            .as_ref()
            .is_some_and(|run| run.pid == pid && run.run_id == run_id)
        {
            *slot = None;
        }
    }
    if let Err(error) = cleanup_result {
        inner.add_log("system", format!("清理已退出 dsh 的记录/日志失败：{error}"));
    }
    inner.cleanup_orphan_artifacts();
    if stopped_by_user {
        inner.add_log("system", format!("接管的 dsh 已停止（PID {pid}）"));
    } else {
        inner.add_log(
            "system",
            format!("接管的 dsh 已退出（PID {pid}），状态已更新为 stopped"),
        );
    }
    inner.broadcast_status();
}

fn normalize_run_log_line(line: &str) -> Option<String> {
    let no_eol = line.trim_end_matches(['\r', '\n']);
    let cleaned = strip_ansi(no_eol);
    let text = cleaned.trim_end().to_string();
    (!text.is_empty()).then_some(text)
}

fn drain_followed_log(inner: &Arc<Inner>, pid: u32, run_id: &str, follower: &mut LogFollower) {
    loop {
        let batch = follower.poll();
        for warning in batch.warnings {
            inner.add_log("system", format!("运行日志跟随警告：{warning}"));
        }
        for line in batch.lines {
            let Some(text) = normalize_run_log_line(&line) else {
                continue;
            };
            inner.add_log(RUN_LOG_STREAM, text.clone());
            if let Some(url) = extract_url(&text) {
                update_url(inner, pid, url);
            }
        }
        update_run_log_position(inner, pid, run_id, follower.position());
        if !batch.has_more {
            break;
        }
    }
}

/// 从一行输出中解析 DSH Web URL（`dsh web:\s*(https?://\S+)`，去尾随标点）。
pub fn extract_url(line: &str) -> Option<String> {
    let cleaned = strip_ansi(line);
    let marker = "dsh web:";
    let idx = cleaned.find(marker)?;
    let rest = cleaned[idx + marker.len()..].trim_start();
    if !(rest.starts_with("http://") || rest.starts_with("https://")) {
        return None;
    }
    let token: String = rest.chars().take_while(|c| !c.is_whitespace()).collect();
    let url = token.trim_end_matches(|c: char| {
        matches!(
            c,
            '.' | ','
                | ';'
                | ':'
                | '!'
                | '?'
                | ')'
                | ']'
                | '}'
                | '>'
                | '"'
                | '\''
                | '。'
                | '，'
                | '；'
                | '：'
                | '！'
                | '？'
                | '）'
                | '】'
                | '》'
                | '」'
                | '』'
        )
    });
    if url.starts_with("http://") && url.len() > "http://".len() {
        return Some(url.to_string());
    }
    if url.starts_with("https://") && url.len() > "https://".len() {
        return Some(url.to_string());
    }
    None
}

/// 检测到 URL 后更新状态为 running 并广播。
fn update_url(inner: &Arc<Inner>, pid: u32, url: String) {
    let changed = {
        let mut info = inner.proc_info.lock().unwrap();
        if info.pid != Some(pid) {
            return;
        }
        if info.state != RunState::Starting && info.state != RunState::Running {
            return;
        }
        let changed = info.state != RunState::Running || info.url.as_deref() != Some(url.as_str());
        info.url = Some(url.clone());
        info.state = RunState::Running;
        info.error = None;
        {
            let mut slot = inner.run.lock().unwrap();
            if let Some(run) = slot.as_mut()
                && run.pid == pid
            {
                run.url = Some(url.clone());
                // spawn 后、exec 前立即观察可能拿到启动器/解释器切换前的身份。
                // dsh 打印 URL 说明真实进程已就绪，此时刷新为稳定身份，供保留/在线 stop 校验。
                // 接管的身份来自已验证的保留记录，绝不能被 PID 复用后的新进程覆盖。
                if run.origin == DshRunOrigin::Managed
                    && let Ok(identity) = crate::retention::read_process_identity(pid)
                    && identity.is_complete()
                {
                    run.identity = Some(identity);
                }
            }
        }
        changed
    };
    if changed {
        inner.add_log("system", format!("dsh 已就绪：{}", url));
        inner.broadcast_status();
    }
}

/// 子进程退出后的状态收敛。
fn finish_process(
    inner: &Arc<Inner>,
    pid: u32,
    exit_status: std::io::Result<std::process::ExitStatus>,
) {
    let code = match &exit_status {
        Ok(s) => s.code(),
        Err(_) => None,
    };
    let message;
    {
        let mut info = inner.proc_info.lock().unwrap();
        if info.pid != Some(pid) {
            return;
        }
        let stopped_by_user = info.stop_requested;
        let had_url = info.url.is_some();
        info.pid = None;
        info.url = None;
        info.started_at = None;
        info.exit_code = code;
        info.stop_requested = false;
        if stopped_by_user {
            info.state = RunState::Stopped;
            info.error = None;
            message = format!(
                "dsh 已停止（退出码 {}）",
                code.map(|c| c.to_string())
                    .unwrap_or_else(|| "未知".to_string())
            );
        } else {
            info.state = RunState::Error;
            let msg = match (code, had_url) {
                (Some(c), true) => format!("dsh 进程已退出（退出码 {}）", c),
                (Some(c), false) => {
                    format!("dsh 进程意外退出（退出码 {}），未输出 DSH Web URL", c)
                }
                (None, true) => "dsh 进程被终止".to_string(),
                (None, false) => "dsh 进程意外终止，未输出 DSH Web URL".to_string(),
            };
            info.error = Some(msg.clone());
            message = msg;
        }
    }
    let run = {
        let mut slot = inner.run.lock().unwrap();
        if slot.as_ref().is_some_and(|run| run.pid == pid) {
            slot.take()
        } else {
            None
        }
    };
    // 进程已退出：显式清理 Job 内可能遗留的子孙；关闭句柄本身不具终止语义。
    #[cfg(windows)]
    {
        let job = inner.job.lock().unwrap().take();
        if let Some(job) = job {
            job.kill();
            drop(job);
        }
    }
    let cleanup_result = match run.as_ref() {
        Some(run) => inner.cleanup_run_artifacts(run),
        None => Ok(()),
    };
    if let Err(error) = cleanup_result {
        inner.add_log("system", format!("清理已退出 dsh 的记录/日志失败：{error}"));
    }
    inner.cleanup_orphan_artifacts();
    inner.add_log("system", message);
    inner.broadcast_status();
}

/// 终止 dsh 进程树：仅 POSIX 使用，对独立进程组发 SIGTERM（不误伤启动器所在组）。
/// Windows 的所有停止路径改走经 OS 身份核验的进程句柄/Job Object，不再按 PID 调 taskkill。
#[cfg(unix)]
async fn kill_process_tree(pid: u32, process_group: Option<u32>) {
    #[cfg(unix)]
    {
        unsafe extern "C" {
            #[link_name = "kill"]
            fn sys_kill(pid: i32, sig: i32) -> i32;
            fn getpgrp() -> i32;
        }
        let own_group = unsafe { getpgrp() };
        // 只接受已经落在本次运行专属进程组里的信息；目标绝不等于启动器自己的组。
        let target = match process_group {
            Some(pgid) => match i32::try_from(pgid) {
                Ok(group) if group > 0 && group != own_group => -group,
                _ => match i32::try_from(pid) {
                    Ok(pid_i) => pid_i,
                    Err(_) => return,
                },
            },
            None => match i32::try_from(pid) {
                Ok(pid_i) => pid_i,
                Err(_) => return,
            },
        };
        // SIGTERM = 15；直接发信号不依赖额外 shell/kill 子进程。
        let _ = unsafe { sys_kill(target, 15) };
    }
}

/// 删除 `<configDir>/runs/` 下合法命名但不再被当前运行或保留记录引用的旧日志。
/// 只处理 `*.log` 普通文件；未知文件、目录、仍在引用的路径均保留。
fn prune_run_logs(config_path: &Path, keep: &[PathBuf]) -> Result<Vec<PathBuf>, String> {
    let runs_dir = retention::config_dir(config_path).join("runs");
    let entries = match std::fs::read_dir(&runs_dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => {
            return Err(format!(
                "读取运行日志目录 {} 失败：{error}",
                runs_dir.display()
            ));
        }
    };
    let mut removed = Vec::new();
    let mut errors = Vec::new();
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                errors.push(format!("读取运行日志目录项失败：{error}"));
                continue;
            }
        };
        let path = entry.path();
        if !matches!(entry.file_type(), Ok(kind) if kind.is_file()) {
            continue;
        }
        let Some(file_name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        let Some(run_id) = file_name.strip_suffix(".log") else {
            continue;
        };
        if crate::runlog::validate_run_id(run_id).is_err() {
            continue;
        }
        if keep.iter().any(|keep_path| keep_path == &path) {
            continue;
        }
        match std::fs::remove_file(&path) {
            Ok(()) => removed.push(path),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                errors.push(format!("删除旧运行日志 {} 失败：{error}", path.display()));
            }
        }
    }
    if errors.is_empty() {
        Ok(removed)
    } else {
        Err(errors.join("；"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extract_url_plain_and_with_ansi() {
        assert_eq!(
            extract_url("dsh web: http://127.0.0.1:54321/?token=abc"),
            Some("http://127.0.0.1:54321/?token=abc".to_string())
        );
        assert_eq!(
            extract_url("\x1b[32mdsh web:\x1b[0m https://example.com/x?y=1"),
            Some("https://example.com/x?y=1".to_string())
        );
        assert_eq!(
            extract_url("some prefix dsh web: https://a.b/c"),
            Some("https://a.b/c".to_string())
        );
    }

    #[test]
    fn extract_url_trims_trailing_punctuation() {
        assert_eq!(
            extract_url("dsh web: http://127.0.0.1:8080/."),
            Some("http://127.0.0.1:8080/".to_string())
        );
        assert_eq!(
            extract_url("dsh web: http://127.0.0.1:8080/,"),
            Some("http://127.0.0.1:8080/".to_string())
        );
        assert_eq!(
            extract_url("dsh web: http://127.0.0.1:8080/?token=abc）。"),
            Some("http://127.0.0.1:8080/?token=abc".to_string())
        );
        assert_eq!(
            extract_url("dsh web: http://127.0.0.1:8080/)"),
            Some("http://127.0.0.1:8080/".to_string())
        );
    }

    #[test]
    fn extract_url_rejects_non_urls() {
        assert_eq!(extract_url("dsh web: listening on 127.0.0.1"), None);
        assert_eq!(extract_url("hello world"), None);
        assert_eq!(extract_url("dsh web: ftp://x/y"), None);
        assert_eq!(extract_url("dsh web: http://"), None);
        assert_eq!(extract_url("dsh web:"), None);
    }

    #[test]
    fn run_state_serializes_lowercase() {
        assert_eq!(
            serde_json::to_string(&RunState::Stopped).unwrap(),
            "\"stopped\""
        );
        assert_eq!(
            serde_json::to_string(&RunState::Starting).unwrap(),
            "\"starting\""
        );
        assert_eq!(
            serde_json::to_string(&RunState::Running).unwrap(),
            "\"running\""
        );
        assert_eq!(
            serde_json::to_string(&RunState::Stopping).unwrap(),
            "\"stopping\""
        );
        assert_eq!(
            serde_json::to_string(&RunState::Error).unwrap(),
            "\"error\""
        );
        assert_eq!(RunState::Running.as_str(), "running");
    }

    #[test]
    fn status_serializes_contract_fields() {
        let inner = Inner::new(PathBuf::from("unused.json"), Config::default(), 17800, None);
        let st = inner.status();
        let v = serde_json::to_value(&st).unwrap();
        for k in [
            "state",
            "pid",
            "url",
            "startedAt",
            "exitCode",
            "error",
            "version",
            "profile",
            "config",
            "upgrading",
            "upgrade",
            "apiPort",
        ] {
            assert!(v.get(k).is_some(), "missing status key {k}");
        }
        assert_eq!(v["state"], "stopped");
        assert_eq!(v["profile"], "web");
        assert_eq!(v["apiPort"], 17800);
        assert_eq!(v["upgrading"], false);
        let up = &v["upgrade"];
        for k in ["running", "target", "phase", "message", "finishedAt"] {
            assert!(up.get(k).is_some(), "missing upgrade key {k}");
        }
        assert_eq!(up["phase"], "idle");
    }

    #[test]
    fn add_log_broadcasts_log_event() {
        let inner = Inner::new(PathBuf::from("unused.json"), Config::default(), 17800, None);
        let mut rx = inner.events.subscribe();
        inner.add_log("system", "hello");
        match rx.try_recv().unwrap() {
            AppEvent::Log(l) => {
                assert_eq!(l.seq, 1);
                assert_eq!(l.stream, "system");
                assert_eq!(l.text, "hello");
                assert!(l.ts.ends_with('Z'));
            }
            other => panic!("unexpected event: {other:?}"),
        }
    }

    #[test]
    fn host_show_request_is_explicit_when_already_visible_and_skipped_when_unavailable() {
        let inner = Inner::new(
            PathBuf::from("unused-host-show.json"),
            Config::default(),
            0,
            None,
        );
        let mut rx = inner.events.subscribe();
        while rx.try_recv().is_ok() {}

        // 主窗口已 Visible 时，重复的显式请求仍要逐次广播，不能被状态去重吞掉。
        assert!(inner.request_host_show());
        assert!(matches!(
            rx.try_recv().unwrap(),
            AppEvent::HostShowRequested
        ));
        assert_eq!(inner.window_state().visibility, WindowVisibility::Visible);
        assert!(inner.request_host_show());
        assert!(matches!(
            rx.try_recv().unwrap(),
            AppEvent::HostShowRequested
        ));

        inner.set_window_visibility(WindowVisibility::Unavailable);
        while rx.try_recv().is_ok() {}
        assert!(!inner.request_host_show(), "没有主窗口时不得发显示请求");
        assert!(rx.try_recv().is_err(), "不可用窗口不得广播显示事件");
        assert!(!Path::new("unused-host-show.json").exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn stop_during_starting_interrupts_process_and_converges_to_stopped() {
        use std::os::unix::fs::PermissionsExt;

        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join("test-tmp-process")
            .join(format!("stop-starting-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let script = dir.join("fake-dsh.sh");
        // 启动后长时间无输出：模拟仍处于 Starting 的 dsh。
        std::fs::write(&script, "#!/bin/sh\nexec /bin/sleep 30\n").unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let cfg = Config {
            dsh_path: Some(script.to_string_lossy().to_string()),
            auto_start: false,
            ..Default::default()
        };
        let inner = Inner::new(dir.join("config.json"), cfg, 0, None);

        let started = inner.start_process().expect("start_process 应成功");
        assert_eq!(started.state, RunState::Starting);
        let pid = started.pid.expect("Starting 状态应有 PID");

        let begin = std::time::Instant::now();
        let stopped = tokio::time::timeout(Duration::from_secs(7), inner.stop_process())
            .await
            .expect("启动中调用停止应在超时内返回");
        assert_eq!(
            stopped.state,
            RunState::Stopped,
            "error={:?}",
            stopped.error
        );
        assert_eq!(stopped.pid, None);
        assert!(stopped.error.is_none());
        assert!(
            begin.elapsed() < Duration::from_secs(6),
            "启动中停止应及时完成，实际 {:?}",
            begin.elapsed()
        );

        // pid 已退出（未被杀死的进程 kill -0 会成功）。
        let probe = std::process::Command::new("kill")
            .args(["-0", &pid.to_string()])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .unwrap();
        assert!(!probe.success(), "进程 {pid} 应已被终止");
        let info = inner.proc_info.lock().unwrap().clone();
        assert!(!info.stop_requested);
        assert_ne!(info.state, RunState::Running);
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ---- CB-27：接管自退/停止/重启清理与无引用日志清理（只在 Unix 用真实 fake dsh 验证）----

    #[cfg(unix)]
    struct Cb27Workspace(PathBuf);

    #[cfg(unix)]
    impl Cb27Workspace {
        fn new(label: &str) -> Self {
            let dir = std::env::temp_dir()
                .join(format!("dsh-process-cb27-{}-{label}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).expect("创建 CB-27 单测临时目录");
            Self(dir)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    #[cfg(unix)]
    impl Drop for Cb27Workspace {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// 在后台回收手动 spawn 的 fake dsh；panic 时 Drop 兜底终止它的独立进程组。
    #[cfg(unix)]
    struct Cb27Reaper {
        pid: u32,
        reaped: Arc<std::sync::atomic::AtomicBool>,
        thread: Option<std::thread::JoinHandle<()>>,
    }

    #[cfg(unix)]
    impl Cb27Reaper {
        fn start(mut child: std::process::Child) -> Self {
            let pid = child.id();
            let reaped = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let flag = Arc::clone(&reaped);
            let thread = std::thread::spawn(move || {
                let _ = child.wait();
                flag.store(true, std::sync::atomic::Ordering::SeqCst);
            });
            Self {
                pid,
                reaped,
                thread: Some(thread),
            }
        }

        fn wait_reaped(&self, timeout: Duration) -> bool {
            let deadline = std::time::Instant::now() + timeout;
            while !self.reaped.load(std::sync::atomic::Ordering::SeqCst) {
                if std::time::Instant::now() >= deadline {
                    return false;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            true
        }
    }

    #[cfg(unix)]
    impl Drop for Cb27Reaper {
        fn drop(&mut self) {
            if !self.reaped.load(std::sync::atomic::Ordering::SeqCst) {
                unsafe extern "C" {
                    fn kill(pid: i32, sig: i32) -> i32;
                }
                if let Ok(raw) = i32::try_from(self.pid)
                    && raw > 1
                {
                    unsafe {
                        kill(-raw, 9);
                        kill(raw, 9);
                    }
                }
            }
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
        }
    }

    #[cfg(unix)]
    fn cb27_free_port() -> u16 {
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).expect("绑定空闲端口");
        listener.local_addr().expect("local_addr").port()
    }

    #[cfg(unix)]
    fn cb27_fake_env_pairs(events: &str, append_log: &str) -> Vec<(&'static str, String)> {
        vec![
            ("FAKE_DSH_LOG", events.to_string()),
            ("FAKE_DSH_VERSION_FILE", String::new()),
            ("FAKE_DSH_PID_FILE", String::new()),
            ("FAKE_DSH_APPEND_LOG", append_log.to_string()),
            ("FAKE_DSH_HEARTBEAT_MS", "0".to_string()),
            ("FAKE_DSH_CHILD", "0".to_string()),
            ("FAKE_DSH_CHILD_PID_FILE", String::new()),
            ("FAKE_DSH_CHILD_PORT", "0".to_string()),
            ("FAKE_DSH_CHILD_LOG", String::new()),
            ("FAKE_DSH_CHILD_HEARTBEAT_MS", "0".to_string()),
            ("FAKE_DSH_AFTER_EXIT_MS", "0".to_string()),
            ("FAKE_DSH_READY_DELAY_MS", "20".to_string()),
            ("FAKE_DSH_EXIT_AFTER_MS", "0".to_string()),
            ("FAKE_DSH_FAIL_START", "0".to_string()),
            ("FAKE_DSH_FAIL_CODE", "7".to_string()),
            ("FAKE_DSH_IGNORE_SIGNALS", "0".to_string()),
            ("FAKE_DSH_NO_URL", "0".to_string()),
        ]
    }

    #[cfg(unix)]
    fn cb27_wait_for_url(log_path: &Path, timeout: Duration) -> String {
        let deadline = std::time::Instant::now() + timeout;
        loop {
            if let Ok(text) = std::fs::read_to_string(log_path) {
                for line in text.lines() {
                    if line.contains("dsh web: http")
                        && let Some(url) = extract_url(line)
                    {
                        return url;
                    }
                }
            }
            if std::time::Instant::now() >= deadline {
                panic!(
                    "fake dsh 未在 {timeout:?} 内写出 URL：{}",
                    log_path.display()
                );
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[cfg(unix)]
    fn cb27_spawn_fake(events: &Path, log_path: &Path) -> (std::process::Child, u32, String) {
        use std::os::unix::process::CommandExt;
        let script = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests")
            .join("fake-dsh")
            .join("fake-dsh.mjs");
        let port_text = cb27_free_port().to_string();
        let mut command = Command::new("node");
        command
            .arg(&script)
            .arg("--host")
            .arg("127.0.0.1")
            .arg("--port")
            .arg(&port_text)
            .arg("--no-open");
        for (key, value) in
            cb27_fake_env_pairs(&events.to_string_lossy(), &log_path.to_string_lossy())
        {
            command.env(key, value);
        }
        command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        unsafe extern "C" {
            fn setsid() -> i32;
        }
        unsafe {
            command.pre_exec(|| {
                if setsid() == -1 {
                    Err(std::io::Error::last_os_error())
                } else {
                    Ok(())
                }
            });
        }
        let child = command.spawn().expect("启动 CB-27 fake dsh");
        let pid = child.id();
        let url = cb27_wait_for_url(log_path, Duration::from_secs(10));
        (child, pid, url)
    }

    #[cfg(unix)]
    struct Cb27Adopted {
        reaper: Cb27Reaper,
        inner: Arc<Inner>,
        _workspace: Cb27Workspace,
        config_path: PathBuf,
        run_id: String,
        log_path: PathBuf,
        pid: u32,
        url: String,
    }

    #[cfg(unix)]
    fn cb27_adopt_fake<F>(label: &str, log_buffer_size: usize, configure: F) -> Cb27Adopted
    where
        F: FnOnce(&mut Config, &Path),
    {
        let workspace = Cb27Workspace::new(label);
        let config_path = workspace.path().join("config.json");
        let run_id = new_run_id();
        let log_handle = RunLogFile::create(&config_path, &run_id).expect("创建 fake dsh 日志");
        let log_path = log_handle.path().to_path_buf();
        drop(log_handle);
        let events = workspace.path().join("fake-events.jsonl");
        let (child, pid, url) = cb27_spawn_fake(&events, &log_path);
        // 先起回收线程：任何断言失败时 Drop 都会 kill 独立进程组并 wait，避免泄漏。
        let reaper = Cb27Reaper::start(child);
        let identity = retention::read_process_identity(pid).expect("读取 fake dsh 进程身份");
        let record = RetainedRecord::new_retained(
            &config_path,
            &run_id,
            pid,
            identity,
            &url,
            "2026-01-02T03:04:05Z",
        )
        .expect("构造保留记录");
        retention::save_record(&config_path, &record).expect("保存保留记录");

        let mut cfg = Config {
            auto_start: false,
            open_window_on_launch: false,
            no_open: true,
            log_buffer_size,
            port: Some(i64::from(cb27_free_port())),
            ..Default::default()
        };
        configure(&mut cfg, workspace.path());
        let inner = Inner::new(config_path.clone(), cfg, 0, None);
        assert!(inner.adopt_retained_dsh(), "有效保留记录应被接管");
        let st = inner.status();
        assert_eq!(st.state, RunState::Running);
        assert_eq!(st.pid, Some(pid));
        assert_eq!(st.url.as_deref(), Some(url.as_str()));
        assert!(retention::record_path(&config_path).exists());
        Cb27Adopted {
            reaper,
            inner,
            _workspace: workspace,
            config_path,
            run_id,
            log_path,
            pid,
            url,
        }
    }

    #[cfg(unix)]
    fn cb27_log_texts(inner: &Arc<Inner>) -> Vec<String> {
        inner
            .logs
            .lock()
            .unwrap()
            .query(None, None)
            .0
            .into_iter()
            .map(|line| line.text)
            .collect()
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn cb27_adopted_dsh_self_exit_sets_stopped_without_exit_code_and_cleans_artifacts() {
        let fixture = cb27_adopt_fake("adopted-self-exit", 20, |_, _| {});
        let pid = fixture.pid;
        unsafe extern "C" {
            fn kill(pid: i32, sig: i32) -> i32;
        }
        assert_eq!(
            unsafe { kill(pid as i32, 15) },
            0,
            "发送 SIGTERM 给 fake dsh 应成功"
        );
        assert!(
            fixture.reaper.wait_reaped(Duration::from_secs(5)),
            "fake dsh 应在 SIGTERM 后退出"
        );
        let expected_log = format!("接管的 dsh 已退出（PID {pid}）");
        let deadline = std::time::Instant::now() + Duration::from_secs(8);
        let status = loop {
            let st = fixture.inner.status();
            // finish_adopted_dsh 先置 Stopped，再清 run 槽并写日志；等这些步骤收敛。
            let settled = st.state == RunState::Stopped
                && fixture.inner.dsh_run().is_none()
                && cb27_log_texts(&fixture.inner)
                    .iter()
                    .any(|text| text.contains(&expected_log));
            if settled {
                break st;
            }
            if std::time::Instant::now() >= deadline {
                panic!("接管进程自退后未在超时内变 Stopped：{st:?}");
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        };
        assert_eq!(status.pid, None);
        assert_eq!(status.url, None);
        assert_eq!(status.exit_code, None, "自退不得显示虚构 exitCode");
        assert!(status.error.is_none());
        assert!(fixture.inner.dsh_run().is_none());
        assert!(
            !retention::record_path(&fixture.config_path).exists(),
            "自退后保留记录应被清理"
        );
        assert!(!fixture.log_path.exists(), "自退后持久日志应被清理");
        let texts = cb27_log_texts(&fixture.inner);
        assert!(
            texts.iter().any(|text| text.contains(&expected_log)),
            "应记录自退日志，实际：{texts:?}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn cb27_adopted_stop_clears_record_and_log() {
        let fixture = cb27_adopt_fake("adopted-stop", 20, |_, _| {});
        let stopped = tokio::time::timeout(Duration::from_secs(8), fixture.inner.stop_process())
            .await
            .expect("停止接管 dsh 不应超时");
        assert_eq!(
            stopped.state,
            RunState::Stopped,
            "error={:?}",
            stopped.error
        );
        assert_eq!(stopped.pid, None);
        assert_eq!(stopped.url, None);
        assert_eq!(stopped.exit_code, None);
        assert!(stopped.error.is_none());
        assert!(fixture.reaper.wait_reaped(Duration::from_secs(3)));
        assert!(
            !retention::record_path(&fixture.config_path).exists(),
            "stop 后应清掉该运行的保留记录"
        );
        assert!(!fixture.log_path.exists(), "stop 后应清掉该运行的持久日志");
        assert!(fixture.inner.dsh_run().is_none());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn cb27_adopted_restart_cleans_old_tree_and_new_run_is_managed() {
        let fixture = cb27_adopt_fake("adopted-restart", 40, |cfg, dir| {
            let wrapper = dir.join("fake-dsh-after-restart.sh");
            let script = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("tests")
                .join("fake-dsh")
                .join("fake-dsh.mjs");
            let events = dir.join("restart-events.jsonl");
            let mut text = String::from("#!/bin/sh");
            text.push('\n');
            for (key, value) in cb27_fake_env_pairs(&events.to_string_lossy(), "") {
                text.push_str(&format!("export {key}='{value}'"));
                text.push('\n');
            }
            text.push_str(&format!("exec node '{}' \"$@\"", script.display()));
            text.push('\n');
            std::fs::write(&wrapper, text).expect("写 restart wrapper");
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755))
                .expect("chmod restart wrapper");
            cfg.dsh_path = Some(wrapper.to_string_lossy().into_owned());
        });
        let old_pid = fixture.pid;
        let old_run_id = fixture.run_id.clone();
        let old_log = fixture.log_path.clone();
        let old_url = fixture.url.clone();

        let restarted =
            tokio::time::timeout(Duration::from_secs(10), fixture.inner.restart_process())
                .await
                .expect("restart 不应超时")
                .expect("adopted restart 应成功");
        assert!(
            matches!(restarted.state, RunState::Starting | RunState::Running),
            "restart 应返回 Starting 或 Running，实际 {:?}",
            restarted.state
        );
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        let running = loop {
            let st = fixture.inner.status();
            if st.state == RunState::Running && st.url.is_some() {
                break st;
            }
            if st.state == RunState::Error {
                panic!("restart 后新 dsh 启动失败：{:?}", st.error);
            }
            if std::time::Instant::now() >= deadline {
                panic!("restart 后新 dsh 未在超时内 Running：{st:?}");
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        };
        let new_run = fixture.inner.dsh_run().expect("新 managed 运行对象应存在");
        let new_pid = running.pid.expect("Running 应有新 PID");
        assert_ne!(new_pid, old_pid, "restart 必须换新 PID");
        assert_eq!(new_run.origin, DshRunOrigin::Managed);
        assert_ne!(new_run.run_id, old_run_id, "restart 必须换新 runId");
        assert_ne!(new_run.log_path, old_log, "restart 必须换新持久日志");
        assert_ne!(running.url.as_deref(), Some(old_url.as_str()));
        assert!(
            fixture.reaper.wait_reaped(Duration::from_secs(3)),
            "旧 adopted dsh 进程应已退出并被回收"
        );
        assert!(!old_log.exists(), "restart 后旧运行日志应被清理");
        assert!(
            !retention::record_path(&fixture.config_path).exists(),
            "restart 后旧保留记录应被清理"
        );
        assert!(new_run.log_path.exists(), "新 managed 运行日志应存在");

        let duplicate = fixture
            .inner
            .start_process()
            .expect_err("Running 时再次 start 必须拒绝");
        assert_eq!(duplicate.code, 409);
        let after_duplicate = fixture.inner.status();
        assert_eq!(after_duplicate.state, RunState::Running);
        assert_eq!(after_duplicate.pid, Some(new_pid));

        let stopped = tokio::time::timeout(Duration::from_secs(8), fixture.inner.stop_process())
            .await
            .expect("新 managed dsh 停止不应超时");
        assert_eq!(
            stopped.state,
            RunState::Stopped,
            "error={:?}",
            stopped.error
        );
        assert_eq!(stopped.pid, None);
        assert!(!new_run.log_path.exists());
        assert!(!retention::record_path(&fixture.config_path).exists());
    }

    #[cfg(unix)]
    #[test]
    fn cb27_orphan_cleanup_keeps_active_and_retained_logs_and_removes_stale_tmp() {
        let workspace = Cb27Workspace::new("orphan-cleanup");
        let config_path = workspace.path().join("config.json");
        let inner = Inner::new(config_path.clone(), Config::default(), 0, None);

        let current_id = new_run_id();
        let current_handle = RunLogFile::create(&config_path, &current_id).unwrap();
        let current_log = current_handle.path().to_path_buf();
        drop(current_handle);
        std::fs::write(&current_log, b"current active log bytes\n").unwrap();

        let identity =
            retention::read_process_identity(std::process::id()).expect("读取测试进程身份");
        let started_at = "2026-01-02T03:04:05Z";
        *inner.run.lock().unwrap() = Some(DshRun {
            run_id: current_id,
            pid: std::process::id(),
            identity: Some(identity.clone()),
            url: Some("http://127.0.0.1:1/".to_string()),
            started_at: started_at.to_string(),
            log_path: current_log.clone(),
            origin: DshRunOrigin::Managed,
            process_group: None,
            job_assigned: false,
            log_position: 0,
        });

        let record_id = new_run_id();
        let record_handle = RunLogFile::create(&config_path, &record_id).unwrap();
        let record_log = record_handle.path().to_path_buf();
        drop(record_handle);
        std::fs::write(&record_log, b"retained log bytes\n").unwrap();
        let record = RetainedRecord::new_retained(
            &config_path,
            &record_id,
            std::process::id(),
            identity,
            "http://127.0.0.1:2/",
            started_at,
        )
        .unwrap();
        retention::save_record(&config_path, &record).unwrap();

        let orphan_id = new_run_id();
        let orphan_handle = RunLogFile::create(&config_path, &orphan_id).unwrap();
        let orphan_log = orphan_handle.path().to_path_buf();
        drop(orphan_handle);
        std::fs::write(&orphan_log, b"orphan log\n").unwrap();

        let runs_dir = orphan_log.parent().unwrap().to_path_buf();
        let unknown = runs_dir.join("notes.txt");
        std::fs::write(&unknown, b"keep unknown file").unwrap();
        // 含空格不是合法 runId（连字符本身是合法 runId 字符）。
        let invalid_name = runs_dir.join("invalid name.log");
        std::fs::write(&invalid_name, b"keep invalid name").unwrap();
        let keep_dir = runs_dir.join("keep-dir");
        std::fs::create_dir_all(&keep_dir).unwrap();

        let dead_pid = {
            let mut child = Command::new("/usr/bin/true").spawn().expect("spawn true");
            let pid = child.id();
            let _ = child.wait();
            pid
        };
        let stale_tmp = workspace
            .path()
            .join(format!("retained-dsh.json.{dead_pid}.tmp"));
        std::fs::write(&stale_tmp, b"stale tmp").unwrap();
        let own_tmp = workspace
            .path()
            .join(format!("retained-dsh.json.{}.tmp", std::process::id()));
        std::fs::write(&own_tmp, b"own tmp").unwrap();

        let live_child = Command::new("/bin/sleep")
            .arg("30")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn sleep");
        let live_pid = live_child.id();
        let live_reaper = Cb27Reaper::start(live_child);
        let live_tmp = workspace
            .path()
            .join(format!("retained-dsh.json.{live_pid}.tmp"));
        std::fs::write(&live_tmp, b"live other pid tmp").unwrap();

        let current_before = std::fs::read(&current_log).unwrap();
        let record_before = std::fs::read(&record_log).unwrap();
        inner.cleanup_orphan_artifacts();

        assert!(!orphan_log.exists(), "无引用旧日志应被清理");
        assert!(!stale_tmp.exists(), "已死 PID 的陈旧临时文件应被清理");
        assert!(current_log.exists(), "当前运行日志不得被清理");
        assert!(record_log.exists(), "保留记录引用的日志不得被清理");
        assert_eq!(std::fs::read(&current_log).unwrap(), current_before);
        assert_eq!(std::fs::read(&record_log).unwrap(), record_before);
        assert!(unknown.exists(), "非 .log 文件必须保留");
        assert!(invalid_name.exists(), "非法 runId 命名文件必须保留");
        assert!(keep_dir.is_dir(), "目录必须保留");
        assert!(!own_tmp.exists(), "本进程遗留的陈旧临时文件应被清理");
        assert!(live_tmp.exists(), "其他存活 PID 的临时文件必须保留");
        drop(live_reaper);
    }
}
