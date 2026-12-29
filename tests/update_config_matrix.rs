#![cfg(windows)]
//! CR-27：隔离的真实 Windows 更新 × 退出配置矩阵。仅运行于 Windows 真实进程环境。

#[path = "update_matrix/cancel_exit.rs"]
mod cancel_exit;
#[path = "update_matrix/mod.rs"]
mod matrix;
#[allow(dead_code)]
#[path = "support/mod.rs"]
mod support;

use matrix::{DshState, Fault, run_case};

/// 矩阵子进程与进程内回归都触及同一测试进程环境/时序，显式串行（默认 cargo test 并发时亦然）。
static CR27_TEST_SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// 2(keep) × 2(dsh) × 4(阶段) = 16 个独立隔离场景；一个场景失败不掩盖其他场景的结果。
#[test]
fn cr27_keep_dsh_exit_by_dsh_state_and_update_phase_matrix() {
    let _serial = CR27_TEST_SERIAL
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let mut failures: Vec<String> = Vec::new();
    for keep in [false, true] {
        for state in [DshState::Running, DshState::Stopped] {
            for fault in [
                Fault::Prepare,
                Fault::Replace,
                Fault::Health,
                Fault::Success,
            ] {
                let label = format!("keep={keep} dsh={} fault={}", state.label(), fault.label());
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    run_case(keep, state, fault)
                }));
                if let Err(payload) = result {
                    let msg = payload
                        .downcast_ref::<String>()
                        .cloned()
                        .or_else(|| payload.downcast_ref::<&str>().map(|s| s.to_string()))
                        .unwrap_or_else(|| "non-string panic".to_string());
                    failures.push(format!("{label}: {msg}"));
                }
            }
        }
    }
    assert!(
        failures.is_empty(),
        "CR-27 矩阵失败 {}/16 场景；未通过清单如下：\n{}",
        failures.len(),
        failures.join("\n")
    );
}

/// 2(keep) × 取消/普通退出。取消用生产 Inner/生命周期入口与内存安装端口替身（非真实安装进程）；
/// 真实 fake-dsh 进程是受测对象；不宣称原生 UI/真实安装监督者取消。
#[test]
fn cr27_cancel_and_ordinary_exit_regressions() {
    let _serial = CR27_TEST_SERIAL
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    cancel_exit::run_regressions();
}
