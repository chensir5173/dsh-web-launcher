//! CR-25：更新重启标记、启动器单实例权、先判定再接管/开放控制面，以及受监看启动门的位置。
//! 真子进程测试只使用隔离配置目录与本地 fake-dsh；不访问网络。
#![allow(dead_code)]

#[path = "support/mod.rs"]
mod support;

use dsh_web_launcher::config::{Config, load_config, save_config_atomic};
use dsh_web_launcher::process::extract_url;
use dsh_web_launcher::retention::ProcessObserver;
use dsh_web_launcher::retention::{self, RetainedRecord, SystemObserver};
use dsh_web_launcher::runlog::{RunLogFile, new_run_id};
use dsh_web_launcher::update::boot::{self, UpdateRestartMarker};
use dsh_web_launcher::update::handoff::{self, UpdateHandoffStatus};
use dsh_web_launcher::update::transaction::{
    self, LaunchContext, TransactionPath, TransactionSpec,
};
use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;
use support::{
    ChildGuard, DEFAULT_WAIT, TestDir, events_named, fake_dsh_command, fake_dsh_entry, free_port,
    http_get, pid_alive, wait_for,
};

const TX: &str = "upd-healthtest0000000000000000000001";
const TARGET: &str = "1.2.4";
const QUIET: Duration = Duration::from_millis(800);

fn apply_fake_env(command: &mut Command, events: &Path, append_log: &Path) {
    command
        .env("FAKE_DSH_LOG", events)
        .env("FAKE_DSH_APPEND_LOG", append_log)
        .env("FAKE_DSH_HEARTBEAT_MS", "0")
        .env("FAKE_DSH_READY_DELAY_MS", "20")
        .env("FAKE_DSH_EXIT_AFTER_MS", "0")
        .env("FAKE_DSH_FAIL_START", "0")
        .env("FAKE_DSH_NO_URL", "0");
}

struct StartedFake {
    child: ChildGuard,
    pid: u32,
    port: u16,
    url: String,
    identity: retention::ProcessIdentity,
    log_path: PathBuf,
    run_id: String,
}

fn start_fake(dir: &TestDir, config_path: &Path, events_name: &str) -> StartedFake {
    let run_id = new_run_id();
    let log_handle = RunLogFile::create(config_path, &run_id).expect("create persistent run log");
    let log_path = log_handle.path().to_path_buf();
    drop(log_handle);
    let port = free_port();
    let port_text = port.to_string();
    let mut command = fake_dsh_command(&["--host", "127.0.0.1", "--port", &port_text, "--no-open"]);
    let events = dir.join(events_name);
    apply_fake_env(&mut command, &events, &log_path);
    let child = ChildGuard::spawn(command, format!("boot fixture fake dsh {run_id}"));
    let pid = child.pid();
    let line = child
        .stdout()
        .wait_for_line("dsh web: http", DEFAULT_WAIT)
        .unwrap_or_else(|| {
            panic!(
                "fake dsh {pid} did not announce URL; stdout={:?}; stderr={:?}",
                child.stdout().text(),
                child.stderr().text()
            )
        });
    let url = extract_url(&line).expect("extract fake dsh URL");
    wait_for(DEFAULT_WAIT, || {
        fs::read_to_string(&log_path)
            .ok()
            .filter(|s| s.contains(&url))
            .map(|_| ())
    })
    .expect("fake dsh appends its URL to persistent run log");
    let identity = retention::read_process_identity(pid).expect("observe live fake dsh");
    assert!(identity.is_complete());
    StartedFake {
        child,
        pid,
        port,
        url,
        identity,
        log_path,
        run_id,
    }
}

fn config_for(fake: &StartedFake, auto_start: bool) -> Config {
    Config {
        auto_start,
        open_window_on_launch: false,
        no_open: true,
        port: Some(i64::from(fake.port)),
        dsh_path: Some(fake_dsh_entry().to_string_lossy().into_owned()),
        auto_check_launcher_updates: false,
        ..Default::default()
    }
}

fn save_config(path: &Path, cfg: &Config) {
    save_config_atomic(path, cfg).expect("save isolated config");
}

fn begin_update(config_path: &Path, tx_id: &str, version: &str) {
    let args = vec!["serve".to_string(), "--no-window".to_string()];
    let launch = LaunchContext::for_current_process(config_path, "1.2.3", &args)
        .expect("build strict launch context");
    let install = config_path
        .parent()
        .expect("config parent")
        .join("install-root");
    let spec = TransactionSpec {
        transaction_id: Some(tx_id.to_string()),
        version: version.to_string(),
        install_root: install.to_string_lossy().into_owned(),
        managed_paths: vec![TransactionPath::new(
            "launcher",
            "unpacked/launcher",
            "backup/launcher",
        )],
        launch_context: launch,
    };
    transaction::begin_transaction(config_path, &spec).expect("begin isolated update transaction");
}

fn save_update_record(
    fake: &StartedFake,
    config_path: &Path,
    tx_id: &str,
    version: &str,
) -> RetainedRecord {
    let record = RetainedRecord::new_update_handoff(
        config_path,
        &fake.run_id,
        fake.pid,
        fake.identity.clone(),
        &fake.url,
        "2026-01-02T03:04:05Z",
        tx_id,
        version,
    )
    .expect("build update handoff record");
    retention::save_record(config_path, &record).expect("save update handoff record");
    record
}

fn marker(tx_id: &str, version: &str) -> UpdateRestartMarker {
    boot::new_update_restart_marker(tx_id, version).expect("build restart marker")
}

fn launcher_command(config_path: &Path, api_port: u16, events: &Path, log: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_dsh-web-launcher"));
    command
        .arg("--api-port")
        .arg(api_port.to_string())
        .arg("--config")
        .arg(config_path)
        .arg("serve")
        .arg("--no-window");
    apply_fake_env(&mut command, events, log);
    command.env_remove(dsh_web_launcher::update::health::INTERNAL_SUPERVISED_TX_ENV);
    command.env_remove(dsh_web_launcher::update::health::INTERNAL_HEALTH_FD_ENV);
    command
}

fn get_json(port: u16, path: &str) -> Option<Value> {
    let reply = http_get("127.0.0.1", port, path).ok()?;
    (reply.status == 200)
        .then(|| serde_json::from_str(&reply.body).ok())
        .flatten()
}

fn wait_status(port: u16, expected: &str) -> Value {
    wait_for(DEFAULT_WAIT, || {
        get_json(port, "/api/status")
            .filter(|v| v.get("state").and_then(Value::as_str) == Some(expected))
    })
    .unwrap_or_else(|| panic!("launcher API port {port} never reached state {expected}"))
}

fn wait_stopped(port: u16) -> Value {
    wait_status(port, "stopped")
}

fn no_fake_start(events: &Path) -> bool {
    !events.exists() || events_named(events, "start").is_empty()
}

#[test]
fn restart_marker_is_strict_atomic_and_roundtrips() {
    let dir = TestDir::new("boot-marker-roundtrip");
    let config_path = dir.join("config.json");
    let created = marker(TX, TARGET);
    assert_eq!(created.transaction_id, TX);
    assert_eq!(created.target_version, TARGET);
    assert!(created.validate().is_ok());
    boot::save_update_restart_marker(&config_path, &created).expect("atomically save marker");
    let path = boot::restart_marker_path(&config_path);
    assert!(path.starts_with(retention::config_dir(&config_path).join("updater")));
    assert!(!path.file_name().unwrap().to_string_lossy().contains(".tmp"));
    assert_eq!(
        boot::load_update_restart_marker(&config_path).expect("load marker"),
        Some(created.clone())
    );
    let parent_entries: Vec<_> = fs::read_dir(path.parent().unwrap())
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(
        parent_entries,
        vec![path.file_name().unwrap().to_string_lossy().into_owned()]
    );

    for bad in [
        "null",
        "{}",
        r#"{"schemaVersion":2,"transactionId":"upd-healthtest0000000000000000000001","targetVersion":"1.2.4","createdAt":"2026-01-02T03:04:05Z"}"#,
        r#"{"schemaVersion":1,"transactionId":"bad id","targetVersion":"1.2.4","createdAt":"2026-01-02T03:04:05Z"}"#,
        r#"{"schemaVersion":1,"transactionId":"upd-healthtest0000000000000000000001","targetVersion":"","createdAt":"2026-01-02T03:04:05Z"}"#,
        r#"{"schemaVersion":1,"transactionId":"upd-healthtest0000000000000000000001","targetVersion":"1.2.4","createdAt":"2026-01-02T03:04:05Z","unknown":true}"#,
    ] {
        fs::write(&path, bad).unwrap();
        assert!(
            boot::load_update_restart_marker(&config_path).is_err(),
            "malformed marker must be rejected: {bad}"
        );
    }
    boot::save_update_restart_marker(&config_path, &created).unwrap();
    assert!(boot::clear_update_restart_marker(&config_path).expect("clear own marker"));
    assert!(!boot::clear_update_restart_marker(&config_path).expect("second clear is idempotent"));
    assert_eq!(
        boot::load_update_restart_marker(&config_path).expect("no marker"),
        None
    );
}

#[test]
fn valid_update_handoff_is_adopted_after_marker_and_transaction_without_starting_another_dsh() {
    let dir = TestDir::new("boot-adopt-update-handoff");
    let config_path = dir.join("config.json");
    let mut fake = start_fake(&dir, &config_path, "fake-original.jsonl");
    let cfg = config_for(&fake, true);
    save_config(&config_path, &cfg);
    begin_update(&config_path, TX, TARGET);
    let record = save_update_record(&fake, &config_path, TX, TARGET);
    let state = handoff::handoff_status(&config_path, TX, TARGET, &SystemObserver);
    assert!(
        matches!(state, UpdateHandoffStatus::Valid { .. }),
        "fixture must first be a valid update handoff: {state:?}"
    );
    assert!(state.valid_record().is_some());
    boot::save_update_restart_marker(&config_path, &marker(TX, TARGET)).unwrap();

    let api_port = free_port();
    let second_events = dir.join("fake-second.jsonl");
    let launcher = {
        let command = launcher_command(&config_path, api_port, &second_events, &fake.log_path);
        ChildGuard::spawn(command, "boot valid update launcher")
    };
    let status = wait_status(api_port, "running");
    assert_eq!(status["pid"].as_u64(), Some(u64::from(fake.pid)));
    assert_eq!(status["url"].as_str(), Some(fake.url.as_str()));
    assert!(
        no_fake_start(&second_events),
        "autoStart must not launch a second dsh during update restart"
    );
    let logs = get_json(api_port, "/api/logs").expect("read adopted run log");
    let text = logs["lines"].to_string();
    assert!(
        text.contains(&fake.url),
        "adopted log backfill must expose the original dsh URL: {text}"
    );
    assert!(
        fake.child.is_running(),
        "adopted original dsh must remain alive"
    );
    assert!(
        boot::restart_marker_path(&config_path).exists(),
        "boot must not clear the restart marker before restart succeeds"
    );
    assert_eq!(
        retention::load_record(&config_path)
            .unwrap()
            .as_ref()
            .map(|r| &r.run_id),
        Some(&record.run_id)
    );
    drop(launcher);
    assert!(fake.pid != 0 && pid_alive(fake.pid));
}

#[test]
fn update_marker_suppresses_autostart_when_no_dsh_was_retained() {
    let dir = TestDir::new("boot-marker-no-handoff");
    let config_path = dir.join("config.json");
    let cfg = Config {
        auto_start: true,
        open_window_on_launch: false,
        no_open: true,
        dsh_path: Some(fake_dsh_entry().to_string_lossy().into_owned()),
        auto_check_launcher_updates: false,
        port: Some(i64::from(free_port())),
        ..Default::default()
    };
    save_config(&config_path, &cfg);
    begin_update(&config_path, TX, TARGET);
    boot::save_update_restart_marker(&config_path, &marker(TX, TARGET)).unwrap();
    let api_port = free_port();
    let events = dir.join("must-not-start.jsonl");
    let launcher = ChildGuard::spawn(
        launcher_command(&config_path, api_port, &events, &dir.join("fake.log")),
        "boot stopped marker launcher",
    );
    let status = wait_stopped(api_port);
    std::thread::sleep(QUIET);
    let again = get_json(api_port, "/api/status")
        .expect("normal control plane remains queryable after assessment");
    assert_eq!(again["state"].as_str(), Some("stopped"));
    assert!(status.get("pid").is_none() || status["pid"].is_null());
    assert!(
        no_fake_start(&events),
        "update restart marker must suppress autoStart even with auto_start=true"
    );
    assert!(
        load_config(&config_path).unwrap().auto_start,
        "boot must not rewrite user config"
    );
    let health = get_json(api_port, "/api/health")
        .expect("normal health is available after fallback assessment");
    assert_eq!(health["ok"], true);
    drop(launcher);
}

#[test]
fn mismatched_identity_update_handoff_is_cleaned_without_signalling_or_autostarting() {
    let dir = TestDir::new("boot-mismatched-update-handoff");
    let config_path = dir.join("config.json");
    let fake = start_fake(&dir, &config_path, "fake-original.jsonl");
    save_config(&config_path, &config_for(&fake, true));
    begin_update(&config_path, TX, TARGET);
    let wrong_identity = SystemObserver
        .observe(std::process::id())
        .expect("observe this test process");
    let record = RetainedRecord::new_update_handoff(
        &config_path,
        &fake.run_id,
        fake.pid,
        wrong_identity,
        &fake.url,
        "2026-01-02T03:04:05Z",
        TX,
        TARGET,
    )
    .unwrap();
    retention::save_record(&config_path, &record).unwrap();
    let before = handoff::handoff_status(&config_path, TX, TARGET, &SystemObserver);
    assert!(
        matches!(before, UpdateHandoffStatus::Mismatched { .. }),
        "mismatched fixture: {before:?}"
    );
    boot::save_update_restart_marker(&config_path, &marker(TX, TARGET)).unwrap();
    let api_port = free_port();
    let events = dir.join("fake-second.jsonl");
    let launcher = ChildGuard::spawn(
        launcher_command(&config_path, api_port, &events, &fake.log_path),
        "boot mismatched launcher",
    );
    wait_stopped(api_port);
    std::thread::sleep(QUIET);
    assert_eq!(
        get_json(api_port, "/api/status").unwrap()["state"].as_str(),
        Some("stopped")
    );
    assert!(
        no_fake_start(&events),
        "rejected handoff must not fall through to autoStart"
    );
    assert!(
        pid_alive(fake.pid),
        "identity mismatch must never signal the unrelated live PID"
    );
    assert!(
        !retention::record_path(&config_path).exists(),
        "unusable update record must be removed"
    );
    assert!(
        !record.log_path.is_empty() && !Path::new(&record.log_path).exists(),
        "only its associated log is cleaned"
    );
    assert!(
        boot::restart_marker_path(&config_path).exists(),
        "failed adoption leaves marker for explicit recovery, not an autoStart"
    );
    drop(launcher);
}

#[test]
fn dead_pid_update_handoff_removes_record_and_log_without_touching_live_processes() {
    let dir = TestDir::new("boot-dead-update-handoff");
    let config_path = dir.join("config.json");
    let mut fake = start_fake(&dir, &config_path, "fake-unrelated.jsonl");
    save_config(&config_path, &config_for(&fake, true));
    begin_update(&config_path, TX, TARGET);
    let mut dead = Command::new("node")
        .args(["-e", "process.exit(0)"])
        .spawn()
        .expect("spawn short-lived node");
    let dead_pid = dead.id();
    assert!(dead.wait().unwrap().success());
    let record = RetainedRecord::new_update_handoff(
        &config_path,
        &fake.run_id,
        dead_pid,
        fake.identity.clone(),
        &fake.url,
        "2026-01-02T03:04:05Z",
        TX,
        TARGET,
    )
    .unwrap();
    retention::save_record(&config_path, &record).unwrap();
    let before = handoff::handoff_status(&config_path, TX, TARGET, &SystemObserver);
    assert!(
        matches!(before, UpdateHandoffStatus::Dead { .. }),
        "dead-pid fixture: {before:?}"
    );
    boot::save_update_restart_marker(&config_path, &marker(TX, TARGET)).unwrap();
    let api_port = free_port();
    let events = dir.join("fake-second.jsonl");
    let launcher = ChildGuard::spawn(
        launcher_command(&config_path, api_port, &events, &fake.log_path),
        "boot dead-pid launcher",
    );
    wait_stopped(api_port);
    std::thread::sleep(QUIET);
    assert_eq!(
        get_json(api_port, "/api/status").unwrap()["state"].as_str(),
        Some("stopped")
    );
    assert!(
        no_fake_start(&events),
        "invalid update handoff must keep autoStart suppressed"
    );
    assert!(
        fake.child.is_running() && pid_alive(fake.pid),
        "the unrelated live process must be untouched"
    );
    assert!(!retention::record_path(&config_path).exists());
    assert!(!Path::new(&record.log_path).exists());
    assert!(boot::restart_marker_path(&config_path).exists());
    drop(launcher);
}

#[test]
fn launcher_lease_rejects_duplicate_and_releases_after_owner_exits() {
    let dir = TestDir::new("boot-launcher-lease");
    let config_path = dir.join("config.json");
    let cfg = Config {
        auto_start: false,
        open_window_on_launch: false,
        no_open: true,
        auto_check_launcher_updates: false,
        dsh_path: Some(fake_dsh_entry().to_string_lossy().into_owned()),
        port: Some(i64::from(free_port())),
        ..Default::default()
    };
    save_config(&config_path, &cfg);
    let api_a = free_port();
    let api_b = free_port();
    let events = dir.join("unused-events.jsonl");
    let first = ChildGuard::spawn(
        launcher_command(&config_path, api_a, &events, &dir.join("unused.log")),
        "boot lease owner",
    );
    wait_stopped(api_a);
    let lock_path = boot::launcher_lease_path(&config_path);
    let first_pid = first.pid();
    assert!(
        lock_path.exists(),
        "lease file is created while the owner is alive"
    );
    {
        let mut duplicate = ChildGuard::spawn(
            launcher_command(&config_path, api_b, &events, &dir.join("unused.log")),
            "boot duplicate launcher",
        );
        let status = duplicate.wait_timeout(Duration::from_secs(15));
        assert!(
            matches!(status, Some(s) if !s.success()),
            "duplicate must fail on launcher lease, got {status:?}; stderr={:?}",
            duplicate.stderr().text()
        );
        assert!(
            http_get("127.0.0.1", api_b, "/api/health").is_err(),
            "duplicate must never bind its normal control port"
        );
    }
    assert_eq!(
        get_json(api_a, "/api/status").unwrap()["state"].as_str(),
        Some("stopped")
    );
    drop(first);
    wait_for(DEFAULT_WAIT, || (!pid_alive(first_pid)).then_some(()))
        .expect("killed lease owner is gone");
    assert!(
        lock_path.exists(),
        "OS lock file may remain; ownership is the held OS lock, not file existence"
    );
    // Windows 的独占字节范围锁会阻止其它句柄读取锁定内容；持有者退出后再核对
    // 持久化的身份记录，证明租约确由该进程取得并保有。
    let lease_doc: Value = serde_json::from_str(
        &fs::read_to_string(&lock_path).expect("lease identity record persists"),
    )
    .unwrap();
    assert_eq!(lease_doc["pid"].as_u64(), Some(u64::from(first_pid)));
    assert!(lease_doc["identity"].is_object());
    let third = ChildGuard::spawn(
        launcher_command(&config_path, api_b, &events, &dir.join("unused.log")),
        "boot lease next owner",
    );
    wait_stopped(api_b);
    drop(third);
}

#[test]
fn update_marker_never_treats_existing_health_reply_as_successful_takeover() {
    let dir = TestDir::new("boot-marker-before-wake-probe");
    let config_path = dir.join("config.json");
    let cfg = Config {
        auto_start: false,
        open_window_on_launch: false,
        no_open: true,
        auto_check_launcher_updates: false,
        dsh_path: Some(fake_dsh_entry().to_string_lossy().into_owned()),
        port: Some(i64::from(free_port())),
        ..Default::default()
    };
    save_config(&config_path, &cfg);
    let api_port = free_port();
    let events = dir.join("unused-events.jsonl");
    let first = ChildGuard::spawn(
        launcher_command(&config_path, api_port, &events, &dir.join("unused.log")),
        "boot existing cold launcher",
    );
    wait_stopped(api_port);
    assert_eq!(get_json(api_port, "/api/health").unwrap()["ok"], true);
    begin_update(&config_path, TX, TARGET);
    boot::save_update_restart_marker(&config_path, &marker(TX, TARGET)).unwrap();
    let mut second = ChildGuard::spawn(
        launcher_command(&config_path, api_port, &events, &dir.join("unused.log")),
        "boot marker contender",
    );
    let status = second.wait_timeout(Duration::from_secs(15));
    assert!(
        matches!(status, Some(s) if !s.success()),
        "update restart must acquire launcher ownership, not exit 0 on the old launcher's health reply: {status:?}; stdout={:?}",
        second.stdout().text()
    );
    drop(second);
    drop(first);
}

#[cfg(unix)]
mod supervised_gate {
    use super::*;
    use dsh_web_launcher::update::health::{self, SupervisedReport};
    use std::io::{BufRead, BufReader, Read};
    use std::os::fd::AsRawFd;
    use std::os::raw::c_int;
    use std::sync::mpsc;
    use std::thread;

    unsafe extern "C" {
        fn fcntl(fd: c_int, cmd: c_int, ...) -> c_int;
    }

    fn supervised_command(
        config_path: &Path,
        api_port: u16,
        events: &Path,
        log: &Path,
        report_fd: i32,
    ) -> Command {
        let mut command = launcher_command(config_path, api_port, events, log);
        command
            .env(health::INTERNAL_SUPERVISED_TX_ENV, TX)
            .env(health::INTERNAL_HEALTH_FD_ENV, report_fd.to_string());
        command
    }

    fn spawn_with_report_pipe(
        config_path: &Path,
        api_port: u16,
        events: &Path,
        log: &Path,
    ) -> (ChildGuard, mpsc::Receiver<String>) {
        let (reader, writer) = std::io::pipe().expect("create inherited report pipe");
        let fd = writer.as_raw_fd();
        // SAFETY: fd is live and owned here; clearing FD_CLOEXEC lets only this child inherit it.
        let flags = unsafe { fcntl(fd, 2, 0) };
        assert!(
            flags >= 0,
            "clear CLOEXEC failed: {}",
            std::io::Error::last_os_error()
        );
        let child = ChildGuard::spawn(
            supervised_command(config_path, api_port, events, log, fd),
            "boot supervised launcher",
        );
        drop(writer);
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            let mut line = String::new();
            let result = BufReader::new(reader)
                .read_line(&mut line)
                .map(|_| line)
                .unwrap_or_else(|e| format!("PIPE_READ_ERROR: {e}"));
            let _ = tx.send(result);
        });
        (child, rx)
    }

    #[test]
    fn invalid_marker_stops_before_reporting_a_supervised_health_endpoint() {
        let dir = TestDir::new("boot-gate-after-assessment");
        let config_path = dir.join("config.json");
        let cfg = Config {
            auto_start: true,
            open_window_on_launch: false,
            no_open: true,
            auto_check_launcher_updates: false,
            dsh_path: Some(fake_dsh_entry().to_string_lossy().into_owned()),
            port: Some(i64::from(free_port())),
            ..Default::default()
        };
        save_config(&config_path, &cfg);
        begin_update(&config_path, TX, TARGET);
        // The transaction result must be checked before opening even the temporary health endpoint.
        let marker_path = boot::restart_marker_path(&config_path);
        fs::create_dir_all(marker_path.parent().unwrap()).unwrap();
        fs::write(&marker_path, "{not-a-marker").unwrap();
        let events = dir.join("must-not-start.jsonl");
        let (mut child, report_rx) =
            spawn_with_report_pipe(&config_path, free_port(), &events, &dir.join("fake.log"));
        let line = report_rx
            .recv_timeout(Duration::from_secs(12))
            .expect("invalid boot must terminate and close report pipe");
        assert!(
            line.is_empty(),
            "invalid update marker must not expose supervised health, got report: {line}"
        );
        assert!(
            !line.starts_with("PIPE_READ_ERROR"),
            "report read failed: {line}"
        );
        let exit = child.wait_timeout(Duration::from_secs(8));
        assert!(
            matches!(exit, Some(s) if !s.success()),
            "invalid marker must fail boot: {exit:?}"
        );
        assert!(
            no_fake_start(&events),
            "rejected update boot must not autoStart"
        );
        assert!(
            marker_path.exists(),
            "invalid marker is not silently deleted"
        );
    }

    #[test]
    fn valid_handoff_is_adopted_before_supervised_gate_and_control_opens_only_after_commit() {
        let dir = TestDir::new("boot-gate-valid-update");
        let config_path = dir.join("config.json");
        let fake = start_fake(&dir, &config_path, "fake-original.jsonl");
        save_config(&config_path, &config_for(&fake, true));
        begin_update(&config_path, TX, TARGET);
        save_update_record(&fake, &config_path, TX, TARGET);
        boot::save_update_restart_marker(&config_path, &marker(TX, TARGET)).unwrap();
        let api_port = free_port();
        let events = dir.join("fake-second.jsonl");
        let (mut child, report_rx) =
            spawn_with_report_pipe(&config_path, api_port, &events, &fake.log_path);
        let line = report_rx
            .recv_timeout(Duration::from_secs(15))
            .expect("adopted supervised launcher reports temp health");
        let report = SupervisedReport::parse_line(&line).expect("parse supervised report");
        assert_eq!(report.transaction_id, TX);
        assert_eq!(report.pid, child.pid());
        assert!(!report.instance_id.is_empty());
        assert!(
            http_get("127.0.0.1", api_port, "/api/health").is_err(),
            "normal control/health must stay closed while waiting for supervisor commit"
        );
        health::request_supervised_commit(report.port, &report.challenge)
            .expect("supervisor commit confirmation accepted");
        let status = wait_status(api_port, "running");
        assert_eq!(
            status["pid"].as_u64(),
            Some(u64::from(fake.pid)),
            "status after commit exposes the adopted original dsh"
        );
        assert_eq!(status["url"].as_str(), Some(fake.url.as_str()));
        assert!(
            no_fake_start(&events),
            "autoStart must remain suppressed after supervised gate as well"
        );
        assert!(fake.child.is_running());
        drop(child);
    }
}
