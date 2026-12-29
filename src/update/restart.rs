//! CR-30：更新已提交后的专用旧退出收尾（UpdateRestart）。
//!
//! 它与普通退出收尾严格分离：不取消更新、不终止/保留 dsh、不写退出配置，也不进入
//! 普通 GuardPending/Finalizing/Exited。只执行一次宿主清理，并在协调器同一把锁内
//! 把本次提交从 RestartRunning 标到 RestartExited；切换/重启由监督者唯一负责。

use std::panic::{AssertUnwindSafe, catch_unwind};

use crate::lifecycle::{LifecycleCoordinator, UpdateCommitStage, UpdateRestartStart};

/// 专用 UpdateRestart 的一次性结果。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UpdateRestartCompletion {
    pub transaction_id: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UpdateRestartReport {
    pub transaction_id: String,
    pub outcome: Result<UpdateRestartCompletion, String>,
}

impl UpdateRestartReport {
    pub fn is_success(&self) -> bool {
        self.outcome.is_ok()
    }
}

/// 唯一驱动者认领后执行：宿主清理 -> 同锁标记 UpdateRestart 完成。
/// 只有已认领（RestartRunning）且事务 ID 匹配的这一轮才会运行 cleanup；
/// cleanup 只得执行一次，普通退出 finalization 不参与、也不会被启动。
/// cleanup 返回 Err（宿主窗口线程超时/取消失败）或 panic 时如实报告失败，
/// 不标记 RestartExited，由调用方保留失败结果供重读，绝不伪报已清理。
pub fn perform_update_restart<F>(
    coordinator: &LifecycleCoordinator,
    transaction_id: &str,
    host_cleanup: F,
) -> UpdateRestartReport
where
    F: FnOnce() -> Result<(), String>,
{
    let failed = |message: String| UpdateRestartReport {
        transaction_id: transaction_id.to_string(),
        outcome: Err(message),
    };
    let view = coordinator.update_commit_view();
    match view {
        Some(view)
            if view.transaction_id == transaction_id
                && view.stage == UpdateCommitStage::RestartRunning => {}
        Some(view) if view.transaction_id == transaction_id => {
            return failed(format!(
                "专用更新重启请求尚未被唯一认领或已结束（阶段 {}）",
                view.stage.as_str()
            ));
        }
        Some(view) => {
            return failed(format!(
                "专用更新重启事务不匹配：当前提交为 {}",
                view.transaction_id
            ));
        }
        None => return failed("没有已提交的更新，拒绝执行专用重启收尾".to_string()),
    }
    match catch_unwind(AssertUnwindSafe(host_cleanup)) {
        Ok(Ok(())) => {}
        Ok(Err(error)) => {
            return failed(format!("宿主清理失败，未标记退出完成：{error}"));
        }
        Err(payload) => {
            let message = if let Some(text) = payload.downcast_ref::<&str>() {
                (*text).to_string()
            } else if let Some(text) = payload.downcast_ref::<String>() {
                text.clone()
            } else {
                "未知异常".to_string()
            };
            return failed(format!("宿主清理异常中止，未标记退出完成：{message}"));
        }
    }
    if !coordinator.mark_update_restart_exited(transaction_id) {
        return failed("无法标记专用更新重启退出完成（阶段已变化或事务不匹配）".to_string());
    }
    UpdateRestartReport {
        transaction_id: transaction_id.to_string(),
        outcome: Ok(UpdateRestartCompletion {
            transaction_id: transaction_id.to_string(),
        }),
    }
}

/// 从已提交且已合并旧退出的协调器认领并直接执行一次（供只验证协议的调用方）。
/// 返回 None 表示当前没有已请求的专用重启（已提交但无退出请求不会自起）。
pub fn drive_requested_update_restart<F>(
    coordinator: &LifecycleCoordinator,
    host_cleanup: F,
) -> Option<UpdateRestartReport>
where
    F: FnOnce() -> Result<(), String>,
{
    match coordinator.begin_update_restart() {
        UpdateRestartStart::Started { transaction_id } => Some(perform_update_restart(
            coordinator,
            &transaction_id,
            host_cleanup,
        )),
        _ => None,
    }
}
