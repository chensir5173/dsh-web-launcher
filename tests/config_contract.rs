//! CB-05/CR-06 配置契约测试：closeWindowAction、keepDshOnExit 与 autoCheckLauncherUpdates 的 API 与 CLI 行为。
//!
//! 运行：
//!   cargo test --test config_contract --offline

#[allow(dead_code)]
#[path = "support/mod.rs"]
mod support;

use dsh_web_launcher::api;
use dsh_web_launcher::config::{self, CloseWindowAction, Config};
use dsh_web_launcher::http_client::{self, HttpResponse};
use dsh_web_launcher::process::{Inner, RunState, Status};
use serde_json::{Value, json};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Output;
use std::sync::Arc;
use std::time::Duration;
use support::{TestDir, free_port, pid_alive, wait_until};

const WAIT: Duration = Duration::from_secs(15);

fn basic_config() -> Config {
    Config {
        auto_start: false,
        open_window_on_launch: false,
        log_buffer_size: 200,
        ..Default::default()
    }
}

fn fake_dsh_config() -> Config {
    let mut cfg = basic_config();
    cfg.dsh_path = Some(support::fake_dsh_entry().to_string_lossy().into_owned());
    cfg.port = Some(i64::from(free_port()));
    cfg
}

async fn spawn_api(config_path: PathBuf, cfg: Config) -> (u16, Arc<Inner>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("绑定 API 测试端口");
    let port = listener.local_addr().expect("API 地址").port();
    let inner = Inner::new(config_path, cfg, port, None);
    let app = api::build_router(Arc::clone(&inner));
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (port, inner)
}

async fn request(port: u16, method: &str, path: &str, body: Option<&str>) -> HttpResponse {
    let method = method.to_string();
    let path = path.to_string();
    let body = body.map(str::to_string);
    let (m2, p2) = (method.clone(), path.clone());
    tokio::task::spawn_blocking(move || {
        http_client::request(
            port,
            &method,
            &path,
            body.as_deref(),
            Duration::from_millis(1500),
            Duration::from_secs(20),
        )
        .unwrap_or_else(|e| panic!("{m2} {p2} 失败：{e}"))
    })
    .await
    .expect("HTTP 请求任务")
}

async fn get_json(port: u16, path: &str) -> Value {
    let resp = request(port, "GET", path, None).await;
    assert_eq!(resp.status, 200, "GET {path} 返回 {}", resp.body);
    serde_json::from_str(&resp.body)
        .unwrap_or_else(|e| panic!("GET {path} 不是 JSON：{e}，正文：{}", resp.body))
}

async fn put_value(port: u16, value: &Value) -> HttpResponse {
    let body = serde_json::to_string(value).expect("序列化 PUT JSON");
    request(port, "PUT", "/api/config", Some(&body)).await
}

async fn put_config(port: u16, cfg: &Config) -> HttpResponse {
    let value = serde_json::to_value(cfg).expect("序列化 Config");
    put_value(port, &value).await
}

async fn status_of(port: u16) -> Status {
    serde_json::from_value(get_json(port, "/api/status").await).expect("解析 Status")
}

async fn wait_until_running(port: u16) -> Status {
    let deadline = tokio::time::Instant::now() + WAIT;
    loop {
        let st = status_of(port).await;
        if st.state == RunState::Running {
            return st;
        }
        if st.state == RunState::Error {
            panic!("fake dsh 启动失败：error={:?}", st.error);
        }
        if tokio::time::Instant::now() >= deadline {
            panic!(
                "等待 fake dsh 进入 Running 超时：state={:?} error={:?}",
                st.state, st.error
            );
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn assert_running_same(port: u16, pid: u32, url: &str, label: &str) {
    let st = status_of(port).await;
    assert_eq!(
        st.state,
        RunState::Running,
        "{label}：运行状态改变了（error={:?}）",
        st.error
    );
    assert_eq!(st.pid, Some(pid), "{label}：dsh PID 改变（疑似重启）");
    assert_eq!(
        st.url.as_deref(),
        Some(url),
        "{label}：dsh URL/端口改变（疑似重启）"
    );
    assert!(pid_alive(pid), "{label}：原 fake dsh PID 已不存活");
}

fn cli_command(args: &[&str], config: &Path) -> std::process::Command {
    let mut cmd = std::process::Command::new(env!("CARGO_BIN_EXE_dsh-web-launcher"));
    cmd.args(args)
        .arg("--config")
        .arg(config)
        .env_remove("DSH_LAUNCHER_API_PORT")
        .env_remove("DSH_LAUNCHER_CONFIG");
    cmd
}

fn run_cli(args: &[&str], config: &Path) -> Output {
    cli_command(args, config)
        .output()
        .expect("启动 dsh-web-launcher CLI")
}

async fn run_cli_async(args: &[&str], config: &Path) -> Output {
    let mut cmd = tokio::process::Command::new(env!("CARGO_BIN_EXE_dsh-web-launcher"));
    cmd.args(args)
        .arg("--config")
        .arg(config)
        .env_remove("DSH_LAUNCHER_API_PORT")
        .env_remove("DSH_LAUNCHER_CONFIG")
        .kill_on_drop(true);
    cmd.output().await.expect("启动 dsh-web-launcher CLI")
}

fn assert_success(out: &Output, label: &str) {
    assert!(
        out.status.success(),
        "{label}：CLI 退出 {:?}，stdout={}，stderr={}",
        out.status.code(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

fn stdout_trim(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn stderr_text(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).to_string()
}

fn disk_json(path: &Path) -> Value {
    let raw = fs::read_to_string(path).expect("读磁盘配置");
    serde_json::from_str(&raw).unwrap_or_else(|e| panic!("磁盘配置不是 JSON：{e}，正文：{raw}"))
}

struct PidGuard(Option<u32>);

impl PidGuard {
    fn new(pid: u32) -> Self {
        Self(Some(pid))
    }

    fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for PidGuard {
    fn drop(&mut self) {
        let Some(pid) = self.0.take() else { return };
        if !pid_alive(pid) {
            return;
        }
        #[cfg(unix)]
        {
            let _ = support::send_signal(pid, support::SIGTERM);
            if !wait_until(Duration::from_secs(5), || !pid_alive(pid)) {
                let _ = support::send_signal(pid, support::SIGKILL);
            }
        }
        #[cfg(windows)]
        {
            let pid_s = pid.to_string();
            let _ = std::process::Command::new("taskkill")
                .args(["/PID", pid_s.as_str(), "/T", "/F"])
                .status();
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn api_config_defaults_from_legacy_file_and_roundtrips() {
    let dir = TestDir::new("config-contract-api-roundtrip");
    let config_path = dir.write("config.json", r#"{"profile":"web","logBufferSize":200}"#);
    let initial = config::load_config(&config_path).expect("旧配置必须可以读取");
    assert_eq!(initial.close_window_action, CloseWindowAction::Ask);
    assert!(!initial.keep_dsh_on_exit);
    assert!(initial.auto_check_launcher_updates);

    let (port, inner) = spawn_api(config_path.clone(), initial.clone()).await;
    let got = get_json(port, "/api/config").await;
    assert_eq!(got["closeWindowAction"], "ask");
    assert_eq!(got["keepDshOnExit"], false);
    assert_eq!(got["autoCheckLauncherUpdates"], true);

    for action in ["minimize", "quit", "ask"] {
        let mut next = inner.current_config();
        next.close_window_action = action.parse().expect("合法枚举");
        let resp = put_config(port, &next).await;
        assert_eq!(resp.status, 200, "PUT {action} 返回 {}", resp.body);
        let returned: Value = serde_json::from_str(&resp.body).expect("PUT 响应 JSON");
        assert_eq!(returned["closeWindowAction"], action);

        let got = get_json(port, "/api/config").await;
        assert_eq!(got["closeWindowAction"], action);
        assert_eq!(got["keepDshOnExit"], false);
        assert_eq!(inner.current_config().close_window_action.as_str(), action);
        assert_eq!(disk_json(&config_path)["closeWindowAction"], action);
        assert_eq!(
            config::load_config(&config_path)
                .expect("重新读取")
                .close_window_action
                .as_str(),
            action
        );
    }

    for keep in [true, false] {
        let mut next = inner.current_config();
        next.keep_dsh_on_exit = keep;
        let resp = put_config(port, &next).await;
        assert_eq!(
            resp.status, 200,
            "PUT keepDshOnExit={keep} 返回 {}",
            resp.body
        );
        let returned: Value = serde_json::from_str(&resp.body).expect("PUT 响应 JSON");
        assert_eq!(returned["keepDshOnExit"], keep);

        let got = get_json(port, "/api/config").await;
        assert_eq!(got["keepDshOnExit"], keep);
        assert_eq!(got["closeWindowAction"], "ask");
        assert_eq!(inner.current_config().keep_dsh_on_exit, keep);
        assert_eq!(disk_json(&config_path)["keepDshOnExit"], keep);
        assert_eq!(
            config::load_config(&config_path)
                .expect("重新读取")
                .keep_dsh_on_exit,
            keep
        );
    }

    for check in [false, true] {
        let mut next = inner.current_config();
        next.auto_check_launcher_updates = check;
        let resp = put_config(port, &next).await;
        assert_eq!(
            resp.status, 200,
            "PUT autoCheckLauncherUpdates={check} 返回 {}",
            resp.body
        );
        let returned: Value = serde_json::from_str(&resp.body).expect("PUT 响应 JSON");
        assert_eq!(returned["autoCheckLauncherUpdates"], check);

        let got = get_json(port, "/api/config").await;
        assert_eq!(got["autoCheckLauncherUpdates"], check);
        assert_eq!(
            got["closeWindowAction"], "ask",
            "改自动检查不应重置关窗策略"
        );
        assert_eq!(got["keepDshOnExit"], false, "改自动检查不应改退出保留设置");
        assert_eq!(inner.current_config().auto_check_launcher_updates, check);
        assert_eq!(disk_json(&config_path)["autoCheckLauncherUpdates"], check);
        assert_eq!(
            config::load_config(&config_path)
                .expect("重新读取")
                .auto_check_launcher_updates,
            check
        );
        // 保存只改该字段：其余持久化配置保持原值。
        assert_eq!(disk_json(&config_path)["profile"], "web");
        assert_eq!(disk_json(&config_path)["logBufferSize"], 200);
    }

    assert_eq!(inner.current_config(), initial);
    assert_eq!(
        get_json(port, "/api/config").await,
        serde_json::to_value(&initial).expect("序列化初始配置")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn api_config_rejects_invalid_values_without_side_effects() {
    let dir = TestDir::new("config-contract-api-invalid");
    let mut baseline = basic_config();
    baseline.close_window_action = CloseWindowAction::Quit;
    baseline.keep_dsh_on_exit = true;
    baseline.auto_check_launcher_updates = true;
    let config_path = dir.join("config.json");
    config::save_config(&config_path, &baseline).expect("保存基线配置");
    let (port, inner) = spawn_api(config_path.clone(), baseline.clone()).await;

    let before_disk = fs::read(&config_path).expect("读基线配置");
    let before_get = get_json(port, "/api/config").await;
    assert_eq!(before_get["closeWindowAction"], "quit");
    assert_eq!(before_get["keepDshOnExit"], true);
    assert_eq!(before_get["autoCheckLauncherUpdates"], true);

    for value in [
        json!("hide"),
        json!("Ask"),
        json!(""),
        json!("ask "),
        json!(null),
        json!(1),
        json!(true),
    ] {
        let mut body = before_get.clone();
        body["closeWindowAction"] = value.clone();
        let resp = put_value(port, &body).await;
        assert!(
            (400..500).contains(&resp.status),
            "closeWindowAction={value} 应为 4xx，实际 {}，正文 {}：",
            resp.status,
            resp.body
        );
        assert!(
            http_client::error_message(&resp.body).is_some(),
            "4xx 响应应含 error 字段：{}",
            resp.body
        );
        assert_eq!(
            get_json(port, "/api/config").await,
            before_get,
            "GET 不应改变"
        );
        assert_eq!(
            fs::read(&config_path).expect("读盘"),
            before_disk,
            "磁盘字节不应改变"
        );
        assert_eq!(inner.current_config(), baseline, "内存有效配置不应改变");
    }

    for value in [
        json!("yes"),
        json!("true"),
        json!("false"),
        json!(1),
        json!(0),
        json!(null),
        json!({}),
        json!([]),
    ] {
        let mut body = before_get.clone();
        body["keepDshOnExit"] = value.clone();
        let resp = put_value(port, &body).await;
        assert!(
            (400..500).contains(&resp.status),
            "keepDshOnExit={value} 应为 4xx，实际 {}，正文 {}：",
            resp.status,
            resp.body
        );
        assert!(
            http_client::error_message(&resp.body).is_some(),
            "4xx 响应应含 error 字段：{}",
            resp.body
        );
        assert_eq!(
            get_json(port, "/api/config").await,
            before_get,
            "GET 不应改变"
        );
        assert_eq!(
            fs::read(&config_path).expect("读盘"),
            before_disk,
            "磁盘字节不应改变"
        );
        assert_eq!(inner.current_config(), baseline, "内存有效配置不应改变");
    }

    let baseline_auto_off = {
        let mut c = baseline.clone();
        c.auto_check_launcher_updates = false;
        c
    };
    let resp = put_value(port, &serde_json::to_value(&baseline_auto_off).unwrap()).await;
    assert_eq!(
        resp.status, 200,
        "PUT autoCheckLauncherUpdates=false 返回 {}",
        resp.body
    );
    let before_get = get_json(port, "/api/config").await;
    assert_eq!(before_get["autoCheckLauncherUpdates"], false);
    assert_eq!(before_get["closeWindowAction"], "quit");
    assert_eq!(before_get["keepDshOnExit"], true);
    let before_disk = fs::read(&config_path).expect("读 autoCheck 基线配置");
    let baseline = baseline_auto_off;
    for value in [
        json!("yes"),
        json!("true"),
        json!("false"),
        json!(1),
        json!(0),
        json!(null),
        json!({}),
        json!([]),
    ] {
        let mut body = before_get.clone();
        body["autoCheckLauncherUpdates"] = value.clone();
        let resp = put_value(port, &body).await;
        assert!(
            (400..500).contains(&resp.status),
            "autoCheckLauncherUpdates={value} 应为 4xx，实际 {}，正文 {}：",
            resp.status,
            resp.body
        );
        assert!(
            http_client::error_message(&resp.body).is_some(),
            "4xx 响应应含 error 字段：{}",
            resp.body
        );
        assert_eq!(
            get_json(port, "/api/config").await,
            before_get,
            "GET 不应改变"
        );
        assert_eq!(
            fs::read(&config_path).expect("读盘"),
            before_disk,
            "磁盘字节不应改变"
        );
        assert_eq!(inner.current_config(), baseline, "内存有效配置不应改变");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn valid_config_changes_do_not_restart_running_dsh() {
    let dir = TestDir::new("config-contract-running-dsh");
    let config_path = dir.join("config.json");
    let cfg = fake_dsh_config();
    config::save_config(&config_path, &cfg).expect("写初始配置");
    let (port, inner) = spawn_api(config_path.clone(), cfg).await;

    let resp = request(port, "POST", "/api/start", Some("{}")).await;
    assert_eq!(resp.status, 200, "启动 fake dsh 返回 {}", resp.body);
    let started = wait_until_running(port).await;
    let pid = started.pid.expect("Running 状态必须有 pid");
    let url = started.url.clone().expect("Running 状态必须有 url");
    let mut guard = PidGuard::new(pid);

    for (action, keep) in [("minimize", true), ("quit", false), ("ask", true)] {
        let mut next = inner.current_config();
        next.close_window_action = action.parse().expect("合法枚举");
        next.keep_dsh_on_exit = keep;
        let resp = put_config(port, &next).await;
        assert_eq!(
            resp.status, 200,
            "PUT action={action}, keep={keep} 返回 {}",
            resp.body
        );
        assert_running_same(port, pid, &url, "API 合法修改后").await;
        let got = get_json(port, "/api/config").await;
        assert_eq!(got["closeWindowAction"], action);
        assert_eq!(got["keepDshOnExit"], keep);
        assert_eq!(inner.current_config().close_window_action.as_str(), action);
        assert_eq!(inner.current_config().keep_dsh_on_exit, keep);
    }

    let api_port = port.to_string();
    for action in ["minimize", "quit", "ask"] {
        let out = run_cli_async(
            &[
                "config",
                "set",
                "closeWindowAction",
                action,
                "--api-port",
                api_port.as_str(),
            ],
            &config_path,
        )
        .await;
        assert_success(&out, "CLI 设置 closeWindowAction");
        let notice = stdout_trim(&out);
        assert!(
            notice.contains("无需重启 dsh") && !notice.contains("dsh-web-launcher restart"),
            "生效字段的保存提示不应要求重启 dsh：{notice}"
        );
        assert_running_same(port, pid, &url, "CLI 修改 closeWindowAction 后").await;
        assert_eq!(
            get_json(port, "/api/config").await["closeWindowAction"],
            action
        );
        assert_eq!(disk_json(&config_path)["closeWindowAction"], action);
    }

    for keep in ["true", "false"] {
        let out = run_cli_async(
            &[
                "config",
                "set",
                "keepDshOnExit",
                keep,
                "--api-port",
                api_port.as_str(),
            ],
            &config_path,
        )
        .await;
        assert_success(&out, "CLI 设置 keepDshOnExit");
        let notice = stdout_trim(&out);
        assert!(
            notice.contains("无需重启 dsh") && !notice.contains("dsh-web-launcher restart"),
            "生效字段的保存提示不应要求重启 dsh：{notice}"
        );
        assert_running_same(port, pid, &url, "CLI 修改 keepDshOnExit 后").await;
        assert_eq!(
            get_json(port, "/api/config").await["keepDshOnExit"],
            keep == "true"
        );
        assert_eq!(disk_json(&config_path)["keepDshOnExit"], keep == "true");
    }

    // autoCheckLauncherUpdates 也无需重启 dsh；改它不能顺带改其它字段。
    for check in [false, true] {
        let mut next = inner.current_config();
        next.auto_check_launcher_updates = check;
        let resp = put_config(port, &next).await;
        assert_eq!(
            resp.status, 200,
            "PUT autoCheckLauncherUpdates={check} 返回 {}",
            resp.body
        );
        assert_running_same(port, pid, &url, "API 修改 autoCheckLauncherUpdates 后").await;
        let got = get_json(port, "/api/config").await;
        assert_eq!(got["autoCheckLauncherUpdates"], check);
        assert_eq!(got["closeWindowAction"], "ask", "改自动检查不应改关窗策略");
        assert_eq!(got["keepDshOnExit"], false, "改自动检查不应改保留设置");
        assert_eq!(disk_json(&config_path)["autoCheckLauncherUpdates"], check);
        assert_eq!(disk_json(&config_path)["closeWindowAction"], "ask");
        assert_eq!(disk_json(&config_path)["keepDshOnExit"], false);
    }

    for check in ["false", "true"] {
        let out = run_cli_async(
            &[
                "config",
                "set",
                "autoCheckLauncherUpdates",
                check,
                "--api-port",
                api_port.as_str(),
            ],
            &config_path,
        )
        .await;
        assert_success(&out, "CLI 设置 autoCheckLauncherUpdates");
        let notice = stdout_trim(&out);
        assert!(
            notice.contains("无需重启 dsh") && !notice.contains("dsh-web-launcher restart"),
            "autoCheckLauncherUpdates 的保存提示不应要求重启 dsh：{notice}"
        );
        assert_running_same(port, pid, &url, "CLI 修改 autoCheckLauncherUpdates 后").await;
        assert_eq!(
            get_json(port, "/api/config").await["autoCheckLauncherUpdates"],
            check == "true"
        );
        assert_eq!(
            disk_json(&config_path)["autoCheckLauncherUpdates"],
            check == "true"
        );
        assert_eq!(disk_json(&config_path)["closeWindowAction"], "ask");
        assert_eq!(disk_json(&config_path)["keepDshOnExit"], false);
    }

    let stopped_resp = request(port, "POST", "/api/stop", Some("{}")).await;
    assert_eq!(
        stopped_resp.status, 200,
        "停止 fake dsh 返回 {}",
        stopped_resp.body
    );
    let stopped: Status = serde_json::from_str(&stopped_resp.body).expect("解析停止响应");
    assert_eq!(stopped.state, RunState::Stopped);
    assert!(
        wait_until(Duration::from_secs(10), || !pid_alive(pid)),
        "停止后 fake dsh 仍然存活"
    );
    guard.disarm();
}

#[test]
fn cli_config_get_defaults_and_offline_set_roundtrip() {
    let dir = TestDir::new("config-contract-cli-roundtrip");
    let config_path = dir.write("config.json", r#"{"profile":"web","logBufferSize":200}"#);

    let out = run_cli(&["config", "get", "closeWindowAction"], &config_path);
    assert_success(&out, "CLI get closeWindowAction 缺省值");
    assert_eq!(stdout_trim(&out), "ask");
    let out = run_cli(&["config", "get", "keepDshOnExit"], &config_path);
    assert_success(&out, "CLI get keepDshOnExit 缺省值");
    assert_eq!(stdout_trim(&out), "false");
    let out = run_cli(&["config", "get", "autoCheckLauncherUpdates"], &config_path);
    assert_success(&out, "CLI get autoCheckLauncherUpdates 缺省值");
    assert_eq!(stdout_trim(&out), "true");

    let out = run_cli(&["config", "get"], &config_path);
    assert_success(&out, "CLI get 完整配置");
    let full: Value = serde_json::from_slice(&out.stdout).expect("config get 输出 JSON");
    assert_eq!(full["closeWindowAction"], "ask");
    assert_eq!(full["keepDshOnExit"], false);
    assert_eq!(full["autoCheckLauncherUpdates"], true);

    let dead_port = free_port().to_string();
    for action in ["minimize", "quit", "ask"] {
        let out = run_cli(
            &[
                "config",
                "set",
                "closeWindowAction",
                action,
                "--api-port",
                dead_port.as_str(),
            ],
            &config_path,
        );
        assert_success(&out, "离线 CLI 设置合法 closeWindowAction");
        assert_eq!(disk_json(&config_path)["closeWindowAction"], action);
        assert_eq!(
            config::load_config(&config_path)
                .expect("重新读取")
                .close_window_action
                .as_str(),
            action
        );
        let out = run_cli(&["config", "get", "closeWindowAction"], &config_path);
        assert_success(&out, "CLI get 回读 closeWindowAction");
        assert_eq!(stdout_trim(&out), action);
    }

    for keep in ["true", "false"] {
        let out = run_cli(
            &[
                "config",
                "set",
                "keepDshOnExit",
                keep,
                "--api-port",
                dead_port.as_str(),
            ],
            &config_path,
        );
        assert_success(&out, "离线 CLI 设置合法 keepDshOnExit");
        assert_eq!(disk_json(&config_path)["keepDshOnExit"], keep == "true");
        assert_eq!(
            config::load_config(&config_path)
                .expect("重新读取")
                .keep_dsh_on_exit,
            keep == "true"
        );
        let out = run_cli(&["config", "get", "keepDshOnExit"], &config_path);
        assert_success(&out, "CLI get 回读 keepDshOnExit");
        assert_eq!(stdout_trim(&out), keep);
    }

    for check in ["false", "true"] {
        let out = run_cli(
            &[
                "config",
                "set",
                "autoCheckLauncherUpdates",
                check,
                "--api-port",
                dead_port.as_str(),
            ],
            &config_path,
        );
        assert_success(&out, "离线 CLI 设置合法 autoCheckLauncherUpdates");
        assert_eq!(
            disk_json(&config_path)["autoCheckLauncherUpdates"],
            check == "true"
        );
        assert_eq!(
            config::load_config(&config_path)
                .expect("重新读取")
                .auto_check_launcher_updates,
            check == "true"
        );
        // 保存该字段不能把静默旧配置的 closeWindowAction/keepDshOnExit 意外改掉。
        assert_eq!(disk_json(&config_path)["closeWindowAction"], "ask");
        assert_eq!(disk_json(&config_path)["keepDshOnExit"], false);
        assert_eq!(disk_json(&config_path)["logBufferSize"], 200);
        let out = run_cli(&["config", "get", "autoCheckLauncherUpdates"], &config_path);
        assert_success(&out, "CLI get 回读 autoCheckLauncherUpdates");
        assert_eq!(stdout_trim(&out), check);
    }

    let final_cfg = config::load_config(&config_path).expect("最终配置可读");
    assert_eq!(final_cfg.close_window_action, CloseWindowAction::Ask);
    assert!(!final_cfg.keep_dsh_on_exit);
    assert!(final_cfg.auto_check_launcher_updates);
    assert_eq!(final_cfg.log_buffer_size, 200, "旧配置其它字段应保留");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cli_config_set_rejects_invalid_values_online_and_offline() {
    let dir = TestDir::new("config-contract-cli-invalid");
    let mut baseline = basic_config();
    baseline.close_window_action = CloseWindowAction::Quit;
    baseline.keep_dsh_on_exit = true;
    let config_path = dir.join("config.json");
    config::save_config(&config_path, &baseline).expect("保存基线配置");
    let (port, inner) = spawn_api(config_path.clone(), baseline.clone()).await;

    let baseline_disk = fs::read(&config_path).expect("读基线配置");
    let baseline_get = get_json(port, "/api/config").await;
    let dead_port = free_port();
    let online_port = port.to_string();
    let cases = [
        ("closeWindowAction", "hide"),
        ("closeWindowAction", "Ask"),
        ("closeWindowAction", ""),
        ("keepDshOnExit", "yes"),
        ("keepDshOnExit", "1"),
        ("keepDshOnExit", "null"),
        ("autoCheckLauncherUpdates", "yes"),
        ("autoCheckLauncherUpdates", "1"),
        ("autoCheckLauncherUpdates", "null"),
    ];

    for (mode, api_port) in [
        ("offline", dead_port.to_string()),
        ("online", online_port.clone()),
    ] {
        for (key, value) in cases {
            let out = run_cli_async(
                &["config", "set", key, value, "--api-port", api_port.as_str()],
                &config_path,
            )
            .await;
            assert!(
                !out.status.success(),
                "{mode} CLI 应拒绝 {key}={value:?}：stdout={} stderr={}",
                stdout_trim(&out),
                stderr_text(&out)
            );
            assert!(!out.stderr.is_empty(), "{mode} CLI 拒绝时应输出 stderr");
            assert_eq!(
                fs::read(&config_path).expect("读盘"),
                baseline_disk,
                "{mode} CLI 拒绝 {key}={value:?} 后磁盘字节不应改变"
            );
            assert_eq!(
                get_json(port, "/api/config").await,
                baseline_get,
                "{mode} CLI 拒绝 {key}={value:?} 后 GET 不应改变"
            );
            assert_eq!(
                inner.current_config(),
                baseline,
                "{mode} CLI 拒绝后内存不应改变"
            );
        }
    }
}
