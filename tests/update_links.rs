#![allow(dead_code)]
#[path = "support/mod.rs"]
mod support;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use dsh_web_launcher::api;
use dsh_web_launcher::config::{Config, save_config_atomic};
use dsh_web_launcher::hosttoken::HOST_TOKEN_HEADER;
use dsh_web_launcher::open::{ExternalLinkOpener, open_external_link, validate_external_url};
use dsh_web_launcher::process::Inner;
use serde_json::{Value, json};
use support::TestDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;

const LIMIT: usize = 8 * 1024;

#[derive(Clone, Default)]
struct FakeOpener {
    calls: Arc<Mutex<Vec<String>>>,
    failure: Arc<Mutex<Option<String>>>,
}

impl FakeOpener {
    fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }
    fn fail_with(&self, message: &str) {
        *self.failure.lock().unwrap() = Some(message.to_string());
    }
}

impl ExternalLinkOpener for FakeOpener {
    fn open_external(&self, url: &str) -> Result<(), String> {
        self.calls.lock().unwrap().push(url.to_string());
        match self.failure.lock().unwrap().clone() {
            Some(message) => Err(message),
            None => Ok(()),
        }
    }
}

struct Server {
    _dir: TestDir,
    port: u16,
    token: String,
    fake: FakeOpener,
    task: JoinHandle<()>,
}

impl Drop for Server {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn start_server(label: &str) -> Server {
    let dir = TestDir::new(label);
    let config_path = dir.join("config.json");
    let cfg = Config {
        auto_start: false,
        open_window_on_launch: false,
        ..Default::default()
    };
    save_config_atomic(&config_path, &cfg).unwrap();
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let inner = Inner::new(config_path, cfg, port, None);
    let token = inner.host_token().as_str().to_string();
    let fake = FakeOpener::default();
    let app = api::build_router_with_external_link_opener(
        Arc::clone(&inner),
        Arc::new(fake.clone()) as Arc<dyn ExternalLinkOpener>,
    );
    let task = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    Server {
        _dir: dir,
        port,
        token,
        fake,
        task,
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

async fn post(server: &Server, token: &str, body: &str) -> (u16, Value) {
    let (status, raw) = http_raw(
        server.port,
        "POST",
        "/api/open-external",
        &[(HOST_TOKEN_HEADER, token)],
        Some(body),
    )
    .await;
    (status, parse_json(&raw))
}

#[test]
fn validator_accepts_public_http_urls_and_returns_the_normalized_target() {
    assert_eq!(
        validate_external_url("https://github.com/").unwrap(),
        "https://github.com/"
    );
    let typed = "https://github.com/chensir5173/dsh-web-launcher/releases?tab=readme#notes";
    assert_eq!(validate_external_url(typed).unwrap(), typed);
    assert!(validate_external_url("http://example.com/package.zip").is_ok());
    assert!(validate_external_url("https://8.8.8.8/").is_ok());
    assert!(
        validate_external_url("https://2001:4860:4860::8888/").is_err(),
        "缺少 IPv6 方括号必须拒绝"
    );
    assert!(validate_external_url("https://[2001:4860:4860::8888]/").is_ok());
}

#[test]
fn validator_rejects_dangerous_credentialed_or_internal_targets() {
    let rejected = [
        "",
        "javascript:alert(1)",
        "data:text/html,hello",
        "file:///etc/passwd",
        "ftp://example.com/file",
        "https://user:pass@example.com/",
        "https://user@example.com/",
        "https://localhost/",
        "https://localhost./",
        "https://app.local/",
        "https://127.0.0.1/",
        "https://127.1/",
        "https://2130706433/",
        "https://10.0.0.1/",
        "https://172.16.0.1/",
        "https://192.168.1.1/",
        "https://169.254.169.254/",
        "https://0.0.0.0/",
        "https://[::1]/",
        "https://[fc00::1]/",
        "https://[fe80::1]/",
        "https://[::ffff:127.0.0.1]/",
        "https://example.com/a b",
        "https://example.com/a\\b",
        "https://example.com/a\nb",
        "//example.com/",
        "/relative/path",
        "github.com/releases",
        "https:///missing-host",
    ];
    for raw in rejected {
        assert!(validate_external_url(raw).is_err(), "必须拒绝 {raw:?}");
    }
    let oversized = format!("https://example.com/{}", "a".repeat(2049));
    assert!(validate_external_url(&oversized).is_err());
}

#[test]
fn open_external_link_validates_before_calling_the_opener_and_passes_normalized_url() {
    let fake = FakeOpener::default();
    assert!(open_external_link(&fake, "javascript:alert(1)").is_err());
    assert!(open_external_link(&fake, "https://127.0.0.1/private").is_err());
    assert!(fake.calls().is_empty(), "未通过校验的 URL 绝不能交给打开器");
    let raw = "http://example.com";
    let expected = validate_external_url(raw).unwrap();
    assert!(
        expected.ends_with('/'),
        "规范化应包含路径分隔符：{expected}"
    );
    open_external_link(&fake, raw).unwrap();
    assert_eq!(fake.calls(), vec![expected]);
}

#[tokio::test]
async fn endpoint_requires_exactly_one_valid_host_token_and_never_opens_on_rejection() {
    let server = start_server("update-links-auth").await;
    let body = json!({"url": "https://github.com/chensir5173/dsh-web-launcher"}).to_string();
    let (status, _) = http_raw(server.port, "POST", "/api/open-external", &[], Some(&body)).await;
    assert_eq!(status, 401);
    let (status, _) = post(&server, "not-the-host-token", &body).await;
    assert_eq!(status, 401);
    let (status, _) = http_raw(
        server.port,
        "POST",
        "/api/open-external",
        &[
            (HOST_TOKEN_HEADER, &server.token),
            (HOST_TOKEN_HEADER, &server.token),
        ],
        Some(&body),
    )
    .await;
    assert_eq!(status, 401, "重复鉴权头也不能通过");
    assert!(server.fake.calls().is_empty());
}

#[tokio::test]
async fn endpoint_opens_public_url_only_after_authorized_explicit_post() {
    let server = start_server("update-links-open").await;
    let raw_url = "http://example.com/release-notes?plain=1";
    let expected = validate_external_url(raw_url).unwrap();
    let body = json!({"url": raw_url}).to_string();
    let (status, reply) = post(&server, &server.token, &body).await;
    assert_eq!(status, 200, "{reply}");
    assert_eq!(reply, json!({"ok": true}));
    assert_eq!(server.fake.calls(), vec![expected.clone()]);
    let (status, _) = post(&server, &server.token, &body).await;
    assert_eq!(status, 200);
    assert_eq!(server.fake.calls(), vec![expected.clone(), expected]);
    let (status, _) = http_raw(server.port, "GET", "/api/open-external", &[], None).await;
    assert_eq!(status, 405);
    assert_eq!(server.fake.calls().len(), 2, "GET 不得触发外链打开");
}

#[tokio::test]
async fn endpoint_rejects_malformed_requests_and_unsafe_urls_with_422_zero_side_effects() {
    let server = start_server("update-links-422").await;
    for invalid_json in [
        "",
        "not-json",
        "{}",
        "{\"url\": 123}",
        "{\"url\": null}",
        "{\"url\": \"https://example.com\", \"extra\": true}",
    ] {
        let (status, _) = post(&server, &server.token, invalid_json).await;
        assert_eq!(status, 422, "请求必须为 422：{invalid_json}");
    }
    for raw in [
        "javascript:alert(1)",
        "https://localhost/",
        "https://10.1.2.3/",
        "https://u:p@example.com/",
        "/relative",
    ] {
        let body = json!({"url": raw}).to_string();
        let (status, _) = post(&server, &server.token, &body).await;
        assert_eq!(status, 422, "URL 必须被服务端拒绝：{raw}");
    }
    assert!(server.fake.calls().is_empty());
}

#[tokio::test]
async fn endpoint_enforces_request_size_limit_before_parsing_or_opening() {
    let server = start_server("update-links-413").await;
    let prefix = "{\"url\":\"https://example.com/";
    let padding = "a".repeat(LIMIT);
    let body = format!("{prefix}{padding}\"}}");
    assert!(body.len() > LIMIT);
    let (status, _) = post(&server, &server.token, &body).await;
    assert_eq!(status, 413);
    assert!(server.fake.calls().is_empty());
}

#[tokio::test]
async fn opener_failure_is_reported_as_502_without_exposing_a_queue_or_retrying() {
    let server = start_server("update-links-502").await;
    server.fake.fail_with("测试打开器失败");
    let body = json!({"url": "https://github.com/chensir5173/dsh-web-launcher"}).to_string();
    let (status, reply) = post(&server, &server.token, &body).await;
    assert_eq!(status, 502);
    let message = reply["error"].as_str().unwrap_or_default();
    assert!(message.contains("无法打开外部浏览器"), "{message}");
    assert!(message.contains("测试打开器失败"), "{message}");
    assert_eq!(server.fake.calls().len(), 1, "一次明确请求只尝试一次");
}
