#![allow(dead_code)]
#[path = "support/mod.rs"]
mod support;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use dsh_web_launcher::api;
use dsh_web_launcher::config::{Config, save_config_atomic};
use dsh_web_launcher::hosttoken::HOST_TOKEN_HEADER;
use dsh_web_launcher::operations::NewOperation;
use dsh_web_launcher::process::{AppEvent, Inner};
use dsh_web_launcher::update::release::{
    MANIFEST_ASSET_NAME, canonical_asset_url, host_platform, release_page_url, releases_page_url,
};
use dsh_web_launcher::update::service::{
    InstallCompletion, InstallFuture, InstallOutcome, InstallRequest, UpdateInstall, UpdateService,
};
use dsh_web_launcher::update::store;
use dsh_web_launcher::update::transport::{HttpFuture, HttpReply, HttpRequest, HttpTransport};
use serde_json::{Value, json};
use support::TestDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Semaphore, oneshot};
use tokio::task::JoinHandle;

const WAIT: Duration = Duration::from_secs(8);
const SHA: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

fn standard_config(auto_check: bool) -> Config {
    Config {
        auto_start: false,
        open_window_on_launch: false,
        log_buffer_size: 200,
        auto_check_launcher_updates: auto_check,
        ..Default::default()
    }
}

#[derive(Clone)]
struct CandidateSpec {
    version: String,
    tag: String,
    file: String,
    size: u64,
    sha256: String,
    notes: String,
    published_at: String,
    manifest_url: String,
    page_url: String,
}

struct FakeState {
    routes: HashMap<String, HttpReply>,
    requests: Vec<HttpRequest>,
}

struct FakeTransport {
    state: Mutex<FakeState>,
    hold: AtomicBool,
    release: Semaphore,
}

impl FakeTransport {
    fn new() -> Self {
        Self {
            state: Mutex::new(FakeState {
                routes: HashMap::new(),
                requests: Vec::new(),
            }),
            hold: AtomicBool::new(false),
            release: Semaphore::new(0),
        }
    }

    fn pause_requests(&self) {
        self.hold.store(true, Ordering::SeqCst);
    }

    fn release_requests(&self) {
        self.hold.store(false, Ordering::SeqCst);
        self.release.add_permits(64);
    }

    fn route(&self, url: String, reply: HttpReply) {
        self.state.lock().unwrap().routes.insert(url, reply);
    }

    fn request_count(&self) -> usize {
        self.state.lock().unwrap().requests.len()
    }

    fn requested_urls(&self) -> Vec<String> {
        self.state
            .lock()
            .unwrap()
            .requests
            .iter()
            .map(|r| r.url.clone())
            .collect()
    }
}

impl HttpTransport for FakeTransport {
    fn get(&self, request: HttpRequest) -> HttpFuture<'_> {
        Box::pin(async move {
            if self.hold.load(Ordering::SeqCst) {
                let permit = self
                    .release
                    .acquire()
                    .await
                    .expect("假传输的释放信号量未关闭");
                permit.forget();
            }
            let mut state = self.state.lock().unwrap();
            let reply = state
                .routes
                .get(&request.url)
                .cloned()
                .unwrap_or_else(|| panic!("测试没有为 {} 配置假响应", request.url));
            state.requests.push(request);
            Ok(reply)
        })
    }
}

fn json_reply(value: &Value) -> HttpReply {
    HttpReply {
        status: 200,
        body: serde_json::to_vec(value).unwrap(),
        ..Default::default()
    }
}

fn setup_candidate(fake: &FakeTransport, version: &str) -> CandidateSpec {
    let platform = host_platform().unwrap().to_string();
    let tag = format!("v{version}");
    let file = format!("dsh-web-launcher-{version}-{platform}.zip");
    let size = 4096u64;
    let notes = "修复关闭行为并改进更新体验\n请查看完整发布说明".to_string();
    let published_at = "2026-12-25T09:00:00Z".to_string();
    let mut packages = serde_json::Map::new();
    packages.insert(
        platform.clone(),
        json!({"file": file.clone(), "size": size, "sha256": SHA}),
    );
    let manifest = json!({
        "schemaVersion": 1,
        "version": version,
        "tag": tag,
        "packages": Value::Object(packages),
    });
    let manifest_bytes = serde_json::to_vec(&manifest).unwrap();
    let manifest_len = manifest_bytes.len() as u64;
    let manifest_url = canonical_asset_url(&tag, MANIFEST_ASSET_NAME).unwrap();
    fake.route(
        manifest_url.clone(),
        HttpReply {
            status: 200,
            body: manifest_bytes,
            ..Default::default()
        },
    );
    let release = json!({
        "id": 42,
        "tag_name": tag,
        "draft": false,
        "prerelease": false,
        "published_at": published_at,
        "body": notes,
        "assets": [
            {"id": 1, "name": MANIFEST_ASSET_NAME, "size": manifest_len},
            {"id": 2, "name": file, "size": size},
        ],
    });
    fake.route(releases_page_url(1), json_reply(&json!([release])));
    let page_url = release_page_url(&tag).unwrap();
    CandidateSpec {
        version: version.to_string(),
        tag,
        file,
        size,
        sha256: SHA.to_string(),
        notes,
        published_at,
        manifest_url,
        page_url,
    }
}

struct PendingInstall {
    requests: Mutex<Vec<InstallRequest>>,
    sender: Mutex<Option<oneshot::Sender<InstallCompletion>>>,
}

impl PendingInstall {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            requests: Mutex::new(Vec::new()),
            sender: Mutex::new(None),
        })
    }

    fn request_count(&self) -> usize {
        self.requests.lock().unwrap().len()
    }

    fn complete(&self, outcome: InstallOutcome, phase: &str, message: &str) {
        let sender = self
            .sender
            .lock()
            .unwrap()
            .take()
            .expect("安装端口应有一个在途请求");
        sender
            .send(InstallCompletion {
                outcome,
                phase: phase.to_string(),
                message: message.to_string(),
            })
            .expect("安装请求的接收端仍在等待完成");
    }
}

impl UpdateInstall for PendingInstall {
    fn availability(&self) -> Result<(), String> {
        Ok(())
    }

    fn start(&self, request: InstallRequest) -> InstallFuture {
        self.requests.lock().unwrap().push(request);
        let (sender, receiver) = oneshot::channel();
        *self.sender.lock().unwrap() = Some(sender);
        Box::pin(async move {
            match receiver.await {
                Ok(completion) => completion,
                Err(_) => InstallCompletion {
                    outcome: InstallOutcome::Failed,
                    phase: "cancelled".to_string(),
                    message: "安装端口已取消".to_string(),
                },
            }
        })
    }
}

struct ApiHarness {
    config_path: PathBuf,
    fake: Arc<FakeTransport>,
    spec: CandidateSpec,
    port: u16,
    inner: Arc<Inner>,
    server: JoinHandle<()>,
}

impl Drop for ApiHarness {
    fn drop(&mut self) {
        self.server.abort();
    }
}

impl ApiHarness {
    fn token(&self) -> String {
        self.inner.host_token().as_str().to_string()
    }

    async fn snapshot(&self) -> Value {
        get_snapshot(self.port).await
    }

    async fn post(&self, path: &str, body: &str) -> (u16, Value) {
        let token = self.token();
        post_json(self.port, &token, path, body).await
    }

    async fn wait_for(&self, predicate: impl Fn(&Value) -> bool) -> Value {
        wait_for_snapshot(self.port, predicate).await
    }

    async fn ensure_candidate(&self) -> Value {
        let (status, _) = self.post("/api/launcher-update/check", "").await;
        assert_eq!(status, 200, "手动检查应被接受");
        let version = self.spec.version.clone();
        self.wait_for(|snap| {
            snap["candidate"]["version"].as_str() == Some(version.as_str())
                && snap["check"]["inProgress"] == false
        })
        .await
    }

    async fn start_body(&self) -> String {
        json!({"version": self.spec.version}).to_string()
    }
}

async fn harness(label: &str, auto_check: bool, version: &str) -> ApiHarness {
    let dir = TestDir::new(label);
    let config_path = dir.join("config.json");
    let cfg = standard_config(auto_check);
    save_config_atomic(&config_path, &cfg).unwrap();
    let fake = Arc::new(FakeTransport::new());
    let spec = setup_candidate(&fake, version);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let inner = Inner::new(config_path.clone(), cfg, port, None);
    inner
        .update_service()
        .configure_update_transport(fake.clone());
    let app = api::build_router(Arc::clone(&inner));
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    ApiHarness {
        config_path,
        fake,
        spec,
        port,
        inner,
        server,
    }
}

async fn http_raw(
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
    for (name, value) in headers {
        request.push_str(&format!("{name}: {value}\r\n"));
    }
    if body.is_some() {
        request.push_str("content-type: application/json\r\n");
        request.push_str(&format!("content-length: {}\r\n", payload.len()));
    }
    request.push_str("\r\n");
    request.push_str(payload);
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut raw = Vec::new();
    tokio::time::timeout(Duration::from_secs(10), stream.read_to_end(&mut raw))
        .await
        .expect("等待 HTTP 响应超时")
        .unwrap();
    let text = String::from_utf8_lossy(&raw).into_owned();
    let (head, body) = text
        .split_once("\r\n\r\n")
        .unwrap_or_else(|| panic!("HTTP 响应缺少头部分隔：{text}"));
    let status = head
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse::<u16>().ok())
        .unwrap_or_else(|| panic!("HTTP 响应没有状态码：{head}"));
    (status, body.to_string())
}

fn parse_json(raw: &str) -> Value {
    serde_json::from_str(raw).unwrap_or_else(|error| panic!("响应不是 JSON（{error}）：{raw}"))
}

async fn post_json(port: u16, token: &str, path: &str, body: &str) -> (u16, Value) {
    let (status, raw) = http_raw(
        port,
        "POST",
        path,
        &[(HOST_TOKEN_HEADER, token)],
        Some(body),
    )
    .await;
    (status, parse_json(&raw))
}

async fn get_snapshot(port: u16) -> Value {
    let (status, raw) = http_raw(port, "GET", "/api/launcher-update", &[], None).await;
    assert_eq!(status, 200, "读取启动器更新快照失败：{raw}");
    parse_json(&raw)
}

async fn wait_for_snapshot(port: u16, predicate: impl Fn(&Value) -> bool) -> Value {
    let deadline = tokio::time::Instant::now() + WAIT;
    loop {
        let snapshot = get_snapshot(port).await;
        if predicate(&snapshot) {
            return snapshot;
        }
        if tokio::time::Instant::now() >= deadline {
            panic!("等待更新快照条件超时，最后快照：{snapshot}");
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

async fn wait_for_install_requests(install: &PendingInstall, expected: usize) {
    let deadline = tokio::time::Instant::now() + WAIT;
    loop {
        if install.request_count() >= expected {
            return;
        }
        if tokio::time::Instant::now() >= deadline {
            panic!(
                "等待安装端口收到 {expected} 个请求超时，当前 {}",
                install.request_count()
            );
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

fn assert_error(value: &Value, expected_status: u16, expected_code: &str, status: u16) {
    assert_eq!(status, expected_status, "响应错误：{value}");
    assert_eq!(value["code"], expected_code, "响应错误：{value}");
    assert!(
        value["error"]
            .as_str()
            .is_some_and(|message| !message.is_empty()),
        "错误必须带面向用户的 message：{value}"
    );
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

struct SseProbe {
    stream: TcpStream,
    buf: Vec<u8>,
}

impl SseProbe {
    async fn connect(port: u16) -> Self {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        let request = "GET /api/events HTTP/1.1\r\nHost: 127.0.0.1\r\nAccept: text/event-stream\r\nConnection: keep-alive\r\n\r\n";
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut probe = Self {
            stream,
            buf: Vec::new(),
        };
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(end) = find_subslice(&probe.buf, b"\r\n\r\n") {
                let header = String::from_utf8_lossy(&probe.buf[..end]).into_owned();
                assert!(header.starts_with("HTTP/1.1 200"), "SSE 连接失败：{header}");
                assert!(
                    header.to_ascii_lowercase().contains("text/event-stream"),
                    "SSE 响应头：{header}"
                );
                break;
            }
            probe.read_more(deadline).await;
        }
        probe
    }

    async fn read_more(&mut self, deadline: tokio::time::Instant) {
        let mut chunk = [0u8; 4096];
        let count = tokio::time::timeout_at(deadline, self.stream.read(&mut chunk))
            .await
            .expect("等待 SSE 数据超时")
            .unwrap_or_else(|error| panic!("读取 SSE 失败：{error}"));
        assert!(
            count > 0,
            "SSE 在期望事件到达前关闭：{:?}",
            String::from_utf8_lossy(&self.buf)
        );
        self.buf.extend_from_slice(&chunk[..count]);
    }

    async fn wait_for_marks(&mut self, marks: &[&[u8]], timeout: Duration) -> String {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            if marks
                .iter()
                .all(|mark| find_subslice(&self.buf, mark).is_some())
            {
                return String::from_utf8_lossy(&self.buf).into_owned();
            }
            self.read_more(deadline).await;
        }
    }
}

#[tokio::test]
async fn snapshot_get_is_read_only_and_actions_require_exact_host_token_and_valid_body() {
    let h = harness("update-api-auth", false, "9.9.9").await;
    let token = h.token();
    let before = h.snapshot().await;
    assert_eq!(before["schemaVersion"], 1);
    assert_eq!(before["currentVersion"], env!("CARGO_PKG_VERSION"));
    assert_eq!(before["platform"], host_platform().unwrap());
    assert_eq!(before["autoCheckEnabled"], false);
    assert_eq!(before["check"]["inProgress"], false);
    assert!(before["check"]["trigger"].is_null());
    assert!(before["candidate"].is_null());
    assert!(before["blockedReason"].is_null());
    assert!(before["progress"].is_null());
    assert!(before["result"].is_null());
    assert!(before["warning"].is_null());
    let instance = before["instanceId"].as_str().unwrap();
    assert_eq!(instance.len(), 32);
    assert!(
        instance
            .chars()
            .all(|c| c.is_ascii_digit() || (c.is_ascii_lowercase() && c.is_ascii_hexdigit()))
    );
    assert_ne!(instance, token);
    assert!(!before.to_string().contains(&token));
    assert_eq!(h.fake.request_count(), 0);
    assert!(!h.config_path.parent().unwrap().join("updater").exists());

    let paths_and_bodies = [
        ("/api/launcher-update/check", ""),
        ("/api/launcher-update/ignore", r#"{"version":"9.9.9"}"#),
        ("/api/launcher-update/start", r#"{"version":"9.9.9"}"#),
    ];
    for (path, body) in paths_and_bodies {
        // 缺凭据。
        let (status, raw) = http_raw(h.port, "POST", path, &[], Some(body)).await;
        let error = parse_json(&raw);
        assert_error(&error, 401, "host_token_required", status);
        assert!(!raw.contains(&token));
        // 错凭据。
        let (status, raw) = http_raw(
            h.port,
            "POST",
            path,
            &[(HOST_TOKEN_HEADER, "wrong-token")],
            Some(body),
        )
        .await;
        let error = parse_json(&raw);
        assert_error(&error, 401, "host_token_required", status);
        // 重复的同一凭据头也不是恰好一个值。
        let (status, raw) = http_raw(
            h.port,
            "POST",
            path,
            &[
                (HOST_TOKEN_HEADER, token.as_str()),
                (HOST_TOKEN_HEADER, token.as_str()),
            ],
            Some(body),
        )
        .await;
        let error = parse_json(&raw);
        assert_error(&error, 401, "host_token_required", status);
    }

    // 有凭据但请求格式非法：固定 422，不改状态。
    let invalid = [
        ("/api/launcher-update/check", r#"{"unknown":true}"#),
        ("/api/launcher-update/check", "not-json"),
        (
            "/api/launcher-update/ignore",
            r#"{"version":"9.9.9","extra":1}"#,
        ),
        ("/api/launcher-update/ignore", r#"{"version":"   "}"#),
        ("/api/launcher-update/ignore", r#"{"version":""}"#),
        (
            "/api/launcher-update/start",
            r#"{"version":"9.9.9","unknown":1}"#,
        ),
        (
            "/api/launcher-update/start",
            r#"{"version":"","transactionId":"x"}"#,
        ),
        (
            "/api/launcher-update/start",
            r#"{"version":"9.9.9","transactionId":"  "}"#,
        ),
    ];
    for (path, body) in invalid {
        let (status, error) = h.post(path, body).await;
        assert_error(&error, 422, "invalid_request", status);
    }
    for path in [
        "/api/launcher-update/check",
        "/api/launcher-update/ignore",
        "/api/launcher-update/start",
    ] {
        let oversized = " ".repeat(8193);
        let (status, error) = h.post(path, &oversized).await;
        assert_error(&error, 413, "request_too_large", status);
    }

    // 合法但还没有确认候选：409 保持原状；检查端点没有用合法请求触发。
    for (path, body) in [
        ("/api/launcher-update/ignore", r#"{"version":"9.9.9"}"#),
        ("/api/launcher-update/start", r#"{"version":"9.9.9"}"#),
    ] {
        let (status, error) = h.post(path, body).await;
        assert_error(&error, 409, "candidate_stale", status);
    }
    let after = h.snapshot().await;
    assert_eq!(after, before);
    assert_eq!(h.fake.request_count(), 0);
    assert!(!h.config_path.parent().unwrap().join("updater").exists());
}

#[tokio::test]
async fn manual_check_persists_candidate_and_emits_launcher_update_notification() {
    let h = harness("update-api-check", false, "9.9.9").await;
    let token = h.token();
    let mut sse = SseProbe::connect(h.port).await;
    sse.wait_for_marks(&[b"event: status"], Duration::from_secs(5))
        .await;

    h.fake.pause_requests();
    let (status, accepted) = h.post("/api/launcher-update/check", "").await;
    assert_eq!(status, 200);
    assert_eq!(
        accepted["check"]["inProgress"], true,
        "手动检查应立刻处于在途状态：{accepted}"
    );
    assert_eq!(accepted["check"]["trigger"], "manual");
    let marked = sse
        .wait_for_marks(
            &[b"event: launcher-update", b"data: {}"],
            Duration::from_secs(5),
        )
        .await;
    assert!(marked.contains("event: launcher-update"));
    h.fake.release_requests();

    let snap = h
        .wait_for(|snap| {
            snap["candidate"]["version"].as_str() == Some("9.9.9")
                && snap["check"]["inProgress"] == false
        })
        .await;
    let candidate = &snap["candidate"];
    assert_eq!(candidate["version"], "9.9.9");
    assert_eq!(candidate["tag"], h.spec.tag);
    assert_eq!(candidate["publishedAt"], h.spec.published_at);
    assert_eq!(candidate["notes"], h.spec.notes);
    assert_eq!(candidate["package"]["file"], h.spec.file);
    assert_eq!(candidate["package"]["size"], h.spec.size);
    assert_eq!(candidate["package"]["sha256"], h.spec.sha256);
    assert_eq!(candidate["releasePageUrl"], h.spec.page_url);
    assert!(candidate["missingPlatformReason"].is_null());
    assert_eq!(candidate["ignored"], false);
    assert_eq!(candidate["canStart"], true);
    assert_eq!(
        snap["check"]["outcome"],
        json!({"kind": "available", "version": "9.9.9"})
    );
    assert!(
        snap["check"]["lastCheckedAt"]
            .as_str()
            .is_some_and(|s| !s.is_empty())
    );
    assert!(snap["check"]["manualFailure"].is_null());
    assert_eq!(snap["autoCheckEnabled"], false);
    assert!(snap["blockedReason"].is_null());
    assert!(snap["progress"].is_null());
    assert!(snap["result"].is_null());
    assert!(!snap.to_string().contains(&token));

    let urls = h.fake.requested_urls();
    assert_eq!(
        urls,
        vec![releases_page_url(1), h.spec.manifest_url.clone()]
    );
    let stored = store::load_state(&h.config_path).unwrap();
    let stored_candidate = stored.candidate.expect("检查成功应保存候选快照");
    assert_eq!(stored_candidate.version, "9.9.9");
    assert!(stored.last_check.is_some(), "最近检查结果应保存");
    assert!(stored.ignored_versions.is_empty());
    assert!(h.config_path.parent().unwrap().join("updater").exists());
    assert_eq!(
        h.snapshot().await,
        snap,
        "重连读取只返回同一快照，不应触发检查"
    );
    assert_eq!(h.fake.request_count(), 2);
}

#[tokio::test]
async fn ignore_requires_confirmed_candidate_persists_across_restart_and_manual_check_clears_it() {
    let h = harness("update-api-ignore", false, "9.9.9").await;
    let available = h.ensure_candidate().await;
    assert_eq!(available["candidate"]["ignored"], false);
    let stale_body = r#"{"version":"9.9.8"}"#;
    let (status, error) = h.post("/api/launcher-update/ignore", stale_body).await;
    assert_error(&error, 409, "candidate_stale", status);
    assert_eq!(h.snapshot().await, available);

    let ignore_body = json!({"version": "9.9.9"}).to_string();
    let (status, ignored) = h.post("/api/launcher-update/ignore", &ignore_body).await;
    assert_eq!(status, 200, "忽略当前候选应成功：{ignored}");
    assert_eq!(ignored["candidate"]["ignored"], true);
    assert_eq!(ignored["candidate"]["canStart"], false);
    assert_eq!(
        ignored["check"]["outcome"],
        json!({"kind": "available", "version": "9.9.9"})
    );
    let stored = store::load_state(&h.config_path).unwrap();
    assert_eq!(stored.ignored_versions, vec!["9.9.9".to_string()]);
    assert!(stored.candidate.is_some());

    let (events, _) = tokio::sync::broadcast::channel::<AppEvent>(16);
    let reopened = UpdateService::new(h.config_path.clone(), events, false);
    let restarted = serde_json::to_value(reopened.snapshot()).unwrap();
    assert_eq!(restarted["candidate"]["version"], "9.9.9");
    assert_eq!(restarted["candidate"]["ignored"], true);
    assert_eq!(restarted["candidate"]["canStart"], false);

    let install = PendingInstall::new();
    h.inner
        .update_service()
        .configure_update_install(install.clone());
    let (status, error) = h.post("/api/launcher-update/start", &ignore_body).await;
    assert_error(&error, 409, "candidate_ignored", status);
    assert_eq!(install.request_count(), 0);
    assert!(h.snapshot().await["progress"].is_null());

    let (status, _) = h.post("/api/launcher-update/check", "").await;
    assert_eq!(status, 200);
    let refreshed = h
        .wait_for(|snap| {
            snap["check"]["inProgress"] == false
                && snap["candidate"]["version"].as_str() == Some("9.9.9")
                && snap["candidate"]["ignored"] == false
        })
        .await;
    assert_eq!(refreshed["candidate"]["canStart"], true);
    assert_eq!(
        refreshed["check"]["outcome"],
        json!({"kind": "available", "version": "9.9.9"})
    );
    let stored = store::load_state(&h.config_path).unwrap();
    assert!(
        stored.ignored_versions.is_empty(),
        "同版本的手动检查成功应清除忽略：{stored:?}"
    );
}

#[tokio::test]
async fn config_update_pushes_auto_check_setting_into_running_scheduler() {
    let h = harness("update-api-auto-config", false, "9.9.9").await;
    h.inner.update_service().start_background();
    tokio::time::sleep(Duration::from_millis(250)).await;
    assert_eq!(
        h.fake.request_count(),
        0,
        "autoCheck=false 时启动后不应自动检查"
    );
    assert_eq!(h.snapshot().await["autoCheckEnabled"], false);

    let enabled = standard_config(true);
    let payload = serde_json::to_string(&enabled).unwrap();
    h.fake.pause_requests();
    let (status, raw) = http_raw(h.port, "PUT", "/api/config", &[], Some(&payload)).await;
    assert_eq!(status, 200, "保存开启自动检查的配置失败：{raw}");
    let in_flight = h
        .wait_for(|snap| {
            snap["autoCheckEnabled"] == true
                && snap["check"]["inProgress"] == true
                && snap["check"]["trigger"] == "automatic"
        })
        .await;
    assert_eq!(in_flight["check"]["outcome"], Value::Null);
    h.fake.release_requests();
    let snap = h
        .wait_for(|snap| {
            snap["autoCheckEnabled"] == true
                && snap["candidate"]["version"].as_str() == Some("9.9.9")
                && snap["check"]["inProgress"] == false
        })
        .await;
    assert_eq!(
        snap["check"]["outcome"],
        json!({"kind": "available", "version": "9.9.9"})
    );
    assert!(h.fake.request_count() > 0);

    let disabled = standard_config(false);
    let payload = serde_json::to_string(&disabled).unwrap();
    let (status, raw) = http_raw(h.port, "PUT", "/api/config", &[], Some(&payload)).await;
    assert_eq!(status, 200, "保存关闭自动检查的配置失败：{raw}");
    let snap = h.wait_for(|snap| snap["autoCheckEnabled"] == false).await;
    assert_eq!(
        snap["candidate"]["version"], "9.9.9",
        "关闭自动检查不应丢弃已有候选"
    );
    let requests_before = h.fake.request_count();
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        h.fake.request_count(),
        requests_before,
        "关闭后不应再启动自动检查"
    );
}

#[tokio::test]
async fn default_install_port_refuses_start_without_consuming_transaction_or_changing_state() {
    let h = harness("update-api-unwired", false, "9.9.9").await;
    let available = h.ensure_candidate().await;
    let body = h.start_body().await;
    let (status, error) = h.post("/api/launcher-update/start", &body).await;
    assert_error(&error, 503, "update_unavailable", status);
    assert!(error["error"].as_str().unwrap().contains("尚未接入"));
    let after = h.snapshot().await;
    assert_eq!(
        after, available,
        "未接线端口拒绝不应改变进度、结果或候选状态"
    );
    assert!(after["result"].is_null());
    assert!(after["progress"].is_null());

    let install = PendingInstall::new();
    h.inner
        .update_service()
        .configure_update_install(install.clone());
    let (status, started) = h.post("/api/launcher-update/start", &body).await;
    assert_eq!(status, 200, "注入端口后的首次更新应被接受：{started}");
    let tx = started["progress"]["transactionId"].as_str().unwrap();
    assert!(tx.ends_with("-0001"), "未接线拒绝不得消耗事务编号：{tx}");
    wait_for_install_requests(&install, 1).await;
    assert_eq!(install.request_count(), 1);
}

#[tokio::test]
async fn wired_start_is_idempotent_by_transaction_and_success_is_read_from_snapshot() {
    let h = harness("update-api-start", false, "9.9.9").await;
    let available = h.ensure_candidate().await;
    let instance = available["instanceId"].as_str().unwrap().to_string();
    let install = PendingInstall::new();
    h.inner
        .update_service()
        .configure_update_install(install.clone());
    let body = h.start_body().await;
    let (status, started) = h.post("/api/launcher-update/start", &body).await;
    assert_eq!(status, 200, "开始更新失败：{started}");
    let tx = started["progress"]["transactionId"]
        .as_str()
        .unwrap()
        .to_string();
    let tx_prefix = format!("upd-{}-", &instance[..8]);
    assert!(tx.starts_with(&tx_prefix), "事务编号前缀应来自实例：{tx}");
    assert!(tx.ends_with("-0001"), "首次事务应为 0001：{tx}");
    assert_eq!(started["progress"]["phase"], "starting");
    assert_eq!(started["progress"]["version"], "9.9.9");
    assert_eq!(started["progress"]["detail"], "正在准备启动器更新");
    assert_eq!(started["progress"]["total"], h.spec.size);
    assert_eq!(started["progress"]["completed"], Value::Null);
    assert_eq!(started["progress"]["cancellable"], true);
    assert!(started["result"].is_null());
    wait_for_install_requests(&install, 1).await;

    {
        let requests = install.requests.lock().unwrap();
        assert_eq!(requests.len(), 1);
        let request = &requests[0];
        assert_eq!(request.transaction_id, tx);
        assert_eq!(request.candidate.version, "9.9.9");
        assert_eq!(request.candidate.notes, h.spec.notes);
        assert_eq!(request.candidate.manifest.packages.len(), 1);
        assert_eq!(request.download.release_id, 42);
        assert_eq!(request.download.asset_id, 2);
        assert_eq!(request.download.tag, h.spec.tag);
        assert_eq!(request.download.file, h.spec.file);
        assert_eq!(request.download.size, h.spec.size);
        assert_eq!(request.download.sha256, h.spec.sha256);
        assert_eq!(
            request.download.url,
            canonical_asset_url(&h.spec.tag, &h.spec.file).unwrap()
        );
    }

    let (status, duplicate) = h.post("/api/launcher-update/start", &body).await;
    assert_eq!(status, 200, "同一在途事务重复开始应幂等：{duplicate}");
    assert_eq!(duplicate, started);
    assert_eq!(install.request_count(), 1);
    let same_tx = json!({"version": "9.9.9", "transactionId": tx}).to_string();
    let (status, duplicate_with_tx) = h.post("/api/launcher-update/start", &same_tx).await;
    assert_eq!(status, 200);
    assert_eq!(duplicate_with_tx, started);
    assert_eq!(install.request_count(), 1);
    let (status, error) = h
        .post(
            "/api/launcher-update/start",
            r#"{"version":"9.9.9","transactionId":"upd-wrong-9999"}"#,
        )
        .await;
    assert_error(&error, 409, "transaction_stale", status);
    assert_eq!(install.request_count(), 1, "错误事务编号不得触发第二次安装");
    let (status, error) = h
        .post("/api/launcher-update/start", r#"{"version":"9.9.8"}"#)
        .await;
    assert_error(&error, 409, "candidate_stale", status);
    assert_eq!(install.request_count(), 1);

    install.complete(InstallOutcome::Success, "success", "启动器已成功更新");
    let finished = h
        .wait_for(|snap| snap["result"]["outcome"] == "success" && snap["progress"].is_null())
        .await;
    assert_eq!(finished["result"]["transactionId"], tx);
    assert_eq!(finished["result"]["version"], "9.9.9");
    assert_eq!(finished["result"]["phase"], "success");
    assert_eq!(finished["result"]["message"], "启动器已成功更新");
    assert!(
        finished["result"]["at"]
            .as_str()
            .is_some_and(|at| !at.is_empty())
    );
    assert_eq!(install.request_count(), 1);
    let (status, repeated) = h.post("/api/launcher-update/start", &body).await;
    assert_eq!(status, 200, "成功终态的重复开始应幂等：{repeated}");
    assert_eq!(repeated["result"], finished["result"]);
    assert_eq!(install.request_count(), 1);
    let (status, error) = h
        .post(
            "/api/launcher-update/start",
            r#"{"version":"9.9.9","transactionId":"upd-goes-away"}"#,
        )
        .await;
    assert_error(&error, 409, "transaction_stale", status);
}

#[tokio::test]
async fn cancel_reports_terminal_cancelled_and_allows_a_new_attempt_without_old_attempt_overwriting_it()
 {
    let h = harness("update-api-cancel", false, "9.9.9").await;
    let available = h.ensure_candidate().await;
    let instance = available["instanceId"].as_str().unwrap().to_string();
    let install = PendingInstall::new();
    h.inner
        .update_service()
        .configure_update_install(install.clone());
    let body = h.start_body().await;
    let (status, started) = h.post("/api/launcher-update/start", &body).await;
    assert_eq!(status, 200);
    let tx1 = started["progress"]["transactionId"]
        .as_str()
        .unwrap()
        .to_string();
    wait_for_install_requests(&install, 1).await;

    let cancelled = h
        .inner
        .update_service()
        .cancel_install(&tx1, "测试取消")
        .unwrap();
    let cancelled = serde_json::to_value(cancelled).unwrap();
    assert!(cancelled["progress"].is_null());
    assert_eq!(cancelled["result"]["transactionId"], tx1);
    assert_eq!(cancelled["result"]["outcome"], "cancelled");
    assert_eq!(cancelled["result"]["phase"], "cancelled");
    assert_eq!(cancelled["result"]["message"], "测试取消");
    let again = serde_json::to_value(
        h.inner
            .update_service()
            .cancel_install(&tx1, "ignored")
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        again["result"], cancelled["result"],
        "对已取消的同一事务重复取消应幂等"
    );
    assert_eq!(h.snapshot().await["result"]["outcome"], "cancelled");

    let old = json!({"version": "9.9.9", "transactionId": tx1}).to_string();
    let (status, error) = h.post("/api/launcher-update/start", &old).await;
    assert_error(&error, 409, "transaction_stale", status);
    assert_eq!(install.request_count(), 1, "已取消的旧编号不能再次开始");

    let (status, second) = h.post("/api/launcher-update/start", &body).await;
    assert_eq!(status, 200, "取消后应允许一个新的更新尝试：{second}");
    let tx2 = second["progress"]["transactionId"]
        .as_str()
        .unwrap()
        .to_string();
    assert_ne!(tx2, tx1);
    assert_eq!(tx2, format!("upd-{}-0002", &instance[..8]));
    assert_eq!(second["progress"]["phase"], "starting");
    wait_for_install_requests(&install, 2).await;
    assert_eq!(install.request_count(), 2);
    assert!(second["result"].is_null(), "新尝试应清掉旧的取消结果");

    // 旧编号的取消不能打断已经进行的新尝试。
    let stale_cancel = h.inner.update_service().cancel_install(&tx1, "迟到的取消");
    assert!(stale_cancel.is_err(), "旧事务的取消应被拒绝");
    let snapshot_after_stale = h.snapshot().await;
    assert_eq!(snapshot_after_stale["progress"]["transactionId"], tx2);
    assert!(snapshot_after_stale["result"].is_null());

    install.complete(InstallOutcome::Success, "success", "第二次更新成功");
    let finished = h
        .wait_for(|snap| snap["result"]["outcome"] == "success" && snap["progress"].is_null())
        .await;
    assert_eq!(finished["result"]["transactionId"], tx2);
    assert_eq!(finished["result"]["message"], "第二次更新成功");
    assert_eq!(install.request_count(), 2);
}

#[tokio::test]
async fn update_operation_and_lifecycle_prompt_are_mirrored_as_blocked_reasons_and_refuse_start() {
    let h = harness("update-api-blockers", false, "9.9.9").await;
    h.ensure_candidate().await;
    let install = PendingInstall::new();
    h.inner
        .update_service()
        .configure_update_install(install.clone());
    let body = h.start_body().await;

    let guard = h
        .inner
        .begin_operation(NewOperation::upgrade("DSH 测试升级", "正在测试更新互斥"))
        .unwrap();
    let blocked = h.snapshot().await;
    assert_eq!(blocked["blockedReason"]["kind"], "blocked-op");
    assert!(
        blocked["blockedReason"]["message"]
            .as_str()
            .unwrap()
            .contains("DSH 测试升级")
    );
    let (status, error) = h.post("/api/launcher-update/start", &body).await;
    assert_error(&error, 409, "update_blocked", status);
    assert_eq!(install.request_count(), 0);
    assert!(h.snapshot().await["progress"].is_null());
    drop(guard);
    let unblocked = h.snapshot().await;
    assert!(
        unblocked["blockedReason"].is_null(),
        "活动 DSH 操作结束后阻止原因应消失：{unblocked}"
    );
    let (status, started) = h.post("/api/launcher-update/start", &body).await;
    assert_eq!(status, 200, "解除 DSH 操作阻止后应能开始：{started}");
    let tx = started["progress"]["transactionId"]
        .as_str()
        .unwrap()
        .to_string();
    wait_for_install_requests(&install, 1).await;
    install.complete(InstallOutcome::Success, "success", "成功");
    h.wait_for(|snap| snap["result"]["outcome"] == "success")
        .await;
    assert!(
        h.inner
            .update_service()
            .cancel_install(&tx, "不应影响")
            .is_err()
    );

    let h2 = harness("update-api-lifecycle-blocker", false, "9.8.8").await;
    h2.ensure_candidate().await;
    h2.inner
        .request_main_close(dsh_web_launcher::lifecycle::MainCloseAction::Ask);
    let blocked = h2.snapshot().await;
    assert_eq!(blocked["blockedReason"]["kind"], "lifecycle");
    assert!(
        blocked["blockedReason"]["message"]
            .as_str()
            .is_some_and(|m| !m.is_empty())
    );
    let install2 = PendingInstall::new();
    h2.inner
        .update_service()
        .configure_update_install(install2.clone());
    let body2 = h2.start_body().await;
    let (status, error) = h2.post("/api/launcher-update/start", &body2).await;
    assert_error(&error, 409, "update_blocked", status);
    assert_eq!(install2.request_count(), 0, "关闭确认期间不得开始更新");
    assert!(h2.snapshot().await["progress"].is_null());
}
