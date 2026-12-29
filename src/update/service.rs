//! 启动器更新服务：检查调度（启动/24h/手动）、候选与忽略状态、进程内安装进度/结果。
//!
//! 服务本身不解释生命周期；生产入口通过同步准入回调，在同一服务状态临界区内
//! 登记为独立的 LauncherUpdate 操作。旧 start_install 保留为无登记的控制面测试入口。
//! HTTP/SSE 层只读取快照或调用本模块，连接与初始加载不会触发检查或安装。

use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tokio::task::JoinHandle;

use super::commit::{
    LauncherSupervisor, ProductionPreparation, UpdateCommitPreparation, UpdateCommitSupervisor,
};
use super::model::{CandidateSnapshot, CheckOutcome, CheckRecord, UpdatePackage};
use super::release::{DownloadTarget, ReleaseClient};
use super::schedule::{CheckJob, CheckScheduler, CheckTrigger, ManualAdmission};
use super::store;
use super::transport::{HttpTransport, ReqwestTransport};
use crate::hosttoken::HostToken;
use crate::lifecycle::{LifecycleCoordinator, UpdateCommitLease};
use crate::operations::OperationHandle;
use crate::process::AppEvent;
use crate::timefmt;

/// 快照与消息协议版本；字段变化时递增。
pub const UPDATE_SERVICE_SCHEMA_VERSION: u32 = 1;
const CHECK_TICK: Duration = Duration::from_millis(200);

/// 检查或安装被统一状态阻止时的可读原因。`kind` 是稳定机器标识。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateBlockedReason {
    pub kind: String,
    pub message: String,
}

impl UpdateBlockedReason {
    pub fn operation(message: impl Into<String>) -> Self {
        Self {
            kind: "blocked-op".to_string(),
            message: message.into(),
        }
    }
    pub fn dsh_transition() -> Self {
        Self {
            kind: "blocked-dsh".to_string(),
            message: "dsh 正在启动或停止，请等待状态稳定后再试。".to_string(),
        }
    }
    pub fn lifecycle(message: impl Into<String>) -> Self {
        Self {
            kind: "lifecycle".to_string(),
            message: message.into(),
        }
    }
}

/// 快照中的检查状态：展示最近完成结果与当前在途任务，不包含瞬时网络日志。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateCheckView {
    pub in_progress: bool,
    /// 在途任务的触发方式：`automatic` 或 `manual`。
    pub trigger: Option<String>,
    pub last_checked_at: Option<String>,
    pub outcome: Option<CheckOutcome>,
    /// 本次进程内手动检查失败的可见原因；自动检查失败不填。
    pub manual_failure: Option<String>,
}

/// 已确认候选的平台相关视图；正文始终为不可信文本，由前端安全渲染。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateCandidateView {
    pub version: String,
    pub tag: String,
    pub published_at: String,
    pub notes: String,
    pub package: Option<UpdatePackage>,
    pub release_page_url: Option<String>,
    pub missing_platform_reason: Option<String>,
    pub ignored: bool,
    pub can_start: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateProgressView {
    pub transaction_id: String,
    pub version: String,
    pub phase: String,
    pub detail: String,
    pub completed: Option<u64>,
    pub total: Option<u64>,
    pub cancellable: bool,
}

/// 安装终态的规范名称；界面与持久恢复均按此取值。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum InstallOutcome {
    Success,
    Failed,
    Cancelled,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateResultView {
    pub transaction_id: String,
    pub version: String,
    pub outcome: InstallOutcome,
    pub phase: String,
    pub message: String,
    pub at: String,
}

/// GET /api/launcher-update 与每次动作后的完整快照。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LauncherUpdateSnapshot {
    pub schema_version: u32,
    pub instance_id: String,
    pub current_version: String,
    pub platform: String,
    pub auto_check_enabled: bool,
    pub check: UpdateCheckView,
    pub candidate: Option<UpdateCandidateView>,
    pub blocked_reason: Option<UpdateBlockedReason>,
    pub progress: Option<UpdateProgressView>,
    pub result: Option<UpdateResultView>,
    pub warning: Option<String>,
}

/// 由 HTTP 层映射为状态码；`code` 是固定机器可读错误标识，message 面向用户。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UpdateActionError {
    pub status: u16,
    pub code: &'static str,
    pub message: String,
}

impl UpdateActionError {
    pub fn invalid(message: impl Into<String>) -> Self {
        Self {
            status: 422,
            code: "invalid_request",
            message: message.into(),
        }
    }
    pub fn conflict(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            status: 409,
            code,
            message: message.into(),
        }
    }
    pub fn storage(message: impl Into<String>) -> Self {
        Self {
            status: 500,
            code: "storage_error",
            message: message.into(),
        }
    }
    pub fn unavailable(message: impl Into<String>) -> Self {
        Self {
            status: 503,
            code: "update_unavailable",
            message: message.into(),
        }
    }
}

/// 传给安装端口的已确认请求；只来自服务内的候选与平台下载目标。
#[derive(Clone, Debug)]
pub struct InstallRequest {
    pub transaction_id: String,
    pub candidate: CandidateSnapshot,
    pub download: DownloadTarget,
}

#[derive(Clone, Debug)]
pub struct InstallCompletion {
    pub outcome: InstallOutcome,
    pub phase: String,
    pub message: String,
}

pub type InstallFuture = Pin<Box<dyn Future<Output = InstallCompletion> + Send + 'static>>;
/// 安装端口完成提交前取消与清理确认的异步结果。
pub type InstallCancelFuture = Pin<Box<dyn Future<Output = Result<(), String>> + Send + 'static>>;

/// 安装事务的进程内端口。CR-10 只提供可注入假端口，真实接线由后续任务完成。
pub trait UpdateInstall: Send + Sync {
    /// 在开始安装前检查端口是否可用；返回 Err 时不得创建任何事务或进度。
    fn availability(&self) -> Result<(), String>;
    fn start(&self, request: InstallRequest) -> InstallFuture;

    /// 在提交前取消 `transaction_id` 的安装尝试并完成全部清理，退出确认路径会等待此
    /// future。返回 `Ok(())` 的唯一含义：该事务已不可能再产生任何副作用，临时候选、
    /// 已启动的下载/安装任务和监督者准备都已终止或清理完毕；服务随后会 abort 并等待
    /// 自己包装 `start` future 的任务结束。端口若无法证明这一点（例如未实现取消协议、
    /// 已进入不可逆提交或清理失败）必须返回 `Err`，服务不会继续退出收尾。
    ///
    /// 默认返回 `Err`：旧端口不会因未实现取消而被当作“已安全清理”。
    fn cancel(&self, transaction_id: &str, _reason: &str) -> InstallCancelFuture {
        let transaction_id = transaction_id.to_string();
        Box::pin(async move {
            Err(format!(
                "安装端口未实现提交前取消清理协议，无法确认事务 {transaction_id} 不再产生副作用"
            ))
        })
    }
}

/// 生产构建在真实安装事务尚未接线的阶段的显式拒绝端口。
#[derive(Clone, Copy, Debug, Default)]
pub struct UnwiredInstall;

impl UpdateInstall for UnwiredInstall {
    fn availability(&self) -> Result<(), String> {
        Err("当前启动器构建尚未接入原位安装；请从 Releases 下载安装包手动更新。".to_string())
    }
    fn start(&self, _request: InstallRequest) -> InstallFuture {
        Box::pin(async {
            InstallCompletion {
                outcome: InstallOutcome::Failed,
                phase: "unavailable".to_string(),
                message: "自动安装端口尚未接线。".to_string(),
            }
        })
    }
}

pub type LogSink = Arc<dyn Fn(&str, String) + Send + Sync + 'static>;

struct ActiveInstall {
    view: UpdateProgressView,
    token: u64,
    handle: Option<JoinHandle<()>>,
    operation: Option<OperationHandle>,
}

struct ServiceState {
    scheduler: CheckScheduler,
    active_check: Option<CheckJob>,
    /// 用户在这次在途检查中点击了手动检查（含加入自动检查）。
    manual_interest: bool,
    manual_failure: Option<String>,
    candidate: Option<CandidateSnapshot>,
    last_check: Option<CheckRecord>,
    ignored: Vec<String>,
    missing_platform_reason: Option<String>,
    /// 最近一次确认成功检查得到的下载目标（不持久化；重启后从候选推导）。
    download: Option<DownloadTarget>,
    active_install: Option<ActiveInstall>,
    result: Option<UpdateResultView>,
    next_transaction: u64,
    next_attempt_token: u64,
    warning: Option<String>,
}

/// 更新检查与安装控制面的唯一内存权威；由 Inner 持有。
pub struct UpdateService {
    config_path: PathBuf,
    current_version: String,
    platform: String,
    instance_id: String,
    events: tokio::sync::broadcast::Sender<AppEvent>,
    origin: Instant,
    state: Mutex<ServiceState>,
    transport: Mutex<Option<Arc<dyn HttpTransport>>>,
    release_client: Mutex<Option<Arc<ReleaseClient>>>,
    install: Mutex<Arc<dyn UpdateInstall>>,
    /// 串行化退出/异步取消尝试；绝不在持有服务状态锁时等待端口或任务。
    cancel_gate: tokio::sync::Mutex<()>,
    /// CR-30：串行化安装尝试的收尾、取消与提交准备。提交在等待监督者确认及发布期间
    /// 持有此门，旧安装任务的失败收口不能把已提交事务写成 aborted。
    commit_gate: tokio::sync::Mutex<()>,
    lifecycle: Mutex<Option<Weak<LifecycleCoordinator>>>,
    background_started: AtomicBool,
    log_sink: Mutex<Option<LogSink>>,
}

/// 生成更新实例标识（16 字节随机 hex）；随机源不可用时退回进程内退化标识并告警。
pub fn generate_instance_id() -> String {
    match HostToken::generate() {
        Ok(token) => token.as_str().to_string(),
        Err(error) => {
            eprintln!("生成更新实例标识失败，使用进程内退化标识：{error}");
            format!("{:x}-{:x}", timefmt::now_unix(), std::process::id())
        }
    }
}

impl UpdateService {
    /// 构造只装载每用户状态，不联网、不启动任何后台任务。生产由 cmd_serve 调用 start_background。
    pub fn new(
        config_path: PathBuf,
        events: tokio::sync::broadcast::Sender<AppEvent>,
        auto_check_enabled: bool,
    ) -> Arc<Self> {
        let instance_id = generate_instance_id();
        Self::new_with_instance_id(config_path, events, auto_check_enabled, instance_id)
    }

    /// 受监看启动使用：把已通过继承管道报告给监督者的实例标识固定为本进程的更新实例标识。
    pub fn new_with_instance_id(
        config_path: PathBuf,
        events: tokio::sync::broadcast::Sender<AppEvent>,
        auto_check_enabled: bool,
        instance_id: String,
    ) -> Arc<Self> {
        let loaded = store::load_state(&config_path);
        let (candidate, last_check, ignored, warning) = match loaded {
            Ok(state) => (
                state.candidate,
                state.last_check,
                state.ignored_versions,
                None,
            ),
            Err(error) => (
                None,
                None,
                Vec::new(),
                Some(format!("读取启动器更新状态失败：{error}")),
            ),
        };
        // 重启后的结果只能来自严格校验过的事务终态，绝不从内存旧快照或锁残留猜测。
        let mut warning = warning;
        let persisted_result = match super::recovery::latest_persisted_result(&config_path) {
            Ok((result, warnings)) => {
                if !warnings.is_empty() {
                    append_service_warning(
                        &mut warning,
                        format!("读取更新结果告警：{}", warnings.join("；")),
                    );
                }
                result.map(result_view_from_persisted)
            }
            Err(error) => {
                append_service_warning(&mut warning, format!("读取持久更新结果失败：{error}"));
                None
            }
        };
        let platform = super::release::host_platform()
            .unwrap_or("unsupported")
            .to_string();
        Arc::new(Self {
            config_path,
            current_version: env!("CARGO_PKG_VERSION").to_string(),
            platform,
            instance_id,
            events,
            origin: Instant::now(),
            state: Mutex::new(ServiceState {
                scheduler: CheckScheduler::new(auto_check_enabled),
                active_check: None,
                manual_interest: false,
                manual_failure: None,
                candidate,
                last_check,
                ignored,
                missing_platform_reason: None,
                download: None,
                active_install: None,
                result: persisted_result,
                next_transaction: 1,
                next_attempt_token: 1,
                warning,
            }),
            transport: Mutex::new(None),
            release_client: Mutex::new(None),
            install: Mutex::new(Arc::new(UnwiredInstall)),
            cancel_gate: tokio::sync::Mutex::new(()),
            commit_gate: tokio::sync::Mutex::new(()),
            lifecycle: Mutex::new(None),
            background_started: AtomicBool::new(false),
            log_sink: Mutex::new(None),
        })
    }

    fn lock_state(&self) -> std::sync::MutexGuard<'_, ServiceState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// 由 Inner 构造时绑定同一个协调器；所有提交后的取消/快照判断都读这一权威。
    pub(crate) fn attach_lifecycle(&self, lifecycle: Weak<LifecycleCoordinator>) {
        *self.lifecycle.lock().unwrap_or_else(|p| p.into_inner()) = Some(lifecycle);
    }

    fn lifecycle(&self) -> Option<Arc<LifecycleCoordinator>> {
        self.lifecycle
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
            .and_then(Weak::upgrade)
    }

    fn is_commit_published(&self, transaction_id: &str) -> bool {
        self.lifecycle()
            .and_then(|lc| lc.update_commit_view())
            .is_some_and(|view| view.is_committed() && view.transaction_id == transaction_id)
    }

    /// 组合根安装日志回调；回调只接收 system 日志文本，不接收任何凭据。
    pub fn set_log_sink(&self, sink: LogSink) {
        let warning = { self.lock_state().warning.clone() };
        *self.log_sink.lock().unwrap_or_else(|p| p.into_inner()) = Some(Arc::clone(&sink));
        if let Some(warning) = warning {
            sink("system", format!("启动器更新状态警告：{warning}"));
        }
    }

    fn log_message(&self, message: &str) {
        let sink = {
            self.log_sink
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .clone()
        };
        if let Some(sink) = sink {
            sink("system", message.to_string());
        }
    }

    fn send_changed(&self) {
        let _ = self.events.send(AppEvent::LauncherUpdate);
    }

    /// 在测试/组合根构造时注入发现传输；重置换缓存。只允许在启动后台调度前使用。
    pub fn configure_update_transport(&self, transport: Arc<dyn HttpTransport>) {
        *self.transport.lock().unwrap_or_else(|p| p.into_inner()) = Some(transport);
        *self
            .release_client
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = None;
    }

    /// 组合根注入真实安装端口；默认 UnwiredInstall 显式拒绝而不是假装开始。
    pub fn configure_update_install(&self, install: Arc<dyn UpdateInstall>) {
        *self.install.lock().unwrap_or_else(|p| p.into_inner()) = install;
    }

    fn release_client(&self) -> Result<Arc<ReleaseClient>, String> {
        let mut cache = self
            .release_client
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if let Some(client) = cache.as_ref() {
            return Ok(Arc::clone(client));
        }
        let transport = {
            let mut slot = self.transport.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(existing) = slot.as_ref() {
                Arc::clone(existing)
            } else {
                let created: Arc<dyn HttpTransport> = Arc::new(ReqwestTransport::new()?);
                *slot = Some(Arc::clone(&created));
                created
            }
        };
        let client = Arc::new(ReleaseClient::new(transport));
        *cache = Some(Arc::clone(&client));
        Ok(client)
    }

    fn age(&self) -> Duration {
        self.origin.elapsed()
    }

    fn trigger_name(trigger: CheckTrigger) -> &'static str {
        match trigger {
            CheckTrigger::Automatic => "automatic",
            CheckTrigger::Manual => "manual",
        }
    }

    fn build_snapshot(&self, st: &ServiceState) -> LauncherUpdateSnapshot {
        let candidate = st.candidate.as_ref().map(|candidate| {
            let package = candidate.manifest.packages.get(&self.platform).cloned();
            let ignored = st
                .ignored
                .iter()
                .any(|version| version == &candidate.version);
            let missing_platform_reason = if package.is_none() {
                Some(st.missing_platform_reason.clone().unwrap_or_else(|| {
                    format!(
                        "该版本没有供 {} 使用的安装包，请在发布页查看其它平台的下载。",
                        self.platform
                    )
                }))
            } else {
                None
            };
            UpdateCandidateView {
                version: candidate.version.clone(),
                tag: candidate.tag.clone(),
                published_at: candidate.published_at.clone(),
                notes: candidate.notes.clone(),
                package: package.clone(),
                release_page_url: super::release::release_page_url(&candidate.tag).ok(),
                missing_platform_reason,
                ignored,
                can_start: package.is_some() && !ignored,
            }
        });
        let (in_progress, trigger) = match st.active_check {
            Some(job) => (true, Some(Self::trigger_name(job.trigger).to_string())),
            None => (false, None),
        };
        LauncherUpdateSnapshot {
            schema_version: UPDATE_SERVICE_SCHEMA_VERSION,
            instance_id: self.instance_id.clone(),
            current_version: self.current_version.clone(),
            platform: self.platform.clone(),
            auto_check_enabled: st.scheduler.is_enabled(),
            check: UpdateCheckView {
                in_progress,
                trigger,
                last_checked_at: st
                    .last_check
                    .as_ref()
                    .map(|record| record.checked_at.clone()),
                outcome: st.last_check.as_ref().map(|record| record.outcome.clone()),
                manual_failure: st.manual_failure.clone(),
            },
            candidate,
            blocked_reason: None,
            progress: st.active_install.as_ref().map(|active| {
                let mut view = active.view.clone();
                if self.is_commit_published(&view.transaction_id) {
                    view.cancellable = false;
                }
                view
            }),
            result: st.result.clone(),
            warning: st.warning.clone(),
        }
    }

    /// 只读快照。不启动检查、不改写任何文件；由 Inner 包装补上统一阻止原因。
    pub fn snapshot(&self) -> LauncherUpdateSnapshot {
        self.build_snapshot(&self.lock_state())
    }

    /// 启动默认后台调度（只一次）：立即 poll 启动到期自动检查，以后每 200ms 检查到期。
    /// 由 cmd_serve 调用；库测试直接持有 Inner 时不会触发任何自动网络检查。
    pub fn start_background(self: &Arc<Self>) {
        if self.background_started.swap(true, Ordering::SeqCst) {
            return;
        }
        self.poll_auto();
        let weak: Weak<Self> = Arc::downgrade(self);
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(CHECK_TICK);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            ticker.tick().await;
            loop {
                ticker.tick().await;
                let Some(service) = weak.upgrade() else {
                    break;
                };
                service.poll_auto();
            }
        });
    }

    fn poll_auto(self: &Arc<Self>) {
        if !self.background_started.load(Ordering::SeqCst) {
            return;
        }
        let started = {
            let mut st = self.lock_state();
            st.scheduler.poll(self.age()).inspect(|&job| {
                st.active_check = Some(job);
                st.manual_interest = false;
            })
        };
        if let Some(job) = started {
            self.send_changed();
            self.spawn_check(job);
        }
    }

    /// PUT 配置把自动检查开关推入调度器（只对值确实改变时调用）。
    pub fn configure_auto(self: &Arc<Self>, enabled: bool) {
        let started_job = {
            let mut st = self.lock_state();
            let job = if !self.background_started.load(Ordering::SeqCst)
                && st.scheduler.active_job().is_none()
            {
                // 非生产组合（库/集成测试未启动后台）不留下永远不执行的 active job。
                st.scheduler = CheckScheduler::new(enabled);
                None
            } else {
                st.scheduler.configure_auto(enabled, self.age())
            };
            if let Some(job) = job {
                st.active_check = Some(job);
                st.manual_interest = false;
            }
            job
        };
        self.send_changed();
        if let Some(job) = started_job {
            self.spawn_check(job);
        }
    }

    /// 手动检查：无在途则新建（不受 autoCheck 开关限制），否则加入。从不清除已确认候选。
    pub fn request_manual_check(self: &Arc<Self>) -> LauncherUpdateSnapshot {
        let (snapshot, started) = {
            let mut st = self.lock_state();
            let admission = st.scheduler.request_manual(self.age());
            let mut started = None;
            match admission {
                ManualAdmission::Started(job) => {
                    st.active_check = Some(job);
                    started = Some(job);
                }
                ManualAdmission::Joined(_) => {}
            }
            st.manual_interest = true;
            st.manual_failure = None;
            let snapshot = self.build_snapshot(&st);
            (snapshot, started)
        };
        self.send_changed();
        if let Some(job) = started {
            self.spawn_check(job);
        }
        snapshot
    }

    fn spawn_check(self: &Arc<Self>, job: CheckJob) {
        let service = Arc::clone(self);
        tokio::spawn(async move {
            let discovery = service.run_discovery().await;
            service.finish_check(job, discovery);
        });
    }

    async fn run_discovery(&self) -> super::release::Discovery {
        let client = match self.release_client() {
            Ok(client) => client,
            Err(error) => return failed_discovery(error),
        };
        client.check(&self.current_version, &self.platform).await
    }

    fn finish_check(&self, job: CheckJob, discovery: super::release::Discovery) {
        let mut warnings = Vec::new();
        let mut failure_for_log: Option<String> = None;
        {
            let mut st = self.lock_state();
            if st.active_check.map(|active| active.id) != Some(job.id) {
                return;
            }
            st.active_check = None;
            st.scheduler.complete(job.id, self.age());
            let was_manual = st.manual_interest;
            st.manual_interest = false;
            let mut outcome = discovery.outcome.clone();
            if let CheckOutcome::Available { version } = &outcome {
                let valid = discovery.candidate.as_ref().is_some_and(|candidate| {
                    &candidate.version == version && candidate.validate().is_ok()
                });
                if !valid {
                    outcome = CheckOutcome::Failed {
                        message: "更新检查返回的候选信息不完整".to_string(),
                    };
                }
            }
            let mut candidate_changed = false;
            match outcome.clone() {
                CheckOutcome::Available { .. } => {
                    let candidate = match discovery.candidate.clone() {
                        Some(candidate) => candidate,
                        None => unreachable!("available outcome must carry a validated candidate"),
                    };
                    match store::save_candidate(&self.config_path, &candidate) {
                        Ok(()) => {
                            candidate_changed =
                                st.candidate.as_ref().map(|old| old.version.clone())
                                    != Some(candidate.version.clone());
                            st.candidate = Some(candidate.clone());
                            st.missing_platform_reason = discovery.missing_platform_reason.clone();
                            st.download = discovery.download.clone();
                            if was_manual {
                                match store::unignore_version(&self.config_path, &candidate.version)
                                {
                                    Ok(_) => {
                                        st.ignored.retain(|version| version != &candidate.version)
                                    }
                                    Err(error) => {
                                        warnings.push(format!("解除版本忽略状态失败：{error}"))
                                    }
                                }
                            }
                        }
                        Err(error) => {
                            outcome = CheckOutcome::Failed {
                                message: format!("无法保存更新候选：{error}"),
                            };
                        }
                    }
                }
                CheckOutcome::UpToDate { .. } => {
                    st.candidate = None;
                    st.missing_platform_reason = None;
                    st.download = None;
                    candidate_changed = true;
                    if let Err(error) = store::clear_candidate(&self.config_path) {
                        warnings.push(format!("清除旧更新候选失败：{error}"));
                    }
                }
                CheckOutcome::Failed { .. } | CheckOutcome::Uncomparable { .. } => {}
            }
            if candidate_changed {
                st.result = None;
            }
            if outcome.validate().is_err() {
                outcome = CheckOutcome::Failed {
                    message: "更新检查返回了无效的结果".to_string(),
                };
            }
            let record = CheckRecord {
                checked_at: timefmt::now_rfc3339(),
                outcome: outcome.clone(),
            };
            if let Err(error) = store::save_last_check(&self.config_path, &record) {
                warnings.push(format!("保存最近检查结果失败：{error}"));
            }
            st.last_check = Some(record);
            match &outcome {
                CheckOutcome::Failed { message } | CheckOutcome::Uncomparable { message } => {
                    failure_for_log = Some(message.clone());
                    if was_manual {
                        st.manual_failure = Some(message.clone());
                    }
                }
                CheckOutcome::UpToDate { .. } | CheckOutcome::Available { .. } => {
                    st.manual_failure = None;
                }
            }
            st.warning = if warnings.is_empty() {
                None
            } else {
                Some(warnings.join("；"))
            };
        }
        self.send_changed();
        if let Some(message) = failure_for_log {
            self.log_message(&format!("启动器更新检查失败：{message}"));
        }
        for warning in &warnings {
            self.log_message(&format!("启动器更新状态警告：{warning}"));
        }
    }

    fn validate_version_arg(version: &str) -> Result<(), UpdateActionError> {
        if version.is_empty()
            || version.len() > 256
            || version.chars().any(|c| c.is_whitespace() || c.is_control())
        {
            return Err(UpdateActionError::invalid(
                "version 必须是非空且不含空白的版本字符串",
            ));
        }
        Ok(())
    }

    fn validate_transaction_arg(transaction_id: &str) -> Result<(), UpdateActionError> {
        if transaction_id.is_empty()
            || transaction_id.len() > 256
            || transaction_id
                .chars()
                .any(|c| c.is_whitespace() || c.is_control())
        {
            return Err(UpdateActionError::invalid(
                "transactionId 必须是非空且不含空白的标识",
            ));
        }
        Ok(())
    }

    /// 忽略当前候选版本：仅精确版本跨重启生效；写盘成功后才改变快照。
    pub fn ignore_candidate(
        &self,
        version: &str,
    ) -> Result<LauncherUpdateSnapshot, UpdateActionError> {
        Self::validate_version_arg(version)?;
        let snapshot = {
            let mut st = self.lock_state();
            if st
                .active_install
                .as_ref()
                .is_some_and(|active| active.view.version == version)
            {
                return Err(UpdateActionError::conflict(
                    "update_in_progress",
                    "更新正在进行，请先完成或取消本次更新",
                ));
            }
            let candidate = match st.candidate.as_ref() {
                Some(candidate) => candidate,
                None => {
                    return Err(UpdateActionError::conflict(
                        "candidate_stale",
                        "当前没有可忽略的更新候选，请重新检查更新",
                    ));
                }
            };
            if candidate.version != version {
                return Err(UpdateActionError::conflict(
                    "candidate_stale",
                    "更新候选已经变化，请刷新后重试",
                ));
            }
            if !st.ignored.iter().any(|existing| existing == version) {
                store::ignore_version(&self.config_path, version)
                    .map_err(UpdateActionError::storage)?;
                st.ignored.push(version.to_string());
                st.ignored.sort();
                st.ignored.dedup();
            }
            self.build_snapshot(&st)
        };
        self.send_changed();
        Ok(snapshot)
    }

    fn download_from_candidate(&self, candidate: &CandidateSnapshot) -> Option<DownloadTarget> {
        let package = candidate.manifest.packages.get(&self.platform)?;
        let url = super::release::canonical_asset_url(&candidate.tag, &package.file).ok()?;
        Some(DownloadTarget {
            release_id: candidate.release_id.unwrap_or(0),
            asset_id: 0,
            tag: candidate.tag.clone(),
            file: package.file.clone(),
            size: package.size,
            sha256: package.sha256.clone(),
            url,
        })
    }

    /// 开始安装：只在最新候选匹配、未被忽略且统一状态允许时创建一次事务；无排队。
    /// 重复请求/重连凭候选版本与已知事务编号幂等返回，不创建第二个任务。
    pub fn start_install(
        self: &Arc<Self>,
        version: &str,
        transaction_id: Option<&str>,
        blocked: Option<UpdateBlockedReason>,
    ) -> Result<LauncherUpdateSnapshot, UpdateActionError> {
        self.start_install_with_admission(version, transaction_id, blocked, |_, _, _| Ok(None))
    }

    /// 生产控制面入口：验证、登记启动器更新与取得首次启动权在同一状态临界区完成。
    /// `admit` 在生命周期状态锁内重算准入并插入登记，返回的 RAII 句柄由活动任务持有。
    pub(crate) fn start_install_admitted<F>(
        self: &Arc<Self>,
        version: &str,
        transaction_id: Option<&str>,
        admit: F,
    ) -> Result<LauncherUpdateSnapshot, UpdateActionError>
    where
        F: FnOnce(&str, &str, u64) -> Result<Option<OperationHandle>, UpdateBlockedReason>,
    {
        self.start_install_with_admission(version, transaction_id, None, admit)
    }

    fn start_install_with_admission<F>(
        self: &Arc<Self>,
        version: &str,
        transaction_id: Option<&str>,
        blocked: Option<UpdateBlockedReason>,
        admit: F,
    ) -> Result<LauncherUpdateSnapshot, UpdateActionError>
    where
        F: FnOnce(&str, &str, u64) -> Result<Option<OperationHandle>, UpdateBlockedReason>,
    {
        Self::validate_version_arg(version)?;
        if let Some(transaction_id) = transaction_id {
            Self::validate_transaction_arg(transaction_id)?;
        }
        let (snapshot, job) = {
            let mut st = self.lock_state();
            if let Some(active) = st.active_install.as_ref() {
                if active.view.version != version {
                    return Err(UpdateActionError::conflict(
                        "candidate_stale",
                        "更新任务已经开始，不能为其它候选再启动更新",
                    ));
                }
                if let Some(transaction_id) = transaction_id
                    && transaction_id != active.view.transaction_id
                {
                    return Err(UpdateActionError::conflict(
                        "transaction_stale",
                        "提供的更新事务编号已过期，请刷新后重试",
                    ));
                }
                return Ok(self.build_snapshot(&st));
            }
            if let Some(transaction_id) = transaction_id {
                match st.result.as_ref() {
                    Some(result)
                        if result.transaction_id == transaction_id && result.version == version =>
                    {
                        if result.outcome == InstallOutcome::Success {
                            return Ok(self.build_snapshot(&st));
                        }
                        return Err(UpdateActionError::conflict(
                            "transaction_stale",
                            "该更新事务已经结束，请重新发起一次更新",
                        ));
                    }
                    _ => {
                        return Err(UpdateActionError::conflict(
                            "transaction_stale",
                            "提供的更新事务编号已过期，请刷新后重试",
                        ));
                    }
                }
            }
            if st.result.as_ref().is_some_and(|result| {
                result.version == version && result.outcome == InstallOutcome::Success
            }) {
                return Ok(self.build_snapshot(&st));
            }
            let candidate = st.candidate.clone().ok_or_else(|| {
                UpdateActionError::conflict(
                    "candidate_stale",
                    "当前没有可安装的更新候选，请重新检查更新",
                )
            })?;
            if candidate.version != version {
                return Err(UpdateActionError::conflict(
                    "candidate_stale",
                    "更新候选已经变化，请刷新后重试",
                ));
            }
            if candidate.validate().is_err() {
                return Err(UpdateActionError::conflict(
                    "candidate_stale",
                    "更新候选快照无效，请重新检查更新",
                ));
            }
            if st.ignored.iter().any(|ignored| ignored == version) {
                return Err(UpdateActionError::conflict(
                    "candidate_ignored",
                    "该版本已被忽略；请手动检查更新或从发布页手动安装",
                ));
            }
            let package = candidate
                .manifest
                .packages
                .get(&self.platform)
                .cloned()
                .ok_or_else(|| {
                    let message = st.missing_platform_reason.clone().unwrap_or_else(|| {
                        format!(
                            "该版本没有供 {} 使用的安装包，请在发布页查看其它平台的下载。",
                            self.platform
                        )
                    });
                    UpdateActionError::conflict("package_unavailable", message)
                })?;
            let download = st
                .download
                .clone()
                .filter(|download| {
                    download.tag == candidate.tag
                        && download.file == package.file
                        && download.size == package.size
                        && download.sha256 == package.sha256
                })
                .or_else(|| self.download_from_candidate(&candidate))
                .ok_or_else(|| {
                    UpdateActionError::conflict(
                        "package_unavailable",
                        "无法从已确认的候选构造当前平台的下载目标，请重新检查更新",
                    )
                })?;
            if let Some(blocked) = blocked {
                return Err(UpdateActionError::conflict(
                    "update_blocked",
                    blocked.message,
                ));
            }
            let transaction_id = format!(
                "upd-{}-{:04}",
                &self.instance_id[..self.instance_id.len().min(8)],
                st.next_transaction
            );
            let operation = match admit(&transaction_id, version, package.size) {
                Ok(operation) => operation,
                Err(blocked) => {
                    return Err(UpdateActionError::conflict(
                        "update_blocked",
                        blocked.message,
                    ));
                }
            };
            let install = { Arc::clone(&*self.install.lock().unwrap_or_else(|p| p.into_inner())) };
            if let Err(message) = install.availability() {
                return Err(UpdateActionError::unavailable(message));
            }
            st.next_transaction = st.next_transaction.saturating_add(1);
            let token = st.next_attempt_token;
            st.next_attempt_token = st.next_attempt_token.saturating_add(1);
            st.result = None;
            st.active_install = Some(ActiveInstall {
                view: UpdateProgressView {
                    transaction_id: transaction_id.clone(),
                    version: version.to_string(),
                    phase: "starting".to_string(),
                    detail: "正在准备启动器更新".to_string(),
                    completed: None,
                    total: Some(package.size),
                    cancellable: true,
                },
                token,
                handle: None,
                operation,
            });
            let request = InstallRequest {
                transaction_id: transaction_id.clone(),
                candidate: candidate.clone(),
                download,
            };
            (
                self.build_snapshot(&st),
                (token, transaction_id, version.to_string(), request, install),
            )
        };
        self.send_changed();
        let (token, transaction_id, version, request, install) = job;
        let service = Arc::clone(self);
        let join = tokio::spawn(async move {
            let completion = install.start(request).await;
            service
                .finish_install(token, &transaction_id, &version, completion)
                .await;
        });
        {
            let mut st = self.lock_state();
            if let Some(active) = st.active_install.as_mut()
                && active.token == token
            {
                active.handle = Some(join);
            }
        }
        Ok(snapshot)
    }

    async fn finish_install(
        &self,
        token: u64,
        transaction_id: &str,
        version: &str,
        completion: InstallCompletion,
    ) {
        // 必须与提交的等待确认/发布串行化：若提交已形成不可取消态，安装端口的
        // 失败收尾无权撤销提交、写 aborted，或覆盖监督者将产生的持久结果。
        let _serial = self.commit_gate.lock().await;
        if self.is_commit_published(transaction_id) {
            self.log_message(&format!(
                "启动器更新 {} 已进入提交；安装端口返回的阶段 {} 不会撤销提交或覆盖提交结果。",
                transaction_id, completion.phase
            ));
            return;
        }
        // 只有提交前失败可以在这里落 aborted；真实切换/健康失败由事务与监督者
        // 写入，服务不覆盖其终态。没有对应事务的假端口仅在内存收口。
        let persisted = if matches!(
            completion.outcome,
            InstallOutcome::Failed | InstallOutcome::Cancelled
        ) {
            match super::recovery::persist_precommit_abort_if_present(
                &self.config_path,
                transaction_id,
                &completion.message,
            ) {
                Ok(result) => result.map(result_view_from_persisted),
                Err(error) => {
                    self.log_message(&format!("启动器更新失败，但无法持久中止事务：{error}"));
                    None
                }
            }
        } else {
            None
        };
        let completed = {
            let mut st = self.lock_state();
            if st.active_install.as_ref().map(|active| active.token) != Some(token) {
                return;
            }
            st.active_install = None;
            let phase = if completion.phase.trim().is_empty() {
                "finished".to_string()
            } else {
                completion.phase
            };
            let result = persisted.unwrap_or(UpdateResultView {
                transaction_id: transaction_id.to_string(),
                version: version.to_string(),
                outcome: completion.outcome,
                phase,
                message: completion.message,
                at: timefmt::now_rfc3339(),
            });
            st.result = Some(result.clone());
            result
        };
        self.send_changed();
        if completed.outcome == InstallOutcome::Failed {
            self.log_message(&format!("启动器更新失败：{}", completed.message));
        }
    }

    /// 一次写入面向界面的安装进度并镜像到操作登记项（tx/version 不可在本次更新中改变）。
    /// 只更新已接受的任务；终态清理后返回冲突，不会复活已结束的同名操作。
    pub fn update_install_progress(
        &self,
        transaction_id: &str,
        phase: &str,
        detail: &str,
        completed: Option<u64>,
        total: Option<u64>,
        cancellable: bool,
    ) -> Result<LauncherUpdateSnapshot, UpdateActionError> {
        if phase.trim().is_empty() || detail.trim().is_empty() {
            return Err(UpdateActionError::invalid("更新阶段和说明不能为空"));
        }
        let changed = {
            let mut st = self.lock_state();
            let Some(active) = st.active_install.as_mut() else {
                return Err(UpdateActionError::conflict(
                    "transaction_stale",
                    "该更新事务不存在或已经结束",
                ));
            };
            if active.view.transaction_id != transaction_id {
                return Err(UpdateActionError::conflict(
                    "transaction_stale",
                    "提供的更新事务编号已过期，请刷新后重试",
                ));
            }
            if self.is_commit_published(transaction_id) {
                // 提交态是权威：旧任务/端口迟到的进度不能把提交改回可取消。
                return Ok(self.build_snapshot(&st));
            }
            active.view.phase = phase.to_string();
            active.view.detail = detail.to_string();
            active.view.completed = completed;
            active.view.total = total;
            active.view.cancellable = cancellable;
            if let Some(operation) = active.operation.as_ref() {
                operation.update_launcher_update(
                    phase,
                    detail.to_string(),
                    completed,
                    total,
                    cancellable,
                );
            }
            self.build_snapshot(&st)
        };
        self.send_changed();
        Ok(changed)
    }

    /// CR-30 实际提交入口：把已 HandoffPrepared 的活动更新推进到写前准备、监督者持锁
    /// 确认和同锁发布。生产构造默认使用交接/事务写前准备与真实监督者端口；在真实安装
    /// 端口接入（UnwiredInstall 仍不产生 handoff-prepared）之前，此入口不会被默认流程触发。
    pub async fn commit_prepared_update(
        self: &Arc<Self>,
        transaction_id: &str,
        target_version: &str,
    ) -> Result<UpdateCommitLease, UpdateActionError> {
        let supervisor = LauncherSupervisor::for_current_exe(Duration::from_secs(20))
            .map_err(UpdateActionError::unavailable)?;
        self.commit_prepared_update_with_ports(
            transaction_id,
            target_version,
            Arc::new(ProductionPreparation::system()),
            Arc::new(supervisor),
        )
        .await
    }

    /// 可注入写前准备/监督者端口的实际服务入口（测试经 Inner 调用；端口不得伪装成真实安装）。
    /// 同一 commit_gate 内完成整个确认期；退出在确认前仍可先行并拒绝发布，安装任务
    /// 的迟到失败/取消不能把已发布提交改写为 aborted。
    pub async fn commit_prepared_update_with_ports(
        self: &Arc<Self>,
        transaction_id: &str,
        target_version: &str,
        preparation: Arc<dyn UpdateCommitPreparation>,
        supervisor: Arc<dyn UpdateCommitSupervisor>,
    ) -> Result<UpdateCommitLease, UpdateActionError> {
        Self::validate_transaction_arg(transaction_id)?;
        Self::validate_version_arg(target_version)?;
        let _serial = self.commit_gate.lock().await;
        if self.is_commit_published(transaction_id) {
            return Err(UpdateActionError::conflict(
                "update_commit_published",
                format!("更新事务 {transaction_id} 已提交为不可取消，不能再次准备或发布。"),
            ));
        }
        let lifecycle = self.lifecycle().ok_or_else(|| {
            UpdateActionError::conflict(
                "update_lifecycle_unavailable",
                "更新服务尚未绑定生命周期协调器，无法提交",
            )
        })?;
        {
            let st = self.lock_state();
            let Some(active) = st.active_install.as_ref() else {
                return Err(UpdateActionError::conflict(
                    "transaction_stale",
                    "该更新事务不存在或已经结束",
                ));
            };
            if active.view.transaction_id != transaction_id {
                return Err(UpdateActionError::conflict(
                    "transaction_stale",
                    "提供的更新事务编号已过期，请刷新后重试",
                ));
            }
            if active.view.version != target_version {
                return Err(UpdateActionError::conflict(
                    "candidate_stale",
                    "提交版本与活动更新不一致",
                ));
            }
            if !active.view.cancellable {
                return Err(UpdateActionError::conflict(
                    "update_not_cancellable",
                    format!(
                        "启动器更新当前阶段为 {}，已不可取消或不能进入提交。",
                        active.view.phase
                    ),
                ));
            }
            if active.view.phase != "handoff-prepared" {
                return Err(UpdateActionError::conflict(
                    "update_not_ready_for_commit",
                    format!(
                        "更新尚未完成写前准备（当前阶段：{}），不能进入提交。",
                        active.view.phase
                    ),
                ));
            }
        }
        let request = super::commit::UpdateCommitRequest::new(
            self.config_path.clone(),
            transaction_id,
            target_version,
        )
        .map_err(UpdateActionError::invalid)?;
        let lease = match super::commit::commit_after_prepare(
            &lifecycle,
            &request,
            preparation,
            supervisor,
        )
        .await
        {
            Ok(lease) => lease,
            Err(error) => {
                use super::commit::UpdateCommitError;
                let message = error.to_string();
                return Err(match error {
                    UpdateCommitError::ExitFirst(phase) => UpdateActionError::conflict(
                        "update_commit_exit_first",
                        format!(
                            "退出已先行（{}），更新未发布不可取消提交：{message}",
                            phase.as_str()
                        ),
                    ),
                    UpdateCommitError::PrepareFailed(_) => {
                        UpdateActionError::conflict("update_prepare_failed", message)
                    }
                    UpdateCommitError::SupervisorNotAcknowledged(_) => {
                        UpdateActionError::conflict("update_supervisor_unacknowledged", message)
                    }
                    UpdateCommitError::CommitRejected(_) => {
                        UpdateActionError::conflict("update_commit_rejected", message)
                    }
                    UpdateCommitError::RollbackFailed { .. } => UpdateActionError {
                        status: 500,
                        code: "update_rollback_failed",
                        message,
                    },
                });
            }
        };
        {
            let mut st = self.lock_state();
            if let Some(active) = st
                .active_install
                .as_mut()
                .filter(|a| a.view.transaction_id == transaction_id)
            {
                active.view.phase = "committing".to_string();
                active.view.detail = "监督者已确认持锁，安装提交已不可取消".to_string();
                active.view.cancellable = false;
                if let Some(operation) = active.operation.as_ref() {
                    operation.update_launcher_update(
                        &active.view.phase,
                        active.view.detail.clone(),
                        active.view.completed,
                        active.view.total,
                        false,
                    );
                }
            }
        }
        self.send_changed();
        self.log_message(&format!(
            "启动器更新事务 {} 已取得监督者持锁确认，进入不可取消提交。",
            transaction_id
        ));
        Ok(lease)
    }
    /// 退出确认路径的更新清理：若存在活动安装，仅当它当前仍明确可取消时才进入取消协议。
    /// 无活动更新返回 `Ok(None)`；不可取消、端口未确认清理、任务未结束或持久化无法确认
    /// 提交前中止时返回错误，调用方必须中止退出收尾，不得继续普通停/保留 dsh。
    pub async fn cancel_for_exit(
        &self,
        reason: &str,
    ) -> Result<Option<LauncherUpdateSnapshot>, UpdateActionError> {
        let active = {
            self.lock_state()
                .active_install
                .as_ref()
                .map(|active| active.view.clone())
        };
        let Some(active) = active else {
            return Ok(None);
        };
        if !active.cancellable {
            return Err(UpdateActionError::conflict(
                "update_not_cancellable",
                format!(
                    "启动器更新（{}，阶段 {}）已不可取消：退出不会中止或修改该更新。",
                    active.version, active.phase
                ),
            ));
        }
        if self.is_commit_published(&active.transaction_id) {
            return Err(UpdateActionError::conflict(
                "update_not_cancellable",
                format!(
                    "启动器更新（{}，事务 {}）已提交，退出不会取消、中止或修改该更新。",
                    active.version, active.transaction_id
                ),
            ));
        }
        self.cancel_install_and_wait(&active.transaction_id, reason)
            .await
            .map(Some)
    }

    /// 取消一次仍可取消的安装尝试，并且只在能证明清理完成后返回成功。
    ///
    /// 顺序是安全边界的一部分：
    /// 1. 在取消门内确认事务仍是同一活动项且 `cancellable == true`；否则拒绝，绝不 abort。
    /// 2. 等待安装端口确认其下载/安装/监督者准备已停止且临时内容已清理；端口返回 Err 时
    ///    保持活动任务与登记项原样，不写取消结果。
    /// 3. 端口确认后 abort 并等待本服务的包装任务结束；若任务已自然收口，不覆盖真实成功，
    ///    只为真实 Cancelled 结果补齐退出取消原因。
    /// 4. 通过事务恢复层持久化提交前 Aborted；没有对应事务目录的假端口只写内存结果。
    ///    若持久层无法确认提交前中止，保留活动项与登记项并把状态标为 `cancel-unconfirmed`，
    ///    绝不把操作释放成可以继续更新或普通退出的状态。
    pub async fn cancel_install_and_wait(
        &self,
        transaction_id: &str,
        reason: &str,
    ) -> Result<LauncherUpdateSnapshot, UpdateActionError> {
        Self::validate_transaction_arg(transaction_id)?;
        let _serial = self.cancel_gate.lock().await;
        let _commit_serial = self.commit_gate.lock().await;
        if self.is_commit_published(transaction_id) {
            return Err(UpdateActionError::conflict(
                "update_not_cancellable",
                format!("启动器更新事务 {transaction_id} 已提交，退出不会取消、中止或修改该更新。"),
            ));
        }
        let (token, phase_at_cancel, install, cancel_message) = {
            let st = self.lock_state();
            if let Some(active) = st.active_install.as_ref() {
                if active.view.transaction_id != transaction_id {
                    return Err(UpdateActionError::conflict(
                        "transaction_stale",
                        "提供的更新事务编号已过期，请刷新后重试",
                    ));
                }
                if !active.view.cancellable {
                    return Err(UpdateActionError::conflict(
                        "update_not_cancellable",
                        format!(
                            "启动器更新当前阶段为 {}，已不可取消；未中断安装任务，退出不会继续。",
                            active.view.phase
                        ),
                    ));
                }
                let install = Arc::clone(
                    &*self
                        .install
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner()),
                );
                (
                    active.token,
                    active.view.phase.clone(),
                    install,
                    super::guard::exit_cancel_message(&active.view.phase, reason),
                )
            } else if st.result.as_ref().is_some_and(|result| {
                result.transaction_id == transaction_id
                    && result.outcome == InstallOutcome::Cancelled
            }) {
                // 同一事务的取消已完成：重复的退出清理请求幂等返回现有结果。
                return Ok(self.build_snapshot(&st));
            } else {
                return Err(UpdateActionError::conflict(
                    "transaction_stale",
                    "该更新事务不存在或已经结束",
                ));
            }
        };
        let is_same = |st: &ServiceState| {
            st.active_install.as_ref().map(|active| active.token) == Some(token)
        };

        // 第一步：端口必须确认取消、任务停止与临时内容清理；返回前不 abort 任何任务。
        if let Err(error) = install.cancel(transaction_id, &cancel_message).await {
            let st = self.lock_state();
            if is_same(&st) {
                return Err(UpdateActionError::conflict(
                    "update_cancel_failed",
                    format!(
                        "安装端口未确认取消并完成清理（阶段：{phase_at_cancel}）；未停止本地任务，退出不会继续：{error}"
                    ),
                ));
            }
            if let Some(result) = st
                .result
                .as_ref()
                .filter(|result| result.transaction_id == transaction_id)
            {
                if result.outcome == InstallOutcome::Success {
                    return Err(UpdateActionError::conflict(
                        "update_not_cancellable",
                        "启动器更新已提交，取消未生效；退出不会继续。",
                    ));
                }
                return Ok(self.build_snapshot(&st));
            }
            return Err(UpdateActionError::conflict(
                "transaction_stale",
                "该更新事务不存在或已经结束",
            ));
        }

        // 第二步：端口已证明不再有副作用，终止并等待服务自己的包装任务，随后再写取消结果。
        let handle = {
            let mut st = self.lock_state();
            if is_same(&st) {
                st.active_install
                    .as_mut()
                    .and_then(|active| active.handle.take())
            } else {
                None
            }
        };
        if let Some(handle) = handle {
            handle.abort();
            if tokio::time::timeout(Duration::from_secs(5), handle)
                .await
                .is_err()
            {
                let message = format!(
                    "安装端口已确认取消（阶段：{phase_at_cancel}），但本地安装任务在 5 秒内未结束；退出不会继续。"
                );
                {
                    let mut st = self.lock_state();
                    if let Some(active) = st
                        .active_install
                        .as_mut()
                        .filter(|active| active.token == token)
                    {
                        active.view.phase = "cancel-unconfirmed".to_string();
                        active.view.detail = message.clone();
                        active.view.cancellable = false;
                        if let Some(operation) = active.operation.as_ref() {
                            operation.update_launcher_update(
                                "cancel-unconfirmed",
                                message.clone(),
                                active.view.completed,
                                active.view.total,
                                false,
                            );
                        }
                    }
                }
                self.send_changed();
                return Err(UpdateActionError::conflict(
                    "update_cancel_unconfirmed",
                    message,
                ));
            }
        }

        // 若任务已自然收口，不覆盖真实成功；只接受未提交的终态并补齐退出取消原因。
        {
            let mut st = self.lock_state();
            if !is_same(&st) {
                let outcome = st
                    .result
                    .as_ref()
                    .filter(|result| result.transaction_id == transaction_id)
                    .map(|result| result.outcome);
                match outcome {
                    Some(InstallOutcome::Success) => {
                        return Err(UpdateActionError::conflict(
                            "update_not_cancellable",
                            "启动器更新已提交，取消未生效；退出不会继续。",
                        ));
                    }
                    Some(InstallOutcome::Cancelled) => {
                        let mut changed = false;
                        if let Some(result) = st.result.as_mut()
                            && !result.message.contains(&cancel_message)
                        {
                            if !result.message.trim().is_empty() {
                                result.message.push('；');
                            }
                            result.message.push_str(&cancel_message);
                            changed = true;
                        }
                        let snapshot = self.build_snapshot(&st);
                        drop(st);
                        if changed {
                            self.send_changed();
                        }
                        return Ok(snapshot);
                    }
                    Some(InstallOutcome::Failed) => return Ok(self.build_snapshot(&st)),
                    None => {
                        return Err(UpdateActionError::conflict(
                            "transaction_stale",
                            "该更新事务不存在或已经结束",
                        ));
                    }
                }
            }
        }

        // 第三步：把提交前中止写入事务恢复层（有事务目录时）；不能确认时保留活动项并阻断退出。
        match super::recovery::persist_precommit_abort_if_present(
            &self.config_path,
            transaction_id,
            &cancel_message,
        ) {
            Ok(persisted) => {
                let snapshot = {
                    let mut st = self.lock_state();
                    if !is_same(&st) {
                        if st.result.as_ref().is_some_and(|result| {
                            result.transaction_id == transaction_id
                                && result.outcome == InstallOutcome::Cancelled
                        }) {
                            return Ok(self.build_snapshot(&st));
                        }
                        return Err(UpdateActionError::conflict(
                            "update_not_cancellable",
                            "启动器更新已提交或状态已变化，取消未生效。",
                        ));
                    }
                    let active = st.active_install.take().expect("checked active install");
                    st.result = Some(persisted.map(result_view_from_persisted).unwrap_or(
                        UpdateResultView {
                            transaction_id: transaction_id.to_string(),
                            version: active.view.version.clone(),
                            outcome: InstallOutcome::Cancelled,
                            phase: "cancelled".to_string(),
                            message: cancel_message.clone(),
                            at: timefmt::now_rfc3339(),
                        },
                    ));
                    self.build_snapshot(&st)
                };
                self.send_changed();
                self.log_message(&format!("启动器更新已取消：{cancel_message}"));
                Ok(snapshot)
            }
            Err(error) => {
                let message = format!(
                    "取消清理已由安装端口确认（原阶段：{phase_at_cancel}），但无法确认取消发生在提交前，未写入取消结果：{error}"
                );
                {
                    let mut st = self.lock_state();
                    if let Some(active) = st
                        .active_install
                        .as_mut()
                        .filter(|active| active.token == token)
                    {
                        active.view.phase = "cancel-unconfirmed".to_string();
                        active.view.detail = message.clone();
                        active.view.cancellable = false;
                        if let Some(operation) = active.operation.as_ref() {
                            operation.update_launcher_update(
                                "cancel-unconfirmed",
                                message.clone(),
                                active.view.completed,
                                active.view.total,
                                false,
                            );
                        }
                    }
                }
                self.send_changed();
                Err(UpdateActionError::conflict("cancel_not_persisted", message))
            }
        }
    }

    ///
    /// 它**不等待**安装端口证明清理完成，也不得用于退出确认：退出守卫必须调用
    /// [`Self::cancel_for_exit`] / [`Self::cancel_install_and_wait`]，先取得端口清理确认，
    /// 等待本地包装任务结束，再写入中止结果。保留此函数只为不破坏既有同步调用者的行为。
    pub fn cancel_install(
        &self,
        transaction_id: &str,
        reason: &str,
    ) -> Result<LauncherUpdateSnapshot, UpdateActionError> {
        Self::validate_transaction_arg(transaction_id)?;
        let cancel_message = if reason.trim().is_empty() {
            "更新已取消"
        } else {
            reason
        };
        let changed = {
            let mut st = self.lock_state();
            if let Some(active) = st.active_install.as_ref() {
                if active.view.transaction_id != transaction_id {
                    return Err(UpdateActionError::conflict(
                        "transaction_stale",
                        "提供的更新事务编号已过期，请刷新后重试",
                    ));
                }
            } else if st.result.as_ref().is_some_and(|result| {
                result.transaction_id == transaction_id
                    && result.outcome == InstallOutcome::Cancelled
            }) {
                return Ok(self.build_snapshot(&st));
            } else {
                return Err(UpdateActionError::conflict(
                    "transaction_stale",
                    "该更新事务不存在或已经结束",
                ));
            }
            let persisted = match super::recovery::persist_precommit_abort_if_present(
                &self.config_path,
                transaction_id,
                cancel_message,
            ) {
                Ok(result) => result.map(result_view_from_persisted),
                Err(error) => {
                    return Err(UpdateActionError::conflict(
                        "cancel_not_persisted",
                        format!("无法确认取消发生在提交前，未写入取消结果：{error}"),
                    ));
                }
            };
            let active = st.active_install.take().expect("checked active install");
            if let Some(handle) = active.handle.as_ref() {
                handle.abort();
            }
            st.result = Some(persisted.unwrap_or(UpdateResultView {
                transaction_id: active.view.transaction_id,
                version: active.view.version,
                outcome: InstallOutcome::Cancelled,
                phase: "cancelled".to_string(),
                message: cancel_message.to_string(),
                at: timefmt::now_rfc3339(),
            }));
            true
        };
        if changed {
            self.send_changed();
        }
        Ok(self.snapshot())
    }
}

fn append_service_warning(current: &mut Option<String>, addition: String) {
    if addition.trim().is_empty() {
        return;
    }
    match current {
        Some(existing) if !existing.trim().is_empty() => {
            existing.push('；');
            existing.push_str(&addition);
        }
        _ => *current = Some(addition),
    }
}

fn result_view_from_persisted(result: super::recovery::PersistedUpdateResult) -> UpdateResultView {
    UpdateResultView {
        transaction_id: result.transaction_id,
        version: result.version,
        outcome: match result.outcome {
            super::transaction::TransactionOutcome::Success => InstallOutcome::Success,
            super::transaction::TransactionOutcome::Aborted => InstallOutcome::Cancelled,
            _ => InstallOutcome::Failed,
        },
        phase: result.phase.as_str().to_string(),
        message: result.message,
        at: result.at,
    }
}

fn failed_discovery(message: String) -> super::release::Discovery {
    super::release::Discovery {
        outcome: CheckOutcome::Failed { message },
        candidate: None,
        download: None,
        missing_platform_reason: None,
        release_page_url: None,
    }
}
