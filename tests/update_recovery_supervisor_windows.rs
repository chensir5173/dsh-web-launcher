#![cfg(windows)]
#![allow(dead_code)]
//! Windows 实跑：真实受监看新实例（helper exe）经继承管道送出非法报告，监督者必须
//! 受控结束自己创建的新实例、回滚并只启动一次旧版；重复监督者入口与直接恢复入口
//! 都必须失败收口，不能第二次启动旧版。旧的“Windows 尚未支持健康提交”断言已不再成立，
//! 由真实失败路径取代；重复入口保护语义保持不变。

#[path = "support/mod.rs"]
mod support;
#[path = "windows_health_helper/mod.rs"]
mod win_health_helper;

use dsh_web_launcher::retention::SystemObserver;
use dsh_web_launcher::update::{recovery, supervisor, transaction as tx};
use std::fs;
use std::time::Duration;
use win_health_helper::{Scenario, claim_pid, count_occurrences, wait_supervisor_terminal};

const TX_ID: &str = "upd-cr22-windows-supervisor-0001";

#[test]
fn windows_health_failure_rolls_back_and_restart_never_launches_old_twice() {
    // malformed_report：真实 helper 从安装目录启动，写出 pid 与非法报告后保持存活。
    let scenario = Scenario::prepare("cr22-supervisor-health-windows", TX_ID, "malformed_report");
    let mut launched = scenario.start_supervisor();
    let supervisor_pid = launched.spawn.pid;
    let terminal = wait_supervisor_terminal(&scenario.txdir, Duration::from_secs(35));
    assert_eq!(
        terminal.status,
        tx::SupervisorStatus::Exited,
        "Windows 首启健康失败应走恢复而非留半途或谎报成功：{}",
        terminal.detail
    );
    assert!(
        terminal.detail.contains("已恢复旧安装并启动旧版本 pid="),
        "终态应真实说明恢复旧版：{}",
        terminal.detail
    );
    assert!(
        terminal.detail.contains("不是更新成功"),
        "必须明确不是更新成功：{}",
        terminal.detail
    );
    assert!(
        support::wait_until(Duration::from_secs(5), || !support::pid_alive(
            supervisor_pid
        )),
        "监督者写出终态后应退出"
    );
    let exit = launched
        .spawn
        .child
        .wait()
        .expect("reap detached supervisor");
    assert_eq!(exit.code(), Some(0), "监督者恢复并启动后退出码应为 0");

    let claim = scenario.txdir.join("recovery-relaunch.claimed");
    let old_pid = claim_pid(&claim);
    assert_ne!(
        old_pid, supervisor_pid,
        "启动的应是恢复的旧版而非监督者自身"
    );
    assert_ne!(old_pid, scenario.decoy_pid, "启动的不能是无关 decoy");
    let helper_pid = scenario.wait_helper_pid(Duration::from_secs(5));
    assert_ne!(
        helper_pid, supervisor_pid,
        "helper 应是被监督者创建的新实例"
    );
    assert!(
        support::wait_until(Duration::from_secs(10), || {
            !support::pid_alive(helper_pid) && !support::pid_alive(old_pid)
        }),
        "受监看 helper 必须在回滚前被受控结束，恢复旧版随后退出"
    );
    assert!(
        support::pid_alive(scenario.decoy_pid),
        "无关 decoy 不得被误杀"
    );

    let log = scenario.log();
    assert!(
        log.contains("受监看启动报告不是合法 JSON："),
        "失败原因应是真实报告校验错误，而不是平台未支持：\n{log}"
    );
    assert!(
        !log.contains("当前平台尚未接入继承健康报告管道"),
        "Windows 已真实接入健康通道：\n{log}"
    );
    assert!(
        log.contains("监督者创建的新实例已确认结束，开始从完整备份恢复旧版"),
        "必须先确认结束自己创建的新实例再回滚：\n{log}"
    );
    assert!(log.contains("已恢复旧安装并启动旧版本"), "log: {log}");
    assert_eq!(
        count_occurrences(&log, "已恢复旧安装并启动旧版本"),
        1,
        "真实恢复启动只应记录一次"
    );
    assert_eq!(
        count_occurrences(&log, "首次启动健康检查通过"),
        0,
        "失败路径不得记录健康通过"
    );

    let claim_before = fs::read(&claim).expect("claim before restart");
    let state_before = tx::load_transaction(&scenario.txdir)
        .expect("reload transaction")
        .state
        .expect("rolled-back state");
    assert_eq!(
        state_before.phase,
        tx::TransactionPhase::RolledBackHealthFailed
    );
    let result_before = state_before.result.expect("persisted rollback result");
    assert_eq!(
        result_before.outcome,
        tx::TransactionOutcome::FirstStartFailedRolledBack
    );

    // 同一事务再次执行真实监督者入口：已领取唯一启动权，必须失败收口，不启动第二次。
    let second = supervisor::run_supervisor_with(&scenario.txdir, &SystemObserver);
    assert_ne!(second, 0, "重复监督者应非零退出");
    let after = tx::load_supervisor_state(&scenario.txdir)
        .expect("second supervisor state")
        .expect("second terminal state");
    assert_eq!(after.status, tx::SupervisorStatus::Failed);
    assert!(
        after.detail.contains("不重复启动"),
        "应说明唯一启动权已消耗：{}",
        after.detail
    );
    assert_eq!(
        fs::read(&claim).expect("claim after restart"),
        claim_before,
        "重复入口不得改写唯一启动凭据"
    );
    let log_after = scenario.log();
    assert_eq!(
        count_occurrences(&log_after, "已恢复旧安装并启动旧版本"),
        1,
        "重复监督者不得第二次启动或记录启动成功"
    );
    assert_eq!(
        tx::load_transaction(&scenario.txdir)
            .expect("reload transaction after restart")
            .state
            .expect("state after restart")
            .phase,
        tx::TransactionPhase::RolledBackHealthFailed,
        "再次进入不得改回成功或重做回滚"
    );
    let result_after = tx::load_transaction(&scenario.txdir)
        .expect("reload result after restart")
        .state
        .expect("state after restart")
        .result
        .expect("rollback result stays persisted");
    assert_eq!(
        result_after.outcome,
        tx::TransactionOutcome::FirstStartFailedRolledBack
    );
    assert!(!result_after.message.contains("更新成功"));

    assert!(
        recovery::launch_recovered_launcher(&scenario.config, &scenario.txdir).is_err(),
        "直接重复启动入口也必须拒绝"
    );
    assert_eq!(
        fs::read(&claim).expect("claim after direct retry"),
        claim_before
    );
    assert!(support::wait_until(Duration::from_secs(10), || {
        !support::pid_alive(old_pid)
    }));
    assert!(support::pid_alive(scenario.decoy_pid), "decoy 全程不受影响");
}
