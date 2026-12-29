#![cfg(windows)]
#![allow(dead_code)]

//! Windows 实跑：真实 TCP 健康交换（生产 probe/commit + 生产路由），以及真实监督者
//! 从安装目录启动替换后的可执行文件（集成测试 exe 副本），经继承匿名管道报告，
//! 完成提交/备份轮换或受控失败回滚；无关 decoy 进程必须全程不受影响。

#[path = "support/mod.rs"]
mod support;
#[path = "windows_health_helper/mod.rs"]
mod win_health_helper;

use dsh_web_launcher::update::backup;
use dsh_web_launcher::update::health;
use dsh_web_launcher::update::transaction as tx;
use std::fs;
use std::path::Path;
use std::sync::Mutex;
use std::time::{Duration, Instant};
use win_health_helper::{
    NEW_VERSION, OLD_VERSION, Scenario, claim_pid, count_occurrences, marker_for,
    wait_supervisor_terminal,
};

// 场景都会拉起真实的监督者/helper/decoy 进程；串行执行避免相互争抢造成计时噪声，
// 也让唯一 60 秒超时用例的耗时断言可解释。
static SCENARIO_LOCK: Mutex<()> = Mutex::new(());

fn scenario_guard() -> std::sync::MutexGuard<'static, ()> {
    SCENARIO_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

async fn blocking_probe(
    port: u16,
    challenge: health::HealthChallenge,
    expected: health::HealthExpectation,
) -> Result<health::VerifiedHealth, health::HealthCheckError> {
    tokio::task::spawn_blocking(move || {
        health::probe_supervised_health(port, &challenge, &expected)
    })
    .await
    .expect("join blocking health probe")
}

async fn blocking_commit(
    port: u16,
    challenge: health::HealthChallenge,
) -> Result<(), health::HealthCheckError> {
    tokio::task::spawn_blocking(move || health::request_supervised_commit(port, &challenge))
        .await
        .expect("join blocking health commit")
}

fn assert_no_file_contains(root: &Path, needle: &str) {
    assert!(!needle.is_empty(), "needle must not be empty");
    let mut pending = vec![root.to_path_buf()];
    let mut scanned = 0usize;
    while let Some(dir) = pending.pop() {
        let entries =
            fs::read_dir(&dir).unwrap_or_else(|err| panic!("read dir {}: {err}", dir.display()));
        for entry in entries {
            let entry = entry.expect("dir entry");
            let path = entry.path();
            let file_type = entry.file_type().expect("file type");
            if file_type.is_dir() {
                pending.push(path);
            } else if file_type.is_file() {
                scanned += 1;
                let bytes =
                    fs::read(&path).unwrap_or_else(|err| panic!("read {}: {err}", path.display()));
                assert!(
                    !bytes
                        .windows(needle.len())
                        .any(|window| window == needle.as_bytes()),
                    "挑战文本不应持久化到 {}",
                    path.display()
                );
            }
        }
    }
    assert!(scanned > 0, "应扫描到 {} 下的持久化文件", root.display());
}

#[test]
fn windows_health_tcp_exchange_validates_challenge_identity_and_commit() {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("build runtime for real TCP health exchange");
    runtime.block_on(async {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind real TCP health listener");
        let port = listener.local_addr().expect("health listener addr").port();
        let challenge = health::HealthChallenge::generate().expect("generate challenge");
        let wrong_challenge =
            health::HealthChallenge::generate().expect("generate wrong challenge");
        let transaction_id = "upd-win-health-tcp-0001".to_string();
        let instance_id = "win-health-tcp-instance".to_string();
        let pid = std::process::id();
        let (commit_tx, mut commit_rx) = tokio::sync::oneshot::channel::<()>();
        let router = health::supervised_health_router(
            challenge.clone(),
            transaction_id.clone(),
            instance_id.clone(),
            pid,
            commit_tx,
        );
        let server = tokio::spawn(async move {
            axum::serve(listener, router)
                .await
                .expect("serve production supervised health router");
        });
        let expected = health::HealthExpectation {
            target_version: env!("CARGO_PKG_VERSION").to_string(),
            transaction_id: transaction_id.clone(),
            pid,
        };

        let verified = blocking_probe(port, challenge.clone(), expected.clone())
            .await
            .expect("matching real TCP health response accepted");
        assert_eq!(
            verified,
            health::VerifiedHealth {
                version: env!("CARGO_PKG_VERSION").to_string(),
                transaction_id: transaction_id.clone(),
                instance_id: instance_id.clone(),
                pid,
            }
        );

        let error = blocking_probe(
            port,
            challenge.clone(),
            health::HealthExpectation {
                target_version: "0.0.0-wrong".to_string(),
                ..expected.clone()
            },
        )
        .await
        .expect_err("wrong target version must be rejected");
        assert_eq!(
            error,
            health::HealthCheckError::VersionMismatch {
                expected: "0.0.0-wrong".to_string(),
                actual: env!("CARGO_PKG_VERSION").to_string(),
            }
        );

        let error = blocking_probe(
            port,
            challenge.clone(),
            health::HealthExpectation {
                transaction_id: "upd-win-health-tcp-other".to_string(),
                ..expected.clone()
            },
        )
        .await
        .expect_err("wrong transaction must be rejected");
        assert_eq!(
            error,
            health::HealthCheckError::TransactionMismatch {
                expected: "upd-win-health-tcp-other".to_string(),
                actual: transaction_id.clone(),
            }
        );

        let other_pid = pid.wrapping_add(1);
        let error = blocking_probe(
            port,
            challenge.clone(),
            health::HealthExpectation {
                pid: other_pid,
                ..expected.clone()
            },
        )
        .await
        .expect_err("wrong PID must be rejected");
        assert_eq!(
            error,
            health::HealthCheckError::PidMismatch {
                expected: other_pid,
                actual: pid
            }
        );

        let error = blocking_probe(port, wrong_challenge.clone(), expected.clone())
            .await
            .expect_err("wrong challenge must be rejected");
        assert_eq!(error, health::HealthCheckError::ChallengeRejected);

        let error = blocking_commit(port, wrong_challenge.clone())
            .await
            .expect_err("commit with wrong challenge must be rejected");
        assert_eq!(error, health::HealthCheckError::ChallengeRejected);
        assert!(
            matches!(
                commit_rx.try_recv(),
                Err(tokio::sync::oneshot::error::TryRecvError::Empty)
            ),
            "被拒绝的 commit 不得唤醒受监看实例"
        );

        blocking_commit(port, challenge.clone())
            .await
            .expect("authorized real TCP commit accepted");
        assert_eq!(
            commit_rx
                .await
                .expect("commit signal delivered to instance"),
            ()
        );

        let error = blocking_commit(port, challenge.clone())
            .await
            .expect_err("commit must be one-shot");
        assert_eq!(error, health::HealthCheckError::HttpStatus(409));

        server.abort();
        let _ = server.await;
    });
}

#[test]
fn windows_healthy_supervised_first_start_commits_persists_rotates_and_keeps_new_instance_alive() {
    let _guard = scenario_guard();
    let tx_id = "upd-win-health-e2e-healthy-0001";
    let scenario = Scenario::prepare("win-health-e2e", tx_id, "healthy");
    let mut run = scenario.start_supervisor();
    let supervisor_pid = run.spawn.pid;
    let terminal = wait_supervisor_terminal(&scenario.txdir, Duration::from_secs(35));
    assert_eq!(
        terminal.status,
        tx::SupervisorStatus::Exited,
        "healthy supervisor terminal detail: {}",
        terminal.detail
    );
    assert_eq!(terminal.detail, "监督者已完成首次启动健康提交");
    assert!(
        support::wait_until(Duration::from_secs(5), || !support::pid_alive(
            supervisor_pid
        )),
        "提交完成后监督者应正常退场"
    );
    let exit = run.spawn.child.wait().expect("reap healthy supervisor");
    assert_eq!(exit.code(), Some(0), "监督者完成提交后退出码应为 0");

    let helper_pid = scenario.wait_helper_pid(Duration::from_secs(5));
    assert_ne!(helper_pid, supervisor_pid, "helper PID 不应等于监督者 PID");
    assert!(
        support::pid_alive(helper_pid),
        "提交后新版受监看实例必须继续存活"
    );
    assert!(support::pid_alive(scenario.decoy_pid), "无关进程不应被误杀");
    assert_eq!(
        fs::read_to_string(scenario.marker_dir.join("commit-received.txt"))
            .expect("read commit marker"),
        tx_id,
        "新版实例必须真实收到 commit，而非仅持久化成功状态"
    );
    let challenge_text = fs::read_to_string(scenario.marker_dir.join("challenge.txt"))
        .expect("read helper challenge marker");
    assert_eq!(
        challenge_text.len(),
        32,
        "helper 生成的挑战应为 32 位随机十六进制文本"
    );

    let view = tx::load_transaction(&scenario.txdir).expect("reload committed transaction");
    let state = view.state.expect("committed transaction state");
    assert_eq!(state.phase, tx::TransactionPhase::Committed);
    let result = state.result.expect("persisted success result");
    assert_eq!(result.outcome, tx::TransactionOutcome::Success);
    assert_eq!(result.message, "首次启动健康检查通过，更新已提交");

    assert_eq!(
        fs::read(scenario.install_root.join("dsh-web-launcher.exe"))
            .expect("read new launcher exe"),
        scenario.new_exe
    );
    assert_eq!(
        fs::read_to_string(scenario.install_root.join("launcher-install.json"))
            .expect("read new marker"),
        marker_for(NEW_VERSION)
    );
    assert_eq!(
        fs::read_to_string(scenario.install_root.join("README.md")).expect("read new readme"),
        "new README\n"
    );
    assert_eq!(
        fs::read_to_string(scenario.install_root.join("unmanaged-user-note.txt"))
            .expect("read unmanaged file"),
        "keep me\n"
    );

    let index = backup::load_backup_index(&scenario.config)
        .expect("load backup index")
        .expect("successful first start must rotate backup index");
    let previous = &index.previous;
    assert_eq!(previous.version, OLD_VERSION);
    assert_eq!(previous.source_transaction_id, tx_id);
    assert_eq!(
        Path::new(&previous.install_root),
        scenario.install_root.as_path()
    );
    let previous_root = backup::previous_install_root(&scenario.config);
    assert_eq!(Path::new(&previous.backup_root), previous_root.as_path());
    assert_eq!(previous.entrypoint, "dsh-web-launcher.exe");
    assert_eq!(previous.platform, "windows-x64");
    assert!(backup::backup_index_path(&scenario.config).is_file());
    assert_eq!(
        fs::read(previous_root.join(&previous.entrypoint)).expect("read previous exe"),
        scenario.old_exe
    );
    assert_eq!(
        fs::read_to_string(previous_root.join("launcher-install.json"))
            .expect("read previous marker"),
        marker_for(OLD_VERSION)
    );
    assert_eq!(
        fs::read_to_string(previous_root.join("README.md")).expect("read previous readme"),
        "old README\n"
    );

    let log = scenario.log();
    assert!(
        log.contains(&format!("受监看新实例已启动：pid={helper_pid} ")),
        "log should record real child PID: {log}"
    );
    assert!(
        log.contains(&format!(
            "首次启动健康检查通过：version={NEW_VERSION} transactionId={tx_id} instanceId="
        )),
        "log should record verified health: {log}"
    );
    assert!(
        log.contains(&format!("pid={helper_pid}")),
        "log should record verified PID: {log}"
    );
    assert!(
        log.contains("事务已持久提交为 committed/success"),
        "log: {log}"
    );
    assert!(
        log.contains(&format!(
            "上一版备份索引轮换完成：transactionId={tx_id} alreadyPromoted=false"
        )),
        "log: {log}"
    );
    assert!(log.contains("已通知新实例结束受监看启动"), "log: {log}");
    assert!(
        log.contains("监督者已完成首次启动健康提交并结束驻留"),
        "log: {log}"
    );
    assert_eq!(
        count_occurrences(&log, "首次启动健康检查通过"),
        1,
        "log: {log}"
    );
    assert_eq!(
        count_occurrences(&log, "已恢复旧安装并启动旧版本"),
        0,
        "成功路径不得恢复旧版: {log}"
    );

    // 挑战只在内存与继承管道中传递：监督者日志、状态与事务目录中的任何落盘文件都不得包含它。
    assert!(!log.contains(&challenge_text), "监督者日志不得泄露挑战");
    assert_no_file_contains(&scenario.txdir, &challenge_text);
    assert_no_file_contains(&scenario.install_root, &challenge_text);

    // 新版在监督者退出后继续存活，只有它自己收到 stop 标记才退出；decoy 始终不受影响。
    assert!(support::pid_alive(helper_pid), "监督者退出后新版应仍在运行");
    fs::write(scenario.marker_dir.join("stop"), "test-done").expect("write helper stop marker");
    assert!(
        support::wait_until(Duration::from_secs(10), || !support::pid_alive(helper_pid)),
        "收到 stop 后测试助手应结束以清理现场"
    );
    assert!(
        support::pid_alive(scenario.decoy_pid),
        "清理新版后无关 decoy 仍应存活"
    );
}

fn run_negative_scenario(behavior: &str, tx_id: &str, label: &str, timeout: Duration) -> Duration {
    let scenario = Scenario::prepare(label, tx_id, behavior);
    assert!(support::pid_alive(scenario.decoy_pid), "decoy 必须预先存活");
    let started = Instant::now();
    let mut run = scenario.start_supervisor();
    let supervisor_pid = run.spawn.pid;
    let terminal = wait_supervisor_terminal(&scenario.txdir, timeout);
    let elapsed = started.elapsed();

    assert_eq!(
        terminal.status,
        tx::SupervisorStatus::Exited,
        "[{behavior}] 失败场景必须由监督者真实恢复并退出：{}",
        terminal.detail
    );
    assert!(
        terminal.detail.contains("已恢复旧安装并启动旧版本 pid="),
        "[{behavior}] 终态必须说明已恢复旧版：{}",
        terminal.detail
    );
    assert!(
        terminal.detail.contains("不是更新成功"),
        "[{behavior}] 必须明确不是更新成功：{}",
        terminal.detail
    );
    assert!(
        !terminal.detail.contains("监督者已完成首次启动健康提交"),
        "[{behavior}] 不得记录成功终态：{}",
        terminal.detail
    );
    assert!(
        support::wait_until(Duration::from_secs(5), || !support::pid_alive(
            supervisor_pid
        )),
        "[{behavior}] 监督者写出终态后应退出"
    );
    let exit = run.spawn.child.wait().expect("reap supervisor");
    assert_eq!(
        exit.code(),
        Some(0),
        "[{behavior}] 监督者恢复并启动后退出码应为 0"
    );

    let claim = scenario.txdir.join("recovery-relaunch.claimed");
    let old_pid = claim_pid(&claim);
    assert_ne!(
        old_pid, supervisor_pid,
        "[{behavior}] 启动的应是恢复的旧版而非监督者自身"
    );
    assert_eq!(
        fs::read_to_string(&claim)
            .expect("read recovery claim")
            .matches("pid=")
            .count(),
        1,
        "[{behavior}] 唯一启动凭据只能记录一次 PID"
    );

    let child_started = behavior != "spawn_fail";
    let helper_pid = scenario.helper_pid();
    if child_started {
        let helper_pid = helper_pid.unwrap_or_else(|| panic!("[{behavior}] helper 应已写出 PID"));
        assert_ne!(
            helper_pid, supervisor_pid,
            "[{behavior}] helper 与监督者不能是同一 PID"
        );
        assert_ne!(
            helper_pid, old_pid,
            "[{behavior}] 恢复的旧 launcher 不能是刚创建的 helper"
        );
        assert!(
            support::wait_until(Duration::from_secs(10), || !support::pid_alive(helper_pid)),
            "[{behavior}] 监督者创建并已确认身份的新实例必须在回滚前结束，PID {helper_pid}"
        );
        assert_ne!(
            old_pid, scenario.decoy_pid,
            "[{behavior}] 恢复的旧版不能是 decoy"
        );
    } else {
        assert!(
            helper_pid.is_none(),
            "[{behavior}] 子进程创建失败时不应出现 helper PID 标记"
        );
    }
    assert!(
        support::wait_until(Duration::from_secs(10), || !support::pid_alive(old_pid)),
        "[{behavior}] 恢复启动的真实旧版应快速退出（helper 参数非法退出 2；spawn 失败场景 --version 退出 0）"
    );
    assert!(
        support::pid_alive(scenario.decoy_pid),
        "[{behavior}] 无关 decoy 进程必须全程存活，不能被误杀"
    );

    let state = tx::load_transaction(&scenario.txdir)
        .expect("reload rolled-back transaction")
        .state
        .expect("rollback state");
    assert_eq!(
        state.phase,
        tx::TransactionPhase::RolledBackHealthFailed,
        "[{behavior}]"
    );
    let result = state.result.expect("persisted rollback result");
    assert_eq!(
        result.outcome,
        tx::TransactionOutcome::FirstStartFailedRolledBack,
        "[{behavior}]"
    );
    assert!(
        result.message.contains("首次启动健康检查失败"),
        "[{behavior}] result: {}",
        result.message
    );
    assert!(
        !result.message.contains("更新成功"),
        "[{behavior}] result: {}",
        result.message
    );

    assert_eq!(
        fs::read(scenario.install_root.join("dsh-web-launcher.exe"))
            .expect("read restored real exe"),
        scenario.old_exe,
        "[{behavior}] 安装目录必须恢复旧版可执行文件"
    );
    assert_eq!(
        fs::read_to_string(scenario.install_root.join("launcher-install.json"))
            .expect("read restored marker"),
        marker_for(OLD_VERSION),
        "[{behavior}]"
    );
    assert_eq!(
        fs::read_to_string(scenario.install_root.join("README.md")).expect("read restored readme"),
        "old README\n",
        "[{behavior}]"
    );
    assert_eq!(
        fs::read_to_string(scenario.install_root.join("unmanaged-user-note.txt"))
            .expect("read unmanaged file"),
        "keep me\n",
        "[{behavior}] 回滚不得触碰未管理文件"
    );
    let backup_dir = scenario.txdir.join("backup");
    assert_eq!(
        fs::read(backup_dir.join("dsh-web-launcher.exe")).expect("read backup exe"),
        scenario.old_exe,
        "[{behavior}]"
    );
    assert_eq!(
        fs::read_to_string(backup_dir.join("launcher-install.json")).expect("read backup marker"),
        marker_for(OLD_VERSION),
        "[{behavior}]"
    );
    assert_eq!(
        fs::read_to_string(backup_dir.join("README.md")).expect("read backup readme"),
        "old README\n",
        "[{behavior}]"
    );
    assert!(
        backup::load_backup_index(&scenario.config)
            .expect("load backup index")
            .is_none(),
        "[{behavior}] 未提交成功不得轮换上一版备份索引"
    );

    let log = scenario.log();
    let expected_reason = match behavior {
        "wrong_report_tx" => {
            "受监看启动报告事务编号 upd-other-transaction-0000 与当前事务不符".to_string()
        }
        "wrong_report_pid" => format!(
            "受监看启动报告 PID {} 与刚创建实例 PID {} 不符",
            scenario.decoy_pid,
            helper_pid.expect("helper pid for wrong_report_pid")
        ),
        "wrong_version" => format!("健康版本不符：期望 {NEW_VERSION}，实际 {NEW_VERSION}-wrong"),
        "wrong_health_pid" => {
            let helper_pid = helper_pid.expect("helper pid for wrong_health_pid");
            format!(
                "健康响应 PID 不符：期望 {helper_pid}，实际 {}",
                helper_pid.wrapping_add(1)
            )
        }
        "wrong_health_challenge" => "健康挑战被拒绝（403）".to_string(),
        "malformed_report" => "受监看启动报告不是合法 JSON：".to_string(),
        "closed_report_alive" => "受监看启动报告为空（继承管道提前关闭）".to_string(),
        "early_exit" => "新版首次启动在健康检查前退出（退出码 Some(7)）".to_string(),
        "silent" => "首次启动健康检查超时：等待受监看启动报告".to_string(),
        "spawn_fail" => format!(
            "启动受监看新实例 {} 失败：",
            scenario.install_root.join("dsh-web-launcher.exe").display()
        ),
        other => panic!("unexpected negative behavior {other}"),
    };
    assert!(
        log.contains(&expected_reason),
        "[{behavior}] 监督者日志缺少预期失败原因 {expected_reason:?}：\n{log}"
    );
    if child_started {
        assert!(
            log.contains("监督者创建的新实例已确认结束，开始从完整备份恢复旧版"),
            "[{behavior}] 有受监看子进程时必须先确认结束它再回滚：\n{log}"
        );
        assert!(
            !log.contains("未创建受监看的新实例，无需终止或交接 dsh"),
            "[{behavior}] 已创建子进程时不得声称未创建：\n{log}"
        );
    } else {
        assert!(
            log.contains("未创建受监看的新实例，无需终止或交接 dsh"),
            "[{behavior}] spawn 失败时不得声称已终止受监看实例：\n{log}"
        );
        assert!(
            !log.contains("监督者创建的新实例已确认结束，开始从完整备份恢复旧版"),
            "[{behavior}] 未创建子进程时不得声称已确认结束实例：\n{log}"
        );
    }
    assert_eq!(
        count_occurrences(&log, "已恢复旧安装并启动旧版本"),
        1,
        "[{behavior}] 只允许一次真实旧版恢复启动：\n{log}"
    );
    assert!(
        !log.contains("首次启动健康检查通过"),
        "[{behavior}] 失败路径不得记录健康通过：\n{log}"
    );
    assert!(
        !log.contains("已通知新实例结束受监看启动"),
        "[{behavior}] 失败路径不得发出 commit：\n{log}"
    );
    elapsed
}

#[test]
fn windows_wrong_report_transaction_rolls_back_without_committing() {
    let _guard = scenario_guard();
    run_negative_scenario(
        "wrong_report_tx",
        "upd-win-health-negative-report-tx-0001",
        "win-health-wrong-report-tx",
        Duration::from_secs(35),
    );
}

#[test]
fn windows_wrong_report_pid_rolls_back_and_never_kills_reported_decoy() {
    let _guard = scenario_guard();
    run_negative_scenario(
        "wrong_report_pid",
        "upd-win-health-negative-report-pid-0001",
        "win-health-wrong-report-pid",
        Duration::from_secs(35),
    );
}

#[test]
fn windows_wrong_health_version_rolls_back_and_does_not_commit() {
    let _guard = scenario_guard();
    run_negative_scenario(
        "wrong_version",
        "upd-win-health-negative-version-0001",
        "win-health-wrong-version",
        Duration::from_secs(35),
    );
}

#[test]
fn windows_wrong_health_pid_rolls_back_and_does_not_commit() {
    let _guard = scenario_guard();
    run_negative_scenario(
        "wrong_health_pid",
        "upd-win-health-negative-health-pid-0001",
        "win-health-wrong-health-pid",
        Duration::from_secs(35),
    );
}

#[test]
fn windows_wrong_health_challenge_rolls_back_and_does_not_commit() {
    let _guard = scenario_guard();
    run_negative_scenario(
        "wrong_health_challenge",
        "upd-win-health-negative-challenge-0001",
        "win-health-wrong-challenge",
        Duration::from_secs(35),
    );
}

#[test]
fn windows_malformed_report_rolls_back_and_terminates_only_own_child() {
    let _guard = scenario_guard();
    run_negative_scenario(
        "malformed_report",
        "upd-win-health-negative-malformed-0001",
        "win-health-malformed-report",
        Duration::from_secs(35),
    );
}

#[test]
fn windows_closed_report_pipe_with_live_child_rolls_back() {
    let _guard = scenario_guard();
    run_negative_scenario(
        "closed_report_alive",
        "upd-win-health-negative-closed-pipe-0001",
        "win-health-closed-report-pipe",
        Duration::from_secs(35),
    );
}

#[test]
fn windows_early_exit_before_health_rolls_back() {
    let _guard = scenario_guard();
    run_negative_scenario(
        "early_exit",
        "upd-win-health-negative-early-exit-0001",
        "win-health-early-exit",
        Duration::from_secs(35),
    );
}

#[test]
fn windows_spawn_failure_rolls_back_without_claiming_child_termination() {
    let _guard = scenario_guard();
    run_negative_scenario(
        "spawn_fail",
        "upd-win-health-negative-spawn-fail-0001",
        "win-health-spawn-fail",
        Duration::from_secs(35),
    );
}

#[test]
fn windows_silent_supervised_instance_times_out_at_fixed_budget_and_rolls_back() {
    let _guard = scenario_guard();
    let elapsed = run_negative_scenario(
        "silent",
        "upd-win-health-negative-silent-0001",
        "win-health-silent",
        Duration::from_secs(120),
    );
    assert!(
        elapsed >= Duration::from_secs(60),
        "固定 60 秒健康预算不得提前放弃：{elapsed:?}"
    );
    assert!(
        elapsed < Duration::from_secs(95),
        "固定预算应在 60 秒后及时收口并恢复，不得无界等待：{elapsed:?}"
    );
}
