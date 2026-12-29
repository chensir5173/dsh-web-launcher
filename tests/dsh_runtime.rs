//! CB-13 acceptance tests: dsh starts in an isolated process group/session,
//! writes stdout+stderr directly to a persistent run log, and the follower
//! keeps feeding the ring buffer and SSE stream while clearing only the ring.

#![allow(dead_code)]

#[path = "support/mod.rs"]
mod support;

use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};
#[cfg(windows)]
use std::process::Command;
#[cfg(windows)]
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use dsh_web_launcher::api;
use dsh_web_launcher::config::Config;
use dsh_web_launcher::process::{DshRunOrigin, Inner, RunState};
use serde_json::Value;
#[cfg(unix)]
use support::pid_alive;
use support::{DEFAULT_WAIT, TestDir, fake_dsh_entry, free_port, read_jsonl, wait_for, wait_until};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::net::tcp::OwnedReadHalf;

/// fake-dsh reads its behavior switches from process environment variables.
/// Integration test functions in this binary run in parallel, so every test
/// that may start or inspect fake-dsh holds this lock for its whole body.
static ENV_LOCK: Mutex<()> = Mutex::new(());

#[derive(Default)]
struct EnvRestore {
    saved: Vec<(&'static str, Option<std::ffi::OsString>)>,
}

impl EnvRestore {
    fn set(&mut self, key: &'static str, value: impl AsRef<OsStr>) {
        let old = std::env::var_os(key);
        self.saved.push((key, old));
        // SAFETY: ENV_LOCK serializes all fake-dsh env users in this test binary.
        unsafe { std::env::set_var(key, value) };
    }
}

impl Drop for EnvRestore {
    fn drop(&mut self) {
        for (key, old) in self.saved.drain(..).rev() {
            // SAFETY: restoring the exact pre-test value under ENV_LOCK.
            unsafe {
                match old {
                    Some(value) => std::env::set_var(key, value),
                    None => std::env::remove_var(key),
                }
            }
        }
    }
}

/// Best-effort cleanup: if an assertion fails before stop completes, kill the
/// whole isolated dsh group so no fake-dsh server or child leaks from the run.
struct GroupCleanup {
    pid: Option<u32>,
    pgid: Option<u32>,
}

impl GroupCleanup {
    fn new(pid: u32) -> Self {
        Self {
            pid: Some(pid),
            #[cfg(unix)]
            pgid: Some(pid),
            #[cfg(not(unix))]
            pgid: None,
        }
    }

    fn disarm(&mut self) {
        self.pid = None;
        self.pgid = None;
    }
}

impl Drop for GroupCleanup {
    fn drop(&mut self) {
        #[cfg(unix)]
        {
            unsafe extern "C" {
                fn kill(pid: i32, sig: i32) -> i32;
            }
            if let Some(pgid) = self.pgid {
                if let Ok(group) = i32::try_from(pgid) {
                    if group > 0 {
                        // SAFETY: negative pid targets only the recorded dsh group.
                        unsafe { kill(-group, 9) };
                    }
                }
            }
            if let Some(pid) = self.pid {
                if let Ok(pid_i) = i32::try_from(pid) {
                    // SAFETY: positive pid targets only the recorded dsh process.
                    unsafe { kill(pid_i, 9) };
                }
            }
        }
        #[cfg(windows)]
        {
            if let Some(pid) = self.pid {
                let _ = Command::new("taskkill")
                    .args(["/PID", &pid.to_string(), "/T", "/F"])
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status();
            }
        }
    }
}

fn basic_config(dsh_port: u16) -> Config {
    Config {
        auto_start: false,
        open_window_on_launch: false,
        log_buffer_size: 200,
        port: Some(dsh_port as i64),
        dsh_path: Some(fake_dsh_entry().to_string_lossy().into_owned()),
        ..Default::default()
    }
}

async fn spawn_api(config_path: PathBuf, cfg: Config) -> (u16, Arc<Inner>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let inner = Inner::new(config_path, cfg, port, None);
    let app = api::build_router(Arc::clone(&inner));
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (port, inner)
}

async fn http(port: u16, method: &str, path: &str) -> (u16, String) {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    let mut request = format!(
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\nContent-Length: 0\r\n"
    );
    request.push_str("\r\n");
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).await.unwrap();
    let text = String::from_utf8_lossy(&raw).into_owned();
    let (head, body) = text
        .split_once("\r\n\r\n")
        .unwrap_or_else(|| panic!("malformed HTTP response: {text:?}"));
    let status = head
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse::<u16>().ok())
        .unwrap_or_else(|| panic!("missing HTTP status in {head:?}"));
    (status, body.to_string())
}

fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

fn find_event_end(buf: &[u8]) -> Option<(usize, usize)> {
    let lf = find_bytes(buf, b"\n\n").map(|pos| (pos, 2));
    let crlf = find_bytes(buf, b"\r\n\r\n").map(|pos| (pos, 4));
    match (lf, crlf) {
        (Some(a), Some(b)) => Some(if a.0 <= b.0 { a } else { b }),
        (a, b) => a.or(b),
    }
}

/// Minimal chunked SSE reader for the local launcher API (same framing style
/// as tests/window_state.rs). Only the events requested by wait_event are returned.
struct SseConn {
    read: OwnedReadHalf,
    _write: tokio::net::tcp::OwnedWriteHalf,
    raw: Vec<u8>,
    body: Vec<u8>,
    pending_chunk: Option<usize>,
    eof: bool,
}

impl SseConn {
    async fn connect(port: u16) -> Self {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        let request = "GET /api/events HTTP/1.1\r\nHost: 127.0.0.1\r\nAccept: text/event-stream\r\nConnection: keep-alive\r\n\r\n";
        stream.write_all(request.as_bytes()).await.unwrap();
        let (mut read, write) = stream.into_split();
        let mut buf = Vec::new();
        let mut tmp = [0u8; 4096];
        let header_end = tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                if let Some(pos) = find_bytes(&buf, b"\r\n\r\n") {
                    return pos + 4;
                }
                let n = read.read(&mut tmp).await.unwrap();
                assert!(n > 0, "SSE connection closed before response headers");
                buf.extend_from_slice(&tmp[..n]);
            }
        })
        .await
        .expect("timed out reading SSE response headers");
        let head = String::from_utf8_lossy(&buf[..header_end]).into_owned();
        assert!(
            head.starts_with("HTTP/1.1 200"),
            "expected 200 for SSE, got {head:?}"
        );
        assert!(
            head.to_ascii_lowercase()
                .contains("transfer-encoding: chunked")
        );
        let mut conn = Self {
            read,
            _write: write,
            raw: buf.split_off(header_end),
            body: Vec::new(),
            pending_chunk: None,
            eof: false,
        };
        conn.decode_chunks();
        conn
    }

    fn decode_chunks(&mut self) {
        loop {
            if let Some(remaining) = self.pending_chunk {
                if remaining == 0 {
                    self.pending_chunk = None;
                    continue;
                }
                if self.raw.is_empty() {
                    break;
                }
                let take = remaining.min(self.raw.len());
                self.body.extend(self.raw.drain(..take));
                let left = remaining - take;
                if left == 0 {
                    self.pending_chunk = None;
                } else {
                    self.pending_chunk = Some(left);
                    break;
                }
                continue;
            }
            if self.raw.starts_with(b"\r\n") {
                self.raw.drain(..2);
                continue;
            }
            let Some(pos) = find_bytes(&self.raw, b"\r\n") else {
                break;
            };
            let line = String::from_utf8_lossy(&self.raw[..pos]).into_owned();
            self.raw.drain(..pos + 2);
            let size_text = line.split(';').next().unwrap_or("").trim();
            let size = usize::from_str_radix(size_text, 16)
                .unwrap_or_else(|_| panic!("invalid chunk size line {line:?}"));
            if size == 0 {
                self.eof = true;
                break;
            }
            self.pending_chunk = Some(size);
        }
    }

    async fn wait_event(&mut self, target: &str, timeout: Duration) -> Option<String> {
        let deadline = tokio::time::Instant::now() + timeout;
        let mut buf = [0u8; 4096];
        loop {
            if let Some(data) = self.take_event(target) {
                return Some(data);
            }
            if self.eof {
                return None;
            }
            let now = tokio::time::Instant::now();
            if now >= deadline {
                return None;
            }
            match tokio::time::timeout(deadline - now, self.read.read(&mut buf)).await {
                Ok(Ok(0)) => {
                    self.eof = true;
                    return None;
                }
                Ok(Ok(n)) => {
                    self.raw.extend_from_slice(&buf[..n]);
                    self.decode_chunks();
                }
                Ok(Err(error)) => panic!("SSE read failed: {error}"),
                Err(_) => return None,
            }
        }
    }

    fn take_event(&mut self, target: &str) -> Option<String> {
        loop {
            let (pos, sep) = find_event_end(&self.body)?;
            let frame = String::from_utf8_lossy(&self.body[..pos]).replace("\r\n", "\n");
            self.body.drain(..pos + sep);
            let mut event_name = None;
            let mut data_lines = Vec::new();
            for line in frame.lines() {
                if line.starts_with(':') || line.is_empty() {
                    continue;
                }
                if let Some(value) = line.strip_prefix("event:") {
                    event_name = Some(value.trim().to_string());
                } else if let Some(value) = line.strip_prefix("data:") {
                    data_lines.push(value.strip_prefix(' ').unwrap_or(value).to_string());
                }
            }
            if event_name.as_deref() == Some(target) {
                return Some(data_lines.join("\n"));
            }
        }
    }
}

fn wait_file_contains(path: &Path, needle: &str) -> bool {
    wait_until(DEFAULT_WAIT, || {
        fs::read_to_string(path)
            .map(|text| text.contains(needle))
            .unwrap_or(false)
    })
}

fn ring_lines(inner: &Arc<Inner>) -> Vec<dsh_web_launcher::logbuf::LogLine> {
    inner.logs.lock().unwrap().query(None, None).0
}

#[cfg(unix)]
fn process_pgid(pid: u32) -> Option<u32> {
    // Direct getpgid(2) avoids depending on /bin/ps being permitted in sandboxed runs.
    unsafe extern "C" {
        fn getpgid(pid: i32) -> i32;
    }
    let pid = i32::try_from(pid).ok()?;
    // SAFETY: getpgid only reads process-group metadata for the given pid.
    let pgid = unsafe { getpgid(pid) };
    if pgid > 0 { Some(pgid as u32) } else { None }
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn dsh_run_isolates_group_persists_logs_and_clear_only_empties_ring() {
    let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let dir = TestDir::new("dsh-runtime-persist");
    let events_path = dir.join("fake-events.jsonl");
    let pid_file = dir.join("fake.pid");
    let child_pid_file = dir.join("child.pid");
    let child_log = dir.join("child-heartbeat.log");
    let mut env = EnvRestore::default();
    env.set("FAKE_DSH_LOG", &events_path);
    env.set("FAKE_DSH_PID_FILE", &pid_file);
    env.set("FAKE_DSH_READY_DELAY_MS", "80");
    env.set("FAKE_DSH_HEARTBEAT_MS", "50");
    env.set("FAKE_DSH_CHILD", "1");
    env.set("FAKE_DSH_CHILD_PID_FILE", &child_pid_file);
    env.set("FAKE_DSH_CHILD_HEARTBEAT_MS", "50");
    env.set("FAKE_DSH_CHILD_LOG", &child_log);

    let dsh_port = free_port();
    let cfg = basic_config(dsh_port);
    let config_path = dir.join("config.json");
    let (api_port, inner) = spawn_api(config_path, cfg.clone()).await;

    let mut sse = SseConn::connect(api_port).await;
    let initial = sse
        .wait_event("status", Duration::from_secs(3))
        .await
        .expect("SSE must emit initial status");
    let initial: Value = serde_json::from_str(&initial).unwrap();
    assert_eq!(initial["state"], "stopped");
    assert!(inner.dsh_run().is_none());

    let started = inner.start_process().expect("start fake-dsh");
    let pid = started.pid.expect("managed run must report a pid");
    let mut cleanup = GroupCleanup::new(pid);
    // Windows 的 dshPath 是 .cmd：状态 PID 是 cmd.exe 包装进程，持久日志里的 PID 是实际 Node 进程。
    let fake_node_pid = wait_for(DEFAULT_WAIT, || {
        fs::read_to_string(&pid_file)
            .ok()
            .and_then(|text| text.trim().parse::<u32>().ok())
    })
    .expect("fake-dsh node pid file");
    #[cfg(unix)]
    assert_eq!(
        fake_node_pid, pid,
        "Unix 直接 exec，状态 PID 应等于 fake-dsh Node PID"
    );
    #[cfg(windows)]
    assert_ne!(
        fake_node_pid, pid,
        "Windows .cmd 包装进程不得与 fake-dsh Node PID 混同"
    );

    let run = inner
        .dsh_run()
        .expect("DshRun must be published for managed run");
    assert!(matches!(run.origin, DshRunOrigin::Managed));
    assert_eq!(run.pid, pid);
    assert_eq!(
        run.run_id.len(),
        32,
        "run id must be 32 lowercase hex chars"
    );
    assert!(
        run.run_id
            .chars()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
    );
    dsh_web_launcher::runlog::validate_run_id(&run.run_id).expect("valid run id");
    let expected_log = dir.path().join("runs").join(format!("{}.log", run.run_id));
    assert_eq!(
        run.log_path, expected_log,
        "log path must be <configDir>/runs/<runId>.log"
    );
    assert_eq!(
        inner.current_run().map(|r| r.run_id),
        Some(run.run_id.clone())
    );

    #[cfg(unix)]
    {
        let own_pgid = process_pgid(std::process::id()).expect("read launcher pgid");
        assert_ne!(own_pgid, pid, "dsh must not share launcher's process group");
        assert!(
            wait_until(DEFAULT_WAIT, || process_pgid(pid) == Some(pid)),
            "dsh pid {pid} must lead its own process group/session"
        );
        let child_pid = wait_for(DEFAULT_WAIT, || {
            fs::read_to_string(&child_pid_file)
                .ok()
                .and_then(|text| text.trim().parse::<u32>().ok())
        })
        .expect("fake-dsh child pid file");
        assert_ne!(child_pid, pid);
        assert!(
            wait_until(DEFAULT_WAIT, || process_pgid(child_pid) == Some(pid)),
            "fake-dsh child {child_pid} must inherit dsh process group {pid}"
        );
    }

    assert!(
        wait_until(DEFAULT_WAIT, || inner.status().state == RunState::Running),
        "fake-dsh must reach running; status={:?}",
        inner.status()
    );
    let running = inner.status();
    assert_eq!(running.pid, Some(pid));
    let url = running
        .url
        .clone()
        .expect("dsh url extracted from persistent log");
    assert!(
        url.starts_with(&format!("http://127.0.0.1:{dsh_port}/"))
            && url.contains("token=test_token_123"),
        "unexpected url {url:?}"
    );
    let run_ready = inner.dsh_run().expect("run still present while running");
    assert_eq!(
        run_ready.url.as_deref(),
        Some(url.as_str()),
        "DshRun.url tracks status.url"
    );
    assert!(
        run_ready.is_group_isolated(),
        "run must report isolated group"
    );
    #[cfg(unix)]
    assert_eq!(run_ready.process_group, Some(pid));
    assert!(wait_until(DEFAULT_WAIT, || inner
        .dsh_run()
        .is_some_and(|r| r.log_position > 0)));

    // 1) Plain files on disk (no pipes): stdout, stderr, and heartbeats all persist.
    assert!(wait_file_contains(
        &run.log_path,
        &format!("fake-dsh: pid={fake_node_pid}")
    ));
    assert!(wait_file_contains(&run.log_path, "dsh web: http://"));
    assert!(wait_file_contains(
        &run.log_path,
        "fake-dsh: (stderr) mock warning line"
    ));
    assert!(wait_file_contains(
        &run.log_path,
        "fake-dsh: heartbeat seq="
    ));
    assert!(wait_file_contains(
        &run.log_path,
        &format!("dsh web: {url}")
    ));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(&run.log_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "run log must be created 0600");
    }

    // 2) SSE receives the persisted stdout/stderr lines as log events.
    let pid_line = format!("fake-dsh: pid={fake_node_pid}");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let (mut saw_pid, mut saw_stderr, mut saw_heartbeat) = (false, false, false);
    while !(saw_pid && saw_stderr && saw_heartbeat) && tokio::time::Instant::now() < deadline {
        let Some(data) = sse.wait_event("log", Duration::from_millis(300)).await else {
            continue;
        };
        let value: Value =
            serde_json::from_str(&data).unwrap_or_else(|e| panic!("bad log JSON {data:?}: {e}"));
        let text = value["text"].as_str().unwrap_or("");
        let stream = value["stream"].as_str().unwrap_or("");
        // System lifecycle lines (starting/ready) also arrive as log events;
        // persisted stdout+stderr lines are attributed to stdout by the follower.
        saw_pid |= stream == "stdout" && text.contains(&pid_line);
        saw_stderr |= stream == "stdout" && text.contains("fake-dsh: (stderr) mock warning line");
        saw_heartbeat |= stream == "stdout" && text.contains("fake-dsh: heartbeat seq=");
    }
    assert!(
        saw_pid && saw_stderr && saw_heartbeat,
        "SSE missing log lines: pid={saw_pid} stderr={saw_stderr} heartbeat={saw_heartbeat}"
    );

    // 3) Ring buffer also receives them, with ready URL in system log.
    assert!(
        wait_until(DEFAULT_WAIT, || {
            let lines = ring_lines(&inner);
            lines.iter().any(|l| l.text.contains(&pid_line))
                && lines
                    .iter()
                    .any(|l| l.text.contains("fake-dsh: (stderr) mock warning line"))
        }),
        "ring buffer missing persisted lines"
    );
    let ring_before_clear = ring_lines(&inner);
    assert!(
        ring_before_clear
            .iter()
            .any(|l| l.stream == "stdout" && l.text.contains("mock warning line"))
    );
    assert!(
        ring_before_clear
            .iter()
            .any(|l| l.stream == "system" && l.text.contains(&url))
    );
    let max_seq_before = ring_before_clear.iter().map(|l| l.seq).max().unwrap();
    let bytes_before = fs::read(&run.log_path).unwrap();
    assert!(!bytes_before.is_empty());

    // 4) /api/logs/clear empties the ring only; the file stays intact and keeps growing.
    let (status_code, body) = http(api_port, "POST", "/api/logs/clear").await;
    assert_eq!(status_code, 200, "clear logs failed: {body}");
    let cleared: Value =
        serde_json::from_str(&body).unwrap_or_else(|e| panic!("bad clear JSON {body:?}: {e}"));
    assert_eq!(cleared["ok"], true);
    let after_clear = ring_lines(&inner);
    assert!(
        after_clear.iter().all(|l| l.seq > max_seq_before),
        "ring must be cleared: old seqs present after clear: {:?}",
        after_clear
            .iter()
            .map(|l| (l.seq, &l.text))
            .collect::<Vec<_>>()
    );
    assert!(
        wait_until(DEFAULT_WAIT, || {
            ring_lines(&inner)
                .iter()
                .any(|l| l.seq > max_seq_before && l.text.contains("fake-dsh: heartbeat seq="))
        }),
        "follower must keep pumping new persisted lines after clear"
    );
    let bytes_after = fs::read(&run.log_path).unwrap();
    assert!(
        bytes_after.len() >= bytes_before.len(),
        "log file must not shrink after clear"
    );
    assert!(
        bytes_after.starts_with(&bytes_before),
        "clear must not truncate/rewrite existing log bytes"
    );
    assert!(
        String::from_utf8_lossy(&bytes_after).contains(&format!("fake-dsh: pid={fake_node_pid}"))
    );
    assert!(String::from_utf8_lossy(&bytes_after).contains("fake-dsh: (stderr) mock warning line"));

    // 5) Stop terminates the whole isolated run group and retires DshRun.
    let stopped = inner.stop_process().await;
    assert_eq!(stopped.state, RunState::Stopped, "stop status: {stopped:?}");
    assert!(stopped.pid.is_none());
    assert!(
        inner.dsh_run().is_none(),
        "DshRun must be cleared after stop"
    );
    #[cfg(unix)]
    {
        let child_pid: u32 = fs::read_to_string(&child_pid_file)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        assert!(
            wait_until(Duration::from_secs(5), || !pid_alive(pid)
                && !pid_alive(child_pid)),
            "dsh {pid} and child {child_pid} must be gone after group stop"
        );
    }
    assert!(
        read_jsonl(&events_path)
            .iter()
            .any(|e| e["event"] == "start")
    );
    cleanup.disarm();
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn uncreatable_run_log_marks_error_without_spawning_or_fallback() {
    let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let dir = TestDir::new("dsh-runtime-log-failure");
    let events_path = dir.join("fake-events.jsonl");
    let pid_file = dir.join("fake.pid");
    let mut env = EnvRestore::default();
    env.set("FAKE_DSH_LOG", &events_path);
    env.set("FAKE_DSH_PID_FILE", &pid_file);

    // A regular file at <configDir>/runs makes RunLogFile::create fail.
    let runs_blocker = dir.path().join("runs");
    fs::write(&runs_blocker, "blocks runs directory").unwrap();

    let cfg = basic_config(free_port());
    let inner = Inner::new(dir.join("config.json"), cfg, free_port(), None);
    assert_eq!(inner.status().state, RunState::Stopped);

    let status = inner
        .start_process()
        .expect("log-setup failure is surfaced via Status.state=Error");
    if let Some(pid) = status.pid {
        let _unexpected = GroupCleanup::new(pid);
    }
    let error = status.error.clone().unwrap_or_default();
    assert_eq!(status.state, RunState::Error, "status={status:?}");
    assert!(
        status.pid.is_none(),
        "no dsh process may be spawned when log setup fails"
    );
    assert!(status.url.is_none());
    assert!(
        error.contains("无法创建 dsh 持久运行日志"),
        "unexpected error: {error:?}"
    );
    assert!(
        !pid_file.exists(),
        "fake-dsh must not have been spawned (pid file exists); error={error}"
    );
    assert!(
        read_jsonl(&events_path).is_empty(),
        "fake-dsh log must have no start events"
    );
    assert!(
        inner.dsh_run().is_none(),
        "failed start must not publish DshRun"
    );
    assert_eq!(inner.status().state, RunState::Error);
    assert_eq!(
        fs::read_to_string(&runs_blocker).unwrap(),
        "blocks runs directory"
    );
    let lines = ring_lines(&inner);
    assert!(
        lines.iter().any(|l| l.stream == "system"
            && l.text.contains("启动失败")
            && l.text.contains("无法创建 dsh 持久运行日志")),
        "ring must explain the startup failure: {:?}",
        lines.iter().map(|l| &l.text).collect::<Vec<_>>()
    );
}
