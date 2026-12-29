//! CB-25：再次启动唤醒已有主窗口的集成验收。
//!
//! HTTP stub 验证命令序列、请求体与 409/失败分支；真实 no-window 实例验证
//! 端口已有时不会再起第二个服务。真正把窗口置前属于宿主窗口任务，见 CB-31。

#![allow(dead_code)]

#[path = "support/mod.rs"]
mod support;

use dsh_web_launcher::config::{Config, save_config_atomic};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;
use support::*;

#[derive(Clone, Debug, PartialEq, Eq)]
struct RecordedRequest {
    method: String,
    path: String,
    body: String,
}

#[derive(Clone, Copy, Debug)]
enum ShowReply {
    Ok,
    WindowUnavailable,
    ServerError,
    Abort,
}

struct StubServer {
    port: u16,
    requests: Arc<Mutex<Vec<RecordedRequest>>>,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl StubServer {
    fn start(show_reply: ShowReply) -> Self {
        let listener = TcpListener::bind(("127.0.0.1", 0)).expect("绑定 HTTP stub 端口");
        let port = listener.local_addr().expect("stub 地址").port();
        listener.set_nonblocking(true).expect("设置 stub 非阻塞");
        let requests = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let thread_requests = Arc::clone(&requests);
        let thread_stop = Arc::clone(&stop);
        let handle = thread::spawn(move || {
            while !thread_stop.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        // macOS 上非阻塞 listener 接受的 socket 可能继承 O_NONBLOCK；
                        // 必须显式切回阻塞，read_timeout 才能稳定等待完整的 HTTP 请求。
                        let _ = stream.set_nonblocking(false);
                        serve_stub_connection(stream, show_reply, &thread_requests);
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });
        Self {
            port,
            requests,
            stop,
            handle: Some(handle),
        }
    }

    fn port(&self) -> u16 {
        self.port
    }

    fn requests(&self) -> Vec<RecordedRequest> {
        self.requests.lock().expect("stub 请求锁").clone()
    }
}

impl Drop for StubServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn read_stub_request(stream: &mut TcpStream) -> std::io::Result<RecordedRequest> {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    let mut buf = Vec::new();
    let mut tmp = [0u8; 4096];
    let mut header_end: Option<usize> = None;
    let mut content_length = 0usize;
    loop {
        if let Some(end) = header_end
            && buf.len() >= end + content_length
        {
            break;
        }
        let n = stream.read(&mut tmp)?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&tmp[..n]);
        if header_end.is_none()
            && let Some(index) = find_bytes(&buf, b"\r\n\r\n")
        {
            let end = index + 4;
            let head = String::from_utf8_lossy(&buf[..index]);
            for line in head.split("\r\n").skip(1) {
                if let Some((name, value)) = line.split_once(':')
                    && name.trim().eq_ignore_ascii_case("content-length")
                {
                    content_length = value.trim().parse::<usize>().unwrap_or(0);
                }
            }
            header_end = Some(end);
        }
    }
    let end = header_end.ok_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::InvalidData, "stub 未读完 HTTP 请求头")
    })?;
    if buf.len() < end + content_length {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "stub 收到的请求体不完整",
        ));
    }
    let head = String::from_utf8_lossy(&buf[..end - 4]);
    let mut first_line = head.split("\r\n").next().unwrap_or("").split_whitespace();
    let method = first_line.next().unwrap_or("").to_string();
    let path = first_line.next().unwrap_or("").to_string();
    let body = String::from_utf8_lossy(&buf[end..end + content_length]).into_owned();
    Ok(RecordedRequest { method, path, body })
}

fn serve_stub_connection(
    mut stream: TcpStream,
    show_reply: ShowReply,
    requests: &Mutex<Vec<RecordedRequest>>,
) {
    let req = match read_stub_request(&mut stream) {
        Ok(req) => req,
        Err(e) => {
            eprintln!("stub 读取请求失败：{e}");
            return;
        }
    };
    let (status, reason, body, abort) = if req.method == "GET" && req.path == "/api/health" {
        (200, "OK", r#"{"ok":true,"version":"relaunch-stub"}"#, false)
    } else if req.method == "POST" && req.path == "/api/window/show" {
        match show_reply {
            ShowReply::Ok => (200, "OK", r#"{"ok":true}"#, false),
            ShowReply::WindowUnavailable => (
                409,
                "Conflict",
                r#"{"error":"当前启动器没有可显示的主窗口","code":"window_unavailable"}"#,
                false,
            ),
            ShowReply::ServerError => (
                500,
                "Internal Server Error",
                r#"{"error":"stub show failure"}"#,
                false,
            ),
            ShowReply::Abort => (0, "", "", true),
        }
    } else if req.path == "/api/status" {
        (
            503,
            "Service Unavailable",
            r#"{"error":"stub status unavailable"}"#,
            false,
        )
    } else {
        (
            404,
            "Not Found",
            r#"{"error":"stub: unexpected request"}"#,
            false,
        )
    };
    requests.lock().expect("stub 请求锁").push(req);
    if abort {
        return;
    }
    let response = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(response.as_bytes());
    let _ = stream.flush();
}

fn test_config() -> Config {
    Config {
        auto_start: false,
        open_window_on_launch: false,
        log_buffer_size: 200,
        ..Default::default()
    }
}

fn write_test_config(dir: &TestDir) -> PathBuf {
    let path = dir.join("config.json");
    save_config_atomic(&path, &test_config()).expect("写隔离测试配置");
    path
}

fn launcher_command(config_path: &Path, api_port: u16, args: &[&str]) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_dsh-web-launcher"));
    cmd.arg("--api-port")
        .arg(api_port.to_string())
        .arg("--config")
        .arg(config_path);
    cmd.args(args)
        .env_remove("DSH_LAUNCHER_API_PORT")
        .env_remove("DSH_LAUNCHER_CONFIG");
    cmd
}

fn wait_for_exit(child: &mut ChildGuard, context: &str, timeout: Duration) -> ExitStatus {
    child.wait_timeout(timeout).unwrap_or_else(|| {
        panic!(
            "{context} 未在 {:?} 内退出；stdout:\n{}\nstderr:\n{}",
            timeout,
            child.stdout().text(),
            child.stderr().text()
        )
    })
}

fn expect_stdout(child: &ChildGuard, needle: &str) {
    assert!(
        wait_for(Duration::from_secs(2), || child
            .stdout()
            .contains(needle)
            .then_some(()))
        .is_some(),
        "stdout 缺少 {needle:?}：\n{}",
        child.stdout().text()
    );
}

fn expect_stderr(child: &ChildGuard, needle: &str) {
    assert!(
        wait_for(Duration::from_secs(2), || child
            .stderr()
            .contains(needle)
            .then_some(()))
        .is_some(),
        "stderr 缺少 {needle:?}：\n{}",
        child.stderr().text()
    );
}

fn request_pairs(requests: &[RecordedRequest]) -> Vec<(&str, &str)> {
    requests
        .iter()
        .map(|r| (r.method.as_str(), r.path.as_str()))
        .collect()
}

fn assert_wake_request_shape(requests: &[RecordedRequest]) {
    assert!(
        requests
            .iter()
            .all(|r| r.method == "GET" || r.path == "/api/window/show"),
        "意外请求：{requests:?}"
    );
    for request in requests.iter().filter(|r| r.path == "/api/window/show") {
        assert_eq!(request.method, "POST");
        assert!(
            request.body.is_empty(),
            "window/show 不应携带 body（不能发送关闭响应、配置或升级参数）：{request:?}"
        );
    }
}

#[test]
fn relaunch_posts_show_and_exits_without_starting_a_second_service() {
    let stub = StubServer::start(ShowReply::Ok);
    let dir = TestDir::new("relaunch-show-ok");
    let config_path = write_test_config(&dir);

    // 不带子命令的普通启动等价于 serve；新进程只能 health -> show -> 退出。
    let mut first = ChildGuard::spawn(
        launcher_command(&config_path, stub.port(), &[]),
        "relaunch-show-ok-first",
    );
    let status = wait_for_exit(
        &mut first,
        "普通再次启动（success）",
        Duration::from_secs(10),
    );
    assert!(
        status.success(),
        "成功调用 window/show 后新进程应退出 0；stdout:\n{}\nstderr:\n{}",
        first.stdout().text(),
        first.stderr().text()
    );
    expect_stdout(&first, "检测到启动器已在运行");
    expect_stdout(&first, "已请求已有启动器显示并前置主窗口");

    let requests = stub.requests();
    assert_eq!(
        request_pairs(&requests),
        vec![("GET", "/api/health"), ("POST", "/api/window/show")],
        "普通再次启动只允许发现实例并请求显示；不能 start/stop/config 或另起服务"
    );
    assert_wake_request_shape(&requests);
    assert!(requests.iter().all(|r| r.body.is_empty()));

    // 主窗口已可见时再次启动也会重新 POST show（由原实例负责仅前置），
    // 不是在本进程里新建窗口或跳过调用。
    let mut again = ChildGuard::spawn(
        launcher_command(&config_path, stub.port(), &["serve"]),
        "relaunch-show-ok-again",
    );
    let status = wait_for_exit(
        &mut again,
        "主窗口已可见时再次启动",
        Duration::from_secs(10),
    );
    assert!(status.success(), "第二次 window/show 应成功退出 0");
    let requests = stub.requests();
    assert_eq!(
        request_pairs(&requests),
        vec![
            ("GET", "/api/health"),
            ("POST", "/api/window/show"),
            ("GET", "/api/health"),
            ("POST", "/api/window/show"),
        ],
        "已有主窗口可见时仍只通知原实例；不得新建服务、窗口或托盘"
    );
    assert_wake_request_shape(&requests);
}

#[test]
fn relaunch_409_reports_unavailable_window_and_does_not_start_service() {
    let stub = StubServer::start(ShowReply::WindowUnavailable);
    let dir = TestDir::new("relaunch-show-409");
    let config_path = write_test_config(&dir);
    let mut child = ChildGuard::spawn(
        launcher_command(&config_path, stub.port(), &["serve"]),
        "relaunch-show-409",
    );
    let status = wait_for_exit(&mut child, "409 无主窗口分支", Duration::from_secs(10));
    assert_eq!(
        status.code(),
        Some(1),
        "无法显示已有主窗口应失败退出；stdout:\n{}\nstderr:\n{}",
        child.stdout().text(),
        child.stderr().text()
    );
    expect_stdout(&child, "检测到启动器已在运行");
    expect_stderr(&child, "无主窗口");
    expect_stderr(&child, "window_unavailable");
    expect_stderr(&child, "不会另起服务");
    assert!(
        !child
            .stdout()
            .text()
            .contains("已请求已有启动器显示并前置主窗口"),
        "409 不能误报唤醒成功：\n{}",
        child.stdout().text()
    );
    let requests = stub.requests();
    assert_eq!(
        request_pairs(&requests),
        vec![("GET", "/api/health"), ("POST", "/api/window/show")],
        "409 后必须退出，不能回落启动流程"
    );
    assert_wake_request_shape(&requests);
}

#[test]
fn relaunch_show_failure_never_falls_back_to_starting_service() {
    let dir = TestDir::new("relaunch-show-failure");
    let config_path = write_test_config(&dir);
    for (reply, label) in [
        (ShowReply::ServerError, "HTTP 500"),
        (ShowReply::Abort, "无响应"),
    ] {
        let stub = StubServer::start(reply);
        let mut child = ChildGuard::spawn(
            launcher_command(&config_path, stub.port(), &["serve"]),
            format!("relaunch-show-failure-{label}"),
        );
        let status = wait_for_exit(&mut child, label, Duration::from_secs(10));
        assert_eq!(
            status.code(),
            Some(1),
            "{label} 时应失败退出；stdout:\n{}\nstderr:\n{}",
            child.stdout().text(),
            child.stderr().text()
        );
        expect_stdout(&child, "检测到启动器已在运行");
        expect_stderr(&child, "请求已有启动器显示主窗口失败");
        expect_stderr(&child, "不会另起服务");
        if matches!(reply, ShowReply::ServerError) {
            expect_stderr(&child, "HTTP 500");
            expect_stderr(&child, "stub show failure");
        }
        let requests = stub.requests();
        assert_eq!(
            request_pairs(&requests),
            vec![("GET", "/api/health"), ("POST", "/api/window/show")],
            "{label}: 唤醒失败后不能 fallthrough 到加载配置、绑定端口或启动 dsh"
        );
        assert_wake_request_shape(&requests);
    }
}

#[test]
fn serve_no_window_still_only_detects_and_never_requests_show() {
    let stub = StubServer::start(ShowReply::Ok);
    let dir = TestDir::new("relaunch-no-window");
    let config_path = write_test_config(&dir);
    let mut child = ChildGuard::spawn(
        launcher_command(&config_path, stub.port(), &["serve", "--no-window"]),
        "relaunch-no-window",
    );
    let status = wait_for_exit(&mut child, "serve --no-window", Duration::from_secs(10));
    assert!(
        status.success(),
        "已有实例时 --no-window 保持原成功退出；stdout:\n{}\nstderr:\n{}",
        child.stdout().text(),
        child.stderr().text()
    );
    expect_stdout(&child, "检测到启动器已在运行");
    assert!(
        !child
            .stdout()
            .text()
            .contains("已请求已有启动器显示并前置主窗口"),
        "--no-window 不得请求显示主窗口：\n{}",
        child.stdout().text()
    );
    let requests = stub.requests();
    assert_eq!(
        request_pairs(&requests),
        vec![("GET", "/api/health")],
        "--no-window 已有实例分支必须保持只检查 health 并退出"
    );
}

#[test]
fn cli_subcommands_never_call_window_show() {
    let stub = StubServer::start(ShowReply::Ok);
    let dir = TestDir::new("relaunch-cli");
    let config_path = write_test_config(&dir);

    let mut status_child = ChildGuard::spawn(
        launcher_command(&config_path, stub.port(), &["status"]),
        "relaunch-cli-status",
    );
    let status = wait_for_exit(&mut status_child, "status 子命令", Duration::from_secs(10));
    assert_eq!(
        status.code(),
        Some(1),
        "stub 的 503 应让 status 正常报错退出"
    );
    let after_status = stub.requests();
    assert_eq!(
        request_pairs(&after_status),
        vec![("GET", "/api/status")],
        "status 应直接访问自己的状态端点"
    );

    let mut stop_child = ChildGuard::spawn(
        launcher_command(&config_path, stub.port(), &["stop"]),
        "relaunch-cli-stop",
    );
    let _stop_status = wait_for_exit(&mut stop_child, "stop 子命令", Duration::from_secs(10));
    let after_stop = stub.requests();
    assert_eq!(
        request_pairs(&after_stop),
        vec![("GET", "/api/status"), ("POST", "/api/stop")],
        "stop 应直接访问自己的控制端点"
    );

    let requests_before_config = stub.requests().len();
    let mut path_child = ChildGuard::spawn(
        launcher_command(&config_path, stub.port(), &["config", "path"]),
        "relaunch-cli-config-path",
    );
    let path_status = wait_for_exit(&mut path_child, "config path", Duration::from_secs(10));
    assert!(path_status.success(), "config path 应离线成功");
    let mut get_child = ChildGuard::spawn(
        launcher_command(&config_path, stub.port(), &["config", "get"]),
        "relaunch-cli-config-get",
    );
    let get_status = wait_for_exit(&mut get_child, "config get", Duration::from_secs(10));
    assert!(get_status.success(), "config get 应离线成功");

    let all = stub.requests();
    assert_eq!(
        all.len(),
        requests_before_config,
        "config path/get 是离线命令，不应访问启动器 HTTP API"
    );
    assert!(
        all.iter().all(|r| r.path != "/api/window/show"),
        "CLI 子命令不得触发唤醒：{all:?}"
    );
}

#[test]
fn real_no_window_instance_returns_409_and_stays_the_only_service() {
    let dir = TestDir::new("relaunch-real");
    let config_path = write_test_config(&dir);
    let api_port = free_port();

    let mut first = ChildGuard::spawn(
        launcher_command(
            &config_path,
            api_port,
            &["serve", "--no-window", "--no-autostart"],
        ),
        "relaunch-real-first",
    );
    let health = wait_for(DEFAULT_WAIT, || {
        http_get("127.0.0.1", api_port, "/api/health")
            .ok()
            .filter(|reply| reply.status == 200)
    });
    assert!(
        health.is_some(),
        "真实 no-window 实例未在 {:?} 内就绪；stdout:\n{}\nstderr:\n{}",
        DEFAULT_WAIT,
        first.stdout().text(),
        first.stderr().text()
    );

    // 对真实 no-window 实例以普通交互方式再次启动：它应拿 409、说明原因并退出。
    let mut second = ChildGuard::spawn(
        launcher_command(&config_path, api_port, &["serve"]),
        "relaunch-real-second",
    );
    let status = wait_for_exit(
        &mut second,
        "面向真实 no-window 实例的再次启动",
        Duration::from_secs(10),
    );
    assert_eq!(
        status.code(),
        Some(1),
        "真实 409 分支应失败退出；stdout:\n{}\nstderr:\n{}",
        second.stdout().text(),
        second.stderr().text()
    );
    expect_stdout(&second, "检测到启动器已在运行");
    expect_stderr(&second, "无主窗口");
    expect_stderr(&second, "window_unavailable");
    expect_stderr(&second, "不会另起服务");
    assert!(
        !second.stderr().text().contains("无法监听"),
        "再次启动不能尝试绑定第二个服务：\n{}",
        second.stderr().text()
    );

    assert!(
        first.try_wait().is_none(),
        "再次启动后原实例必须仍存活；stdout:\n{}\nstderr:\n{}",
        first.stdout().text(),
        first.stderr().text()
    );
    let health_again = http_get("127.0.0.1", api_port, "/api/health").expect("原实例健康检查");
    assert_eq!(health_again.status, 200, "原实例仍应提供原来的 health 服务");

    first.terminate();
    let stopped = first.wait_timeout(Duration::from_secs(15));
    assert!(
        stopped.is_some(),
        "原实例未在 SIGTERM 后退出；stdout:\n{}\nstderr:\n{}",
        first.stdout().text(),
        first.stderr().text()
    );
}
