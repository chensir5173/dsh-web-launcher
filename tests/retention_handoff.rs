//! CB-26 acceptance tests: adopt a valid retained dsh at startup, backfill and
//! follow its persistent log, and clean unusable records without signalling
//! live or unrelated processes.

#![allow(dead_code)]

#[path = "support/mod.rs"]
mod support;

use dsh_web_launcher::config::{Config, save_config_atomic};
use dsh_web_launcher::process::{DshRunOrigin, Inner, RunState, extract_url};
use dsh_web_launcher::retention::{self, ProcessIdentity, RetainedRecord};
use dsh_web_launcher::runlog::{RunLogFile, new_run_id};
use serde_json::{Value, json};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;
use support::{
    ChildGuard, DEFAULT_WAIT, TestDir, events_named, fake_dsh_command, fake_dsh_entry, free_port,
    http_get, pid_alive, wait_for,
};

/// Last-resort cleanup for a fake-dsh process group; normally the test exits
/// cleanly through the ChildGuard and this only reaps leftovers after a panic.
struct GroupCleanup {
    pid: Option<u32>,
}

impl GroupCleanup {
    fn new(pid: u32) -> Self {
        Self { pid: Some(pid) }
    }

    fn disarm(&mut self) {
        self.pid = None;
    }
}

fn force_kill_group(pid: u32) {
    #[cfg(unix)]
    unsafe extern "C" {
        fn kill(pid: i32, sig: i32) -> i32;
    }
    #[cfg(unix)]
    {
        if let Ok(p) = i32::try_from(pid) {
            if p > 1 {
                // SAFETY: only the independently isolated process group recorded
                // by this test is signalled.
                unsafe {
                    kill(-p, 9);
                    kill(p, 9);
                }
            }
        }
    }
    #[cfg(windows)]
    {
        let _ = std::process::Command::new("taskkill")
            .args(["/PID", &pid.to_string(), "/T", "/F"])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
    }
}

impl Drop for GroupCleanup {
    fn drop(&mut self) {
        if let Some(pid) = self.pid {
            force_kill_group(pid);
        }
    }
}

fn apply_fake_env(command: &mut Command, events: &Path, append_log: &Path) {
    command
        .env("FAKE_DSH_LOG", events)
        .env("FAKE_DSH_VERSION_FILE", "")
        .env("FAKE_DSH_PID_FILE", "")
        .env("FAKE_DSH_APPEND_LOG", append_log)
        .env("FAKE_DSH_HEARTBEAT_MS", "0")
        .env("FAKE_DSH_CHILD", "0")
        .env("FAKE_DSH_CHILD_PID_FILE", "")
        .env("FAKE_DSH_CHILD_PORT", "0")
        .env("FAKE_DSH_CHILD_LOG", "")
        .env("FAKE_DSH_CHILD_HEARTBEAT_MS", "0")
        .env("FAKE_DSH_AFTER_EXIT_MS", "0")
        .env("FAKE_DSH_READY_DELAY_MS", "20")
        .env("FAKE_DSH_EXIT_AFTER_MS", "0")
        .env("FAKE_DSH_FAIL_START", "0")
        .env("FAKE_DSH_FAIL_CODE", "7")
        .env("FAKE_DSH_IGNORE_SIGNALS", "0")
        .env("FAKE_DSH_NO_URL", "0");
}

/// A fake dsh with its persistent run log and OS process identity. Field order
/// matters: the process handle is dropped before the group cleanup fallback.
struct StartedFake {
    child: ChildGuard,
    cleanup: GroupCleanup,
    pid: u32,
    port: u16,
    url: String,
    identity: ProcessIdentity,
    events: PathBuf,
    log_path: PathBuf,
    run_id: String,
}

fn start_fake(dir: &TestDir, config_path: &Path) -> StartedFake {
    let run_id = new_run_id();
    let log_handle = RunLogFile::create(config_path, &run_id)
        .unwrap_or_else(|err| panic!("create run log for {run_id} failed: {err}"));
    let log_path = log_handle.path().to_path_buf();
    drop(log_handle);

    let port = free_port();
    let port_text = port.to_string();
    let mut command = fake_dsh_command(&["--host", "127.0.0.1", "--port", &port_text, "--no-open"]);
    let events = dir.join(&format!("fake-events-{run_id}.jsonl"));
    apply_fake_env(&mut command, &events, &log_path);
    let child = ChildGuard::spawn(command, format!("retention fake dsh {run_id}"));
    let pid = child.pid();
    let cleanup = GroupCleanup::new(pid);

    let line = child
        .stdout()
        .wait_for_line("dsh web: http", DEFAULT_WAIT)
        .unwrap_or_else(|| {
            panic!(
                "fake dsh {pid} did not announce a URL; stdout={:?}; stderr={:?}",
                child.stdout().text(),
                child.stderr().text()
            )
        });
    let url = extract_url(&line)
        .unwrap_or_else(|| panic!("could not extract fake dsh URL from {line:?}"));
    wait_for(DEFAULT_WAIT, || {
        fs::read_to_string(&log_path)
            .ok()
            .filter(|contents| contents.contains(&url))
            .map(|_| ())
    })
    .unwrap_or_else(|| panic!("fake dsh URL was not appended to {}", log_path.display()));
    let identity = retention::read_process_identity(pid)
        .unwrap_or_else(|err| panic!("read process identity for fake dsh {pid} failed: {err}"));
    assert!(
        identity.is_complete(),
        "fake dsh identity should be complete: {identity:?}"
    );

    StartedFake {
        child,
        cleanup,
        pid,
        port,
        url,
        identity,
        events,
        log_path,
        run_id,
    }
}

fn config_for(fake: &StartedFake, auto_start: bool, log_buffer_size: usize) -> Config {
    Config {
        auto_start,
        open_window_on_launch: false,
        no_open: true,
        port: Some(i64::from(fake.port)),
        dsh_path: Some(fake_dsh_entry().to_string_lossy().into_owned()),
        log_buffer_size,
        ..Default::default()
    }
}

fn save_config(config_path: &Path, cfg: &Config) {
    save_config_atomic(config_path, cfg)
        .unwrap_or_else(|err| panic!("save config {} failed: {err}", config_path.display()));
}

fn save_record_for(fake: &StartedFake, config_path: &Path) -> RetainedRecord {
    let record = RetainedRecord::new_retained(
        config_path,
        &fake.run_id,
        fake.pid,
        fake.identity.clone(),
        &fake.url,
        "2026-01-02T03:04:05Z",
    )
    .expect("build retained record");
    retention::save_record(config_path, &record)
        .unwrap_or_else(|err| panic!("save retained record failed: {err}"));
    record
}

fn append_log(path: &Path, text: &str) {
    let mut file = OpenOptions::new()
        .append(true)
        .open(path)
        .unwrap_or_else(|err| panic!("open {} for append failed: {err}", path.display()));
    file.write_all(text.as_bytes())
        .unwrap_or_else(|err| panic!("append to {} failed: {err}", path.display()));
    file.flush().expect("flush appended log");
}

fn log_texts(inner: &Arc<Inner>) -> Vec<String> {
    inner
        .logs
        .lock()
        .unwrap()
        .query(None, None)
        .0
        .into_iter()
        .map(|line| line.text)
        .collect()
}

fn count_text(texts: &[String], wanted: &str) -> usize {
    texts.iter().filter(|text| text.as_str() == wanted).count()
}

fn wait_status_running(api_port: u16) -> Option<Value> {
    wait_for(DEFAULT_WAIT, || {
        let reply = http_get("127.0.0.1", api_port, "/api/status").ok()?;
        if reply.status != 200 {
            return None;
        }
        let status: Value = serde_json::from_str(&reply.body).ok()?;
        (status.get("state")?.as_str()? == "running").then_some(status)
    })
}

fn spawn_launcher(
    config_path: &Path,
    api_port: u16,
    fake: &StartedFake,
    second_events: &Path,
) -> ChildGuard {
    let mut command = Command::new(env!("CARGO_BIN_EXE_dsh-web-launcher"));
    command
        .arg("--api-port")
        .arg(api_port.to_string())
        .arg("--config")
        .arg(config_path)
        .arg("serve")
        .arg("--no-window");
    apply_fake_env(&mut command, second_events, &fake.log_path);
    ChildGuard::spawn(command, "retention handoff launcher")
}

#[test]
fn adopt_retained_dsh_restores_running_state_and_backfills_then_follows_tail() {
    let dir = TestDir::new("retention-adopt-core");
    let config_path = dir.join("config.json");
    let fake = start_fake(&dir, &config_path);
    let cfg = config_for(&fake, false, 4);
    save_config(&config_path, &cfg);

    let old = [
        "custom-21",
        "custom-22",
        "custom-23",
        "custom-24",
        "custom-25",
        "custom-26",
    ];
    for text in old {
        append_log(&fake.log_path, &format!("{text}\n"));
    }
    let before_len = fs::metadata(&fake.log_path)
        .expect("run log metadata")
        .len();
    let record = save_record_for(&fake, &config_path);

    let inner = Inner::new(config_path.clone(), cfg.clone(), free_port(), None);
    assert_eq!(inner.status().state, RunState::Stopped);
    assert!(
        inner.adopt_retained_dsh(),
        "matched retained dsh should be adopted"
    );

    let status = inner.status();
    assert_eq!(status.state, RunState::Running);
    assert_eq!(status.pid, Some(fake.pid));
    assert_eq!(status.url.as_deref(), Some(fake.url.as_str()));
    assert_eq!(
        status.started_at.as_deref(),
        Some(record.started_at.as_str())
    );
    assert_eq!(status.exit_code, None);

    let run = inner.dsh_run().expect("adopted run snapshot");
    assert!(matches!(run.origin, DshRunOrigin::Adopted));
    assert_eq!(run.run_id, fake.run_id);
    assert_eq!(run.pid, fake.pid);
    assert_eq!(run.identity.as_ref(), Some(&fake.identity));
    assert_eq!(run.url.as_deref(), Some(fake.url.as_str()));
    assert_eq!(run.log_path, fake.log_path);
    assert_eq!(run.log_position, before_len);
    assert!(
        run.is_group_isolated(),
        "POSIX adopted run should retain its process group"
    );

    // Capacity 4: the takeover notice is evicted and exactly the last four
    // complete pre-existing lines remain, in file order.
    let texts = log_texts(&inner);
    assert_eq!(
        texts.len(),
        4,
        "ring should hold exactly logBufferSize=4: {texts:?}"
    );
    assert_eq!(
        texts,
        vec!["custom-23", "custom-24", "custom-25", "custom-26"],
        "backfill should keep only the last N complete non-ANSI lines"
    );

    append_log(&fake.log_path, "custom-27\n");
    let after_len = fs::metadata(&fake.log_path)
        .expect("run log metadata")
        .len();
    assert!(
        wait_for(DEFAULT_WAIT, || {
            (count_text(&log_texts(&inner), "custom-27") == 1).then_some(())
        })
        .is_some(),
        "follower should pick up a newly appended line; logs={:?}",
        log_texts(&inner)
    );
    assert!(
        wait_for(DEFAULT_WAIT, || {
            inner
                .dsh_run()
                .filter(|run| run.log_position >= after_len)
                .map(|_| ())
        })
        .is_some(),
        "follower should publish its new byte position"
    );
    // Give a late duplicate poll a chance to show up before asserting.
    std::thread::sleep(Duration::from_millis(150));
    let texts = log_texts(&inner);
    assert_eq!(
        texts.len(),
        4,
        "ring must stay within logBufferSize: {texts:?}"
    );
    assert_eq!(
        count_text(&texts, "custom-27"),
        1,
        "new line must be appended once: {texts:?}"
    );
    assert_eq!(texts.last().map(String::as_str), Some("custom-27"));
    assert_eq!(
        count_text(&texts, "custom-26"),
        1,
        "old line must not repeat: {texts:?}"
    );
    assert!(
        fs::metadata(&fake.log_path)
            .expect("run log metadata")
            .len()
            >= after_len,
        "following must never truncate the persistent log"
    );
    let status = inner.status();
    assert_eq!(status.state, RunState::Running);
    assert_eq!(status.url.as_deref(), Some(fake.url.as_str()));
    assert_eq!(status.pid, Some(fake.pid));
}

fn assert_cli_startup_adopts(auto_start: bool) {
    let dir = TestDir::new(if auto_start {
        "retention-cli-autostart"
    } else {
        "retention-cli-normal"
    });
    let config_path = dir.join("config.json");
    let fake = start_fake(&dir, &config_path);
    let cfg = config_for(&fake, auto_start, 8);
    save_config(&config_path, &cfg);
    let record = save_record_for(&fake, &config_path);
    append_log(&fake.log_path, "offline-before-restart\n");

    let api_port = free_port();
    let second_events = dir.join(&format!("second-launcher-events-{}.jsonl", fake.run_id));
    let mut launcher = spawn_launcher(&config_path, api_port, &fake, &second_events);
    let status = wait_status_running(api_port).unwrap_or_else(|| {
        panic!(
            "launcher did not report the adopted dsh as Running (auto_start={auto_start}); stdout={:?}; stderr={:?}",
            launcher.stdout().text(),
            launcher.stderr().text()
        )
    });
    assert_eq!(status["state"].as_str(), Some("running"));
    assert_eq!(status["pid"].as_u64(), Some(u64::from(fake.pid)));
    assert_eq!(status["url"].as_str(), Some(fake.url.as_str()));
    assert_eq!(
        status["startedAt"].as_str(),
        Some(record.started_at.as_str())
    );
    assert_eq!(status["exitCode"], Value::Null);
    assert_eq!(status["error"], Value::Null);
    assert!(
        launcher
            .stdout()
            .wait_for_line("已接管保留的 dsh", DEFAULT_WAIT)
            .is_some(),
        "launcher should report takeover; stdout={:?}",
        launcher.stdout().text()
    );
    assert!(
        launcher.stdout().contains("已接管保留的 dsh"),
        "takeover report should be on stdout: {:?}",
        launcher.stdout().text()
    );

    let logs = wait_for(DEFAULT_WAIT, || {
        let reply = http_get("127.0.0.1", api_port, "/api/logs").ok()?;
        if reply.status != 200 {
            return None;
        }
        let value: Value = serde_json::from_str(&reply.body).ok()?;
        let lines = value.get("lines")?.as_array()?;
        lines
            .iter()
            .any(|line| line.get("text").and_then(Value::as_str) == Some("offline-before-restart"))
            .then_some(value)
    })
    .unwrap_or_else(|| {
        panic!("GET /api/logs did not expose the offline line (auto_start={auto_start})")
    });
    let lines = logs["lines"].as_array().expect("logs.lines array");
    assert!(
        lines.len() <= cfg.log_buffer_size,
        "API log response must stay within logBufferSize: {}",
        lines.len()
    );

    // autoStart=true must still cause zero additional launches. --version probes
    // may add `version` events, so assert specifically on `start` events.
    std::thread::sleep(Duration::from_millis(650));
    let starts = events_named(&second_events, "start");
    assert!(
        starts.is_empty(),
        "startup handoff must not spawn a second dsh (auto_start={auto_start}): {starts:?}"
    );
    assert!(
        launcher.is_running(),
        "launcher must remain running after adoption"
    );
    let health = http_get("127.0.0.1", api_port, "/api/health").expect("launcher health request");
    assert_eq!(health.status, 200);
    let after: Value = serde_json::from_str(
        &http_get("127.0.0.1", api_port, "/api/status")
            .expect("status request after settling")
            .body,
    )
    .expect("status JSON after settling");
    assert_eq!(after["state"].as_str(), Some("running"));
    assert_eq!(after["pid"].as_u64(), Some(u64::from(fake.pid)));
    assert_eq!(after["url"].as_str(), Some(fake.url.as_str()));
    assert!(pid_alive(fake.pid), "original fake dsh must still be alive");
    assert_eq!(
        http_get("127.0.0.1", fake.port, "/health")
            .expect("fake dsh health")
            .status,
        200,
        "the adopted dsh should still serve its original URL"
    );

    // Explicit cleanup: the launcher is killed first and then the process group.
    launcher.kill();
    let _ = launcher.wait_timeout(DEFAULT_WAIT);
}

#[test]
fn cli_startup_adopts_retained_dsh_with_autostart_enabled() {
    assert_cli_startup_adopts(true);
}

#[test]
fn cli_startup_adopts_retained_dsh_with_autostart_disabled() {
    assert_cli_startup_adopts(false);
}

#[test]
fn dead_record_is_cleaned_without_port_probe_and_leaves_stopped() {
    let dir = TestDir::new("retention-dead");
    let config_path = dir.join("config.json");
    let mut fake = start_fake(&dir, &config_path);
    let cfg = config_for(&fake, false, 8);
    save_config(&config_path, &cfg);

    let probe = TcpListener::bind(("127.0.0.1", 0)).expect("bind sentinel URL listener");
    probe
        .set_nonblocking(true)
        .expect("nonblocking sentinel listener");
    let probe_port = probe.local_addr().expect("sentinel local addr").port();
    let record = RetainedRecord::new_retained(
        &config_path,
        &fake.run_id,
        fake.pid,
        fake.identity.clone(),
        format!("http://127.0.0.1:{probe_port}/?token=sentinel"),
        "2026-01-02T03:04:05Z",
    )
    .expect("build dead retained record");
    retention::save_record(&config_path, &record).expect("save dead retained record");
    let log_path = PathBuf::from(&record.log_path);
    assert!(log_path.exists(), "pre-existing retained log should exist");

    fake.child.kill();
    fake.child
        .wait_timeout(DEFAULT_WAIT)
        .expect("fake dsh should die after SIGKILL");
    fake.cleanup.disarm();
    assert!(
        matches!(
            retention::inspect_retained_system(&config_path),
            retention::RetainedCandidate::Dead { .. }
        ),
        "dead pid should be classified Dead"
    );

    let inner = Inner::new(config_path.clone(), cfg, free_port(), None);
    assert!(
        !inner.adopt_retained_dsh(),
        "dead record must not be adopted"
    );
    assert_eq!(inner.status().state, RunState::Stopped);
    assert_eq!(inner.status().pid, None);
    assert!(inner.dsh_run().is_none());
    assert!(
        !retention::record_path(&config_path).exists(),
        "dead record must be removed"
    );
    assert!(!log_path.exists(), "dead record's run log must be removed");

    match probe.accept() {
        Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {}
        other => panic!("adoption must not probe the recorded URL port: {other:?}"),
    }
    assert!(
        events_named(&fake.events, "signal").is_empty(),
        "cleanup must not signal the recorded process"
    );
}

#[test]
fn mismatched_identity_is_cleaned_without_signalling_the_live_process() {
    let dir = TestDir::new("retention-mismatch");
    let config_path = dir.join("config.json");
    let fake = start_fake(&dir, &config_path);
    let cfg = config_for(&fake, false, 8);
    save_config(&config_path, &cfg);
    let mut record = save_record_for(&fake, &config_path);
    record.identity.start_token.push_str("-tampered");
    retention::save_record(&config_path, &record).expect("save mismatched retained record");
    let log_path = PathBuf::from(&record.log_path);
    assert!(log_path.exists());

    assert!(
        matches!(
            retention::inspect_retained_system(&config_path),
            retention::RetainedCandidate::Mismatched { .. }
        ),
        "tampered identity should classify Mismatched"
    );
    let inner = Inner::new(config_path.clone(), cfg, free_port(), None);
    assert!(
        !inner.adopt_retained_dsh(),
        "mismatched record must not be adopted"
    );
    assert_eq!(inner.status().state, RunState::Stopped);
    assert!(inner.dsh_run().is_none());
    assert!(
        !retention::record_path(&config_path).exists(),
        "mismatched record must be removed"
    );
    assert!(
        !log_path.exists(),
        "mismatched record's run log must be removed"
    );

    assert!(
        pid_alive(fake.pid),
        "the live PID must not be signalled or stopped"
    );
    assert_eq!(
        http_get("127.0.0.1", fake.port, "/health")
            .expect("live fake health")
            .status,
        200,
        "unrelated live process should keep serving"
    );
    assert!(
        events_named(&fake.events, "signal").is_empty(),
        "identity mismatch cleanup must be signal-free"
    );
    assert_eq!(
        events_named(&fake.events, "start").len(),
        1,
        "only the original fake dsh start event should exist"
    );
}

#[test]
fn invalid_record_is_cleaned_without_touching_the_live_process_or_its_log() {
    let dir = TestDir::new("retention-invalid");
    let config_path = dir.join("config.json");
    let fake = start_fake(&dir, &config_path);
    let cfg = config_for(&fake, false, 8);
    save_config(&config_path, &cfg);
    let record = save_record_for(&fake, &config_path);
    let record_path = retention::record_path(&config_path);
    let log_path = PathBuf::from(&record.log_path);

    let mut raw: Value = serde_json::from_slice(&fs::read(&record_path).expect("read record"))
        .expect("parse record JSON");
    raw["version"] = json!(99);
    fs::write(
        &record_path,
        serde_json::to_vec(&raw).expect("serialize invalid record"),
    )
    .expect("write invalid record");

    assert!(
        matches!(
            retention::inspect_retained_system(&config_path),
            retention::RetainedCandidate::Invalid { .. }
        ),
        "unsupported version should classify Invalid"
    );
    let inner = Inner::new(config_path.clone(), cfg, free_port(), None);
    assert!(
        !inner.adopt_retained_dsh(),
        "invalid record must not be adopted"
    );
    assert_eq!(inner.status().state, RunState::Stopped);
    assert!(inner.dsh_run().is_none());
    assert!(!record_path.exists(), "invalid record must be removed");
    assert!(
        !log_path.exists(),
        "invalid record's locatable run log must be removed"
    );

    assert!(
        pid_alive(fake.pid),
        "the live PID must not be signalled or stopped"
    );
    assert_eq!(
        http_get("127.0.0.1", fake.port, "/health")
            .expect("live fake health")
            .status,
        200,
        "invalid-record cleanup must not disturb the unrelated live process"
    );
    assert!(
        events_named(&fake.events, "signal").is_empty(),
        "invalid-record cleanup must be signal-free"
    );
}
