//! 启动器更新期间的退出守卫语义。
//!
//! 这里只根据**当前**登记项生成退出影响的真实说明；是否允许退出仍由
//! `LifecycleCoordinator` 与 `UpdateService` 的状态机决定。前端不能仅凭文案决定行为。

use crate::operations::{OperationInfo, OperationKind};

/// 确认退出时传给安装端口与取消结果的固定原因前缀；结果必须能追溯这是退出取消。
pub const EXIT_CANCEL_REASON: &str = "用户确认退出，更新将中止";

/// 活动更新的退出影响。普通升级/插件写操作返回 `None`，不改变它们的守卫协议。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UpdateExitImpact {
    /// 确认退出是否会中止（取消并清理）这次启动器更新。
    pub will_abort: bool,
    /// 面向用户和日志的真实退出影响说明，当前阶段来自登记项的实时值。
    pub reason: String,
}

/// 由守卫内实时操作集合推导退出对启动器更新的影响。
///
/// 只要存在一个仍明确标记为可取消的活动更新，就承诺并执行“退出将中止更新”；
/// 一旦更新进入提交/不可取消阶段（`cancellable == Some(false)`），这里绝不承诺中止。
/// 说明中不借用“更新期间保留 dsh 运行”的文案：确认退出首先取消的是更新本身。
pub fn update_exit_impact(operations: &[OperationInfo]) -> Option<UpdateExitImpact> {
    let updates: Vec<&OperationInfo> = operations
        .iter()
        .filter(|operation| operation.kind == OperationKind::LauncherUpdate)
        .collect();
    if updates.is_empty() {
        return None;
    }
    let cancellable = updates
        .iter()
        .any(|operation| operation.cancellable == Some(true));
    if cancellable {
        let phases: Vec<String> = updates
            .iter()
            .map(|operation| {
                operation
                    .phase
                    .clone()
                    .filter(|phase| !phase.trim().is_empty())
                    .or_else(|| {
                        operation
                            .version
                            .as_ref()
                            .map(|version| format!("版本 {version}"))
                    })
                    .unwrap_or_else(|| "准备中".to_string())
            })
            .collect();
        Some(UpdateExitImpact {
            will_abort: true,
            reason: format!(
                "退出将中止正在进行的启动器更新（当前阶段：{}）：确认退出会先取消本次更新，等待安装任务停止并清理临时候选与监督者准备，更新不会继续。取消守卫则更新继续。",
                phases.join("、")
            ),
        })
    } else {
        Some(UpdateExitImpact {
            will_abort: false,
            reason: "启动器更新正在提交或已不可取消：退出不会中止该更新，更新由提交流程继续处理。"
                .to_string(),
        })
    }
}

/// 退出确认触发的取消原因，附带请求取消时的原阶段，供安装端口与结果记录使用。
/// 调用方未给原因时使用固定退出取消原因；自定义原因也保留原阶段便于排障。
pub fn exit_cancel_message(phase: &str, reason: &str) -> String {
    let reason = reason.trim();
    let base = if reason.is_empty() {
        EXIT_CANCEL_REASON
    } else {
        reason
    };
    let phase = phase.trim();
    if phase.is_empty() {
        base.to_string()
    } else {
        format!("{base}（取消时阶段：{phase}）")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::operations::{NewOperation, OperationHandle, OperationRegistry};
    use std::sync::Arc;

    fn registered(spec: NewOperation) -> (Arc<OperationRegistry>, OperationHandle, OperationInfo) {
        let registry = Arc::new(OperationRegistry::new());
        let handle = registry.insert(spec);
        let info = handle.snapshot().expect("active operation snapshot");
        (registry, handle, info)
    }

    #[test]
    fn impact_is_absent_for_non_update_operations() {
        let (_registry, _handle, info) = registered(NewOperation::upgrade("升级", "进行中"));
        assert!(update_exit_impact(std::slice::from_ref(&info)).is_none());
    }

    #[test]
    fn cancellable_update_states_abort_and_stage() {
        let (_registry, _handle, info) = registered(NewOperation::launcher_update(
            "upd-1",
            "1.2.3",
            "downloading",
            "下载中",
        ));
        let impact = update_exit_impact(&[info]).expect("update impact");
        assert!(impact.will_abort);
        assert!(impact.reason.contains("退出将中止"));
        assert!(impact.reason.contains("downloading"));
        assert!(!impact.reason.contains("保留"));
    }

    #[test]
    fn non_cancellable_update_never_promises_abort() {
        let mut spec = NewOperation::launcher_update("upd-1", "1.2.3", "committing", "正在提交");
        spec.cancellable = Some(false);
        let (_registry, _handle, info) = registered(spec);
        let impact = update_exit_impact(&[info]).expect("update impact");
        assert!(!impact.will_abort);
        assert!(!impact.reason.contains("退出将中止"));
        assert!(impact.reason.contains("不会中止"));
    }
}
