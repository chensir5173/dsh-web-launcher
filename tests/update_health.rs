#![cfg(unix)]
#![allow(dead_code)]
//! CR-21：首次启动监督、一次性挑战与固定预算健康（tests/update_health.rs）。
//!
//! 覆盖：
//! - A 组：挑战/启动报告/健康响应解析、临时健康路由与提交确认、客户端错误分支。
//! - B 组：wait_for_healthy 固定 deadline、提前退出、超时、可重试传输错误、致命校验失败、
//!   受管进程身份变化/不可读/不存在。
//! - C 组（仅 macOS 本机）：真实监督者二进制 + 隔离事务目录 + 受监看新实例脚本走完
//!   切换→报告→健康校验→持久提交→备份轮换→通知新实例→监督者退出；失败路径逐类断言。
//!
//! Windows 继承健康报告管道与 Job 行为由 CR-35 覆盖，不在此宣称通过。

#[path = "support/mod.rs"]
mod support;

use dsh_web_launcher::retention::{ProcessIdentity, ProcessObserveError, ProcessObserver};
use dsh_web_launcher::update::health::{
    self, HEALTH_POLL_INTERVAL, HEALTH_REQUEST_TIMEOUT, HEALTH_SCHEMA_VERSION, HEALTH_TIMEOUT,
    HealthChallenge, HealthCheckError, HealthExpectation, HealthWaitError,
    MAX_HEALTH_RESPONSE_BYTES, SUPERVISED_COMMIT_PATH, SUPERVISED_COMMIT_WAIT,
    SUPERVISED_HEALTH_PATH, SupervisedReport, VerifiedHealth,
};
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

const LAUNCHER: &str = env!("CARGO_BIN_EXE_dsh-web-launcher");
const READY_TIMEOUT: Duration = Duration::from_secs(20);
const EXIT_TIMEOUT: Duration = Duration::from_secs(25);
const CHALLENGE_HEX: &str = "0123456789abcdef0123456789abcdef";
const OTHER_TX: &str = "upd-other0000000000000000000000000000";

fn expectation() -> HealthExpectation {
    HealthExpectation {
        target_version: "1.2.4".to_string(),
        transaction_id: "upd-healthtest0000000000000000000001".to_string(),
        pid: 4321,
    }
}

fn valid_health_doc(expected: &HealthExpectation) -> Value {
    json!({
        "schemaVersion": HEALTH_SCHEMA_VERSION,
        "ok": true,
        "version": expected.target_version,
        "transactionId": expected.transaction_id,
        "instanceId": "instance-abc",
        "pid": expected.pid,
    })
}

// ---------------------------------------------------------------------------
// A 组：纯函数与临时健康路由
// ---------------------------------------------------------------------------

#[test]
fn challenge_parse_verify_and_redacted_debug() {
    let parsed = HealthChallenge::parse(CHALLENGE_HEX).expect("合法挑战应通过解析");
    assert_eq!(parsed.as_str(), CHALLENGE_HEX);
    assert!(
        parsed.verify_header(Some(CHALLENGE_HEX)),
        "正确挑战应通过校验"
    );
    assert!(!parsed.verify_header(None));
    assert!(!parsed.verify_header(Some("ffffffffffffffffffffffffffffffff")));
    assert!(
        !parsed.verify_header(Some("0123456789ABCDEF0123456789abcdef")),
        "挑战必须小写"
    );
    let debug = format!("{parsed:?}");
    assert_eq!(debug, "HealthChallenge(<redacted>)");
    assert!(!debug.contains(CHALLENGE_HEX));

    let err = HealthChallenge::parse("abc").unwrap_err();
    assert!(err.contains("32 位小写十六进制"), "{err}");
    let err = HealthChallenge::parse("0123456789abcdef0123456789abcdeg").unwrap_err();
    assert!(err.contains("32 位小写十六进制"), "{err}");
    let err = HealthChallenge::parse("0123456789ABCDEF0123456789abcdef").unwrap_err();
    assert!(err.contains("32 位小写十六进制"), "{err}");

    let first = HealthChallenge::generate().expect("生成挑战");
    let second = HealthChallenge::generate().expect("生成挑战");
    assert_eq!(first.as_str().len(), 32);
    assert!(
        first
            .as_str()
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    );
    assert_ne!(
        first.as_str(),
        second.as_str(),
        "每次启动挑战必须随机且不同"
    );
}

#[test]
fn supervised_report_roundtrip_and_parse_error_messages() {
    let challenge = HealthChallenge::parse(CHALLENGE_HEX).unwrap();
    let report = SupervisedReport {
        schema_version: HEALTH_SCHEMA_VERSION,
        port: 45678,
        challenge: challenge.clone(),
        transaction_id: "upd-report000000000000000000000001".to_string(),
        instance_id: "inst-abcdef0123456789".to_string(),
        pid: 4242,
    };
    let line = report.to_line();
    assert!(!line.contains('\n'), "报告必须是单行 JSON：{line}");
    let parsed =
        SupervisedReport::parse_line(&format!("{line}\n")).expect("带换行的报告行应可解析");
    assert_eq!(parsed, report);
    let with_crlf = SupervisedReport::parse_line(&format!("{line}\r\n")).expect("CRLF 应可解析");
    assert_eq!(with_crlf, report);

    assert_eq!(
        SupervisedReport::parse_line("\r\n").unwrap_err(),
        "受监看启动报告为空（继承管道提前关闭）"
    );
    assert_eq!(
        SupervisedReport::parse_line("").unwrap_err(),
        "受监看启动报告为空（继承管道提前关闭）"
    );

    let invalid_json = SupervisedReport::parse_line("{not json").unwrap_err();
    assert!(
        invalid_json.starts_with("受监看启动报告不是合法 JSON："),
        "{invalid_json}"
    );
    assert_eq!(
        SupervisedReport::parse_line("[1,2]").unwrap_err(),
        "受监看启动报告必须是 JSON 对象"
    );

    let base = json!({
        "schemaVersion": 1,
        "port": 45678,
        "challenge": CHALLENGE_HEX,
        "transactionId": "upd-report000000000000000000000001",
        "instanceId": "inst-abc",
        "pid": 4242,
    });
    let swap = |key: &str, value: Value| -> String {
        let mut copy = base.clone();
        copy.as_object_mut()
            .expect("对象")
            .insert(key.to_string(), value);
        copy.to_string()
    };
    assert_eq!(
        SupervisedReport::parse_line(&swap("schemaVersion", json!(null))).unwrap_err(),
        "受监看启动报告缺少 schemaVersion"
    );
    assert_eq!(
        SupervisedReport::parse_line(&swap("schemaVersion", json!(2))).unwrap_err(),
        "不支持的受监看启动报告版本：2"
    );
    assert_eq!(
        SupervisedReport::parse_line(&swap("port", json!(0))).unwrap_err(),
        "受监看启动报告端口无效"
    );
    assert_eq!(
        SupervisedReport::parse_line(&swap("port", json!(70000))).unwrap_err(),
        "受监看启动报告端口无效"
    );
    let missing_challenge = swap("challenge", json!(null));
    let err = SupervisedReport::parse_line(&missing_challenge).unwrap_err();
    assert!(err.contains("challenge"), "{err}");
    let bad_challenge = swap("challenge", json!("0123456789ABCDEF0123456789abcdef"));
    let err = SupervisedReport::parse_line(&bad_challenge).unwrap_err();
    assert!(err.contains("32 位小写十六进制"), "{err}");
    assert_eq!(
        SupervisedReport::parse_line(&swap("transactionId", json!("bad id!"))).unwrap_err(),
        "受监看启动报告事务编号无效"
    );
    assert_eq!(
        SupervisedReport::parse_line(&swap("instanceId", json!(""))).unwrap_err(),
        "受监看启动报告实例编号无效"
    );
    assert_eq!(
        SupervisedReport::parse_line(&swap("instanceId", json!("has space"))).unwrap_err(),
        "受监看启动报告实例编号无效"
    );
    assert_eq!(
        SupervisedReport::parse_line(&swap("pid", json!(0))).unwrap_err(),
        "受监看启动报告 PID 无效"
    );
}

#[test]
fn health_budget_constants_are_fixed_compile_time_values() {
    assert_eq!(
        HEALTH_TIMEOUT,
        Duration::from_secs(60),
        "总预算固定约 60 秒编译常量"
    );
    assert_eq!(HEALTH_POLL_INTERVAL, Duration::from_millis(200));
    assert_eq!(HEALTH_REQUEST_TIMEOUT, Duration::from_millis(800));
    assert_eq!(SUPERVISED_COMMIT_WAIT, Duration::from_secs(75));
    assert_eq!(HEALTH_SCHEMA_VERSION, 1);
    assert_eq!(MAX_HEALTH_RESPONSE_BYTES, 64 * 1024);
    assert_eq!(
        health::HEALTH_CHALLENGE_HEADER,
        "X-Launcher-Health-Challenge"
    );
    assert_eq!(SUPERVISED_HEALTH_PATH, "/api/health");
    assert_eq!(SUPERVISED_COMMIT_PATH, "/api/health/commit");
}

#[test]
fn verify_health_document_accepts_matching_and_reports_exact_errors() {
    let expected = expectation();
    let doc = valid_health_doc(&expected);
    let verified =
        health::verify_health_document(&expected, &doc.to_string()).expect("健康响应应通过");
    assert_eq!(
        verified,
        VerifiedHealth {
            version: "1.2.4".to_string(),
            transaction_id: expected.transaction_id.clone(),
            instance_id: "instance-abc".to_string(),
            pid: 4321,
        }
    );
    // 额外字段不阻断；对象字段顺序无关。
    let mut extra = doc.clone();
    extra["extraField"] = json!(true);
    assert!(health::verify_health_document(&expected, &extra.to_string()).is_ok());

    assert!(matches!(
        health::verify_health_document(&expected, "not json"),
        Err(HealthCheckError::Malformed(ref msg)) if msg.starts_with("不是合法 JSON：")
    ));
    assert_eq!(
        health::verify_health_document(&expected, "[]").unwrap_err(),
        HealthCheckError::Malformed("响应不是 JSON 对象".to_string())
    );

    let swap = |key: &str, value: Value| -> String {
        let mut copy = doc.clone();
        copy.as_object_mut()
            .expect("对象")
            .insert(key.to_string(), value);
        copy.to_string()
    };
    let missing_schema = {
        let mut c = doc.clone();
        c.as_object_mut().unwrap().remove("schemaVersion");
        c.to_string()
    };
    assert_eq!(
        health::verify_health_document(&expected, &missing_schema).unwrap_err(),
        HealthCheckError::Malformed("健康响应缺少 schemaVersion".to_string())
    );
    assert_eq!(
        health::verify_health_document(&expected, &swap("schemaVersion", json!(2))).unwrap_err(),
        HealthCheckError::Malformed("不支持的健康响应版本：2".to_string())
    );
    assert_eq!(
        health::verify_health_document(&expected, &swap("ok", json!(false))).unwrap_err(),
        HealthCheckError::Malformed("健康响应缺少 ok=true".to_string())
    );
    let missing_ok = {
        let mut c = doc.clone();
        c.as_object_mut().unwrap().remove("ok");
        c.to_string()
    };
    assert_eq!(
        health::verify_health_document(&expected, &missing_ok).unwrap_err(),
        HealthCheckError::Malformed("健康响应缺少 ok=true".to_string())
    );
    assert_eq!(
        health::verify_health_document(&expected, &swap("version", json!(null))).unwrap_err(),
        HealthCheckError::Malformed("健康响应缺少 version".to_string())
    );
    let missing_tx = {
        let mut c = doc.clone();
        c.as_object_mut().unwrap().remove("transactionId");
        c.to_string()
    };
    assert_eq!(
        health::verify_health_document(&expected, &missing_tx).unwrap_err(),
        HealthCheckError::Malformed("健康响应缺少 transactionId".to_string())
    );
    for bad_instance in [
        json!(""),
        json!("has space"),
        json!("line\nbreak"),
        json!("x".repeat(129)),
    ] {
        assert_eq!(
            health::verify_health_document(&expected, &swap("instanceId", bad_instance))
                .unwrap_err(),
            HealthCheckError::InvalidInstanceId
        );
    }
    assert_eq!(
        health::verify_health_document(&expected, &swap("pid", json!(0))).unwrap_err(),
        HealthCheckError::Malformed("健康响应缺少有效 pid".to_string())
    );
    assert_eq!(
        health::verify_health_document(&expected, &swap("pid", json!("4321"))).unwrap_err(),
        HealthCheckError::Malformed("健康响应缺少有效 pid".to_string())
    );

    // 校验顺序：版本 → 事务 → PID；先发生的不匹配先报。
    let mut bad = doc.clone();
    bad["version"] = json!("9.9.9");
    bad["transactionId"] = json!(OTHER_TX);
    bad["pid"] = json!(9999);
    let err = health::verify_health_document(&expected, &bad.to_string()).unwrap_err();
    assert_eq!(
        err,
        HealthCheckError::VersionMismatch {
            expected: "1.2.4".into(),
            actual: "9.9.9".into()
        }
    );
    assert_eq!(err.to_string(), "健康版本不符：期望 1.2.4，实际 9.9.9");
    assert!(!err.is_retryable(), "版本不匹配属于致命失败，不可重试");

    let mut bad = doc.clone();
    bad["transactionId"] = json!(OTHER_TX);
    bad["pid"] = json!(9999);
    let err = health::verify_health_document(&expected, &bad.to_string()).unwrap_err();
    assert_eq!(
        err,
        HealthCheckError::TransactionMismatch {
            expected: expected.transaction_id.clone(),
            actual: OTHER_TX.into()
        }
    );
    assert_eq!(
        err.to_string(),
        format!(
            "健康事务编号不符：期望 {}，实际 {OTHER_TX}",
            expected.transaction_id
        )
    );
    assert!(!err.is_retryable());

    let mut bad = doc.clone();
    bad["pid"] = json!(9999);
    let err = health::verify_health_document(&expected, &bad.to_string()).unwrap_err();
    assert_eq!(
        err,
        HealthCheckError::PidMismatch {
            expected: 4321,
            actual: 9999
        }
    );
    assert_eq!(err.to_string(), "健康响应 PID 不符：期望 4321，实际 9999");
    assert!(!err.is_retryable());

    let transport = HealthCheckError::Transport("连接失败".to_string());
    assert!(transport.is_retryable(), "连接未就绪可重试到固定 deadline");
    assert_eq!(transport.to_string(), "健康端点不可达：连接失败");
    assert_eq!(
        HealthCheckError::ChallengeRejected.to_string(),
        "健康挑战被拒绝（403）"
    );
    assert_eq!(
        HealthCheckError::HttpStatus(500).to_string(),
        "健康端点返回 HTTP 500"
    );
    assert_eq!(
        HealthCheckError::InvalidInstanceId.to_string(),
        "健康响应实例编号无效"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn supervised_health_router_serves_challenge_health_and_commit_once() {
    let challenge = HealthChallenge::parse(CHALLENGE_HEX).unwrap();
    let tx_id = "upd-router000000000000000000000001".to_string();
    let instance_id = "inst-router0000000000000000000001".to_string();
    let pid = 4242u32;
    let (commit_tx, commit_rx) = tokio::sync::oneshot::channel::<()>();
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("绑定临时端口");
    let port = listener.local_addr().expect("local_addr").port();
    let router = health::supervised_health_router(
        challenge.clone(),
        tx_id.clone(),
        instance_id.clone(),
        pid,
        commit_tx,
    );
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });

    let expected = HealthExpectation {
        target_version: env!("CARGO_PKG_VERSION").to_string(),
        transaction_id: tx_id.clone(),
        pid,
    };
    let verified = health::probe_supervised_health(port, &challenge, &expected)
        .expect("正确挑战与期望应通过健康探测");
    assert_eq!(
        verified,
        VerifiedHealth {
            version: env!("CARGO_PKG_VERSION").to_string(),
            transaction_id: tx_id.clone(),
            instance_id: instance_id.clone(),
            pid,
        }
    );

    let wrong_challenge = HealthChallenge::parse("ffffffffffffffffffffffffffffffff").unwrap();
    assert_eq!(
        health::probe_supervised_health(port, &wrong_challenge, &expected).unwrap_err(),
        HealthCheckError::ChallengeRejected,
    );
    let mut wrong_version = expected.clone();
    wrong_version.target_version = "9.9.9".to_string();
    assert_eq!(
        health::probe_supervised_health(port, &challenge, &wrong_version).unwrap_err(),
        HealthCheckError::VersionMismatch {
            expected: "9.9.9".into(),
            actual: env!("CARGO_PKG_VERSION").into()
        },
    );
    let mut wrong_tx = expected.clone();
    wrong_tx.transaction_id = OTHER_TX.to_string();
    assert_eq!(
        health::probe_supervised_health(port, &challenge, &wrong_tx).unwrap_err(),
        HealthCheckError::TransactionMismatch {
            expected: OTHER_TX.into(),
            actual: tx_id.clone()
        },
    );
    let mut wrong_pid = expected.clone();
    wrong_pid.pid = 9999;
    assert_eq!(
        health::probe_supervised_health(port, &challenge, &wrong_pid).unwrap_err(),
        HealthCheckError::PidMismatch {
            expected: 9999,
            actual: pid
        },
    );

    // 提交确认：错误挑战 403；首次成功并触发 oneshot；重复提交 409。
    assert_eq!(
        health::request_supervised_commit(port, &wrong_challenge).unwrap_err(),
        HealthCheckError::ChallengeRejected,
    );
    health::request_supervised_commit(port, &challenge).expect("首次提交确认应成功");
    assert!(commit_rx.await.is_ok(), "提交确认应通知受监看启动结束等待");
    assert_eq!(
        health::request_supervised_commit(port, &challenge).unwrap_err(),
        HealthCheckError::HttpStatus(409),
    );

    // 不带挑战头的裸 GET 得到 403 challenge_rejected，响应体说明挑战不匹配。
    let raw = support::http_get("127.0.0.1", port, SUPERVISED_HEALTH_PATH).expect("裸 GET");
    assert_eq!(raw.status, 403);
    let body: Value = serde_json::from_str(&raw.body).expect("403 响应为 JSON");
    assert_eq!(body["code"], json!("challenge_rejected"));
    assert_eq!(body["error"], json!("健康挑战不匹配"));

    server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn supervised_client_rejects_malformed_commit_and_unexpected_status() {
    use axum::Json;
    use axum::http::StatusCode;
    use axum::routing::{get, post};

    async fn serve_commit_false() -> (StatusCode, Json<Value>) {
        (StatusCode::OK, Json(json!({"ok": false})))
    }
    async fn serve_commit_plain() -> (StatusCode, &'static str) {
        (StatusCode::OK, "not json")
    }
    async fn serve_health_500() -> StatusCode {
        StatusCode::INTERNAL_SERVER_ERROR
    }

    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let port_ok_false = listener.local_addr().unwrap().port();
    let app = axum::Router::new().route(SUPERVISED_COMMIT_PATH, post(serve_commit_false));
    let s1 = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    let challenge = HealthChallenge::parse(CHALLENGE_HEX).unwrap();
    let err = health::request_supervised_commit(port_ok_false, &challenge).unwrap_err();
    assert_eq!(
        err,
        HealthCheckError::Malformed("commit 响应缺少 ok=true".to_string())
    );
    s1.abort();

    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let port_plain = listener.local_addr().unwrap().port();
    let app = axum::Router::new().route(SUPERVISED_COMMIT_PATH, post(serve_commit_plain));
    let s2 = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    let err = health::request_supervised_commit(port_plain, &challenge).unwrap_err();
    assert!(
        matches!(err, HealthCheckError::Malformed(ref msg) if msg.starts_with("commit 响应不是合法 JSON：")),
        "{err:?}"
    );
    s2.abort();

    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let port_500 = listener.local_addr().unwrap().port();
    let app = axum::Router::new().route(SUPERVISED_HEALTH_PATH, get(serve_health_500));
    let s3 = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    let expected = HealthExpectation {
        target_version: env!("CARGO_PKG_VERSION").to_string(),
        transaction_id: "upd-healthtest0000000000000000000001".to_string(),
        pid: 4321,
    };
    let err = health::probe_supervised_health(port_500, &challenge, &expected).unwrap_err();
    assert_eq!(err, HealthCheckError::HttpStatus(500));
    s3.abort();
}

// ---------------------------------------------------------------------------
// B 组：wait_for_healthy（mock 身份观察器 + 真实短命子进程/回环 HTTP 桩）
// ---------------------------------------------------------------------------

fn mock_identity(tag: &str) -> ProcessIdentity {
    ProcessIdentity {
        platform: "macos".to_string(),
        start_token: format!("token-{tag}"),
        executable: format!("/tmp/mock-launcher-{tag}"),
    }
}

/// 脚本化身份观察器：按顺序弹出响应；队列耗尽后重复最后一个响应。
struct ScriptedObserver {
    responses: Mutex<VecDeque<Result<ProcessIdentity, ProcessObserveError>>>,
    last: Mutex<Option<Result<ProcessIdentity, ProcessObserveError>>>,
}

impl ScriptedObserver {
    fn new(mut responses: Vec<Result<ProcessIdentity, ProcessObserveError>>) -> Self {
        let mut queue = VecDeque::new();
        let mut last = None;
        for response in responses.drain(..) {
            last = Some(response.clone());
            queue.push_back(response);
        }
        Self {
            responses: Mutex::new(queue),
            last: Mutex::new(last),
        }
    }

    fn always(response: Result<ProcessIdentity, ProcessObserveError>) -> Self {
        Self {
            responses: Mutex::new(VecDeque::new()),
            last: Mutex::new(Some(response)),
        }
    }
}

impl ProcessObserver for ScriptedObserver {
    fn observe(&self, _pid: u32) -> Result<ProcessIdentity, ProcessObserveError> {
        let mut queue = self.responses.lock().expect("队列锁");
        if let Some(response) = queue.pop_front() {
            *self.last.lock().expect("last 锁") = Some(response.clone());
            return response;
        }
        self.last
            .lock()
            .expect("last 锁")
            .clone()
            .unwrap_or_else(|| Ok(mock_identity("default")))
    }
}

/// 轻量回环 HTTP 桩（std 线程）：用于 wait_for_healthy 与旧服务占端口场景。
struct StdHttpServer {
    port: u16,
    stop: Arc<AtomicBool>,
    join: Option<thread::JoinHandle<()>>,
}

impl StdHttpServer {
    fn from_listener(
        listener: TcpListener,
        handler: Box<dyn Fn(&str) -> (u16, String) + Send>,
    ) -> Self {
        let port = listener.local_addr().expect("local_addr").port();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_thread = Arc::clone(&stop);
        let join = thread::spawn(move || {
            listener.set_nonblocking(true).expect("set_nonblocking");
            while !stop_thread.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_millis(800)));
                        let mut buf = [0u8; 4096];
                        let n = stream.read(&mut buf).unwrap_or(0);
                        let request = String::from_utf8_lossy(&buf[..n]).into_owned();
                        let (status, body) = handler(&request);
                        let reason = match status {
                            200 => "OK",
                            403 => "Forbidden",
                            409 => "Conflict",
                            500 => "Internal Server Error",
                            _ => "Error",
                        };
                        let raw = format!(
                            "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = stream.write_all(raw.as_bytes());
                        let _ = stream.flush();
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });
        Self {
            port,
            stop,
            join: Some(join),
        }
    }

    fn start(handler: impl Fn(&str) -> (u16, String) + Send + 'static) -> Self {
        let listener = TcpListener::bind(("127.0.0.1", 0)).expect("绑定回环临时端口");
        Self::from_listener(listener, Box::new(handler))
    }
}

impl Drop for StdHttpServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

fn header_value<'a>(request: &'a str, name: &str) -> Option<&'a str> {
    request.lines().skip(1).find_map(|line| {
        let (key, value) = line.split_once(':')?;
        if key.trim().eq_ignore_ascii_case(name) {
            Some(value.trim())
        } else {
            None
        }
    })
}

/// 返回会校验挑战头并返回固定健康文档的桩处理器。
fn health_stub_handler(
    challenge: String,
    doc: Value,
    accept_challenge: Option<String>,
) -> impl Fn(&str) -> (u16, String) + Send + 'static {
    move |request| {
        let expected = accept_challenge
            .clone()
            .unwrap_or_else(|| challenge.clone());
        let got = header_value(request, health::HEALTH_CHALLENGE_HEADER).unwrap_or("");
        if got != expected {
            return (
                403,
                json!({"code": "challenge_rejected", "error": "健康挑战不匹配"}).to_string(),
            );
        }
        (200, doc.to_string())
    }
}

/// 直接持有一个可回收的 `Child`（wait_for_healthy 需要 `&mut Child`）；Drop 兜底强杀。
struct OwnedChild {
    child: Child,
}

impl OwnedChild {
    fn spawn_sleeper() -> Self {
        let child = Command::new("/bin/sh")
            .args(["-c", "sleep 60"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn sleeper");
        Self { child }
    }

    fn pid(&self) -> u32 {
        self.child.id()
    }

    fn finish(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for OwnedChild {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn wait_for_healthy_succeeds_with_matching_health_and_live_child() {
    let challenge = HealthChallenge::parse(CHALLENGE_HEX).unwrap();
    let mut child_guard = OwnedChild::spawn_sleeper();
    let pid = child_guard.pid();
    let expected = HealthExpectation {
        target_version: "1.2.4".to_string(),
        transaction_id: "upd-healthtest0000000000000000000001".to_string(),
        pid,
    };
    let doc = valid_health_doc(&expected);
    let server = StdHttpServer::start(health_stub_handler(CHALLENGE_HEX.to_string(), doc, None));
    let observer = ScriptedObserver::always(Ok(mock_identity("ok")));
    let started = Instant::now();
    let verified = health::wait_for_healthy(
        &mut &mut child_guard.child,
        &expected,
        &challenge,
        server.port,
        Instant::now() + Duration::from_secs(5),
        &observer,
        Duration::from_millis(20),
    )
    .expect("版本/事务/PID/挑战全部匹配时应通过");
    assert_eq!(verified.version, "1.2.4");
    assert_eq!(verified.transaction_id, expected.transaction_id);
    assert_eq!(verified.pid, pid);
    assert_eq!(verified.instance_id, "instance-abc");
    assert!(started.elapsed() < Duration::from_secs(5));
    child_guard.finish();
}

#[test]
fn wait_for_healthy_retries_transport_after_recording_identity_until_server_starts() {
    let challenge = HealthChallenge::parse(CHALLENGE_HEX).unwrap();
    let mut child_guard = OwnedChild::spawn_sleeper();
    let pid = child_guard.pid();
    let expected = HealthExpectation {
        target_version: "1.2.4".to_string(),
        transaction_id: "upd-healthtest0000000000000000000001".to_string(),
        pid,
    };
    let doc = valid_health_doc(&expected);
    let port = support::free_port();
    let observer = ScriptedObserver::always(Ok(mock_identity("retry")));
    let server_thread = {
        let challenge = CHALLENGE_HEX.to_string();
        thread::spawn(move || {
            thread::sleep(Duration::from_millis(350));
            let listener = TcpListener::bind(("127.0.0.1", port)).expect("延迟启动健康桩");
            StdHttpServer::from_listener(
                listener,
                Box::new(health_stub_handler(challenge, doc, None)),
            )
        })
    };
    let verified = health::wait_for_healthy(
        &mut &mut child_guard.child,
        &expected,
        &challenge,
        port,
        Instant::now() + Duration::from_secs(5),
        &observer,
        Duration::from_millis(30),
    )
    .expect("首次探测连接拒绝后应持续重试到服务就绪并通过");
    assert_eq!(verified.pid, pid);
    let server = server_thread.join().expect("健康桩线程");
    drop(server);
    child_guard.finish();
}

#[test]
fn wait_for_healthy_reports_early_exit_code() {
    let challenge = HealthChallenge::parse(CHALLENGE_HEX).unwrap();
    let mut child = Command::new("/bin/sh")
        .args(["-c", "exit 7"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn exit 7");
    let pid = child.id();
    let expected = HealthExpectation {
        target_version: "1.2.4".to_string(),
        transaction_id: "upd-healthtest0000000000000000000001".to_string(),
        pid,
    };
    let observer = ScriptedObserver::always(Ok(mock_identity("exit")));
    let port = support::free_port();
    let err = health::wait_for_healthy(
        &mut child,
        &expected,
        &challenge,
        port,
        Instant::now() + Duration::from_secs(5),
        &observer,
        Duration::from_millis(20),
    )
    .expect_err("提前退出必须失败");
    assert_eq!(err, HealthWaitError::EarlyExit(Some(7)));
    assert_eq!(
        err.to_string(),
        "新版首次启动在健康检查前退出（退出码 Some(7)）"
    );
}

#[test]
fn wait_for_healthy_times_out_with_fixed_deadline_and_does_not_reset_on_retries() {
    let challenge = HealthChallenge::parse(CHALLENGE_HEX).unwrap();
    let mut child_guard = OwnedChild::spawn_sleeper();
    let pid = child_guard.pid();
    let expected = HealthExpectation {
        target_version: "1.2.4".to_string(),
        transaction_id: "upd-healthtest0000000000000000000001".to_string(),
        pid,
    };
    let port = support::free_port();
    let observer = ScriptedObserver::always(Ok(mock_identity("timeout")));
    let deadline = Instant::now() + Duration::from_millis(250);
    let started = Instant::now();
    let err = health::wait_for_healthy(
        &mut &mut child_guard.child,
        &expected,
        &challenge,
        port,
        deadline,
        &observer,
        Duration::from_millis(40),
    )
    .expect_err("无健康响应必须超时");
    let elapsed = started.elapsed();
    assert!(
        matches!(&err, HealthWaitError::Timeout { last } if last.contains("健康端点不可达")),
        "超时应保留最后一次可重试错误：{err:?}"
    );
    assert!(
        elapsed >= Duration::from_millis(200),
        "不得早于固定 deadline 返回：{elapsed:?}"
    );
    assert!(
        elapsed < Duration::from_secs(2),
        "轮询不得重置或显著拉长 deadline：{elapsed:?}"
    );
    assert!(
        err.to_string()
            .starts_with("首次启动健康检查超时：健康端点不可达")
    );
    child_guard.finish();
}

#[test]
fn wait_for_healthy_fails_fast_on_fatal_health_mismatches() {
    let mut child_guard = OwnedChild::spawn_sleeper();
    let pid = child_guard.pid();
    let expected = HealthExpectation {
        target_version: "1.2.4".to_string(),
        transaction_id: "upd-healthtest0000000000000000000001".to_string(),
        pid,
    };
    let observer = ScriptedObserver::always(Ok(mock_identity("fatal")));
    let challenge = HealthChallenge::parse(CHALLENGE_HEX).unwrap();

    // 错版本：服务返回 9.9.9。
    let mut wrong_version = valid_health_doc(&expected);
    wrong_version["version"] = json!("9.9.9");
    let server = StdHttpServer::start(health_stub_handler(
        CHALLENGE_HEX.to_string(),
        wrong_version,
        None,
    ));
    let started = Instant::now();
    let err = health::wait_for_healthy(
        &mut &mut child_guard.child,
        &expected,
        &challenge,
        server.port,
        Instant::now() + Duration::from_secs(10),
        &observer,
        Duration::from_millis(20),
    )
    .unwrap_err();
    assert_eq!(
        err,
        HealthWaitError::Fatal(HealthCheckError::VersionMismatch {
            expected: "1.2.4".into(),
            actual: "9.9.9".into()
        })
    );
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "致命错误必须立即失败，不等 deadline"
    );
    drop(server);

    // 错误挑战：服务对本次挑战一律 403。
    let doc = valid_health_doc(&expected);
    let server = StdHttpServer::start(health_stub_handler(
        CHALLENGE_HEX.to_string(),
        doc,
        Some("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_string()),
    ));
    let err = health::wait_for_healthy(
        &mut &mut child_guard.child,
        &expected,
        &challenge,
        server.port,
        Instant::now() + Duration::from_secs(10),
        &observer,
        Duration::from_millis(20),
    )
    .unwrap_err();
    assert_eq!(
        err,
        HealthWaitError::Fatal(HealthCheckError::ChallengeRejected)
    );
    assert_eq!(
        err.to_string(),
        "首次启动健康检查失败：健康挑战被拒绝（403）"
    );
    drop(server);
    child_guard.finish();
}

#[test]
fn wait_for_healthy_rejects_identity_change_or_vanish() {
    let challenge = HealthChallenge::parse(CHALLENGE_HEX).unwrap();
    let mut child_guard = OwnedChild::spawn_sleeper();
    let pid = child_guard.pid();
    let expected = HealthExpectation {
        target_version: "1.2.4".to_string(),
        transaction_id: "upd-healthtest0000000000000000000001".to_string(),
        pid,
    };
    let port = support::free_port();
    let observer = ScriptedObserver::new(vec![
        Ok(mock_identity("first")),
        Ok(mock_identity("second")),
    ]);
    let err = health::wait_for_healthy(
        &mut &mut child_guard.child,
        &expected,
        &challenge,
        port,
        Instant::now() + Duration::from_secs(3),
        &observer,
        Duration::from_millis(20),
    )
    .unwrap_err();
    assert_eq!(
        err,
        HealthWaitError::Identity("受管进程身份发生变化（PID 被复用或实例被替换）".to_string())
    );
    assert!(err.to_string().contains("无法确认受管进程存活"));

    // 观察器报告进程不存在：按提前退出（无退出码）处理。
    let vanished = ScriptedObserver::always(Err(ProcessObserveError::NotFound));
    let err = health::wait_for_healthy(
        &mut &mut child_guard.child,
        &expected,
        &challenge,
        port,
        Instant::now() + Duration::from_secs(2),
        &vanished,
        Duration::from_millis(20),
    )
    .unwrap_err();
    assert_eq!(err, HealthWaitError::EarlyExit(None));
    assert_eq!(
        err.to_string(),
        "新版首次启动在健康检查前退出（退出码 None）"
    );
    child_guard.finish();
}

#[test]
fn wait_for_healthy_treats_inaccessible_identity_as_retryable_until_timeout() {
    let challenge = HealthChallenge::parse(CHALLENGE_HEX).unwrap();
    let mut child_guard = OwnedChild::spawn_sleeper();
    let pid = child_guard.pid();
    let expected = HealthExpectation {
        target_version: "1.2.4".to_string(),
        transaction_id: "upd-healthtest0000000000000000000001".to_string(),
        pid,
    };
    let port = support::free_port();
    let observer =
        ScriptedObserver::always(Err(ProcessObserveError::Inaccessible("权限不足".into())));
    let err = health::wait_for_healthy(
        &mut &mut child_guard.child,
        &expected,
        &challenge,
        port,
        Instant::now() + Duration::from_millis(150),
        &observer,
        Duration::from_millis(40),
    )
    .unwrap_err();
    assert!(
        matches!(&err, HealthWaitError::Timeout { last } if last == "无法读取受管进程身份：权限不足"),
        "{err:?}"
    );
    assert!(
        err.to_string()
            .contains("首次启动健康检查超时：无法读取受管进程身份：权限不足")
    );

    let incomplete = ScriptedObserver::always(Ok(ProcessIdentity {
        platform: "macos".to_string(),
        start_token: "token".to_string(),
        executable: String::new(),
    }));
    let err = health::wait_for_healthy(
        &mut &mut child_guard.child,
        &expected,
        &challenge,
        port,
        Instant::now() + Duration::from_millis(120),
        &incomplete,
        Duration::from_millis(40),
    )
    .unwrap_err();
    assert!(
        matches!(&err, HealthWaitError::Timeout { last } if last == "受管进程身份不完整"),
        "{err:?}"
    );
    child_guard.finish();
}

#[cfg(target_os = "macos")]
#[path = "update_health_e2e/mod.rs"]
mod macos_e2e;
