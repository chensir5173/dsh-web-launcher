//! 新实例首次启动健康挑战、一次性验证与固定预算等待（CR-21）。
//!
//! 协议要点：
//! - 受监看新实例启动时生成 128 位随机挑战（`HealthChallenge`），只在内存中保存，
//!   并通过继承管道以单行 JSON 报告给监督者；挑战绝不进入 argv、磁盘、日志、快照或 UI。
//! - 新实例在显示窗口/正常 UI 之前只绑定 127.0.0.1 临时端口，仅提供携带挑战头的健康端点。
//! - 监督者对回环地址轮询，校验版本==目标、事务编号、新实例 PID/身份与存活；
//!   总预算从启动时刻起固定为编译期常量 `HEALTH_TIMEOUT`，轮询不重置。
//! - 健康通过后由监督者持久提交成功与上一版备份索引，再通过带挑战的 commit 请求
//!   通知新实例结束受监看启动。

use crate::hosttoken::HostToken;
use crate::retention::{ProcessObserveError, ProcessObserver};
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{Value, json};
use std::fmt;
use std::io;
use std::process::Child;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::oneshot;

/// 首次启动健康检查的固定总预算（编译期常量，约 60 秒；轮询不重置）。
pub const HEALTH_TIMEOUT: Duration = Duration::from_secs(60);
/// 健康轮询间隔。
pub const HEALTH_POLL_INTERVAL: Duration = Duration::from_millis(200);
/// 单次健康探测的连接/读写超时。
pub const HEALTH_REQUEST_TIMEOUT: Duration = Duration::from_millis(800);
/// 受监看新实例等待 commit 通知的上限（略大于总健康预算）。
pub const SUPERVISED_COMMIT_WAIT: Duration = Duration::from_secs(75);
/// 健康挑战请求头（仅回环请求使用）。
pub const HEALTH_CHALLENGE_HEADER: &str = "X-Launcher-Health-Challenge";
/// 受监看新实例健康端点路径。
pub const SUPERVISED_HEALTH_PATH: &str = "/api/health";
/// 受监看新实例结束监看的 commit 路径。
pub const SUPERVISED_COMMIT_PATH: &str = "/api/health/commit";
/// 受监看启动的环境变量：当前更新事务编号（非秘密）。
pub const INTERNAL_SUPERVISED_TX_ENV: &str = "DSH_LAUNCHER_INTERNAL_SUPERVISED_TX";
/// 受监看启动的环境变量：回传给监督者的继承管道写端句柄（Unix FD 号 / Windows HANDLE 值）。
pub const INTERNAL_HEALTH_FD_ENV: &str = "DSH_LAUNCHER_INTERNAL_HEALTH_FD";
/// 报告行/健康响应 schema 版本。
pub const HEALTH_SCHEMA_VERSION: u32 = 1;
/// 单次 HTTP 响应最大字节数。
pub const MAX_HEALTH_RESPONSE_BYTES: usize = 64 * 1024;

/// 一次性健康挑战：128 位随机值（32 位小写 hex），只在内存与继承管道中传递。
#[derive(Clone, PartialEq, Eq)]
pub struct HealthChallenge {
    token: HostToken,
}

impl HealthChallenge {
    /// 使用操作系统密码学随机源生成挑战。
    pub fn generate() -> io::Result<Self> {
        HostToken::generate().map(|token| Self { token })
    }

    /// 解析 32 位小写 hex 挑战文本。
    pub fn parse(text: &str) -> Result<Self, String> {
        if text.len() != 32 {
            return Err("健康挑战长度必须为 32 位小写十六进制".to_string());
        }
        if !text
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        {
            return Err("健康挑战必须为 32 位小写十六进制".to_string());
        }
        Ok(Self {
            token: HostToken::from_bytes(hex_to_bytes(text)?),
        })
    }

    /// hex 文本（用于回环 HTTP 请求头与报告行）。
    pub fn as_str(&self) -> &str {
        self.token.as_str()
    }

    /// 常量时间校验候选请求头值。
    pub fn verify_header(&self, header_value: Option<&str>) -> bool {
        self.token.verify_header(header_value)
    }
}

impl fmt::Debug for HealthChallenge {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("HealthChallenge(<redacted>)")
    }
}

fn hex_to_bytes(text: &str) -> Result<[u8; 16], String> {
    let bytes = text.as_bytes();
    let mut out = [0u8; 16];
    for (i, chunk) in bytes.as_chunks::<2>().0.iter().enumerate() {
        let hi = hex_nibble(chunk[0]).ok_or_else(|| "健康挑战含非十六进制字符".to_string())?;
        let lo = hex_nibble(chunk[1]).ok_or_else(|| "健康挑战含非十六进制字符".to_string())?;
        out[i] = (hi << 4) | lo;
    }
    Ok(out)
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        _ => None,
    }
}

/// 受监看新实例通过继承管道回传给监督者的启动报告。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SupervisedReport {
    pub schema_version: u32,
    pub port: u16,
    pub challenge: HealthChallenge,
    pub transaction_id: String,
    pub instance_id: String,
    pub pid: u32,
}

impl SupervisedReport {
    /// 序列化为单行 JSON（只写入继承管道，不落盘、不写日志）。
    pub fn to_line(&self) -> String {
        json!({
            "schemaVersion": self.schema_version,
            "port": self.port,
            "challenge": self.challenge.as_str(),
            "transactionId": self.transaction_id,
            "instanceId": self.instance_id,
            "pid": self.pid,
        })
        .to_string()
    }

    /// 从管道单行解析并校验报告。
    pub fn parse_line(line: &str) -> Result<Self, String> {
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            return Err("受监看启动报告为空（继承管道提前关闭）".to_string());
        }
        let value: Value = serde_json::from_str(trimmed)
            .map_err(|err| format!("受监看启动报告不是合法 JSON：{err}"))?;
        let obj = value
            .as_object()
            .ok_or_else(|| "受监看启动报告必须是 JSON 对象".to_string())?;
        let schema_version = obj
            .get("schemaVersion")
            .and_then(Value::as_u64)
            .ok_or_else(|| "受监看启动报告缺少 schemaVersion".to_string())?;
        if schema_version != HEALTH_SCHEMA_VERSION as u64 {
            return Err(format!("不支持的受监看启动报告版本：{schema_version}"));
        }
        let port = obj
            .get("port")
            .and_then(Value::as_u64)
            .and_then(|v| u16::try_from(v).ok())
            .filter(|p| *p != 0)
            .ok_or_else(|| "受监看启动报告端口无效".to_string())?;
        let challenge_text = obj
            .get("challenge")
            .and_then(Value::as_str)
            .ok_or_else(|| "受监看启动报告缺少 challenge".to_string())?;
        let challenge = HealthChallenge::parse(challenge_text)?;
        let transaction_id = obj
            .get("transactionId")
            .and_then(Value::as_str)
            .map(str::to_string)
            .filter(|id| {
                !id.is_empty()
                    && id.len() <= 128
                    && id
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
            })
            .ok_or_else(|| "受监看启动报告事务编号无效".to_string())?;
        let instance_id = obj
            .get("instanceId")
            .and_then(Value::as_str)
            .map(str::to_string)
            .filter(|id| {
                !id.is_empty()
                    && id.len() <= 128
                    && !id.chars().any(|c| c.is_whitespace() || c.is_control())
            })
            .ok_or_else(|| "受监看启动报告实例编号无效".to_string())?;
        let pid = obj
            .get("pid")
            .and_then(Value::as_u64)
            .and_then(|v| u32::try_from(v).ok())
            .filter(|p| *p != 0)
            .ok_or_else(|| "受监看启动报告 PID 无效".to_string())?;
        Ok(Self {
            schema_version: HEALTH_SCHEMA_VERSION,
            port,
            challenge,
            transaction_id,
            instance_id,
            pid,
        })
    }
}

/// 读取受监看事务编号环境变量；不存在或为空返回 None。
pub fn supervised_transaction_env() -> Option<String> {
    let value = std::env::var(INTERNAL_SUPERVISED_TX_ENV).ok()?;
    let trimmed = value.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

/// 继承健康报告管道写端的平台句柄类型：Unix 为 fd，Windows 为原始 HANDLE 数值。
#[cfg(unix)]
pub type HealthReportHandle = i32;
#[cfg(windows)]
pub type HealthReportHandle = usize;
#[cfg(not(any(unix, windows)))]
pub type HealthReportHandle = i32;

/// 读取继承健康报告管道写端句柄环境变量。
pub fn supervised_health_fd_env() -> Option<HealthReportHandle> {
    let value = std::env::var(INTERNAL_HEALTH_FD_ENV).ok()?;
    let parsed: HealthReportHandle = value.trim().parse().ok()?;
    if parsed > 0 { Some(parsed) } else { None }
}

/// 把受监看启动报告写入继承管道并关闭写端（不落盘、不写日志）。
#[cfg(unix)]
pub fn write_report_line_to_fd(
    report: &SupervisedReport,
    fd: HealthReportHandle,
) -> Result<(), String> {
    use std::io::Write;
    use std::os::fd::FromRawFd;
    // SAFETY: FD 来自父进程显式传入并清除了 CLOEXEC 的管道写端，本进程仅持有一次。
    let mut file = unsafe { std::fs::File::from_raw_fd(fd) };
    let line = format!("{}\n", report.to_line());
    file.write_all(line.as_bytes())
        .and_then(|_| file.flush())
        .map_err(|err| format!("写入受监看启动报告管道失败：{err}"))
}

/// Windows：把监督者显式标记为可继承的匿名管道写端交给子进程，只继承写端；
/// 子进程用同一 HANDLE 数值写入唯一一行报告后关闭，读端留在监督者且不可继承。
#[cfg(windows)]
pub fn write_report_line_to_fd(
    report: &SupervisedReport,
    handle: HealthReportHandle,
) -> Result<(), String> {
    use std::io::Write;
    use std::os::windows::io::FromRawHandle;
    // SAFETY: 句柄值来自父进程显式传入的继承管道写端，本进程仅接管这一份所有权。
    let mut file =
        unsafe { std::fs::File::from_raw_handle(handle as std::os::windows::io::RawHandle) };
    let line = format!("{}\n", report.to_line());
    file.write_all(line.as_bytes())
        .and_then(|_| file.flush())
        .map_err(|err| format!("写入受监看启动报告管道失败：{err}"))
}

/// Windows：仅给报告管道写端加可继承标志；读端保持不可继承。
/// 调用方必须在同进程没有其它线程并发创建子进程的窗口内完成 spawn 并立即释放写端。
#[cfg(windows)]
pub fn make_report_writer_inheritable(writer: &io::PipeWriter) -> Result<(), String> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Foundation::{HANDLE_FLAG_INHERIT, SetHandleInformation};
    // SAFETY: writer 持有有效管道句柄；只修改继承标志，不改动句柄所有权。
    let ok = unsafe {
        SetHandleInformation(
            writer.as_raw_handle() as _,
            HANDLE_FLAG_INHERIT,
            HANDLE_FLAG_INHERIT,
        )
    };
    if ok == 0 {
        Err(format!(
            "设置继承健康报告管道标志失败：{}",
            std::io::Error::last_os_error()
        ))
    } else {
        Ok(())
    }
}

#[cfg(not(any(unix, windows)))]
pub fn write_report_line_to_fd(
    _report: &SupervisedReport,
    _fd: HealthReportHandle,
) -> Result<(), String> {
    Err("当前平台尚未接入继承健康报告管道（Windows 由 CR-35 验证）".to_string())
}

/// 受监看健康端点的共享状态。
#[derive(Clone)]
struct SupervisedHealthState {
    challenge: HealthChallenge,
    transaction_id: String,
    instance_id: String,
    pid: u32,
    commit: Arc<Mutex<Option<oneshot::Sender<()>>>>,
}

fn challenge_ok(headers: &HeaderMap, challenge: &HealthChallenge) -> bool {
    let value = headers
        .get(HEALTH_CHALLENGE_HEADER)
        .and_then(|value| value.to_str().ok());
    challenge.verify_header(value)
}

fn challenge_rejected() -> (StatusCode, Json<Value>) {
    (
        StatusCode::FORBIDDEN,
        Json(json!({"code": "challenge_rejected", "error": "健康挑战不匹配"})),
    )
}

fn supervised_health_response(state: &SupervisedHealthState) -> (StatusCode, Json<Value>) {
    (
        StatusCode::OK,
        Json(json!({
            "schemaVersion": HEALTH_SCHEMA_VERSION,
            "ok": true,
            "version": env!("CARGO_PKG_VERSION"),
            "transactionId": state.transaction_id,
            "instanceId": state.instance_id,
            "pid": state.pid,
        })),
    )
}

async fn supervised_health_handler(
    State(state): State<SupervisedHealthState>,
    headers: HeaderMap,
) -> (StatusCode, Json<Value>) {
    if !challenge_ok(&headers, &state.challenge) {
        return challenge_rejected();
    }
    supervised_health_response(&state)
}

async fn supervised_commit_handler(
    State(state): State<SupervisedHealthState>,
    headers: HeaderMap,
) -> (StatusCode, Json<Value>) {
    if !challenge_ok(&headers, &state.challenge) {
        return challenge_rejected();
    }
    let sender = state.commit.lock().ok().and_then(|mut guard| guard.take());
    match sender {
        Some(sender) => {
            let _ = sender.send(());
            (StatusCode::OK, Json(json!({"ok": true})))
        }
        None => (
            StatusCode::CONFLICT,
            Json(json!({"code": "already_committed", "error": "受监看启动已收到提交确认"})),
        ),
    }
}

/// 构造受监看新实例临时端口上的最小健康路由（仅 /api/health 与 /api/health/commit）。
pub fn supervised_health_router(
    challenge: HealthChallenge,
    transaction_id: impl Into<String>,
    instance_id: impl Into<String>,
    pid: u32,
    commit_tx: oneshot::Sender<()>,
) -> Router {
    let state = SupervisedHealthState {
        challenge,
        transaction_id: transaction_id.into(),
        instance_id: instance_id.into(),
        pid,
        commit: Arc::new(Mutex::new(Some(commit_tx))),
    };
    Router::new()
        .route(SUPERVISED_HEALTH_PATH, get(supervised_health_handler))
        .route(SUPERVISED_COMMIT_PATH, post(supervised_commit_handler))
        .with_state(state)
}

/// 受监看健康检查的期望值。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HealthExpectation {
    pub target_version: String,
    pub transaction_id: String,
    pub pid: u32,
}

/// 通过验证的健康响应。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VerifiedHealth {
    pub version: String,
    pub transaction_id: String,
    pub instance_id: String,
    pub pid: u32,
}

/// 健康探测错误。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HealthCheckError {
    /// 连接/读取失败（尚未就绪，可重试到固定 deadline）。
    Transport(String),
    /// 非 200/非预期 HTTP 状态。
    HttpStatus(u16),
    /// 403：挑战不匹配（错误挑战，终止失败）。
    ChallengeRejected,
    /// 响应格式无效。
    Malformed(String),
    /// 版本与目标不符。
    VersionMismatch { expected: String, actual: String },
    /// 事务编号与目标事务不符。
    TransactionMismatch { expected: String, actual: String },
    /// PID 不是刚创建的新实例。
    PidMismatch { expected: u32, actual: u32 },
    /// 实例编号无效。
    InvalidInstanceId,
}

impl HealthCheckError {
    /// 连接失败/超时等尚未就绪错误可继续轮询；版本/事务/挑战/PID 错误立即失败。
    pub fn is_retryable(&self) -> bool {
        matches!(self, Self::Transport(_))
    }
}

impl fmt::Display for HealthCheckError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Transport(msg) => write!(f, "健康端点不可达：{msg}"),
            Self::HttpStatus(status) => write!(f, "健康端点返回 HTTP {status}"),
            Self::ChallengeRejected => f.write_str("健康挑战被拒绝（403）"),
            Self::Malformed(msg) => write!(f, "健康响应格式无效：{msg}"),
            Self::VersionMismatch { expected, actual } => {
                write!(f, "健康版本不符：期望 {expected}，实际 {actual}")
            }
            Self::TransactionMismatch { expected, actual } => {
                write!(f, "健康事务编号不符：期望 {expected}，实际 {actual}")
            }
            Self::PidMismatch { expected, actual } => {
                write!(f, "健康响应 PID 不符：期望 {expected}，实际 {actual}")
            }
            Self::InvalidInstanceId => f.write_str("健康响应实例编号无效"),
        }
    }
}

/// 解析并校验健康响应正文（不含 HTTP 状态码的纯 JSON）。
pub fn verify_health_document(
    expected: &HealthExpectation,
    body: &str,
) -> Result<VerifiedHealth, HealthCheckError> {
    let value: Value = serde_json::from_str(body)
        .map_err(|err| HealthCheckError::Malformed(format!("不是合法 JSON：{err}")))?;
    let obj = value
        .as_object()
        .ok_or_else(|| HealthCheckError::Malformed("响应不是 JSON 对象".to_string()))?;
    match obj.get("schemaVersion").and_then(Value::as_u64) {
        Some(v) if v == HEALTH_SCHEMA_VERSION as u64 => {}
        Some(v) => {
            return Err(HealthCheckError::Malformed(format!(
                "不支持的健康响应版本：{v}"
            )));
        }
        None => {
            return Err(HealthCheckError::Malformed(
                "健康响应缺少 schemaVersion".to_string(),
            ));
        }
    }
    if obj.get("ok").and_then(Value::as_bool) != Some(true) {
        return Err(HealthCheckError::Malformed(
            "健康响应缺少 ok=true".to_string(),
        ));
    }
    let version = obj
        .get("version")
        .and_then(Value::as_str)
        .ok_or_else(|| HealthCheckError::Malformed("健康响应缺少 version".to_string()))?
        .to_string();
    let transaction_id = obj
        .get("transactionId")
        .and_then(Value::as_str)
        .ok_or_else(|| HealthCheckError::Malformed("健康响应缺少 transactionId".to_string()))?
        .to_string();
    let instance_id = obj
        .get("instanceId")
        .and_then(Value::as_str)
        .map(str::to_string)
        .filter(|id| {
            !id.is_empty()
                && id.len() <= 128
                && !id.chars().any(|c| c.is_whitespace() || c.is_control())
        })
        .ok_or(HealthCheckError::InvalidInstanceId)?;
    let pid = obj
        .get("pid")
        .and_then(Value::as_u64)
        .and_then(|v| u32::try_from(v).ok())
        .filter(|p| *p != 0)
        .ok_or_else(|| HealthCheckError::Malformed("健康响应缺少有效 pid".to_string()))?;
    if version != expected.target_version {
        return Err(HealthCheckError::VersionMismatch {
            expected: expected.target_version.clone(),
            actual: version,
        });
    }
    if transaction_id != expected.transaction_id {
        return Err(HealthCheckError::TransactionMismatch {
            expected: expected.transaction_id.clone(),
            actual: transaction_id,
        });
    }
    if pid != expected.pid {
        return Err(HealthCheckError::PidMismatch {
            expected: expected.pid,
            actual: pid,
        });
    }
    Ok(VerifiedHealth {
        version,
        transaction_id,
        instance_id,
        pid,
    })
}

fn read_limited(stream: &mut impl io::Read, limit: usize) -> io::Result<Vec<u8>> {
    let mut out = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        let n = stream.read(&mut buf)?;
        if n == 0 {
            break;
        }
        if out.len() + n > limit {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "健康响应超过最大允许字节数",
            ));
        }
        out.extend_from_slice(&buf[..n]);
    }
    Ok(out)
}

fn exchange_with_health_endpoint(
    port: u16,
    method: &str,
    path: &str,
    challenge: &HealthChallenge,
    timeout: Duration,
) -> Result<(u16, String), HealthCheckError> {
    use std::io::Write;
    use std::net::{SocketAddr, TcpStream};
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let mut stream = TcpStream::connect_timeout(&addr, timeout)
        .map_err(|err| HealthCheckError::Transport(format!("连接 127.0.0.1:{port} 失败：{err}")))?;
    let _ = stream.set_read_timeout(Some(timeout));
    let _ = stream.set_write_timeout(Some(timeout));
    let request = format!(
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAccept: application/json\r\n{header}: {challenge}\r\n{length}Connection: close\r\n\r\n",
        header = HEALTH_CHALLENGE_HEADER,
        challenge = challenge.as_str(),
        length = if method == "POST" {
            "Content-Length: 0\r\n"
        } else {
            ""
        },
    );
    stream
        .write_all(request.as_bytes())
        .and_then(|_| stream.flush())
        .map_err(|err| HealthCheckError::Transport(format!("发送健康请求失败：{err}")))?;
    let raw = read_limited(&mut stream, MAX_HEALTH_RESPONSE_BYTES)
        .map_err(|err| HealthCheckError::Transport(format!("读取健康响应失败：{err}")))?;
    let parsed =
        crate::http_client::parse_http_response(&raw).map_err(HealthCheckError::Malformed)?;
    Ok((parsed.status, parsed.body))
}

/// 向受监看新实例的临时健康端点发起带挑战的 GET 并校验响应。
pub fn probe_supervised_health(
    port: u16,
    challenge: &HealthChallenge,
    expected: &HealthExpectation,
) -> Result<VerifiedHealth, HealthCheckError> {
    probe_with_timeout(port, challenge, expected, HEALTH_REQUEST_TIMEOUT)
}

fn probe_with_timeout(
    port: u16,
    challenge: &HealthChallenge,
    expected: &HealthExpectation,
    timeout: Duration,
) -> Result<VerifiedHealth, HealthCheckError> {
    let (status, body) =
        exchange_with_health_endpoint(port, "GET", SUPERVISED_HEALTH_PATH, challenge, timeout)?;
    match status {
        200 => verify_health_document(expected, &body),
        403 => Err(HealthCheckError::ChallengeRejected),
        other => Err(HealthCheckError::HttpStatus(other)),
    }
}

/// 健康通过并已持久提交后，通知新实例结束受监看启动。
pub fn request_supervised_commit(
    port: u16,
    challenge: &HealthChallenge,
) -> Result<(), HealthCheckError> {
    let (status, body) = exchange_with_health_endpoint(
        port,
        "POST",
        SUPERVISED_COMMIT_PATH,
        challenge,
        HEALTH_REQUEST_TIMEOUT,
    )?;
    match status {
        200 => {
            let value: Value = serde_json::from_str(&body).map_err(|err| {
                HealthCheckError::Malformed(format!("commit 响应不是合法 JSON：{err}"))
            })?;
            if value.get("ok").and_then(Value::as_bool) == Some(true) {
                Ok(())
            } else {
                Err(HealthCheckError::Malformed(
                    "commit 响应缺少 ok=true".to_string(),
                ))
            }
        }
        403 => Err(HealthCheckError::ChallengeRejected),
        other => Err(HealthCheckError::HttpStatus(other)),
    }
}

/// 首次启动健康等待失败原因。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HealthWaitError {
    /// 子进程在健康通过前退出（含退出码）。
    EarlyExit(Option<i32>),
    /// 达到固定总预算仍无匹配健康响应。
    Timeout { last: String },
    /// 探测到不可恢复错误（错版本/错事务/错 PID/错误挑战/不可复核身份）。
    Fatal(HealthCheckError),
    /// 无法在操作系统层确认受管进程身份或已不存在。
    Identity(String),
}

impl fmt::Display for HealthWaitError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EarlyExit(code) => {
                write!(f, "新版首次启动在健康检查前退出（退出码 {code:?}）")
            }
            Self::Timeout { last } => write!(f, "首次启动健康检查超时：{last}"),
            Self::Fatal(err) => write!(f, "首次启动健康检查失败：{err}"),
            Self::Identity(msg) => write!(f, "无法确认受管进程存活：{msg}"),
        }
    }
}

/// 以固定 deadline 轮询受监看实例，必须同时满足：子进程存活、OS 可观察身份一致、
/// 健康响应版本/事务/PID 全部匹配。轮询不会重置 deadline。
pub fn wait_for_healthy(
    child: &mut Child,
    expected: &HealthExpectation,
    challenge: &HealthChallenge,
    port: u16,
    deadline: Instant,
    observer: &dyn ProcessObserver,
    poll_interval: Duration,
) -> Result<VerifiedHealth, HealthWaitError> {
    let mut last = "尚无健康响应".to_string();
    let mut recorded_identity: Option<crate::retention::ProcessIdentity> = None;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Err(HealthWaitError::EarlyExit(status.code())),
            Ok(None) => {}
            Err(err) => {
                return Err(HealthWaitError::Identity(format!(
                    "无法查询受管子进程状态：{err}"
                )));
            }
        }
        if Instant::now() >= deadline {
            return Err(HealthWaitError::Timeout { last });
        }
        match observer.observe(expected.pid) {
            Ok(identity) => {
                if !identity.is_complete() {
                    last = "受管进程身份不完整".to_string();
                } else {
                    if let Some(recorded) = &recorded_identity {
                        if !recorded.matches(&identity) {
                            return Err(HealthWaitError::Identity(
                                "受管进程身份发生变化（PID 被复用或实例被替换）".to_string(),
                            ));
                        }
                    } else {
                        recorded_identity = Some(identity);
                    }
                    // 身份一致时持续轮询健康端点直到固定 deadline；连接未就绪（Transport）
                    // 是可重试错误，不得因已记录身份而停止探测。
                    match probe_with_timeout(port, challenge, expected, HEALTH_REQUEST_TIMEOUT) {
                        Ok(verified) => return Ok(verified),
                        Err(err) if err.is_retryable() => last = err.to_string(),
                        Err(err) => return Err(HealthWaitError::Fatal(err)),
                    }
                }
            }
            Err(ProcessObserveError::NotFound) => {
                return Err(HealthWaitError::EarlyExit(None));
            }
            Err(ProcessObserveError::Inaccessible(reason)) => {
                last = format!("无法读取受管进程身份：{reason}");
            }
        }
        let now = Instant::now();
        if now >= deadline {
            return Err(HealthWaitError::Timeout { last });
        }
        let sleep_for = poll_interval.min(deadline.saturating_duration_since(now));
        std::thread::sleep(sleep_for);
    }
}

#[cfg(not(any(unix, windows)))]
fn exchange_with_health_endpoint(
    _port: u16,
    _method: &str,
    _path: &str,
    _challenge: &HealthChallenge,
    _timeout: Duration,
) -> Result<(u16, String), HealthCheckError> {
    Err(HealthCheckError::Transport(
        "当前平台尚未接入回环健康探测（Windows 由 CR-35 验证）".to_string(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn challenge_debug_is_redacted() {
        let challenge = HealthChallenge::parse("0123456789abcdef0123456789abcdef").unwrap();
        assert!(format!("{challenge:?}").contains("redacted"));
        assert!(!format!("{challenge:?}").contains(challenge.as_str()));
    }
}
