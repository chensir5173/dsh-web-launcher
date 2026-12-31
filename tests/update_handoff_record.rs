#![cfg(unix)]
//! CR-24 验收：更新用途的保留交接记录与提交校验。
//!
//! 覆盖：同一 retained-dsh.json v1 schema 的 purpose/transactionId/targetVersion
//! 字段与校验；旧 v1 无 purpose 仍按 legacy 读取但不通过 update 校验；伪记录
//! 不算有效；纯 prepare/verify 不停止/不杀 dsh 且失败零副作用；只有
//! Running+URL+身份匹配+日志可写+独立进程组才可提交；写失败保留旧记录且
//! 不留临时文件；PID 重用/进程退出/身份不可读不算有效；普通 stop/restart
//! 仍清理 update 记录与日志。当前在 macOS/Unix 实测，Windows Job 由 CR-35。
#![allow(dead_code)]

#[path = "support/mod.rs"]
mod support;

use dsh_web_launcher::config::Config;
use dsh_web_launcher::process::{DshRunOrigin, Inner, RunState};
use dsh_web_launcher::retention::{
    self, ProcessIdentity, ProcessObserveError, ProcessObserver, RecordPurpose, RetainedRecord,
    SystemObserver, current_platform,
};
use dsh_web_launcher::runlog;
use dsh_web_launcher::update::handoff::{self, UpdateHandoffInput, UpdateHandoffStatus};
use serde_json::{Value, json};
use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use support::{DEFAULT_WAIT, TestDir, fake_dsh_entry, free_port, pid_alive, wait_for, wait_until};

const TX_ID: &str = "upd-0123456789abcdef0123456789abcdef";
const TX_B: &str = "upd-bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const TARGET: &str = "0.4.0";
const TARGET_B: &str = "0.5.0";

/// fake-dsh 从进程环境读取开关；本测试二进制的用例并行运行，凡启动真实
/// fake-dsh 的用例须全程持有该锁。
static ENV_LOCK: Mutex<()> = Mutex::new(());

#[derive(Default)]
struct EnvRestore {
    saved: Vec<(&'static str, Option<std::ffi::OsString>)>,
}

impl EnvRestore {
    fn set(&mut self, key: &'static str, value: impl AsRef<OsStr>) {
        let old = std::env::var_os(key);
        self.saved.push((key, old));
        // SAFETY: ENV_LOCK 串行化本测试二进制里所有 fake-dsh 环境使用者。
        unsafe { std::env::set_var(key, value) };
    }
}

impl Drop for EnvRestore {
    fn drop(&mut self) {
        for (key, old) in self.saved.drain(..).rev() {
            // SAFETY: 在 ENV_LOCK 下恢复测试前原值。
            unsafe {
                match old {
                    Some(value) => std::env::set_var(key, value),
                    None => std::env::remove_var(key),
                }
            }
        }
    }
}

/// 兜底清理：断言失败或提前返回时终止测试启动的 fake-dsh 独立进程组。
struct FakeCleanup {
    pids: Vec<u32>,
}

impl FakeCleanup {
    fn new() -> Self {
        Self { pids: Vec::new() }
    }

    fn add(&mut self, pid: u32) {
        self.pids.push(pid);
    }
}

impl Drop for FakeCleanup {
    fn drop(&mut self) {
        unsafe extern "C" {
            fn kill(pid: i32, sig: i32) -> i32;
        }
        for pid in self.pids.drain(..) {
            if let Ok(p) = i32::try_from(pid)
                && p > 1
            {
                // SAFETY: 只对测试自己启动并记录 pid 的独立进程组/进程发信号。
                unsafe {
                    kill(-p, 9);
                    kill(p, 9);
                }
            }
        }
    }
}

struct FakeObserver {
    result: Result<ProcessIdentity, ProcessObserveError>,
}

impl FakeObserver {
    fn ok(identity: ProcessIdentity) -> Self {
        Self {
            result: Ok(identity),
        }
    }

    fn err(error: ProcessObserveError) -> Self {
        Self { result: Err(error) }
    }
}

impl ProcessObserver for FakeObserver {
    fn observe(&self, _pid: u32) -> Result<ProcessIdentity, ProcessObserveError> {
        self.result.clone()
    }
}

fn install_fake_env(env: &mut EnvRestore, dir: &TestDir) {
    env.set("FAKE_DSH_LOG", dir.join("fake-events.jsonl"));
    env.set("FAKE_DSH_APPEND_LOG", "");
    env.set("FAKE_DSH_VERSION_FILE", "");
    env.set("FAKE_DSH_PID_FILE", "");
    env.set("FAKE_DSH_CHILD", "0");
    env.set("FAKE_DSH_CHILD_PID_FILE", "");
    env.set("FAKE_DSH_CHILD_PORT", "0");
    env.set("FAKE_DSH_CHILD_LOG", "");
    env.set("FAKE_DSH_CHILD_HEARTBEAT_MS", "0");
    env.set("FAKE_DSH_AFTER_EXIT_MS", "0");
    env.set("FAKE_DSH_READY_DELAY_MS", "20");
    env.set("FAKE_DSH_HEARTBEAT_MS", "0");
    env.set("FAKE_DSH_EXIT_AFTER_MS", "0");
    env.set("FAKE_DSH_FAIL_START", "0");
    env.set("FAKE_DSH_FAIL_CODE", "7");
    env.set("FAKE_DSH_IGNORE_SIGNALS", "0");
    env.set("FAKE_DSH_NO_URL", "0");
}

fn test_config(dsh_port: u16) -> Config {
    Config {
        auto_start: false,
        open_window_on_launch: false,
        no_open: true,
        log_buffer_size: 200,
        port: Some(i64::from(dsh_port)),
        dsh_path: Some(fake_dsh_entry().to_string_lossy().into_owned()),
        auto_check_launcher_updates: false,
        ..Default::default()
    }
}

async fn start_fake_dsh(dir: &TestDir, cleanup: &mut FakeCleanup) -> (Arc<Inner>, PathBuf) {
    let config_path = dir.join("config.json");
    let api_port = free_port();
    let dsh_port = free_port();
    let inner = Inner::new(config_path.clone(), test_config(dsh_port), api_port, None);
    inner.start_process().expect("start fake-dsh");
    let pid = wait_for(DEFAULT_WAIT, || {
        let status = inner.status();
        (status.state == RunState::Running && status.pid.is_some() && status.url.is_some())
            .then_some(status.pid.unwrap())
    })
    .unwrap_or_else(|| {
        panic!(
            "fake-dsh did not reach Running with URL; status={:?}",
            inner.status()
        )
    });
    cleanup.add(pid);
    (inner, config_path)
}

async fn stop_and_assert_clean(inner: &Arc<Inner>, config_path: &Path) {
    let stopped = inner.stop_process().await;
    assert_eq!(stopped.state, RunState::Stopped, "stop status: {stopped:?}");
    assert!(inner.dsh_run().is_none(), "run must be retired after stop");
    assert!(
        !retention::record_path(config_path).exists(),
        "stop must clean the retained/update record"
    );
}

fn write_raw_record(record_path: &Path, value: &Value) {
    if let Some(parent) = record_path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(record_path, serde_json::to_vec_pretty(value).unwrap()).unwrap();
}

fn list_names(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = match fs::read_dir(dir) {
        Ok(entries) => entries
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(error) => panic!("read_dir {} failed: {error}", dir.display()),
    };
    names.sort();
    names
}

#[test]
fn legacy_v1_and_forged_records_never_pass_update_validation() {
    let dir = TestDir::new("handoff-schema");
    let config_path = dir.join("config.json");
    let run_id = runlog::new_run_id();
    let log_handle = runlog::RunLogFile::create(&config_path, &run_id).expect("create run log");
    let log_path = log_handle.path().to_path_buf();
    drop(log_handle);

    let pid = 4242u32;
    let identity = ProcessIdentity {
        platform: current_platform().to_string(),
        start_token: "1700000000.123456".to_string(),
        executable: "/opt/dsh/bin/dsh".to_string(),
    };
    let url = "http://127.0.0.1:43127/?token=abc".to_string();
    let observer = FakeObserver::ok(identity.clone());
    let record_path = retention::record_path(&config_path);

    // 旧 v1 记录（无 purpose 字段）：仍按 legacy 读取，可被普通保留/接管路径使用，
    // 但绝不能通过 update 校验。
    let legacy = RetainedRecord::new_retained(
        &config_path,
        &run_id,
        pid,
        identity.clone(),
        &url,
        "2026-12-24T09:00:00Z",
    )
    .expect("build legacy record");
    let legacy_raw_without_purpose: Value = {
        let mut raw = serde_json::to_value(&legacy).unwrap();
        raw.as_object_mut().unwrap().remove("purpose");
        raw
    };
    write_raw_record(&record_path, &legacy_raw_without_purpose);
    let loaded = retention::load_record(&config_path)
        .expect("legacy v1 without purpose must still load")
        .expect("record present");
    assert_eq!(loaded.purpose, RecordPurpose::LegacyRetained);
    assert!(loaded.is_legacy());
    assert_eq!(loaded.transaction_id, None);
    assert_eq!(loaded.target_version, None);
    assert!(matches!(
        handoff::handoff_status(&config_path, TX_ID, TARGET, &observer),
        UpdateHandoffStatus::Legacy { .. }
    ));
    let err = handoff::verify_update_handoff(&config_path, TX_ID, TARGET, &observer)
        .expect_err("legacy record must not verify as update handoff");
    assert!(err.contains("legacy-retained"), "{err}");

    // 有效 update 记录的基准 JSON。
    let update = RetainedRecord::new_update_handoff(
        &config_path,
        &run_id,
        pid,
        identity.clone(),
        &url,
        "2026-12-24T09:00:00Z",
        TX_ID,
        TARGET,
    )
    .expect("build update record");
    let valid_raw = serde_json::to_value(&update).unwrap();
    assert_eq!(valid_raw["version"].as_u64(), Some(1));
    assert_eq!(valid_raw["purpose"].as_str(), Some("update"));
    assert_eq!(valid_raw["transactionId"].as_str(), Some(TX_ID));
    assert_eq!(valid_raw["targetVersion"].as_str(), Some(TARGET));

    let forbidden: Vec<(&str, Value)> = vec![
        ("update without transactionId", {
            let mut raw = valid_raw.clone();
            raw.as_object_mut().unwrap().remove("transactionId");
            raw
        }),
        ("update without targetVersion", {
            let mut raw = valid_raw.clone();
            raw.as_object_mut().unwrap().remove("targetVersion");
            raw
        }),
        ("update with invalid transactionId", {
            let mut raw = valid_raw.clone();
            raw["transactionId"] = json!("bad id");
            raw
        }),
        ("update with empty targetVersion", {
            let mut raw = valid_raw.clone();
            raw["targetVersion"] = json!("");
            raw
        }),
        ("update with whitespace targetVersion", {
            let mut raw = valid_raw.clone();
            raw["targetVersion"] = json!("0.4.0 beta");
            raw
        }),
        ("legacy with transaction binding", {
            let mut raw = legacy_raw_without_purpose.clone();
            raw["transactionId"] = json!(TX_ID);
            raw["targetVersion"] = json!(TARGET);
            raw
        }),
        ("legacy explicit with transaction binding", {
            let mut raw = legacy_raw_without_purpose.clone();
            raw["purpose"] = json!("legacy-retained");
            raw["transactionId"] = json!(TX_ID);
            raw
        }),
        ("unknown purpose", {
            let mut raw = valid_raw.clone();
            raw["purpose"] = json!("reboot");
            raw
        }),
        ("unknown schema version", {
            let mut raw = valid_raw.clone();
            raw["version"] = json!(2);
            raw
        }),
        ("url is not http(s)", {
            let mut raw = valid_raw.clone();
            raw["url"] = json!("file:///tmp/dsh");
            raw
        }),
        ("logPath outside config dir", {
            let mut raw = valid_raw.clone();
            raw["logPath"] = json!(dir.join("elsewhere.log").to_string_lossy());
            raw
        }),
        ("zero pid", {
            let mut raw = valid_raw.clone();
            raw["pid"] = json!(0);
            raw
        }),
    ];
    for (label, raw) in &forbidden {
        write_raw_record(&record_path, raw);
        assert!(
            retention::load_record(&config_path).is_err(),
            "{label}: must be rejected by record schema validation"
        );
        let status = handoff::handoff_status(&config_path, TX_ID, TARGET, &observer);
        assert!(
            matches!(status, UpdateHandoffStatus::Invalid { .. }),
            "{label}: expected Invalid, got {status:?}"
        );
        assert!(status.valid_record().is_none(), "{label}");
        assert!(
            handoff::verify_update_handoff(&config_path, TX_ID, TARGET, &observer).is_err(),
            "{label}"
        );
    }

    // 损坏的 JSON 同样不是有效交接记录。
    fs::write(&record_path, "{not valid json").unwrap();
    assert!(retention::load_record(&config_path).is_err());
    assert!(matches!(
        handoff::handoff_status(&config_path, TX_ID, TARGET, &observer),
        UpdateHandoffStatus::Invalid { .. }
    ));

    // 对应的合法 update 记录必须通过校验（避免测试只会拒绝）。
    write_raw_record(&record_path, &valid_raw);
    let status = handoff::handoff_status(&config_path, TX_ID, TARGET, &observer);
    assert!(
        matches!(status, UpdateHandoffStatus::Valid { .. }),
        "{status:?}"
    );
    let verified = handoff::verify_update_handoff(&config_path, TX_ID, TARGET, &observer)
        .expect("valid update record must verify");
    assert!(verified.record().is_update());
    assert_eq!(verified.record().transaction_id.as_deref(), Some(TX_ID));
    assert_eq!(verified.observed_identity(), &identity);

    // 非法期望绑定同样 Invalid，不会返回任何有效记录。
    for (tx, version) in [("bad id", TARGET), (TX_ID, "")] {
        let status = handoff::handoff_status(&config_path, tx, version, &observer);
        assert!(
            matches!(status, UpdateHandoffStatus::Invalid { .. }),
            "{tx:?}/{version:?}: {status:?}"
        );
        assert!(status.valid_record().is_none());
    }

    assert_eq!(log_path, runlog::log_path(&config_path, &run_id).unwrap());
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn prepare_and_verify_keep_dsh_running_and_commit_is_bound_to_transaction() {
    let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut env = EnvRestore::default();
    let dir = TestDir::new("handoff-real");
    install_fake_env(&mut env, &dir);
    let mut cleanup = FakeCleanup::new();
    let (inner, config_path) = start_fake_dsh(&dir, &mut cleanup).await;

    let run = inner.dsh_run().expect("managed run must be published");
    assert_eq!(run.origin, DshRunOrigin::Managed);
    assert!(
        run.is_group_isolated(),
        "run must own an isolated process group"
    );
    let pid = run.pid;
    let log_path = run.log_path.clone();
    let log_len_before = fs::metadata(&log_path).unwrap().len();
    let record_path = retention::record_path(&config_path);
    assert!(!record_path.exists(), "no retained record before handoff");

    // 纯准备：不停止 dsh、不写记录、不改日志、不创建临时文件。
    let input = UpdateHandoffInput::from_inner(&inner, TX_ID, TARGET);
    assert_eq!(input.state, RunState::Running);
    assert_eq!(input.pid, Some(pid));
    let prepared = handoff::prepare_update_handoff(&input, &SystemObserver).expect("prepare");
    assert_eq!(prepared.record().purpose, RecordPurpose::Update);
    assert_eq!(prepared.record().transaction_id.as_deref(), Some(TX_ID));
    assert_eq!(prepared.record().target_version.as_deref(), Some(TARGET));
    assert_eq!(prepared.record().pid, pid);
    assert_eq!(prepared.record().run_id, run.run_id);
    assert_eq!(prepared.record().url, run.url.clone().expect("run url"));
    assert_eq!(Path::new(&prepared.record().log_path), log_path.as_path());
    assert_eq!(prepared.record_path(), record_path);
    assert!(
        !record_path.exists(),
        "prepare must not write retained-dsh.json"
    );
    assert_eq!(
        fs::metadata(&log_path).unwrap().len(),
        log_len_before,
        "prepare must not write the log"
    );
    assert_eq!(
        list_names(&retention::config_dir(&config_path))
            .iter()
            .filter(|n| n.ends_with(".tmp"))
            .count(),
        0
    );
    assert_eq!(inner.status().state, RunState::Running);
    assert_eq!(inner.status().pid, Some(pid));
    assert!(pid_alive(pid), "prepare must not signal/stop dsh");
    assert!(inner.dsh_run().is_some());

    // 未提交时不存在有效交接。
    assert!(matches!(
        handoff::handoff_status(&config_path, TX_ID, TARGET, &SystemObserver),
        UpdateHandoffStatus::Absent
    ));
    let err = handoff::verify_update_handoff(&config_path, TX_ID, TARGET, &SystemObserver)
        .expect_err("absent record must not verify");
    assert!(err.contains("没有保留记录"), "{err}");

    // 提交：原子写入绑定本次事务 ID/目标版本的 update 记录。
    let committed = prepared.commit(&SystemObserver).expect("commit");
    assert_eq!(committed.record_path, record_path);
    assert!(record_path.exists());
    let raw: Value = serde_json::from_str(&fs::read_to_string(&record_path).unwrap()).unwrap();
    assert_eq!(raw["version"].as_u64(), Some(1));
    assert_eq!(raw["state"].as_str(), Some("retained"));
    assert_eq!(raw["purpose"].as_str(), Some("update"));
    assert_eq!(raw["transactionId"].as_str(), Some(TX_ID));
    assert_eq!(raw["targetVersion"].as_str(), Some(TARGET));
    assert_eq!(raw["runId"].as_str(), Some(run.run_id.as_str()));
    assert_eq!(raw["pid"].as_u64(), Some(u64::from(pid)));
    assert_eq!(raw["url"].as_str(), run.url.as_deref());
    assert!(raw.get("transaction_id").is_none());
    assert!(raw.get("target_version").is_none());

    // 提交后 dsh 仍在运行（没有被停止/杀）。
    assert_eq!(inner.status().state, RunState::Running);
    assert_eq!(inner.status().pid, Some(pid));
    assert!(pid_alive(pid));

    let verified = handoff::verify_update_handoff(&config_path, TX_ID, TARGET, &SystemObserver)
        .expect("committed record must verify");
    assert!(verified.record().is_update());
    assert_eq!(verified.record().pid, pid);
    assert!(
        verified
            .observed_identity()
            .matches(run.identity.as_ref().expect("run identity"))
    );
    assert!(matches!(
        handoff::handoff_status(&config_path, TX_ID, TARGET, &SystemObserver),
        UpdateHandoffStatus::Valid { .. }
    ));

    // 绑定不一致不是有效更新交接。
    assert!(matches!(
        handoff::handoff_status(&config_path, "upd-other", TARGET, &SystemObserver),
        UpdateHandoffStatus::WrongTransaction { .. }
    ));
    assert!(matches!(
        handoff::handoff_status(&config_path, TX_ID, "0.5.0", &SystemObserver),
        UpdateHandoffStatus::WrongVersion { .. }
    ));

    // PID 重用：同 PID 身份不符 → Mismatched；进程已退出 → Dead；不可读 → Unverifiable。
    let mismatched = ProcessIdentity {
        start_token: "9999999999.000001".to_string(),
        ..run.identity.clone().expect("run identity")
    };
    let reused = FakeObserver::ok(mismatched.clone());
    assert!(matches!(
        handoff::handoff_status(&config_path, TX_ID, TARGET, &reused),
        UpdateHandoffStatus::Mismatched { .. }
    ));
    let err = handoff::verify_update_handoff(&config_path, TX_ID, TARGET, &reused)
        .expect_err("reused pid identity must not verify");
    assert!(err.contains("身份"), "{err}");
    let dead = FakeObserver::err(ProcessObserveError::NotFound);
    assert!(matches!(
        handoff::handoff_status(&config_path, TX_ID, TARGET, &dead),
        UpdateHandoffStatus::Dead { .. }
    ));
    let denied = FakeObserver::err(ProcessObserveError::Inaccessible("EPERM".to_string()));
    assert!(matches!(
        handoff::handoff_status(&config_path, TX_ID, TARGET, &denied),
        UpdateHandoffStatus::Unverifiable { .. }
    ));

    // 普通 stop 即使面对 update 记录也照常清理记录与日志（不绕过身份校验）。
    stop_and_assert_clean(&inner, &config_path).await;
    assert!(!record_path.exists(), "stop must remove update record");
    assert!(!log_path.exists(), "stop must remove the run log");
    assert!(
        wait_until(Duration::from_secs(5), || !pid_alive(pid)),
        "stopped dsh must exit"
    );
    assert!(matches!(
        handoff::handoff_status(&config_path, TX_ID, TARGET, &SystemObserver),
        UpdateHandoffStatus::Absent
    ));
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn prepare_rejects_missing_url_unwritable_log_unisolated_and_write_failures_have_no_effect() {
    let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut env = EnvRestore::default();
    let dir = TestDir::new("handoff-reject");
    install_fake_env(&mut env, &dir);
    let mut cleanup = FakeCleanup::new();
    let (inner, config_path) = start_fake_dsh(&dir, &mut cleanup).await;

    let run = inner.dsh_run().expect("managed run");
    let pid = run.pid;
    let record_path = retention::record_path(&config_path);
    let base = UpdateHandoffInput::from_inner(&inner, TX_ID, TARGET);
    assert_eq!(base.state, RunState::Running);

    // 1) 无 URL（状态与运行对象都没有 URL）→ 拒绝。
    let mut no_url = base.clone();
    no_url.url = None;
    no_url.run.as_mut().unwrap().url = None;
    let err = handoff::prepare_update_handoff(&no_url, &SystemObserver).expect_err("no url");
    assert!(err.contains("URL"), "{err}");
    assert_eq!(inner.status().state, RunState::Running);
    assert!(!record_path.exists());

    // 2) 日志不可写 → 拒绝。
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(&run.log_path, fs::Permissions::from_mode(0o400)).unwrap();
    let err = handoff::prepare_update_handoff(&base, &SystemObserver).expect_err("unwritable log");
    assert!(err.contains("不可写"), "{err}");
    assert_eq!(inner.status().state, RunState::Running);
    assert!(!record_path.exists());
    fs::set_permissions(&run.log_path, fs::Permissions::from_mode(0o600)).unwrap();

    // 3) 非 Running、无独立生命周期（无进程组且未入 Job）、PID 不一致、身份缺失、平台不符。
    let mut stopped = base.clone();
    stopped.state = RunState::Stopped;
    assert!(
        handoff::prepare_update_handoff(&stopped, &SystemObserver)
            .expect_err("stopped")
            .contains("Running")
    );
    let mut unisolated = base.clone();
    unisolated.run.as_mut().unwrap().process_group = None;
    unisolated.run.as_mut().unwrap().job_assigned = false;
    assert!(
        handoff::prepare_update_handoff(&unisolated, &SystemObserver)
            .expect_err("unisolated")
            .contains("独立进程组")
    );
    let mut wrong_pid = base.clone();
    wrong_pid.pid = Some(pid.wrapping_add(1));
    assert!(handoff::prepare_update_handoff(&wrong_pid, &SystemObserver).is_err());
    let mut no_identity = base.clone();
    no_identity.run.as_mut().unwrap().identity = None;
    assert!(
        handoff::prepare_update_handoff(&no_identity, &SystemObserver)
            .expect_err("no identity")
            .contains("身份")
    );
    let mut foreign_platform = base.clone();
    let foreign = if current_platform() == "windows" {
        "macos"
    } else {
        "windows"
    };
    foreign_platform
        .run
        .as_mut()
        .unwrap()
        .identity
        .as_mut()
        .unwrap()
        .platform = foreign.to_string();
    assert!(handoff::prepare_update_handoff(&foreign_platform, &SystemObserver).is_err());
    let mut wrong_log = base.clone();
    wrong_log.run.as_mut().unwrap().log_path = dir.join("not-the-run.log");
    assert!(handoff::prepare_update_handoff(&wrong_log, &SystemObserver).is_err());
    // 进程身份不匹配（PID 重用模拟）→ 拒绝准备。
    let mismatched = ProcessIdentity {
        start_token: "9999999999.000001".to_string(),
        ..run.identity.clone().expect("run identity")
    };
    let err = handoff::prepare_update_handoff(&base, &FakeObserver::ok(mismatched))
        .expect_err("mismatch");
    assert!(err.contains("身份"), "{err}");
    // 进程已退出 → 拒绝准备。
    let err =
        handoff::prepare_update_handoff(&base, &FakeObserver::err(ProcessObserveError::NotFound))
            .expect_err("dead");
    assert!(err.contains("退出") || err.contains("不存在"), "{err}");

    // 以上全部失败都不得停止/杀 dsh，也不得留下记录或临时文件。
    assert_eq!(inner.status().state, RunState::Running);
    assert_eq!(inner.status().pid, Some(pid));
    assert!(pid_alive(pid));
    assert!(inner.dsh_run().is_some());
    assert!(!record_path.exists());
    assert_eq!(
        list_names(&retention::config_dir(&config_path))
            .iter()
            .filter(|n| n.ends_with(".tmp"))
            .count(),
        0
    );

    // 4) 写失败：已有 legacy 记录不被替换、不留临时文件，且不能让旧记录变成有效更新交接。
    let legacy = RetainedRecord::new_retained(
        &config_path,
        &run.run_id,
        pid,
        run.identity.clone().expect("run identity"),
        run.url.as_deref().expect("run url"),
        "2026-12-24T09:00:00Z",
    )
    .expect("build legacy record");
    retention::save_record(&config_path, &legacy).expect("save legacy record");
    let legacy_before = fs::read_to_string(&record_path).unwrap();
    let prepared = handoff::prepare_update_handoff(&base, &SystemObserver).expect("prepare ok");
    let blocked_tmp = retention::config_dir(&config_path)
        .join(format!("retained-dsh.json.{}.tmp", std::process::id()));
    fs::create_dir(&blocked_tmp).unwrap();
    let err = prepared
        .commit(&SystemObserver)
        .expect_err("write failure must fail commit");
    assert!(err.contains("创建临时保留记录"), "{err}");
    assert_eq!(
        fs::read_to_string(&record_path).unwrap(),
        legacy_before,
        "failed write must preserve the existing record"
    );
    assert!(blocked_tmp.is_dir());
    assert!(
        matches!(
            handoff::handoff_status(&config_path, TX_ID, TARGET, &SystemObserver),
            UpdateHandoffStatus::Legacy { .. }
        ),
        "legacy record must not become a valid update handoff after failed write"
    );
    assert!(handoff::verify_update_handoff(&config_path, TX_ID, TARGET, &SystemObserver).is_err());
    fs::remove_dir(&blocked_tmp).unwrap();

    // 解除写阻塞后提交成功；日志不可写时该记录也不被认作有效，恢复后可核验。
    let committed = prepared
        .commit(&SystemObserver)
        .expect("commit after unblock");
    assert!(committed.record.is_update());
    assert_eq!(committed.record.log_path, run.log_path.to_string_lossy());
    fs::set_permissions(&run.log_path, fs::Permissions::from_mode(0o400)).unwrap();
    let status = handoff::handoff_status(&config_path, TX_ID, TARGET, &SystemObserver);
    assert!(
        matches!(status, UpdateHandoffStatus::LogUnavailable { .. }),
        "{status:?}"
    );
    assert!(status.valid_record().is_none());
    fs::set_permissions(&run.log_path, fs::Permissions::from_mode(0o600)).unwrap();
    assert!(matches!(
        handoff::handoff_status(&config_path, TX_ID, TARGET, &SystemObserver),
        UpdateHandoffStatus::Valid { .. }
    ));
    assert!(
        pid_alive(pid),
        "handoff preparation/commit must never stop dsh"
    );

    stop_and_assert_clean(&inner, &config_path).await;
    assert!(!record_path.exists());
    assert!(wait_until(Duration::from_secs(5), || !pid_alive(pid)));
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn rebinding_reuses_process_and_log_and_ordinary_restart_stop_clean_update_record() {
    let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut env = EnvRestore::default();
    let dir = TestDir::new("handoff-restart");
    install_fake_env(&mut env, &dir);
    let mut cleanup = FakeCleanup::new();
    let (inner, config_path) = start_fake_dsh(&dir, &mut cleanup).await;

    let run = inner.dsh_run().expect("managed run");
    let old_pid = run.pid;
    let old_run_id = run.run_id.clone();
    let old_log = run.log_path.clone();
    let old_url = run.url.clone().expect("run url");
    let record_path = retention::record_path(&config_path);
    let runs_dir = retention::config_dir(&config_path).join("runs");

    let committed1 = handoff::commit_update_handoff(
        &UpdateHandoffInput::from_inner(&inner, TX_ID, TARGET),
        &SystemObserver,
    )
    .expect("commit first binding");
    assert_eq!(committed1.record.transaction_id.as_deref(), Some(TX_ID));
    assert!(record_path.exists());
    let runs_before = list_names(&runs_dir);

    // 同一运行对象切换事务绑定：复用同一 PID 与日志，不创建第二个进程/日志。
    let committed2 = handoff::commit_update_handoff(
        &UpdateHandoffInput::from_inner(&inner, TX_B, TARGET_B),
        &SystemObserver,
    )
    .expect("rebind same run");
    assert_eq!(committed2.record.purpose, RecordPurpose::Update);
    assert_eq!(committed2.record.run_id, old_run_id);
    assert_eq!(committed2.record.pid, old_pid);
    assert_eq!(committed2.record.url, old_url);
    assert_eq!(committed2.record.log_path, old_log.to_string_lossy());
    assert_eq!(committed2.record.transaction_id.as_deref(), Some(TX_B));
    assert_eq!(committed2.record.target_version.as_deref(), Some(TARGET_B));
    assert_eq!(
        list_names(&runs_dir),
        runs_before,
        "rebinding must not create or replace the run log"
    );
    assert!(pid_alive(old_pid), "rebinding must not restart dsh");
    assert_eq!(inner.dsh_run().map(|r| r.pid), Some(old_pid));
    assert!(matches!(
        handoff::handoff_status(&config_path, TX_B, TARGET_B, &SystemObserver),
        UpdateHandoffStatus::Valid { .. }
    ));
    assert!(matches!(
        handoff::handoff_status(&config_path, TX_ID, TARGET, &SystemObserver),
        UpdateHandoffStatus::WrongTransaction { .. }
    ));

    // 普通 restart：旧 update 记录与旧日志被清理，新运行拥有新 PID/runId/日志。
    inner.restart_process().await.expect("ordinary restart");
    let new_pid = wait_for(DEFAULT_WAIT, || {
        let status = inner.status();
        (status.state == RunState::Running
            && status.pid.is_some()
            && status.pid != Some(old_pid)
            && status.url.is_some())
        .then(|| status.pid.unwrap())
    })
    .unwrap_or_else(|| {
        panic!(
            "restarted fake-dsh did not reach Running; status={:?}",
            inner.status()
        )
    });
    cleanup.add(new_pid);
    assert!(
        !record_path.exists(),
        "ordinary restart must clean the old update handoff record"
    );
    assert!(
        !old_log.exists(),
        "ordinary restart must remove the old run log"
    );
    assert!(
        wait_until(Duration::from_secs(5), || !pid_alive(old_pid)),
        "old dsh {old_pid} must exit on restart"
    );
    let new_run = inner.dsh_run().expect("new run after restart");
    assert_ne!(new_pid, old_pid);
    assert_ne!(new_run.run_id, old_run_id);
    assert_eq!(
        new_run.log_path,
        runlog::log_path(&config_path, &new_run.run_id).unwrap()
    );
    assert!(matches!(
        handoff::handoff_status(&config_path, TX_B, TARGET_B, &SystemObserver),
        UpdateHandoffStatus::Absent
    ));

    // 新运行可再次提交新的 update 绑定；普通 stop 仍清理。
    let committed3 = handoff::commit_update_handoff(
        &UpdateHandoffInput::from_inner(&inner, TX_ID, TARGET),
        &SystemObserver,
    )
    .expect("commit on new run");
    assert_eq!(committed3.record.pid, new_pid);
    assert_eq!(committed3.record.run_id, new_run.run_id);
    assert!(matches!(
        handoff::handoff_status(&config_path, TX_ID, TARGET, &SystemObserver),
        UpdateHandoffStatus::Valid { .. }
    ));
    let new_log = new_run.log_path.clone();
    stop_and_assert_clean(&inner, &config_path).await;
    assert!(
        !record_path.exists(),
        "ordinary stop must clean update record"
    );
    assert!(
        !new_log.exists(),
        "ordinary stop must clean current run log"
    );
    assert!(matches!(
        handoff::handoff_status(&config_path, TX_ID, TARGET, &SystemObserver),
        UpdateHandoffStatus::Absent
    ));
    assert!(wait_until(Duration::from_secs(5), || !pid_alive(new_pid)));
}
