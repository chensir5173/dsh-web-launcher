//! HTTP/SSE acceptance tests for the window state contract (CB-07).

#![allow(dead_code)]

#[path = "support/mod.rs"]
mod support;

use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use dsh_web_launcher::api;
use dsh_web_launcher::config::{CloseWindowAction, Config, normalize};
use dsh_web_launcher::lifecycle::{
    CloseAction, CloseOutcome, ExitAdmission, ExitSource, LifecycleError, LifecyclePhase,
    MainCloseAction, MainCloseOutcome, RegisterError,
};
use dsh_web_launcher::operations::NewOperation;
use dsh_web_launcher::process::{Inner, RunState, WindowVisibility};
use serde_json::{Value, json};
use support::TestDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::net::tcp::OwnedReadHalf;

fn basic_config() -> Config {
    Config {
        auto_start: false,
        open_window_on_launch: false,
        log_buffer_size: 200,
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

async fn http(
    port: u16,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
) -> (u16, String, String) {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    let mut request =
        format!("{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n");
    for (name, value) in headers {
        request.push_str(&format!("{name}: {value}\r\n"));
    }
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
    (status, head.to_string(), body.to_string())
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

/// Minimal keep-alive SSE reader that decodes HTTP/1.1 chunked framing without
/// assuming frames align with TCP or HTTP chunks.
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
                assert!(
                    !buf.windows(4).any(|window| window == b"\r\n\r\n")
                        || buf.windows(4).any(|window| window == b"\r\n\r\n")
                );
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
            "expected 200 for SSE subscription, got {head:?}"
        );
        assert!(
            head.to_ascii_lowercase()
                .contains("content-type: text/event-stream"),
            "missing SSE content-type in {head:?}"
        );
        assert!(
            head.to_ascii_lowercase()
                .contains("transfer-encoding: chunked"),
            "test reader expects chunked SSE, got {head:?}"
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

fn parse_event_data(data: &str) -> Value {
    serde_json::from_str(data).unwrap_or_else(|error| panic!("bad SSE JSON {data:?}: {error}"))
}

async fn get_state(port: u16, token: &str) -> Value {
    let (status, _, body) = http(
        port,
        "GET",
        "/api/window/state",
        &[("x-launcher-host-token", token)],
    )
    .await;
    assert_eq!(status, 200, "GET /api/window/state failed: {body}");
    serde_json::from_str(&body)
        .unwrap_or_else(|error| panic!("invalid snapshot JSON {body:?}: {error}"))
}

fn expected_normalized(cfg: &Config) -> Config {
    normalize(cfg.clone())
}

#[tokio::test]
async fn window_state_requires_valid_host_token_and_uses_http_contract() {
    let dir = TestDir::new("window-state-auth");
    let cfg = basic_config();
    let (port, inner) = spawn_api(dir.join("config.json"), cfg.clone()).await;
    let token = inner.host_token().as_str().to_string();
    assert!(!token.is_empty());

    // Missing header.
    let (status, _head, body) = http(port, "GET", "/api/window/state", &[]).await;
    assert_eq!(
        status, 401,
        "missing Host token must be rejected, body={body}"
    );
    let error: Value = serde_json::from_str(&body).unwrap();
    assert!(
        error
            .get("error")
            .and_then(Value::as_str)
            .is_some_and(|msg| !msg.is_empty())
    );
    assert!(!body.contains(&token));

    // Wrong token values, including a different length and a same-length token.
    let mut wrong_same_length = token.clone().into_bytes();
    let last = wrong_same_length.last_mut().unwrap();
    *last = if *last == b'a' { b'b' } else { b'a' };
    let wrong_same_length = String::from_utf8(wrong_same_length).unwrap();
    assert_ne!(wrong_same_length, token);
    for wrong in ["wrong", wrong_same_length.as_str()] {
        let (status, _, body) = http(
            port,
            "GET",
            "/api/window/state",
            &[("x-launcher-host-token", wrong)],
        )
        .await;
        assert_eq!(
            status, 401,
            "wrong token {wrong:?} must be rejected, body={body}"
        );
        assert!(!body.contains(&token));
        assert!(!body.contains(wrong));
    }

    // Duplicate credential headers must not be accepted by accident.
    let (status, _, _) = http(
        port,
        "GET",
        "/api/window/state",
        &[
            ("x-launcher-host-token", &token),
            ("x-launcher-host-token", &token),
        ],
    )
    .await;
    assert_eq!(status, 401, "duplicate host token headers must be rejected");

    // Valid token with the conventional lower-case header name.
    let snapshot = get_state(port, &token).await;
    assert_eq!(snapshot["visibility"], "visible");
    assert!(snapshot.get("closePrompt").is_some_and(Value::is_null));
    assert!(snapshot.get("exitGuard").is_some_and(Value::is_null));
    assert_eq!(snapshot["dsh"]["state"], "stopped");
    let effective: Config = serde_json::from_value(snapshot["effectiveConfig"].clone()).unwrap();
    assert_eq!(effective, expected_normalized(&cfg));
    assert_eq!(snapshot["effectiveConfig"]["closeWindowAction"], "ask");
    assert_eq!(snapshot["effectiveConfig"]["autoStart"], false);

    // The snapshot must not leak the host credential.
    let serialized = serde_json::to_string(&snapshot).unwrap();
    assert!(!serialized.contains(&token));
}

#[tokio::test]
async fn window_state_sse_broadcasts_prompt_and_reload_reuses_same_id() {
    let dir = TestDir::new("window-state-prompt");
    let config_path = dir.join("config.json");
    let cfg = basic_config();
    let (port, inner) = spawn_api(config_path.clone(), cfg.clone()).await;
    let token = inner.host_token().as_str().to_string();
    let mut sse = SseConn::connect(port).await;

    let initial = sse
        .wait_event("status", Duration::from_secs(3))
        .await
        .expect("SSE must start with the initial status event");
    let initial_json = parse_event_data(&initial);
    assert_eq!(initial_json["state"], "stopped");
    assert!(
        sse.wait_event("window-state", Duration::from_millis(200))
            .await
            .is_none(),
        "initial status subscription must not emit an unsolicited window-state snapshot"
    );

    // Enter the close prompt: no remember flag, default action.
    let prompt_id = match inner.request_main_close(MainCloseAction::Ask) {
        MainCloseOutcome::Prompt { prompt_id, created } => {
            assert!(created);
            prompt_id
        }
        other => panic!("expected Prompt, got {other:?}"),
    };
    let event = sse
        .wait_event("window-state", Duration::from_secs(3))
        .await
        .expect("entering close prompt must broadcast window-state");
    let snapshot = parse_event_data(&event);
    assert_eq!(snapshot["closePrompt"], json!({ "id": prompt_id }));
    assert!(snapshot["exitGuard"].is_null());
    assert!(snapshot["closePrompt"].get("remember").is_none());
    assert_eq!(
        snapshot["effectiveConfig"],
        json!(expected_normalized(&cfg))
    );
    assert_eq!(get_state(port, &token).await, snapshot);

    // Repeating Ask must not create a new id or re-broadcast.
    match inner.request_main_close(MainCloseAction::Ask) {
        MainCloseOutcome::Prompt {
            prompt_id: again,
            created,
        } => {
            assert!(!created);
            assert_eq!(again, prompt_id);
        }
        other => panic!("expected duplicate Prompt, got {other:?}"),
    }
    assert!(
        sse.wait_event("window-state", Duration::from_millis(180))
            .await
            .is_none(),
        "duplicate request_main_close must not emit window-state"
    );
    assert_eq!(
        get_state(port, &token).await["closePrompt"]["id"],
        prompt_id
    );

    // Cancel clears the prompt and returns to normal.
    let outcome = inner
        .close_response(&prompt_id, CloseAction::Cancel, false)
        .unwrap();
    assert_eq!(outcome, CloseOutcome::Cancelled);
    let event = sse
        .wait_event("window-state", Duration::from_secs(3))
        .await
        .expect("cancelling the prompt must broadcast window-state");
    let snapshot = parse_event_data(&event);
    assert!(snapshot["closePrompt"].is_null());
    assert!(snapshot["exitGuard"].is_null());
    assert!(get_state(port, &token).await["closePrompt"].is_null());

    // A fresh prompt gets a fresh id; Quit with remember=true reaches Finalizing.
    let first_prompt_id_for_comparison = prompt_id.clone();
    let second_prompt = match inner.request_main_close(MainCloseAction::Ask) {
        MainCloseOutcome::Prompt { prompt_id, created } => {
            assert!(created);
            assert_ne!(prompt_id, first_prompt_id_for_comparison);
            prompt_id
        }
        other => panic!("expected second Prompt, got {other:?}"),
    };
    let event = sse
        .wait_event("window-state", Duration::from_secs(3))
        .await
        .expect("second prompt must broadcast window-state");
    assert_eq!(parse_event_data(&event)["closePrompt"]["id"], second_prompt);

    let outcome = inner
        .close_response(&second_prompt, CloseAction::Quit, true)
        .unwrap();
    assert_eq!(outcome, CloseOutcome::Finalizing);
    assert_eq!(inner.lifecycle.phase(), LifecyclePhase::Finalizing);
    let event = sse
        .wait_event("window-state", Duration::from_secs(3))
        .await
        .expect("Finalizing must broadcast window-state");
    let snapshot = parse_event_data(&event);
    assert!(snapshot["closePrompt"].is_null());
    assert!(snapshot["exitGuard"].is_null());
    assert_eq!(snapshot["effectiveConfig"]["closeWindowAction"], "quit");
    assert_eq!(snapshot["dsh"]["state"], "stopped");

    // Memory and disk agree after the durable write.
    assert_eq!(
        inner.current_config().close_window_action,
        CloseWindowAction::Quit
    );
    let saved: Config = serde_json::from_str(&fs::read_to_string(&config_path).unwrap()).unwrap();
    assert_eq!(saved.close_window_action, CloseWindowAction::Quit);
    let reloaded = get_state(port, &token).await;
    assert_eq!(reloaded["effectiveConfig"]["closeWindowAction"], "quit");
    assert!(reloaded["closePrompt"].is_null());
    assert!(reloaded["exitGuard"].is_null());

    // A page reload (new authorized GET) observes the same persisted preference.
    let snapshot_after_reload = get_state(port, &token).await;
    assert_eq!(snapshot_after_reload, reloaded);
}

#[tokio::test]
async fn window_state_sse_reports_guard_operations_visibility_and_blocked_reason() {
    let dir = TestDir::new("window-state-guard");
    let cfg = basic_config();
    let (port, inner) = spawn_api(dir.join("config.json"), cfg).await;
    let token = inner.host_token().as_str().to_string();
    let mut sse = SseConn::connect(port).await;
    assert!(
        sse.wait_event("status", Duration::from_secs(3))
            .await
            .is_some(),
        "SSE must deliver initial status"
    );

    {
        let mut info = inner.proc_info.lock().unwrap();
        info.state = RunState::Running;
        info.url = Some("http://127.0.0.1:43210".to_string());
    }
    let op = inner
        .begin_operation(
            NewOperation::plugin_write("批量升级插件", "准备升级 2 个插件").with_progress(0, 2),
        )
        .unwrap();
    let operation_id = op.id().to_string();
    assert_eq!(operation_id, "op-1");

    match inner.request_main_close(MainCloseAction::Ask) {
        MainCloseOutcome::Prompt { .. } => {}
        other => panic!("expected Prompt, got {other:?}"),
    };
    // Consume the prompt transition before entering the guard.
    assert!(
        sse.wait_event("window-state", Duration::from_secs(3))
            .await
            .is_some()
    );

    let admission = inner.try_admit_exit(ExitSource::Tray);
    let guard_id = match admission {
        ExitAdmission::GuardPending { guard_id, created } => {
            assert!(created);
            guard_id
        }
        other => panic!("expected GuardPending, got {other:?}"),
    };
    let event = sse
        .wait_event("window-state", Duration::from_secs(3))
        .await
        .expect("entering guard must broadcast window-state");
    let snapshot = parse_event_data(&event);
    assert!(snapshot["closePrompt"].is_null());
    assert_eq!(snapshot["exitGuard"]["id"], guard_id);
    assert_eq!(snapshot["visibility"], "visible");
    assert!(snapshot["exitGuard"].get("blockedReason").is_none());
    assert_eq!(
        snapshot["exitGuard"]["operations"],
        json!([{
            "id": "op-1",
            "kind": "plugin-write",
            "title": "批量升级插件",
            "detail": "准备升级 2 个插件",
            "completed": 0,
            "total": 2,
            "status": "running"
        }])
    );
    assert_eq!(
        snapshot["dsh"],
        json!({ "state": "running", "url": "http://127.0.0.1:43210" })
    );
    // A reloaded page re-fetches state and observes the same pending guard and operation ids.
    let reloaded = get_state(port, &token).await;
    assert_eq!(reloaded["exitGuard"]["id"], guard_id);
    assert_eq!(reloaded["exitGuard"]["operations"][0]["id"], "op-1");
    assert_eq!(reloaded["exitGuard"]["operations"][0]["status"], "running");
    assert_eq!(reloaded["visibility"], "visible");

    // New operations are rejected while the guard is pending and emit nothing.
    assert!(matches!(
        inner.begin_operation(NewOperation::upgrade("升级启动器", "下载并校验更新")),
        Err(RegisterError::GuardPending)
    ));
    assert!(
        sse.wait_event("window-state", Duration::from_millis(150))
            .await
            .is_none(),
        "rejected registration must not emit window-state"
    );

    // Detail/progress changes on the live handle broadcast.
    assert!(op.update_detail("正在升级第 2 个插件"));
    let event = sse
        .wait_event("window-state", Duration::from_secs(3))
        .await
        .expect("update_detail must broadcast window-state");
    let snapshot = parse_event_data(&event);
    assert_eq!(snapshot["exitGuard"]["id"], guard_id);
    assert_eq!(
        snapshot["exitGuard"]["operations"][0]["detail"],
        "正在升级第 2 个插件"
    );
    assert_eq!(snapshot["exitGuard"]["operations"][0]["completed"], 0);
    assert_eq!(snapshot["exitGuard"]["operations"][0]["total"], 2);

    assert!(op.set_progress(2, 2));
    let event = sse
        .wait_event("window-state", Duration::from_secs(3))
        .await
        .expect("set_progress must broadcast window-state");
    let snapshot = parse_event_data(&event);
    let entry = &snapshot["exitGuard"]["operations"][0];
    assert_eq!(entry["id"], "op-1");
    assert_eq!(entry["completed"], 2);
    assert_eq!(entry["total"], 2);
    assert_eq!(entry["detail"], "正在升级第 2 个插件");
    assert_eq!(entry["status"], "running");

    // Hiding to tray broadcasts visibility but leaves the exit guard pending and unblocked.
    assert!(inner.set_window_visibility(WindowVisibility::HiddenToTray));
    let event = sse
        .wait_event("window-state", Duration::from_secs(3))
        .await
        .expect("visibility change must broadcast window-state");
    let snapshot = parse_event_data(&event);
    assert_eq!(snapshot["visibility"], "hiddenToTray");
    assert_eq!(snapshot["exitGuard"]["id"], guard_id);
    assert!(snapshot["exitGuard"].get("blockedReason").is_none());
    assert_eq!(
        snapshot["exitGuard"]["operations"]
            .as_array()
            .unwrap()
            .len(),
        1
    );

    // Unavailable UI blocks confirmation and is reported in the same snapshot.
    assert!(inner.set_window_visibility(WindowVisibility::Unavailable));
    let event = sse
        .wait_event("window-state", Duration::from_secs(3))
        .await
        .expect("unavailable visibility must broadcast window-state");
    let snapshot = parse_event_data(&event);
    assert_eq!(snapshot["visibility"], "unavailable");
    assert_eq!(snapshot["exitGuard"]["id"], guard_id);
    assert_eq!(
        snapshot["exitGuard"]["blockedReason"]["code"],
        "blockedNoUi"
    );
    assert!(
        snapshot["exitGuard"]["blockedReason"]["message"]
            .as_str()
            .is_some_and(|msg| !msg.is_empty())
    );
    assert_eq!(
        snapshot["exitGuard"]["operations"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(get_state(port, &token).await, snapshot);
    assert!(matches!(
        inner.begin_operation(NewOperation::upgrade("升级启动器", "下载并校验更新")),
        Err(RegisterError::GuardPending)
    ));

    // Becoming visible again clears the block; no-op visibility changes emit nothing.
    assert!(inner.set_window_visibility(WindowVisibility::Visible));
    let event = sse
        .wait_event("window-state", Duration::from_secs(3))
        .await
        .expect("visible visibility must broadcast window-state");
    let snapshot = parse_event_data(&event);
    assert_eq!(snapshot["visibility"], "visible");
    assert_eq!(snapshot["exitGuard"]["id"], guard_id);
    assert!(snapshot["exitGuard"].get("blockedReason").is_none());
    assert!(!inner.set_window_visibility(WindowVisibility::Visible));
    assert!(
        sse.wait_event("window-state", Duration::from_millis(150))
            .await
            .is_none(),
        "no-op visibility must not emit window-state"
    );

    // RAII drop removes the operation from the pending guard and broadcasts.
    drop(op);
    let event = sse
        .wait_event("window-state", Duration::from_secs(3))
        .await
        .expect("dropping an operation handle must broadcast window-state");
    let snapshot = parse_event_data(&event);
    assert_eq!(snapshot["exitGuard"]["id"], guard_id);
    assert_eq!(snapshot["exitGuard"]["operations"], json!([]));
    assert!(snapshot["exitGuard"].get("blockedReason").is_none());
    assert_eq!(snapshot["exitGuard"]["operations"], json!([]));

    // Cancelling the pending guard returns to Normal; one-shot id is retired.
    assert_eq!(inner.cancel_guard(&guard_id), Ok(()));
    let event = sse
        .wait_event("window-state", Duration::from_secs(3))
        .await
        .expect("cancelling guard must broadcast window-state");
    let snapshot = parse_event_data(&event);
    assert!(snapshot["exitGuard"].is_null());
    assert_eq!(snapshot["visibility"], "visible");
    assert_eq!(snapshot["dsh"]["state"], "running");
    assert_eq!(
        inner.cancel_guard(&guard_id),
        Err(LifecycleError::InvalidGuardId)
    );
    assert!(
        sse.wait_event("window-state", Duration::from_millis(150))
            .await
            .is_none(),
        "stale guard id must not broadcast window-state"
    );
}

#[tokio::test]
async fn window_state_persist_failure_is_atomic_and_retryable() {
    let dir = TestDir::new("window-state-persist-failure");
    // Existing directory at the filesystem path of config.json makes rename fail.
    let config_path = dir.join("config-is-dir");
    fs::create_dir_all(&config_path).unwrap();
    let cfg = basic_config();
    let before = expected_normalized(&cfg);
    let (port, inner) = spawn_api(config_path.clone(), cfg).await;
    let token = inner.host_token().as_str().to_string();

    // Case 1: active operation -> Quit + remember enters GuardPending, later confirm fails.
    let op = inner
        .begin_operation(NewOperation::plugin_write("安装插件", "写入插件文件"))
        .unwrap();
    let prompt_id = match inner.request_main_close(MainCloseAction::Ask) {
        MainCloseOutcome::Prompt { prompt_id, created } => {
            assert!(created);
            prompt_id
        }
        other => panic!("expected Prompt, got {other:?}"),
    };
    let guard_id = match inner
        .close_response(&prompt_id, CloseAction::Quit, true)
        .unwrap()
    {
        CloseOutcome::GuardPending { guard_id } => guard_id,
        other => panic!("expected GuardPending, got {other:?}"),
    };
    let snapshot = get_state(port, &token).await;
    assert_eq!(snapshot["exitGuard"]["id"], guard_id);
    assert_eq!(
        snapshot["exitGuard"]["operations"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(snapshot["effectiveConfig"]["closeWindowAction"], "ask");
    assert_eq!(inner.current_config(), before);

    let error = inner
        .confirm_guard(&guard_id)
        .expect_err("persist must fail on directory target");
    assert!(
        matches!(error, LifecycleError::PersistFailed(_)),
        "unexpected error: {error:?}"
    );
    let error2 = inner
        .confirm_guard(&guard_id)
        .expect_err("retry must fail the same way");
    assert!(
        matches!(error2, LifecycleError::PersistFailed(_)),
        "unexpected retry error: {error2:?}"
    );

    // Failed persistence leaves the guard pending, operation intact, preference unchanged.
    let snapshot = get_state(port, &token).await;
    assert_eq!(snapshot["exitGuard"]["id"], guard_id);
    assert_eq!(
        snapshot["exitGuard"]["operations"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert!(snapshot["exitGuard"].get("blockedReason").is_none());
    assert_eq!(snapshot["effectiveConfig"]["closeWindowAction"], "ask");
    assert_eq!(inner.current_config(), before);
    assert_eq!(inner.lifecycle.phase(), LifecyclePhase::GuardPending);
    assert!(
        config_path.is_dir(),
        "original config-as-directory must remain untouched"
    );
    // Guard remains active so new operations are still rejected.
    assert!(matches!(
        inner.begin_operation(NewOperation::upgrade("升级启动器", "下载并校验更新")),
        Err(RegisterError::GuardPending)
    ));

    // Cancel is still possible after a failed confirm, and never reuses the guard id.
    assert_eq!(inner.cancel_guard(&guard_id), Ok(()));
    assert_eq!(
        inner.cancel_guard(&guard_id),
        Err(LifecycleError::InvalidGuardId)
    );
    assert_eq!(inner.lifecycle.phase(), LifecyclePhase::Normal);
    assert_eq!(inner.current_config(), before);
    drop(op);
    assert!(sse_has_no_temp_file(dir.path()));

    // Case 2: no active operation; persistent failure must keep the close prompt.
    let prompt_id = match inner.request_main_close(MainCloseAction::Ask) {
        MainCloseOutcome::Prompt { prompt_id, created } => {
            assert!(created);
            prompt_id
        }
        other => panic!("expected Prompt, got {other:?}"),
    };
    let error = inner
        .close_response(&prompt_id, CloseAction::Quit, true)
        .expect_err("persist failure must not finalize");
    assert!(
        matches!(error, LifecycleError::PersistFailed(_)),
        "unexpected error: {error:?}"
    );
    let snapshot = get_state(port, &token).await;
    assert_eq!(snapshot["closePrompt"]["id"], prompt_id);
    assert!(snapshot["exitGuard"].is_null());
    assert_eq!(snapshot["effectiveConfig"]["closeWindowAction"], "ask");
    assert_eq!(inner.current_config(), before);
    assert_eq!(inner.lifecycle.phase(), LifecyclePhase::ClosePrompt);

    // Same prompt and id remain valid; retry still fails atomically.
    match inner.request_main_close(MainCloseAction::Ask) {
        MainCloseOutcome::Prompt {
            prompt_id: again,
            created,
        } => {
            assert!(!created);
            assert_eq!(again, prompt_id);
        }
        other => panic!("expected existing Prompt, got {other:?}"),
    }
    let error = inner
        .close_response(&prompt_id, CloseAction::Quit, true)
        .expect_err("retry persist failure must not finalize");
    assert!(
        matches!(error, LifecycleError::PersistFailed(_)),
        "unexpected retry error: {error:?}"
    );
    assert_eq!(
        get_state(port, &token).await["closePrompt"]["id"],
        prompt_id
    );
    assert_eq!(inner.current_config(), before);
    assert!(config_path.is_dir());
    assert!(sse_has_no_temp_file(dir.path()));

    // User can still cancel; state returns to Normal with no persisted change.
    match inner.close_response(&prompt_id, CloseAction::Cancel, false) {
        Ok(CloseOutcome::Cancelled) => {}
        other => panic!("expected Cancelled, got {other:?}"),
    }
    assert_eq!(inner.lifecycle.phase(), LifecyclePhase::Normal);
    assert!(get_state(port, &token).await["closePrompt"].is_null());
    assert_eq!(inner.current_config(), before);
}

fn sse_has_no_temp_file(root: &std::path::Path) -> bool {
    fs::read_dir(root)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .all(|name| !name.contains(".tmp"))
}

#[tokio::test]
async fn window_state_guard_confirm_persists_then_finalizes_and_retires_ids() {
    let dir = TestDir::new("window-state-guard-confirm");
    let config_path = dir.join("config.json");
    let cfg = basic_config();
    let (port, inner) = spawn_api(config_path.clone(), cfg).await;
    let token = inner.host_token().as_str().to_string();
    let mut sse = SseConn::connect(port).await;
    assert!(
        sse.wait_event("status", Duration::from_secs(3))
            .await
            .is_some()
    );

    let op = inner
        .begin_operation(NewOperation::plugin_write("写入插件", "正在写入插件文件"))
        .unwrap();
    let operation_id = op.id().to_string();
    let prompt_id = match inner.request_main_close(MainCloseAction::Ask) {
        MainCloseOutcome::Prompt { prompt_id, created } => {
            assert!(created);
            prompt_id
        }
        other => panic!("expected Prompt, got {other:?}"),
    };
    assert!(
        sse.wait_event("window-state", Duration::from_secs(3))
            .await
            .is_some()
    );
    let guard_id = match inner
        .close_response(&prompt_id, CloseAction::Quit, true)
        .unwrap()
    {
        CloseOutcome::GuardPending { guard_id } => guard_id,
        other => panic!("expected GuardPending, got {other:?}"),
    };
    let event = sse
        .wait_event("window-state", Duration::from_secs(3))
        .await
        .expect("Guarded Quit must broadcast window-state");
    let snapshot = parse_event_data(&event);
    assert_eq!(snapshot["exitGuard"]["id"], guard_id);
    assert_eq!(snapshot["exitGuard"]["operations"][0]["id"], operation_id);
    assert_eq!(snapshot["effectiveConfig"]["closeWindowAction"], "ask");
    assert_eq!(
        inner.current_config().close_window_action,
        CloseWindowAction::Ask
    );
    assert!(
        !config_path.exists(),
        "config must not be written before guard confirmation"
    );

    // Confirmation is the commit point: persist first, then enter Finalizing.
    assert_eq!(inner.confirm_guard(&guard_id), Ok(()));
    assert_eq!(inner.lifecycle.phase(), LifecyclePhase::Finalizing);
    assert_eq!(
        inner.current_config().close_window_action,
        CloseWindowAction::Quit
    );
    let saved: Config = serde_json::from_str(&fs::read_to_string(&config_path).unwrap()).unwrap();
    assert_eq!(saved.close_window_action, CloseWindowAction::Quit);
    let event = sse
        .wait_event("window-state", Duration::from_secs(3))
        .await
        .expect("guard confirmation must broadcast window-state");
    let snapshot = parse_event_data(&event);
    assert!(snapshot["exitGuard"].is_null());
    assert!(snapshot["closePrompt"].is_null());
    assert_eq!(snapshot["effectiveConfig"]["closeWindowAction"], "quit");
    assert_eq!(get_state(port, &token).await, snapshot);

    // One-shot guard id: replay through either confirmation path is rejected without side effects.
    assert_eq!(
        inner.confirm_guard(&guard_id),
        Err(LifecycleError::InvalidGuardId)
    );
    let exited = inner
        .exit_response(&guard_id, true)
        .expect_err("stale guard id must be rejected through the OS exit path");
    assert!(matches!(exited, LifecycleError::InvalidGuardId));
    assert_eq!(inner.lifecycle.phase(), LifecyclePhase::Finalizing);
    assert_eq!(
        inner.current_config().close_window_action,
        CloseWindowAction::Quit
    );
    assert!(
        sse.wait_event("window-state", Duration::from_millis(150))
            .await
            .is_none(),
        "stale guard rejection must not emit window-state"
    );

    // Finalizing rejects new operations, while explicit abort returns to Normal.
    assert!(matches!(
        inner.begin_operation(NewOperation::upgrade("升级启动器", "下载并校验更新")),
        Err(RegisterError::Finalizing)
    ));
    drop(op);
    assert!(
        sse.wait_event("window-state", Duration::from_secs(3))
            .await
            .is_some()
    );
    assert_eq!(inner.abort_finalizing(), Ok(()));
    assert_eq!(inner.lifecycle.phase(), LifecyclePhase::Normal);
    let next = inner
        .begin_operation(NewOperation::upgrade("升级启动器", "下载并校验更新"))
        .expect("Normal state must accept operations after abort");
    assert_ne!(next.id(), operation_id);
    drop(next);
    // Give the RAII notification a chance to flush before the runtime shuts down.
    assert!(
        sse.wait_event("window-state", Duration::from_secs(3))
            .await
            .is_some()
    );
    let final_state = get_state(port, &token).await;
    assert_eq!(final_state["effectiveConfig"]["closeWindowAction"], "quit");
    assert!(final_state["exitGuard"].is_null());
}
