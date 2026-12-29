//! CR-30：提交写前准备、监督者持锁确认与退出准入的同锁线性化。
//!
//! 协议分两段：先在协调器同一把状态锁内检查退出并登记 `AwaitingAck` 占位（任何已有
//! 退出或提交立即拒绝，prepare 不会被调用）；随后在锁外完成可回滚的写前准备
//! （交接核验 + 事务 CommitPending）。只有监督者确认已持事务 OS 锁、并再次回锁复核
//! 退出仍未抢先之后，才发布不可取消的 `Committed`。任何确认前失败都清除预备态并中止事务。
//! 本模块不宣称多文件 rename 原子或 SIGKILL/断电保证；那由事务日志与恢复协议约束。

use std::fmt;
use std::path::{Path, PathBuf};
use std::process::Child;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::lifecycle::{CommitGateReject, LifecycleCoordinator, LifecyclePhase, UpdateCommitLease};
use crate::retention::{ProcessObserver, SystemObserver};
use crate::timefmt;
use crate::update::handoff;
use crate::update::recovery;
use crate::update::supervisor;
use crate::update::transaction as tx;

/// 一次提交请求：事务目录由 `config_path` 与事务 ID 绑定派生。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UpdateCommitRequest {
    pub config_path: PathBuf,
    pub transaction_id: String,
    pub target_version: String,
}

impl UpdateCommitRequest {
    pub fn new(
        config_path: impl Into<PathBuf>,
        transaction_id: impl Into<String>,
        target_version: impl Into<String>,
    ) -> Result<Self, String> {
        let request = Self {
            config_path: config_path.into(),
            transaction_id: transaction_id.into(),
            target_version: target_version.into(),
        };
        if request.config_path.as_os_str().is_empty() {
            return Err("提交请求缺少 configPath".to_string());
        }
        handoff::validate_update_handoff_binding(&request.transaction_id, &request.target_version)?;
        Ok(request)
    }
}

/// 写前准备的产物；只在本次尝试内有效，失败时由 preparation 回滚/中止。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PreparedCommit {
    transaction_id: String,
    target_version: String,
    transaction_dir: PathBuf,
}

impl PreparedCommit {
    pub fn new(
        transaction_id: impl Into<String>,
        target_version: impl Into<String>,
        transaction_dir: impl Into<PathBuf>,
    ) -> Result<Self, String> {
        let prepared = Self {
            transaction_id: transaction_id.into(),
            target_version: target_version.into(),
            transaction_dir: transaction_dir.into(),
        };
        handoff::validate_update_handoff_binding(
            &prepared.transaction_id,
            &prepared.target_version,
        )?;
        if prepared.transaction_dir.as_os_str().is_empty() {
            return Err("提交准备缺少事务目录".to_string());
        }
        Ok(prepared)
    }

    pub fn transaction_id(&self) -> &str {
        &self.transaction_id
    }
    pub fn target_version(&self) -> &str {
        &self.target_version
    }
    pub fn transaction_dir(&self) -> &Path {
        &self.transaction_dir
    }
}

/// 监督者持锁确认（commit ack）。它不代表切换已经发生，只代表提交可以不可取消地发布。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SupervisorAck {
    pub supervisor_id: String,
    pub pid: u32,
}

/// 写前准备端口（可注入；生产实现为交接核验 + 事务日志 CommitPending）。
pub trait UpdateCommitPreparation: Send + Sync {
    /// 在协调器状态锁外执行。失败返回错误；实现需保证失败可回滚或可恢复。
    fn prepare(&self, request: &UpdateCommitRequest) -> Result<PreparedCommit, String>;
    /// 中止提交前已写入的准备。`prepared=None` 表示 prepare 返回失败后的清理。
    fn abort(
        &self,
        request: &UpdateCommitRequest,
        prepared: Option<&PreparedCommit>,
        reason: &str,
    ) -> Result<(), String>;
}

/// 监督者端口（可注入；生产实现拉起真实监督者并核验 OS 锁）。
pub trait UpdateCommitSupervisor: Send + Sync {
    fn launch_and_confirm(&self, prepared: &PreparedCommit) -> Result<SupervisorAck, String>;
    /// 协调器已发布不可取消提交：移交驻留监督者（例如关闭子进程句柄但不终止/不等待）。
    /// 只有这一显式移交之后才不再承认 `abandon`；成功返回提交凭据前必须调用。
    fn commit_confirmed(&self, prepared: &PreparedCommit);
    /// 仅在尚未发布不可取消提交时调用：停止本次拉起的监督者，不触碰已提交事务。
    fn abandon(&self, prepared: &PreparedCommit);
}

/// 生产写前准备：验证更新交接，再把事务从 HandoffPrepared 推进到 CommitPending。
/// 观察器可注入用于测试进程身份边界；默认系统观察器。
#[derive(Clone)]
pub struct ProductionPreparation {
    observer: Arc<dyn ProcessObserver + Send + Sync>,
}

impl ProductionPreparation {
    pub fn system() -> Self {
        Self {
            observer: Arc::new(SystemObserver),
        }
    }
    pub fn with_observer(observer: Arc<dyn ProcessObserver + Send + Sync>) -> Self {
        Self { observer }
    }
}

impl Default for ProductionPreparation {
    fn default() -> Self {
        Self::system()
    }
}

impl UpdateCommitPreparation for ProductionPreparation {
    fn prepare(&self, request: &UpdateCommitRequest) -> Result<PreparedCommit, String> {
        let txdir = tx::transaction_dir(&request.config_path, &request.transaction_id)?;
        let view = tx::load_transaction(&txdir)?;
        if view.is_unknown() {
            return Err(format!(
                "事务 {} 状态未知或不完整，拒绝准备提交",
                request.transaction_id
            ));
        }
        let state = view.state.ok_or_else(|| "事务状态缺失".to_string())?;
        state.validate()?;
        if state.transaction_id != request.transaction_id
            || txdir != tx::transaction_dir(&request.config_path, &state.transaction_id)?
        {
            return Err("事务身份与提交请求不一致".to_string());
        }
        if state.version != request.target_version {
            return Err(format!(
                "事务目标版本 {} 与提交请求 {} 不一致",
                state.version, request.target_version
            ));
        }
        if state.phase != tx::TransactionPhase::HandoffPrepared {
            return Err(format!(
                "事务当前阶段 {} 不能进入提交准备（需要 handoff-prepared）",
                state.phase.as_str()
            ));
        }
        handoff::verify_update_handoff(
            &request.config_path,
            &request.transaction_id,
            &request.target_version,
            self.observer.as_ref(),
        )?;
        let mut next = state;
        next.phase = tx::TransactionPhase::CommitPending;
        next.revision = next
            .revision
            .checked_add(1)
            .ok_or_else(|| "事务 revision 溢出".to_string())?;
        next.updated_at = timefmt::now_rfc3339();
        tx::persist_transaction_state(&txdir, &next)?;
        PreparedCommit::new(
            request.transaction_id.clone(),
            request.target_version.clone(),
            txdir,
        )
    }

    fn abort(
        &self,
        request: &UpdateCommitRequest,
        _prepared: Option<&PreparedCommit>,
        reason: &str,
    ) -> Result<(), String> {
        let txdir = tx::transaction_dir(&request.config_path, &request.transaction_id)?;
        if !txdir.is_dir() {
            return Ok(());
        }
        recovery::abort_before_commit(&request.config_path, &txdir, reason).map(|_| ())
    }
}

/// 真实监督者端口：启动可注入路径的监督者进程，只接受“进程身份 + 同一事务 OS 锁”双重核验的 ack。
pub struct LauncherSupervisor {
    program: PathBuf,
    timeout: Duration,
    /// 仅在 ack 确认前持有子进程句柄；确认成功后移交驻留，abandon 才终止它。
    child: Mutex<Option<Child>>,
}

impl LauncherSupervisor {
    pub fn new(program: impl Into<PathBuf>, timeout: Duration) -> Result<Self, String> {
        let program = program.into();
        if program.as_os_str().is_empty() {
            return Err("监督者可执行文件路径为空".to_string());
        }
        Ok(Self {
            program,
            timeout,
            child: Mutex::new(None),
        })
    }

    pub fn for_current_exe(timeout: Duration) -> Result<Self, String> {
        let program =
            std::env::current_exe().map_err(|err| format!("读取当前可执行文件路径失败：{err}"))?;
        Self::new(program, timeout)
    }
}

fn stop_and_reap(child: Child) {
    let mut child = child;
    let _ = child.kill();
    let _ = child.wait();
}

impl UpdateCommitSupervisor for LauncherSupervisor {
    fn launch_and_confirm(&self, prepared: &PreparedCommit) -> Result<SupervisorAck, String> {
        let mut slot = self
            .child
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if slot.is_some() {
            return Err("监督者端口同一时刻只能负责一次尚未结束的确认".to_string());
        }
        let spawn = supervisor::spawn_supervisor_from(&self.program, prepared.transaction_dir())?;
        let expected_id = spawn.supervisor_id.clone();
        let expected_pid = spawn.pid;
        *slot = Some(spawn.child);
        match supervisor::wait_for_supervisor_commit_ack(prepared.transaction_dir(), self.timeout) {
            Ok(record) if record.supervisor_id == expected_id && record.pid == expected_pid => {
                // 仍持有子进程句柄直到协调器真正发布提交；期间若退出抢先，
                // abandon 必须还能终止本次尚未发布的监督者，阻止它继续推进切换。
                Ok(SupervisorAck {
                    supervisor_id: expected_id,
                    pid: expected_pid,
                })
            }
            Ok(record) => {
                if let Some(child) = slot.take() {
                    stop_and_reap(child);
                }
                Err(format!(
                    "监督者确认与本次启动不一致：期望 {expected_id}/{expected_pid}，观察到 {}/{}",
                    record.supervisor_id, record.pid
                ))
            }
            Err(err) => {
                if let Some(child) = slot.take() {
                    stop_and_reap(child);
                }
                Err(err)
            }
        }
    }

    fn commit_confirmed(&self, _prepared: &PreparedCommit) {
        let mut slot = self
            .child
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(child) = slot.take() {
            // 显式移交驻留：不 kill、不 wait、不触发 Drop 时的清理。
            std::mem::forget(child);
        }
    }

    fn abandon(&self, _prepared: &PreparedCommit) {
        let mut slot = self
            .child
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(child) = slot.take() {
            stop_and_reap(child);
        }
    }
}

impl Drop for LauncherSupervisor {
    fn drop(&mut self) {
        let child = self
            .child
            .get_mut()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        if let Some(child) = child {
            stop_and_reap(child);
        }
    }
}

/// 提交失败原因。只有 RollbackFailed 表示内存/持久准备态可能仍未清净，须按恢复协议处理。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UpdateCommitError {
    PrepareFailed(String),
    ExitFirst(LifecyclePhase),
    SupervisorNotAcknowledged(String),
    CommitRejected(CommitGateReject),
    RollbackFailed { cause: String, rollback: String },
}

impl UpdateCommitError {
    pub fn is_exit_first(&self) -> bool {
        matches!(self, Self::ExitFirst(_))
    }
    pub fn is_committed(&self) -> bool {
        false
    }
}

impl fmt::Display for UpdateCommitError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::PrepareFailed(message) => write!(f, "更新提交准备失败：{message}"),
            Self::ExitFirst(phase) => {
                write!(f, "退出已先确认（当前阶段 {}），更新不提交", phase.as_str())
            }
            Self::SupervisorNotAcknowledged(message) => {
                write!(f, "监督者未确认持锁，更新未提交：{message}")
            }
            Self::CommitRejected(reject) => write!(f, "更新提交被拒绝：{reject}"),
            Self::RollbackFailed { cause, rollback } => {
                write!(f, "{cause}；回滚准备态也未完成：{rollback}")
            }
        }
    }
}

impl std::error::Error for UpdateCommitError {}

fn reject_to_error(reject: CommitGateReject) -> UpdateCommitError {
    match reject {
        CommitGateReject::ExitInProgress(phase) => UpdateCommitError::ExitFirst(phase),
        other => UpdateCommitError::CommitRejected(other),
    }
}

fn rollback_attempt(
    coordinator: &LifecycleCoordinator,
    request: &UpdateCommitRequest,
    prepared: &PreparedCommit,
    preparation: &Arc<dyn UpdateCommitPreparation>,
    supervisor: &Arc<dyn UpdateCommitSupervisor>,
    cause: UpdateCommitError,
    reason: &str,
) -> UpdateCommitError {
    // 先停监督者（释放其 OS 锁并阻止其继续观察事务），再清同锁预备态，最后按事务协议中止。
    supervisor.abandon(prepared);
    let gate_cleared = coordinator.rollback_update_commit(&request.transaction_id);
    let abort_result = preparation.abort(request, Some(prepared), reason);
    let mut problems = Vec::new();
    if !gate_cleared {
        problems.push("协调器预备态已变化，无法回滚为未提交".to_string());
    }
    if let Err(err) = abort_result {
        problems.push(format!("写前准备中止失败：{err}"));
    }
    if problems.is_empty() {
        cause
    } else {
        UpdateCommitError::RollbackFailed {
            cause: cause.to_string(),
            rollback: problems.join("；"),
        }
    }
}

/// 完整提交协议入口：写前准备（锁外）→ 同锁登记等待 ack → 监督者持锁确认（锁外）→
/// 回同一把锁复核并发布不可取消提交。提交前任何失败都清理内存预备态并尝试中止持久准备。
///
/// 调用方需要对同一事务的并发提交尝试串行化（`UpdateService` 实际入口已串行化）；
/// 退出无需串行化：它与本函数通过 `LifecycleCoordinator` 的同一把状态锁竞争。
pub async fn commit_after_prepare(
    coordinator: &Arc<LifecycleCoordinator>,
    request: &UpdateCommitRequest,
    preparation: Arc<dyn UpdateCommitPreparation>,
    supervisor: Arc<dyn UpdateCommitSupervisor>,
) -> Result<UpdateCommitLease, UpdateCommitError> {
    // 先在协调器同一把锁内登记待确认预备态，再允许任何写前 I/O。已 GuardPending/Finalizing/
    // Exited 或已有提交/重启登记时不执行 prepare，也不触碰事务成功态。
    if let Err(reject) = coordinator.begin_update_commit(&request.transaction_id) {
        return Err(reject_to_error(reject));
    }
    let prepared = match preparation.prepare(request) {
        Ok(prepared) => prepared,
        Err(message) => {
            let reason = format!("写前准备失败：{message}");
            let gate_cleared = coordinator.rollback_update_commit(&request.transaction_id);
            let abort_result = preparation.abort(request, None, &reason);
            let mut problems = Vec::new();
            if !gate_cleared {
                problems.push("协调器预备态已变化，无法回滚为未提交".to_string());
            }
            if let Err(err) = abort_result {
                problems.push(format!("写前准备中止失败：{err}"));
            }
            return if problems.is_empty() {
                Err(UpdateCommitError::PrepareFailed(message))
            } else {
                Err(UpdateCommitError::RollbackFailed {
                    cause: format!("写前准备失败：{message}"),
                    rollback: problems.join("；"),
                })
            };
        }
    };
    if prepared.transaction_id() != request.transaction_id
        || prepared.target_version() != request.target_version
    {
        let cause = UpdateCommitError::PrepareFailed("写前准备产物与提交请求不匹配".to_string());
        let reason = "写前准备产物归属不一致";
        return Err(rollback_attempt(
            coordinator,
            request,
            &prepared,
            &preparation,
            &supervisor,
            cause,
            reason,
        ));
    }
    if let Err(reject) = coordinator.verify_update_commit_prepared(&request.transaction_id) {
        // 准备期间退出抢先或预备态已变化：此时还没启动监督者，直接清理本次预备态并中止写前准备。
        let cause = reject_to_error(reject);
        let reason = "退出先于监督者确认，中止未提交的写前准备";
        return Err(rollback_attempt(
            coordinator,
            request,
            &prepared,
            &preparation,
            &supervisor,
            cause,
            reason,
        ));
    }
    let prepared_for_ack = prepared.clone();
    let supervisor_for_ack = Arc::clone(&supervisor);
    let ack_result = match tokio::task::spawn_blocking(move || {
        supervisor_for_ack.launch_and_confirm(&prepared_for_ack)
    })
    .await
    {
        Ok(result) => result,
        Err(err) => Err(format!("等待监督者确认的任务异常终止：{err}")),
    };
    if let Err(message) = ack_result {
        let cause = UpdateCommitError::SupervisorNotAcknowledged(message);
        return Err(rollback_attempt(
            coordinator,
            request,
            &prepared,
            &preparation,
            &supervisor,
            cause,
            "监督者未确认持锁，回滚写前准备",
        ));
    }
    if let Err(reject) = coordinator.finish_update_commit(&request.transaction_id) {
        let cause = reject_to_error(reject);
        return Err(rollback_attempt(
            coordinator,
            request,
            &prepared,
            &preparation,
            &supervisor,
            cause,
            "确认后退出已抢先或提交闸门失效，回滚写前准备",
        ));
    }
    // 发布已线性化成功，监督者从此独立驻留；此前它仍可被回滚路径终止。
    supervisor.commit_confirmed(&prepared);
    Ok(UpdateCommitLease::from_published(
        request.transaction_id.clone(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn request_rejects_invalid_binding() {
        assert!(UpdateCommitRequest::new("cfg.json", "", "1.0.0").is_err());
        assert!(UpdateCommitRequest::new("", "upd-1", "1.0.0").is_err());
        assert!(UpdateCommitRequest::new("cfg.json", "upd-1", "   ").is_err());
        assert!(UpdateCommitRequest::new("cfg.json", "upd-1", "99.0.0").is_ok());
    }
}
