//! HTTP acceptance tests for the window control endpoints (CB-09).

#![allow(dead_code)]

#[path = "support/mod.rs"]
mod support;

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use dsh_web_launcher::api;
use dsh_web_launcher::config::{CloseWindowAction, Config, load_config, normalize};
use dsh_web_launcher::lifecycle::{
    LifecyclePhase, MainCloseAction, MainCloseOutcome, RegisterError,
};
use dsh_web_launcher::operations::NewOperation;
use dsh_web_launcher::process::{Inner, WindowVisibility};
use serde_json::{Value, json};
use support::TestDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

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
    body: Option<&str>,
) -> (u16, String) {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    let payload = body.unwrap_or("");
    let mut request =
        format!("{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n");
    if body.is_some() {
        request.push_str("content-type: application/json\r\n");
        request.push_str(&format!("content-length: {}\r\n", payload.len()));
    }
    for (name, value) in headers {
        request.push_str(&format!("{name}: {value}\r\n"));
    }
    request.push_str("\r\n");
    request.push_str(payload);
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut raw = Vec::new();
    tokio::time::timeout(Duration::from_secs(10), stream.read_to_end(&mut raw))
        .await
        .expect("timed out reading HTTP response")
        .unwrap();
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

fn json_body(raw: &str) -> Value {
    serde_json::from_str(raw).unwrap_or_else(|error| panic!("invalid JSON {raw:?}: {error}"))
}

async fn post_json(port: u16, path: &str, token: Option<&str>, payload: &Value) -> (u16, Value) {
    let body = payload.to_string();
    let (status, raw) = match token {
        Some(token) => {
            http(
                port,
                "POST",
                path,
                &[("x-launcher-host-token", token)],
                Some(&body),
            )
            .await
        }
        None => http(port, "POST", path, &[], Some(&body)).await,
    };
    (status, json_body(&raw))
}

fn error_message(body: &Value) -> &str {
    body.get("error")
        .and_then(Value::as_str)
        .filter(|message| !message.trim().is_empty())
        .unwrap_or_else(|| panic!("missing error message in {body}"))
}

fn open_prompt(inner: &Inner) -> String {
    match inner.request_main_close(MainCloseAction::Ask) {
        MainCloseOutcome::Prompt { prompt_id, created } => {
            assert!(created, "expected a new close prompt");
            prompt_id
        }
        other => panic!("expected Prompt, got {other:?}"),
    }
}

fn assert_no_temp_files(dir: &Path) {
    for entry in fs::read_dir(dir).unwrap() {
        let name = entry.unwrap().file_name().to_string_lossy().into_owned();
        assert!(!name.contains(".tmp"), "temporary file left behind: {name}");
    }
}

#[tokio::test]
async fn window_control_endpoints_require_host_token_and_validate_fields() {
    let dir = TestDir::new("window-api-auth-validation");
    let config_path = dir.join("config.json");
    let (port, inner) = spawn_api(config_path.clone(), basic_config()).await;
    let token = inner.host_token().as_str().to_string();
    let before = inner.window_state();
    assert_eq!(before.visibility, WindowVisibility::Visible);

    let protected = [
        (
            "/api/window/close-response",
            json!({ "promptId": "prompt-1", "action": "cancel", "remember": false }),
        ),
        (
            "/api/window/exit-response",
            json!({ "guardId": "guard-1", "confirm": true }),
        ),
    ];
    for (path, payload) in &protected {
        let raw = payload.to_string();
        let (status, response) = http(port, "POST", path, &[], Some(&raw)).await;
        assert_eq!(status, 401, "missing token for {path}: {response}");
        assert!(!error_message(&json_body(&response)).is_empty());
        assert!(!response.contains(&token));

        let (status, response) = http(
            port,
            "POST",
            path,
            &[("x-launcher-host-token", "definitely-wrong-token")],
            Some(&raw),
        )
        .await;
        assert_eq!(status, 401, "wrong token for {path}: {response}");
        assert!(!error_message(&json_body(&response)).is_empty());

        let (status, _) = http(
            port,
            "POST",
            path,
            &[
                ("x-launcher-host-token", token.as_str()),
                ("x-launcher-host-token", token.as_str()),
            ],
            Some(&raw),
        )
        .await;
        assert_eq!(status, 401, "duplicate token headers for {path}");
    }

    // window/show needs no host credential, even when an unrelated token is present.
    let (status, raw) = http(port, "POST", "/api/window/show", &[], None).await;
    assert_eq!(status, 200, "window/show without token: {raw}");
    assert_eq!(json_body(&raw), json!({ "ok": true }));
    let (status, _) = http(
        port,
        "POST",
        "/api/window/show",
        &[("x-launcher-host-token", "not-used-by-show")],
        None,
    )
    .await;
    assert_eq!(status, 200, "window/show must ignore unrelated credentials");

    let invalid_close = [
        json!({ "action": "cancel", "remember": false }),
        json!({ "promptId": "prompt-1", "remember": false }),
        json!({ "promptId": "prompt-1", "action": "cancel" }),
        json!({ "promptId": "prompt-1", "action": "hide", "remember": false }),
        json!({ "promptId": "prompt-1", "action": "Cancel", "remember": false }),
        json!({ "promptId": "prompt-1", "action": "cancel", "remember": "false" }),
        json!({ "promptId": "prompt-1", "action": "cancel", "remember": 1 }),
        json!({ "promptId": "prompt-1", "action": "cancel", "remember": false, "extra": true }),
        json!({ "promptId": "   ", "action": "minimize", "remember": false }),
        json!({ "promptId": null, "action": "quit", "remember": false }),
        json!(["not", "an", "object"]),
    ];
    for payload in &invalid_close {
        let (status, body) =
            post_json(port, "/api/window/close-response", Some(&token), payload).await;
        assert_eq!(status, 422, "invalid close-response {payload}: {body}");
        assert!(!error_message(&body).is_empty());
    }

    let invalid_exit = [
        json!({ "confirm": true }),
        json!({ "guardId": "guard-1" }),
        json!({ "guardId": "guard-1", "confirm": "true" }),
        json!({ "guardId": "guard-1", "confirm": 1 }),
        json!({ "guardId": "   ", "confirm": true }),
        json!({ "guardId": "guard-1", "confirm": true, "extra": null }),
        json!({ "guardId": 7, "confirm": true }),
        json!("not an object"),
    ];
    for payload in &invalid_exit {
        let (status, body) =
            post_json(port, "/api/window/exit-response", Some(&token), payload).await;
        assert_eq!(status, 422, "invalid exit-response {payload}: {body}");
        assert!(!error_message(&body).is_empty());
    }

    let (status, raw) = http(
        port,
        "POST",
        "/api/window/close-response",
        &[("x-launcher-host-token", token.as_str())],
        Some("{"),
    )
    .await;
    assert_eq!(status, 422, "malformed JSON: {raw}");
    assert!(!error_message(&json_body(&raw)).is_empty());

    assert_eq!(
        inner.window_state(),
        before,
        "invalid requests must have no side effects"
    );
    assert_eq!(inner.lifecycle.phase(), LifecyclePhase::Normal);
    assert!(
        !config_path.exists(),
        "invalid requests must not write config"
    );
}

#[tokio::test]
async fn close_response_cancel_clears_prompt_without_side_effects_and_retires_id() {
    let dir = TestDir::new("window-api-cancel");
    let config_path = dir.join("config.json");
    let cfg = basic_config();
    let (port, inner) = spawn_api(config_path.clone(), cfg.clone()).await;
    let token = inner.host_token().as_str().to_string();
    let prompt_id = open_prompt(&inner);
    let active = inner.window_state();
    assert_eq!(active.close_prompt.as_ref().unwrap().id, prompt_id);

    let (status, body) = post_json(
        port,
        "/api/window/close-response",
        Some(&token),
        &json!({ "promptId": "prompt-does-not-exist", "action": "cancel", "remember": true }),
    )
    .await;
    assert_eq!(status, 409, "unknown prompt id: {body}");
    assert!(!error_message(&body).is_empty());
    assert_eq!(
        inner.window_state(),
        active,
        "unknown prompt id must not clear the prompt"
    );

    let (status, body) = post_json(
        port,
        "/api/window/close-response",
        Some(&token),
        &json!({ "promptId": prompt_id, "action": "cancel", "remember": true }),
    )
    .await;
    assert_eq!(status, 200, "cancel: {body}");
    assert_eq!(body["ok"], true);
    assert_eq!(body["outcome"], "cancelled");
    let after_cancel = inner.window_state();
    assert!(after_cancel.close_prompt.is_none());
    assert!(after_cancel.exit_guard.is_none());
    assert_eq!(after_cancel.visibility, WindowVisibility::Visible);
    assert_eq!(after_cancel.effective_config, normalize(cfg.clone()));
    assert_eq!(after_cancel.dsh, active.dsh);
    assert_eq!(inner.lifecycle.phase(), LifecyclePhase::Normal);
    assert!(!config_path.exists(), "cancel must not save config");

    // Replaying the consumed id (even as a remembered quit) is a conflict and changes nothing.
    let (status, body) = post_json(
        port,
        "/api/window/close-response",
        Some(&token),
        &json!({ "promptId": prompt_id, "action": "quit", "remember": true }),
    )
    .await;
    assert_eq!(status, 409, "replayed prompt id: {body}");
    assert!(!error_message(&body).is_empty());
    assert_eq!(inner.window_state(), after_cancel);
    assert!(!config_path.exists());

    // An old prompt id must not cancel or otherwise affect a newer prompt.
    let next_prompt = open_prompt(&inner);
    assert_ne!(next_prompt, prompt_id);
    let active_next = inner.window_state();
    let (status, body) = post_json(
        port,
        "/api/window/close-response",
        Some(&token),
        &json!({ "promptId": prompt_id, "action": "quit", "remember": true }),
    )
    .await;
    assert_eq!(status, 409, "stale prompt id: {body}");
    assert_eq!(inner.window_state(), active_next);
    assert_eq!(inner.lifecycle.phase(), LifecyclePhase::ClosePrompt);
    assert!(!config_path.exists());
}

#[tokio::test]
async fn minimize_remember_failure_keeps_prompt_and_window_until_successful_retry() {
    let dir = TestDir::new("window-api-minimize-remember");
    let config_path = dir.join("config.json");
    let (port, inner) = spawn_api(config_path.clone(), basic_config()).await;
    let token = inner.host_token().as_str().to_string();
    let prompt_id = open_prompt(&inner);

    // A directory at the target path makes the atomic rename fail.
    fs::create_dir_all(&config_path).unwrap();
    let before = inner.window_state();
    let (status, body) = post_json(
        port,
        "/api/window/close-response",
        Some(&token),
        &json!({ "promptId": prompt_id, "action": "minimize", "remember": true }),
    )
    .await;
    assert_eq!(status, 500, "minimize save failure: {body}");
    assert!(error_message(&body).contains("保存退出选项失败"), "{body}");
    assert_eq!(
        inner.window_state(),
        before,
        "failed save must keep prompt and visibility"
    );
    assert_eq!(inner.lifecycle.phase(), LifecyclePhase::ClosePrompt);
    assert_eq!(inner.window_state().visibility, WindowVisibility::Visible);
    assert_eq!(
        inner.current_config().close_window_action,
        CloseWindowAction::Ask
    );
    assert!(config_path.is_dir());
    assert_no_temp_files(dir.path());

    // Fixing the target path makes the same prompt id retryable; only now is it hidden.
    fs::remove_dir_all(&config_path).unwrap();
    let (status, body) = post_json(
        port,
        "/api/window/close-response",
        Some(&token),
        &json!({ "promptId": prompt_id, "action": "minimize", "remember": true }),
    )
    .await;
    assert_eq!(status, 200, "minimize retry: {body}");
    assert_eq!(body["outcome"], "minimized");
    assert_eq!(body["remembered"], true);
    let after = inner.window_state();
    assert!(after.close_prompt.is_none());
    assert!(after.exit_guard.is_none());
    assert_eq!(after.visibility, WindowVisibility::HiddenToTray);
    assert_eq!(
        after.effective_config.close_window_action,
        CloseWindowAction::Minimize
    );
    assert_eq!(
        inner.current_config().close_window_action,
        CloseWindowAction::Minimize
    );
    assert_eq!(after.dsh, before.dsh);
    assert_eq!(inner.lifecycle.phase(), LifecyclePhase::Normal);

    let saved: Config = serde_json::from_str(&fs::read_to_string(&config_path).unwrap()).unwrap();
    assert_eq!(saved.close_window_action, CloseWindowAction::Minimize);
    assert_eq!(load_config(&config_path).unwrap(), after.effective_config);
    assert_no_temp_files(dir.path());
}

#[tokio::test]
async fn minimize_without_remember_hides_without_saving_config() {
    let dir = TestDir::new("window-api-minimize-no-remember");
    let config_path = dir.join("config.json");
    let (port, inner) = spawn_api(config_path.clone(), basic_config()).await;
    let token = inner.host_token().as_str().to_string();
    let prompt_id = open_prompt(&inner);
    let (status, body) = post_json(
        port,
        "/api/window/close-response",
        Some(&token),
        &json!({ "promptId": prompt_id, "action": "minimize", "remember": false }),
    )
    .await;
    assert_eq!(status, 200, "minimize without remember: {body}");
    assert_eq!(body["outcome"], "minimized");
    assert_eq!(body["remembered"], false);
    let after = inner.window_state();
    assert!(after.close_prompt.is_none());
    assert_eq!(after.visibility, WindowVisibility::HiddenToTray);
    assert_eq!(
        after.effective_config.close_window_action,
        CloseWindowAction::Ask
    );
    assert_eq!(inner.lifecycle.phase(), LifecyclePhase::Normal);
    assert!(!config_path.exists(), "remember=false must not save config");
}

#[tokio::test]
async fn quit_without_operations_saves_quit_before_finalizing_and_failure_aborts_exit() {
    let dir = TestDir::new("window-api-quit-no-operations");
    let config_path = dir.join("config.json");
    let (port, inner) = spawn_api(config_path.clone(), basic_config()).await;
    let token = inner.host_token().as_str().to_string();
    let prompt_id = open_prompt(&inner);

    fs::create_dir_all(&config_path).unwrap();
    let before = inner.window_state();
    let (status, body) = post_json(
        port,
        "/api/window/close-response",
        Some(&token),
        &json!({ "promptId": prompt_id, "action": "quit", "remember": true }),
    )
    .await;
    assert_eq!(status, 500, "quit save failure: {body}");
    assert!(error_message(&body).contains("保存退出选项失败"), "{body}");
    assert_eq!(
        inner.window_state(),
        before,
        "failed quit must leave the prompt active"
    );
    assert_eq!(inner.lifecycle.phase(), LifecyclePhase::ClosePrompt);
    assert_eq!(
        inner.current_config().close_window_action,
        CloseWindowAction::Ask
    );
    assert!(config_path.is_dir());
    assert_no_temp_files(dir.path());

    fs::remove_dir_all(&config_path).unwrap();
    let (status, body) = post_json(
        port,
        "/api/window/close-response",
        Some(&token),
        &json!({ "promptId": prompt_id, "action": "quit", "remember": true }),
    )
    .await;
    assert_eq!(status, 200, "quit retry: {body}");
    assert_eq!(body["outcome"], "finalizing");
    let after = inner.window_state();
    assert!(after.close_prompt.is_none());
    assert!(after.exit_guard.is_none());
    assert_eq!(after.visibility, WindowVisibility::Visible);
    assert_eq!(
        after.effective_config.close_window_action,
        CloseWindowAction::Quit
    );
    assert_eq!(after.dsh, before.dsh);
    assert_eq!(inner.lifecycle.phase(), LifecyclePhase::Finalizing);
    assert_eq!(
        load_config(&config_path).unwrap().close_window_action,
        CloseWindowAction::Quit
    );
    assert_no_temp_files(dir.path());

    let (status, body) = post_json(
        port,
        "/api/window/close-response",
        Some(&token),
        &json!({ "promptId": prompt_id, "action": "quit", "remember": true }),
    )
    .await;
    assert_eq!(status, 409, "replayed prompt after finalizing: {body}");
    assert_eq!(inner.window_state(), after);
}

#[tokio::test]
async fn quit_with_active_operation_guards_without_writing_until_confirmed() {
    let dir = TestDir::new("window-api-guard-confirm");
    let config_path = dir.join("config.json");
    let (port, inner) = spawn_api(config_path.clone(), basic_config()).await;
    let token = inner.host_token().as_str().to_string();
    let op = inner
        .begin_operation(NewOperation::plugin_write("安装插件", "正在写入插件文件"))
        .unwrap();
    let op_id = op.id().to_string();
    let prompt_id = open_prompt(&inner);

    let (status, body) = post_json(
        port,
        "/api/window/close-response",
        Some(&token),
        &json!({ "promptId": prompt_id, "action": "quit", "remember": true }),
    )
    .await;
    assert_eq!(status, 200, "guarded quit: {body}");
    assert_eq!(body["outcome"], "guardPending");
    let guard_id = body["guardId"]
        .as_str()
        .unwrap_or_else(|| panic!("missing guardId in {body}"))
        .to_string();
    let guarded = inner.window_state();
    assert!(guarded.close_prompt.is_none());
    let guard = guarded
        .exit_guard
        .as_ref()
        .expect("exit guard must be pending");
    assert_eq!(guard.id, guard_id);
    assert_eq!(guard.operations.len(), 1);
    assert_eq!(guard.operations[0].id, op_id);
    assert_eq!(
        guarded.effective_config.close_window_action,
        CloseWindowAction::Ask
    );
    assert_eq!(
        inner.current_config().close_window_action,
        CloseWindowAction::Ask
    );
    assert_eq!(inner.lifecycle.phase(), LifecyclePhase::GuardPending);
    assert!(
        !config_path.exists(),
        "entering the guard must not save rememberQuit"
    );

    // Replaying the consumed prompt id while the guard is pending is a conflict.
    let (status, body) = post_json(
        port,
        "/api/window/close-response",
        Some(&token),
        &json!({ "promptId": prompt_id, "action": "quit", "remember": true }),
    )
    .await;
    assert_eq!(status, 409, "replayed prompt during guard: {body}");
    assert_eq!(inner.window_state(), guarded);
    assert!(!config_path.exists());

    // Cancelling the guard clears it without saving config or dropping the active operation.
    let (status, body) = post_json(
        port,
        "/api/window/exit-response",
        Some(&token),
        &json!({ "guardId": guard_id, "confirm": false }),
    )
    .await;
    assert_eq!(status, 200, "cancel guard: {body}");
    assert_eq!(body["outcome"], "cancelled");
    assert_eq!(inner.lifecycle.phase(), LifecyclePhase::Normal);
    assert!(inner.window_state().exit_guard.is_none());
    assert_eq!(
        inner.current_config().close_window_action,
        CloseWindowAction::Ask
    );
    assert!(
        !config_path.exists(),
        "cancelling the guard must not save config"
    );

    // The operation still exists: another guarded quit lists the same operation id.
    let prompt_id = open_prompt(&inner);
    let (status, body) = post_json(
        port,
        "/api/window/close-response",
        Some(&token),
        &json!({ "promptId": prompt_id, "action": "quit", "remember": true }),
    )
    .await;
    assert_eq!(status, 200, "second guarded quit: {body}");
    assert_eq!(body["outcome"], "guardPending");
    let guard_id2 = body["guardId"]
        .as_str()
        .unwrap_or_else(|| panic!("missing guardId in {body}"))
        .to_string();
    assert_ne!(guard_id2, guard_id);
    let guarded2 = inner.window_state();
    let guard = guarded2
        .exit_guard
        .as_ref()
        .expect("exit guard must be pending");
    assert_eq!(guard.id, guard_id2);
    assert_eq!(guard.operations.len(), 1);
    assert_eq!(
        guard.operations[0].id, op_id,
        "cancelling the guard must not cancel the operation"
    );
    assert!(!config_path.exists());

    // The old guard id can never confirm the new guard.
    let (status, body) = post_json(
        port,
        "/api/window/exit-response",
        Some(&token),
        &json!({ "guardId": guard_id, "confirm": true }),
    )
    .await;
    assert_eq!(status, 409, "stale guard id: {body}");
    assert_eq!(inner.window_state(), guarded2);
    assert!(!config_path.exists());

    // Confirming with rememberQuit persists first; a failed save leaves the same guard retryable.
    fs::create_dir_all(&config_path).unwrap();
    let before_failure = inner.window_state();
    let (status, body) = post_json(
        port,
        "/api/window/exit-response",
        Some(&token),
        &json!({ "guardId": guard_id2, "confirm": true }),
    )
    .await;
    assert_eq!(status, 500, "confirm save failure: {body}");
    assert!(error_message(&body).contains("保存退出选项失败"), "{body}");
    assert_eq!(inner.window_state(), before_failure);
    assert_eq!(inner.lifecycle.phase(), LifecyclePhase::GuardPending);
    assert_eq!(
        inner.current_config().close_window_action,
        CloseWindowAction::Ask
    );
    assert_eq!(
        inner.window_state().exit_guard.as_ref().unwrap().id,
        guard_id2
    );
    assert!(matches!(
        inner.begin_operation(NewOperation::upgrade("升级启动器", "下载并校验更新")),
        Err(RegisterError::GuardPending)
    ));
    assert_no_temp_files(dir.path());

    fs::remove_dir_all(&config_path).unwrap();
    let (status, body) = post_json(
        port,
        "/api/window/exit-response",
        Some(&token),
        &json!({ "guardId": guard_id2, "confirm": true }),
    )
    .await;
    assert_eq!(status, 200, "confirm retry: {body}");
    assert_eq!(body["outcome"], "finalizing");
    let finalized = inner.window_state();
    assert!(finalized.exit_guard.is_none());
    assert!(finalized.close_prompt.is_none());
    assert_eq!(finalized.visibility, WindowVisibility::Visible);
    assert_eq!(
        finalized.effective_config.close_window_action,
        CloseWindowAction::Quit
    );
    assert_eq!(inner.lifecycle.phase(), LifecyclePhase::Finalizing);
    assert_eq!(
        load_config(&config_path).unwrap().close_window_action,
        CloseWindowAction::Quit
    );
    assert_no_temp_files(dir.path());

    // Both the consumed guard id and the older cancelled one are rejected without changes.
    for stale in [guard_id.as_str(), guard_id2.as_str()] {
        let (status, body) = post_json(
            port,
            "/api/window/exit-response",
            Some(&token),
            &json!({ "guardId": stale, "confirm": true }),
        )
        .await;
        assert_eq!(status, 409, "replayed guard id {stale}: {body}");
        assert!(!error_message(&body).is_empty());
        assert_eq!(inner.window_state(), finalized);
    }
    drop(op);
}

#[tokio::test]
async fn window_show_needs_no_token_and_only_restores_existing_window() {
    let dir = TestDir::new("window-api-show");
    let config_path = dir.join("config.json");
    let (port, inner) = spawn_api(config_path.clone(), basic_config()).await;
    let token = inner.host_token().as_str().to_string();
    inner.set_window_visibility(WindowVisibility::HiddenToTray);
    let hidden = inner.window_state();
    assert_eq!(hidden.visibility, WindowVisibility::HiddenToTray);

    let (status, raw) = http(port, "POST", "/api/window/show", &[], None).await;
    assert_eq!(status, 200, "show hidden window: {raw}");
    assert_eq!(json_body(&raw), json!({ "ok": true }));
    let shown = inner.window_state();
    assert_eq!(shown.visibility, WindowVisibility::Visible);
    assert_eq!(shown.effective_config, hidden.effective_config);
    assert_eq!(shown.dsh, hidden.dsh);
    assert_eq!(shown.close_prompt, hidden.close_prompt);
    assert_eq!(shown.exit_guard, hidden.exit_guard);
    assert!(!config_path.exists());

    // Showing an already visible window is idempotent, even with an unrelated token.
    let (status, _) = http(
        port,
        "POST",
        "/api/window/show",
        &[("x-launcher-host-token", "not-a-valid-host-token")],
        None,
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(inner.window_state(), shown);

    // With no main window (Unavailable), show cannot pretend to have one.
    inner.set_window_visibility(WindowVisibility::Unavailable);
    let unavailable = inner.window_state();
    let (status, raw) = http(port, "POST", "/api/window/show", &[], None).await;
    assert_eq!(status, 409, "show without main window: {raw}");
    let body = json_body(&raw);
    assert_eq!(body["code"], "window_unavailable");
    assert!(!error_message(&body).is_empty());
    assert!(!raw.contains(&token));
    assert_eq!(inner.window_state(), unavailable);

    // A real window can be restored again after leaving Unavailable.
    inner.set_window_visibility(WindowVisibility::HiddenToTray);
    let (status, _) = http(port, "POST", "/api/window/show", &[], None).await;
    assert_eq!(status, 200);
    assert_eq!(inner.window_state().visibility, WindowVisibility::Visible);

    // Showing the window never consumes or changes an open close prompt or dsh state.
    let prompt_id = open_prompt(&inner);
    let before_show = inner.window_state();
    let (status, _) = http(port, "POST", "/api/window/show", &[], None).await;
    assert_eq!(status, 200);
    let after_show = inner.window_state();
    assert_eq!(after_show.visibility, WindowVisibility::Visible);
    assert_eq!(after_show.close_prompt.as_ref().unwrap().id, prompt_id);
    assert_eq!(after_show.effective_config, before_show.effective_config);
    assert_eq!(after_show.dsh, before_show.dsh);
    assert_eq!(after_show.exit_guard, before_show.exit_guard);
    assert_eq!(inner.lifecycle.phase(), LifecyclePhase::ClosePrompt);
    assert!(!config_path.exists());
}
