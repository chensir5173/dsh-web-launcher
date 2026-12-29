//! 启动器更新的统一只读准入判断。
//! 生产写入入口在生命周期 `state` 锁内重算这份判断并登记，不能把展示快照当作许可。

use super::service::UpdateBlockedReason;
use crate::lifecycle::LifecyclePhase;
use crate::operations::{OperationInfo, OperationKind};
use crate::process::RunState;

pub(crate) fn blocked_reason(
    phase: LifecyclePhase,
    operations: &[OperationInfo],
    process_control_pending: bool,
    runtime: RunState,
) -> Option<UpdateBlockedReason> {
    match phase {
        LifecyclePhase::Normal => {}
        LifecyclePhase::ClosePrompt => {
            return Some(UpdateBlockedReason::lifecycle(
                "关闭窗口确认框正在等待处理，请先完成关闭选择后再更新启动器。",
            ));
        }
        LifecyclePhase::GuardPending => {
            return Some(UpdateBlockedReason::lifecycle(
                "退出确认或收尾正在进行，请先取消退出或结束后重新打开启动器。",
            ));
        }
        LifecyclePhase::Finalizing => {
            return Some(UpdateBlockedReason::lifecycle(
                "启动器正在退出，不能开始更新。",
            ));
        }
        LifecyclePhase::Exited => {
            return Some(UpdateBlockedReason::lifecycle(
                "启动器已经退出，不能开始更新。",
            ));
        }
    }
    if let Some(operation) = operations.iter().find(|operation| {
        matches!(
            operation.kind,
            OperationKind::Upgrade | OperationKind::PluginWrite
        )
    }) {
        let kind = if operation.kind == OperationKind::Upgrade {
            "DSH 升级"
        } else {
            "插件写操作"
        };
        return Some(UpdateBlockedReason::operation(format!(
            "{kind}「{}」正在进行，完成或取消后才能更新启动器。",
            operation.title
        )));
    }
    if operations
        .iter()
        .any(|operation| operation.kind == OperationKind::LauncherUpdate)
    {
        return Some(UpdateBlockedReason::operation(
            "启动器更新正在进行，请等待本次更新结束。",
        ));
    }
    if process_control_pending || matches!(runtime, RunState::Starting | RunState::Stopping) {
        return Some(UpdateBlockedReason::dsh_transition());
    }
    None
}
