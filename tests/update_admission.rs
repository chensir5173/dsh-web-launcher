//! CR-28 启动器更新准入集成测试：独立 LauncherUpdate 登记、统一生命周期拒绝原因、
//! 进程启停控制互斥、事务幂等、终态释放与进度镜像。
//!
//! 只通过公开 API 驱动；每个用例使用唯一 TestDir 与独立 Inner；不启动真实外部 dsh/npm，
//! 唯一真实 start_upgrade 用例使用仓库内 fake-npm 与 fake-dsh。

#![allow(dead_code)]
#[path = "support/mod.rs"]
mod support;

use std::collections::HashMap;
use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use dsh_web_launcher::api;
use dsh_web_launcher::config::{Config, save_config_atomic};
use dsh_web_launcher::hosttoken::HOST_TOKEN_HEADER;
use dsh_web_launcher::lifecycle::{
    CloseAction, CloseOutcome, ExitAdmission, ExitSource, LifecycleCoordinator, LifecyclePhase,
    MainCloseAction, MainCloseOutcome, RegisterError,
};
use dsh_web_launcher::operations::{NewOperation, OperationInfo, OperationKind, OperationStatus};
use dsh_web_launcher::process::{Inner, RunState};
use dsh_web_launcher::update::release::{
    MANIFEST_ASSET_NAME, canonical_asset_url, host_platform, release_page_url, releases_page_url,
};
use dsh_web_launcher::update::service::{
    InstallCompletion, InstallFuture, InstallOutcome, InstallRequest, UpdateActionError,
    UpdateInstall,
};
use dsh_web_launcher::update::transport::{HttpFuture, HttpReply, HttpRequest, HttpTransport};
use dsh_web_launcher::upgrade::start_upgrade;
use serde_json::{Value, json};
use support::{TestDir, fake_dsh_entry, repo_root};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

const WAIT: Duration = Duration::from_secs(8);
const SHA: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

const MSG_UPDATE_ACTIVE: &str = "启动器更新正在进行，请等待本次更新结束。";
const MSG_UPGRADE_WRITE_ACTIVE: &str =
    "启动器更新正在进行，暂时不能开始 DSH 升级或插件写操作，请等待更新完成";
const MSG_CLOSE_PROMPT: &str = "关闭窗口确认框正在等待处理，请先完成关闭选择后再更新启动器。";
const MSG_GUARD: &str = "退出确认或收尾正在进行，请先取消退出或结束后重新打开启动器。";
const MSG_FINALIZING: &str = "启动器正在退出，不能开始更新。";
const MSG_EXITED: &str = "启动器已经退出，不能开始更新。";
const MSG_TX_STALE: &str = "提供的更新事务编号已过期，请刷新后重试";
const MSG_TX_ENDED: &str = "该更新事务已经结束，请重新发起一次更新";
const MSG_TX_MISSING: &str = "该更新事务不存在或已经结束";
const MSG_CANDIDATE_ACTIVE: &str = "更新任务已经开始，不能为其它候选再启动更新";
const MSG_INVALID_PROGRESS: &str = "更新阶段和说明不能为空";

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
    release: tokio::sync::Semaphore,
}

impl FakeTransport {
    fn new() -> Self {
        Self {
            state: Mutex::new(FakeState {
                routes: HashMap::new(),
                requests: Vec::new(),
            }),
            hold: AtomicBool::new(false),
            release: tokio::sync::Semaphore::new(0),
        }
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
    dir: TestDir,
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

async fn harness_with_dsh(
    label: &str,
    auto_check: bool,
    version: &str,
    dsh_path: Option<&str>,
) -> ApiHarness {
    let dir = TestDir::new(label);
    let config_path = dir.join("config.json");
    let mut cfg = standard_config(auto_check);
    if let Some(path) = dsh_path {
        cfg.dsh_path = Some(path.to_string());
    }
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
        dir,
        config_path,
        fake,
        spec,
        port,
        inner,
        server,
    }
}

async fn harness(label: &str, auto_check: bool, version: &str) -> ApiHarness {
    harness_with_dsh(label, auto_check, version, None).await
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

fn expect_register_error<T>(result: Result<T, RegisterError>, label: &str) -> RegisterError {
    match result {
        Ok(_) => panic!("{label}：不应获准登记"),
        Err(error) => error,
    }
}

fn expect_action_error<T>(result: Result<T, UpdateActionError>, label: &str) -> UpdateActionError {
    match result {
        Ok(_) => panic!("{label}：不应成功"),
        Err(error) => error,
    }
}

fn assert_action_error(error: &UpdateActionError, status: u16, code: &str, message: &str) {
    assert_eq!(error.status, status, "status: {error:?}");
    assert_eq!(error.code, code, "code: {error:?}");
    assert_eq!(error.message, message, "message: {error:?}");
}

fn assert_blocked_reason(snapshot: &Value, kind: &str, message: &str) {
    assert_eq!(
        snapshot["blockedReason"],
        json!({"kind": kind, "message": message}),
        "blockedReason 不符；snapshot={snapshot}"
    );
}

#[allow(clippy::too_many_arguments)]
fn assert_progress(
    snapshot: &Value,
    tx: &str,
    version: &str,
    phase: &str,
    detail: &str,
    completed: Option<u64>,
    total: Option<u64>,
    cancellable: bool,
) {
    let progress = &snapshot["progress"];
    assert!(progress.is_object(), "缺少 progress；snapshot={snapshot}");
    assert_eq!(progress["transactionId"], tx, "snapshot={snapshot}");
    assert_eq!(progress["version"], version);
    assert_eq!(progress["phase"], phase);
    assert_eq!(progress["detail"], detail);
    assert_eq!(progress["completed"], Value::from(completed));
    assert_eq!(progress["total"], Value::from(total));
    assert_eq!(progress["cancellable"], cancellable);
}

fn launcher_info(h: &ApiHarness) -> OperationInfo {
    let entries = h.inner.lifecycle.registry().snapshot();
    assert_eq!(entries.len(), 1, "应恰好有一条登记：{entries:?}");
    assert_eq!(entries[0].kind, OperationKind::LauncherUpdate);
    entries[0].clone()
}

static ENV_LOCK: LazyLock<tokio::sync::Mutex<()>> = LazyLock::new(|| tokio::sync::Mutex::new(()));

#[derive(Default)]
struct EnvRestore {
    saved: Vec<(&'static str, Option<OsString>)>,
}

impl EnvRestore {
    fn set(&mut self, key: &'static str, value: impl AsRef<std::ffi::OsStr>) {
        let old = std::env::var_os(key);
        self.saved.push((key, old));
        unsafe {
            std::env::set_var(key, value.as_ref());
        }
    }
}

impl Drop for EnvRestore {
    fn drop(&mut self) {
        for (key, old) in self.saved.drain(..).rev() {
            match old {
                Some(value) => unsafe {
                    std::env::set_var(key, value);
                },
                None => unsafe {
                    std::env::remove_var(key);
                },
            }
        }
    }
}

#[tokio::test]
async fn launcher_update_registration_is_independent_and_raii_release_allows_explicit_retry() {
    let coord = LifecycleCoordinator::new();
    let registry = coord.registry();
    assert!(registry.is_empty());
    assert_eq!(coord.phase(), LifecyclePhase::Normal);
    assert!(!registry.is_upgrading());
    assert!(!registry.is_plugin_write_active());

    let spec =
        NewOperation::launcher_update("upd-test-0001", "9.9.9", "starting", "正在准备启动器更新")
            .with_progress(0, 4096);
    let handle = coord
        .admit_launcher_update(RunState::Stopped, spec)
        .expect("正常阶段应允许登记启动器更新");
    let first_id = handle.id().to_string();
    let entries = registry.snapshot();
    assert_eq!(entries.len(), 1);
    let info = &entries[0];
    assert_eq!(info.id, first_id);
    assert_eq!(info.kind, OperationKind::LauncherUpdate);
    assert_eq!(info.kind.as_str(), "launcher-update");
    assert_eq!(info.title, "更新启动器");
    assert_eq!(info.detail, "正在准备启动器更新");
    assert_eq!(info.completed, Some(0));
    assert_eq!(info.total, Some(4096));
    assert_eq!(info.transaction_id.as_deref(), Some("upd-test-0001"));
    assert_eq!(info.version.as_deref(), Some("9.9.9"));
    assert_eq!(info.phase.as_deref(), Some("starting"));
    assert_eq!(info.cancellable, Some(true));
    assert_eq!(info.status, OperationStatus::Running);

    // 序列化协议形状（守卫弹框/前端消费）：camelCase、kebab-case。
    let info_json = serde_json::to_value(info).unwrap();
    assert_eq!(info_json["kind"], "launcher-update");
    assert_eq!(info_json["status"], "running");
    assert_eq!(info_json["title"], "更新启动器");
    assert_eq!(info_json["transactionId"], "upd-test-0001");
    assert_eq!(info_json["version"], "9.9.9");
    assert_eq!(info_json["phase"], "starting");
    assert_eq!(info_json["completed"], 0);
    assert_eq!(info_json["total"], 4096);
    assert_eq!(info_json["cancellable"], true);
    assert_eq!(info_json["detail"], "正在准备启动器更新");

    // 独立于 DSH 升级/插件写。
    assert!(!registry.is_upgrading());
    assert!(!registry.is_plugin_write_active());
    assert_eq!(handle.snapshot(), Some(info.clone()));
    let blocker = coord
        .launcher_update_blocker(RunState::Stopped)
        .expect("活动更新应有阻止原因");
    assert_eq!(blocker.kind, "blocked-op");
    assert_eq!(blocker.message, MSG_UPDATE_ACTIVE);

    // 元数据更新只作用于本条目。
    assert!(handle.update_launcher_update(
        "downloading",
        "正在下载更新包",
        Some(1024),
        Some(4096),
        false
    ));
    let updated = handle.snapshot().expect("句柄仍活动");
    assert_eq!(updated.id, first_id);
    assert_eq!(updated.phase.as_deref(), Some("downloading"));
    assert_eq!(updated.detail, "正在下载更新包");
    assert_eq!(updated.completed, Some(1024));
    assert_eq!(updated.total, Some(4096));
    assert_eq!(updated.cancellable, Some(false));
    assert_eq!(updated.transaction_id.as_deref(), Some("upd-test-0001"));
    assert_eq!(updated.version.as_deref(), Some("9.9.9"));
    assert!(!registry.is_upgrading());
    assert!(!registry.is_plugin_write_active());

    // 普通升级/插件写被拒绝，且不改变活动状态。
    let before = registry.snapshot();
    let upgrade_err = expect_register_error(
        coord.begin_operation(NewOperation::upgrade("升级 dsh", "不应登记")),
        "LauncherUpdate 活动期间升级",
    );
    assert_eq!(upgrade_err, RegisterError::LauncherUpdateActive);
    assert_eq!(upgrade_err.http_status(), 409);
    assert_eq!(upgrade_err.message(), MSG_UPGRADE_WRITE_ACTIVE);
    let write_err = expect_register_error(
        coord.begin_operation(NewOperation::plugin_write("安装插件", "不应登记")),
        "LauncherUpdate 活动期间插件写",
    );
    assert_eq!(write_err, RegisterError::LauncherUpdateActive);
    assert_eq!(write_err.http_status(), 409);
    assert_eq!(write_err.message(), MSG_UPGRADE_WRITE_ACTIVE);
    let scoped_err = expect_register_error(
        coord.begin_operation_scoped(NewOperation::upgrade("升级 dsh", "不应登记")),
        "LauncherUpdate 活动期间 scoped 登记",
    );
    assert_eq!(scoped_err, RegisterError::LauncherUpdateActive);
    assert_eq!(registry.snapshot(), before, "拒绝不得改变登记表");
    assert_eq!(registry.len(), 1);
    assert!(!registry.is_upgrading());
    assert!(!registry.is_plugin_write_active());
    assert_eq!(handle.snapshot(), Some(updated), "拒绝不得改动现有更新条目");

    // 重复登记启动器更新被拒绝；用普通升级冒充启动器更新登记也被拒绝（不入队）。
    let dup = coord
        .admit_launcher_update(
            RunState::Stopped,
            NewOperation::launcher_update("upd-test-0002", "9.9.9", "starting", "不应登记"),
        )
        .expect_err("重复的退出门被拒绝");
    assert_eq!(dup.kind, "blocked-op");
    assert_eq!(dup.message, MSG_UPDATE_ACTIVE);
    let wrong_spec = coord
        .admit_launcher_update(
            RunState::Stopped,
            NewOperation::upgrade("升级 dsh", "不应登记"),
        )
        .expect_err("非 LauncherUpdate 规格应被拒绝");
    assert_eq!(wrong_spec.kind, "blocked-op");
    assert_eq!(wrong_spec.message, "无效的启动器更新登记");
    assert_eq!(registry.snapshot(), before, "拒绝不得改变登记表");

    // Drop 释放：只移除自己，不自动执行任何被拒操作，也不自动重新登记。
    drop(handle);
    assert!(registry.is_empty());
    assert!(!registry.is_upgrading());
    assert!(!registry.is_plugin_write_active());
    assert_eq!(coord.launcher_update_blocker(RunState::Stopped), None);
    tokio::task::yield_now().await;
    assert!(registry.is_empty(), "释放后不得自动登记被拒操作");

    // 下一次显式调用才可再次登记：显式升级成功。
    let upgrade_handle = coord
        .begin_operation(NewOperation::upgrade("升级 dsh", "显式开始"))
        .expect("释放后应允许升级");
    assert!(registry.is_upgrading());
    assert!(!registry.is_plugin_write_active());
    drop(upgrade_handle);
    assert!(registry.is_empty());
    assert!(!registry.is_upgrading());

    let second = coord
        .admit_launcher_update(
            RunState::Stopped,
            NewOperation::launcher_update("upd-test-0002", "9.9.10", "starting", "第二次显式登记"),
        )
        .expect("释放后显式调用应可再次登记");
    let second_id = second.id().to_string();
    assert_ne!(
        second_id, first_id,
        "新登记必须使用新的操作 id，不复用旧 id"
    );
    assert_eq!(registry.len(), 1);
    assert_eq!(
        registry.snapshot()[0].transaction_id.as_deref(),
        Some("upd-test-0002")
    );
    assert!(!registry.is_upgrading());
    drop(second);
    assert!(registry.is_empty());
}

#[tokio::test]
async fn existing_upgrade_operation_blocks_update_start_without_state_change_or_transaction_consumption()
 {
    let h = harness("admission-existing-upgrade", false, "9.9.9").await;
    h.ensure_candidate().await;
    let install = PendingInstall::new();
    h.inner
        .update_service()
        .configure_update_install(install.clone());
    let before_upgrade = h.snapshot().await;
    assert_eq!(before_upgrade["candidate"]["version"], "9.9.9");

    let upgrade = h
        .inner
        .begin_operation(NewOperation::upgrade(
            "升级 dsh",
            "正在安装 @deepseek-ai/dsh@1.2.3…",
        ))
        .expect("空闲时应能登记升级");
    let status_before = h.inner.status();
    let registry_before = h.inner.lifecycle.registry().snapshot();
    assert_eq!(registry_before.len(), 1);
    assert_eq!(registry_before[0].kind, OperationKind::Upgrade);
    assert!(h.inner.lifecycle.registry().is_upgrading());
    let expected_message = "DSH 升级「升级 dsh」正在进行，完成或取消后才能更新启动器。";

    let snap = h.snapshot().await;
    assert_blocked_reason(&snap, "blocked-op", expected_message);
    assert!(snap["progress"].is_null());
    assert!(snap["result"].is_null());
    assert_eq!(
        snap["candidate"], before_upgrade["candidate"],
        "只读快照不得改变候选"
    );

    let (status, error) = h
        .post("/api/launcher-update/start", &h.start_body().await)
        .await;
    assert_eq!(status, 409, "已有升级时启动更新应被拒绝：{error}");
    assert_eq!(
        error,
        json!({"code": "update_blocked", "error": expected_message}),
        "409 固定错误契约"
    );
    assert_eq!(install.request_count(), 0, "拒绝不得调用安装端口");
    assert!(h.inner.lifecycle.registry().is_upgrading());
    assert_eq!(
        h.inner.lifecycle.registry().snapshot(),
        registry_before,
        "拒绝不得改登记表"
    );
    let after = h.snapshot().await;
    assert!(after["progress"].is_null(), "拒绝不得创建更新进度: {after}");
    assert!(after["result"].is_null());
    assert!(
        !after.to_string().contains("upd-"),
        "拒绝不得消耗或外泄事务编号: {after}"
    );
    let status_after = h.inner.status();
    assert_eq!(status_after.state, status_before.state);
    assert_eq!(status_after.pid, status_before.pid);
    assert_eq!(status_after.error, status_before.error);
    assert_eq!(status_after.upgrading, status_before.upgrading);
    assert_eq!(status_after.upgrade, status_before.upgrade);

    // 只读快照与手动检查仍被允许。
    let checked_before = snap["check"]["lastCheckedAt"].clone();
    let (check_status, check_body) = h.post("/api/launcher-update/check", "").await;
    assert_eq!(
        check_status, 200,
        "升级操作期间只读检查仍应允许：{check_body}"
    );
    assert_eq!(
        check_body["check"]["inProgress"], true,
        "手动检查应被受理：{check_body}"
    );
    let version = h.spec.version.clone();
    h.wait_for(|s| {
        s["check"]["inProgress"] == false
            && s["check"]["lastCheckedAt"]
                .as_str()
                .is_some_and(|v| !v.is_empty())
            && s["candidate"]["version"] == version.as_str()
    })
    .await;
    let _ = checked_before;
    assert_eq!(install.request_count(), 0);
    assert_eq!(
        h.inner.lifecycle.registry().snapshot(),
        registry_before,
        "只读检查不得改登记表"
    );
    assert_eq!(h.inner.status().state, status_before.state);

    // 释放升级操作后不会自动启动更新；下一次显式调用才可登记。
    drop(upgrade);
    let released = h.snapshot().await;
    assert!(
        released["blockedReason"].is_null(),
        "释放后阻止原因应消失：{released}"
    );
    assert!(
        released["progress"].is_null(),
        "释放后不得自动启动更新：{released}"
    );
    assert_eq!(install.request_count(), 0);
    assert!(h.inner.lifecycle.registry().is_empty());

    let (status, started) = h
        .post("/api/launcher-update/start", &h.start_body().await)
        .await;
    assert_eq!(status, 200, "释放后显式启动应成功：{started}");
    let tx = started["progress"]["transactionId"]
        .as_str()
        .expect("应有事务编号")
        .to_string();
    assert!(
        tx.ends_with("-0001"),
        "拒绝不应消耗事务编号，首个成功事务应从 0001 开始：{tx}"
    );
    assert_progress(
        &started,
        &tx,
        "9.9.9",
        "starting",
        "正在准备启动器更新",
        None,
        Some(4096),
        true,
    );
    assert!(started["result"].is_null());
    let info = launcher_info(&h);
    assert_eq!(info.title, "更新启动器");
    assert_eq!(info.transaction_id.as_deref(), Some(tx.as_str()));
    assert_eq!(info.version.as_deref(), Some("9.9.9"));
    assert_eq!(info.phase.as_deref(), Some("starting"));
    assert_eq!(info.detail, "正在准备启动器更新");
    assert_eq!(info.completed, Some(0));
    assert_eq!(info.total, Some(4096));
    assert_eq!(info.cancellable, Some(true));
    wait_for_install_requests(&install, 1).await;
    install.complete(InstallOutcome::Success, "finished", "更新成功");
    h.wait_for(|s| {
        s["result"]["outcome"] == "success"
            && s["progress"].is_null()
            && s["blockedReason"].is_null()
    })
    .await;
    assert!(h.inner.lifecycle.registry().is_empty());
    assert_eq!(install.request_count(), 1);
}

#[tokio::test]
async fn existing_plugin_write_blocks_update_start_without_state_change_or_transaction_consumption()
{
    let h = harness("admission-existing-plugin-write", false, "9.9.9").await;
    h.ensure_candidate().await;
    let install = PendingInstall::new();
    h.inner
        .update_service()
        .configure_update_install(install.clone());
    let status_before = h.inner.status();

    let write = h
        .inner
        .begin_operation(NewOperation::plugin_write("安装插件", "正在写入插件文件"))
        .expect("空闲时应能登记插件写");
    let registry_before = h.inner.lifecycle.registry().snapshot();
    assert_eq!(registry_before.len(), 1);
    assert_eq!(registry_before[0].kind, OperationKind::PluginWrite);
    assert!(h.inner.lifecycle.registry().is_plugin_write_active());
    let expected_message = "插件写操作「安装插件」正在进行，完成或取消后才能更新启动器。";

    let snap = h.snapshot().await;
    assert_blocked_reason(&snap, "blocked-op", expected_message);
    assert!(snap["progress"].is_null());
    assert!(snap["result"].is_null());

    let (status, error) = h
        .post("/api/launcher-update/start", &h.start_body().await)
        .await;
    assert_eq!(status, 409, "已有插件写时启动更新应被拒绝：{error}");
    assert_eq!(
        error,
        json!({"code": "update_blocked", "error": expected_message})
    );
    assert_eq!(install.request_count(), 0, "拒绝不得调用安装端口");
    assert_eq!(
        h.inner.lifecycle.registry().snapshot(),
        registry_before,
        "拒绝不得改登记表"
    );
    let after = h.snapshot().await;
    assert!(after["progress"].is_null(), "拒绝不得创建更新进度: {after}");
    assert!(after["result"].is_null());
    assert!(
        !after.to_string().contains("upd-"),
        "拒绝不得消耗或外泄事务编号: {after}"
    );
    let status_after = h.inner.status();
    assert_eq!(status_after.state, status_before.state);
    assert_eq!(status_after.pid, status_before.pid);
    assert_eq!(status_after.error, status_before.error);
    assert!(!status_after.upgrading);
    assert_eq!(status_after.upgrade, status_before.upgrade);

    // 只读检查仍可，且不会放行启动。
    let (check_status, check_body) = h.post("/api/launcher-update/check", "").await;
    assert_eq!(
        check_status, 200,
        "插件写期间只读检查仍应允许：{check_body}"
    );
    assert_eq!(
        check_body["check"]["inProgress"], true,
        "手动检查应被受理：{check_body}"
    );
    let version = h.spec.version.clone();
    h.wait_for(|s| {
        s["check"]["inProgress"] == false && s["candidate"]["version"] == version.as_str()
    })
    .await;
    assert_eq!(install.request_count(), 0);
    assert_eq!(h.inner.lifecycle.registry().snapshot(), registry_before);
    assert_blocked_reason(&h.snapshot().await, "blocked-op", expected_message);

    drop(write);
    let released = h.snapshot().await;
    assert!(released["blockedReason"].is_null());
    assert!(
        released["progress"].is_null(),
        "释放后不得自动启动更新：{released}"
    );
    assert_eq!(install.request_count(), 0);

    // 显式启动占用编号 0001。
    let (status, started) = h
        .post("/api/launcher-update/start", &h.start_body().await)
        .await;
    assert_eq!(status, 200, "释放后显式启动应成功：{started}");
    let tx = started["progress"]["transactionId"]
        .as_str()
        .expect("应有事务编号")
        .to_string();
    assert!(tx.ends_with("-0001"), "拒绝不应消耗事务编号：{tx}");
    wait_for_install_requests(&install, 1).await;

    let cancelled = h
        .inner
        .update_service()
        .cancel_install(&tx, "测试取消")
        .expect("取消应成功");
    assert!(cancelled.progress.is_none());
    let result = cancelled.result.as_ref().expect("取消后应有终态结果");
    assert_eq!(result.outcome, InstallOutcome::Cancelled);
    assert_eq!(result.phase, "cancelled");
    assert_eq!(result.message, "测试取消");
    assert_eq!(result.transaction_id, tx);
    assert_eq!(result.version, "9.9.9");
    h.wait_for(|s| {
        s["result"]["outcome"] == "cancelled"
            && s["progress"].is_null()
            && s["blockedReason"].is_null()
    })
    .await;
    assert!(h.inner.lifecycle.registry().is_empty());
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert!(
        h.inner.lifecycle.registry().is_empty(),
        "取消后不得自动重启或重新登记"
    );
    assert_eq!(install.request_count(), 1);

    // 旧事务编号已结束：再次携带旧 tx 必须是固定 409，且不调用安装端口。
    let old_tx_body = json!({"version": "9.9.9", "transactionId": tx}).to_string();
    let (status, error) = h.post("/api/launcher-update/start", &old_tx_body).await;
    assert_eq!(status, 409, "已取消旧事务应被拒绝：{error}");
    assert_eq!(
        error,
        json!({"code": "transaction_stale", "error": MSG_TX_ENDED})
    );
    assert_eq!(install.request_count(), 1);
    let snap = h.snapshot().await;
    assert!(snap["progress"].is_null());
    assert_eq!(snap["result"]["outcome"], "cancelled");
}

#[tokio::test]
async fn real_start_upgrade_blocks_update_start_and_no_state_or_transaction_is_consumed() {
    let _serial = ENV_LOCK.lock().await;
    let mut env = EnvRestore::default();
    let npm = repo_root()
        .join("tests")
        .join("fake-npm")
        .join(if cfg!(windows) {
            "npm.cmd"
        } else {
            "fake-npm.mjs"
        });
    env.set("DSH_LAUNCHER_NPM", &npm);
    env.set("FAKE_NPM_DELAY_MS", "1500");
    env.set("FAKE_NPM_FAIL", "0");
    let dsh = fake_dsh_entry();
    let dsh_path = dsh.to_string_lossy().into_owned();
    let h = harness_with_dsh(
        "admission-real-upgrade",
        false,
        "9.9.9",
        Some(dsh_path.as_str()),
    )
    .await;
    h.ensure_candidate().await;
    let install = PendingInstall::new();
    h.inner
        .update_service()
        .configure_update_install(install.clone());

    start_upgrade(&h.inner, "1.2.3".to_string(), false).expect("真实 start_upgrade 应被受理");
    let registry_before = h.inner.lifecycle.registry().snapshot();
    assert_eq!(
        registry_before.len(),
        1,
        "应登记真实升级操作：{registry_before:?}"
    );
    assert_eq!(registry_before[0].kind, OperationKind::Upgrade);
    assert_eq!(registry_before[0].title, "升级 dsh");
    assert!(h.inner.lifecycle.registry().is_upgrading());
    assert!(h.inner.status().upgrading, "真实升级应置 upgrading");
    let expected_message = "DSH 升级「升级 dsh」正在进行，完成或取消后才能更新启动器。";
    let snap = h.snapshot().await;
    assert_blocked_reason(&snap, "blocked-op", expected_message);
    assert!(snap["progress"].is_null());
    assert!(snap["result"].is_null());

    let (status, error) = h
        .post("/api/launcher-update/start", &h.start_body().await)
        .await;
    assert_eq!(status, 409, "真实升级期间启动更新应被拒绝：{error}");
    assert_eq!(
        error,
        json!({"code": "update_blocked", "error": expected_message})
    );
    assert_eq!(install.request_count(), 0, "拒绝不得调用安装端口");
    assert!(h.inner.lifecycle.registry().is_upgrading());
    assert_eq!(
        h.inner.lifecycle.registry().snapshot(),
        registry_before,
        "拒绝不得改登记表"
    );
    let after = h.snapshot().await;
    assert!(after["progress"].is_null(), "拒绝不得创建更新进度: {after}");
    assert!(after["result"].is_null());
    assert!(
        !after.to_string().contains("upd-"),
        "拒绝不得消耗事务编号: {after}"
    );

    // 等待真实 fake-npm 升级任务收尾（不重启 dsh）。
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    while h.inner.lifecycle.registry().is_upgrading() || h.inner.upgrade_status().running {
        if tokio::time::Instant::now() >= deadline {
            panic!("等待真实升级任务收尾超时：{:?}", h.inner.upgrade_status());
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let finished = h.inner.upgrade_status();
    assert_eq!(
        finished.phase, "done",
        "fake-npm 升级应成功结束：{finished:?}"
    );
    assert!(!finished.running);
    assert!(
        h.inner.lifecycle.registry().is_empty(),
        "升级结束后登记应释放"
    );
    let released = h.snapshot().await;
    assert!(released["blockedReason"].is_null());
    assert!(
        released["progress"].is_null(),
        "升级结束不得自动启动更新：{released}"
    );
    assert_eq!(install.request_count(), 0);

    let (status, started) = h
        .post("/api/launcher-update/start", &h.start_body().await)
        .await;
    assert_eq!(status, 200, "真实升级结束后显式启动更新应成功：{started}");
    let tx = started["progress"]["transactionId"]
        .as_str()
        .expect("应有事务编号")
        .to_string();
    assert!(tx.ends_with("-0001"), "被拒绝的启动不得消耗事务编号：{tx}");
    wait_for_install_requests(&install, 1).await;
    install.complete(InstallOutcome::Success, "finished", "更新成功");
    h.wait_for(|s| {
        s["result"]["outcome"] == "success"
            && s["progress"].is_null()
            && s["blockedReason"].is_null()
    })
    .await;
    assert!(h.inner.lifecycle.registry().is_empty());
    assert_eq!(install.request_count(), 1);
}
#[tokio::test]
async fn registered_launcher_update_blocks_new_dsh_operations_and_process_control_without_changing_runtime_state()
 {
    let h = harness("admission-process-controls", false, "9.9.9").await;
    h.ensure_candidate().await;
    let install = PendingInstall::new();
    h.inner
        .update_service()
        .configure_update_install(install.clone());

    let (status, started) = h
        .post("/api/launcher-update/start", &h.start_body().await)
        .await;
    assert_eq!(status, 200, "登记启动器更新应成功：{started}");
    let tx = started["progress"]["transactionId"]
        .as_str()
        .expect("应有事务编号")
        .to_string();
    wait_for_install_requests(&install, 1).await;
    let info_before = launcher_info(&h);
    assert_eq!(info_before.transaction_id.as_deref(), Some(tx.as_str()));
    assert_eq!(install.requests.lock().unwrap()[0].transaction_id, tx);
    let status_before = h.inner.status();
    let upgrade_before = h.inner.upgrade_status();
    assert_eq!(status_before.state, RunState::Stopped);
    assert_eq!(status_before.pid, None);
    assert_eq!(status_before.error, None);
    assert!(!status_before.upgrading);
    assert!(!h.inner.lifecycle.registry().is_upgrading());
    assert!(!h.inner.lifecycle.registry().is_plugin_write_active());
    let registry_before = h.inner.lifecycle.registry().snapshot();
    assert_eq!(registry_before.len(), 1);
    assert_eq!(registry_before[0].kind, OperationKind::LauncherUpdate);

    // 1) 新的 DSH 升级/插件写全部被拒（Inner 与协调器两条入口）。
    let err = expect_register_error(
        h.inner
            .begin_operation(NewOperation::upgrade("升级 dsh", "不应登记")),
        "启动器更新期间 Inner 升级",
    );
    assert_eq!(err, RegisterError::LauncherUpdateActive);
    let err = expect_register_error(
        h.inner
            .begin_operation(NewOperation::plugin_write("安装插件", "不应登记")),
        "启动器更新期间 Inner 插件写",
    );
    assert_eq!(err, RegisterError::LauncherUpdateActive);
    let err = expect_register_error(
        h.inner
            .lifecycle
            .begin_operation(NewOperation::upgrade("升级 dsh", "不应登记")),
        "启动器更新期间协调器升级",
    );
    assert_eq!(err, RegisterError::LauncherUpdateActive);
    assert_eq!(err.http_status(), 409);
    assert_eq!(err.message(), MSG_UPGRADE_WRITE_ACTIVE);
    let err = expect_register_error(
        h.inner
            .lifecycle
            .begin_operation_scoped(NewOperation::plugin_write("安装插件", "不应登记")),
        "启动器更新期间协调器 scoped 插件写",
    );
    assert_eq!(err, RegisterError::LauncherUpdateActive);
    assert_eq!(err.message(), MSG_UPGRADE_WRITE_ACTIVE);

    // 2) 进程控制许可被拒；所有进程入口同样被拒且不改运行状态/error。
    let err = expect_register_error(
        h.inner.lifecycle.acquire_process_control(),
        "启动器更新期间进程控制许可",
    );
    assert_eq!(err, RegisterError::LauncherUpdateActive);
    let start_err = h
        .inner
        .start_process()
        .expect_err("活动启动器更新期间不得启动进程");
    assert_eq!(start_err.code, 409);
    assert_eq!(start_err.message, MSG_UPGRADE_WRITE_ACTIVE);
    let stop_err = h
        .inner
        .stop_process_request()
        .await
        .expect_err("活动启动器更新期间不得停止进程");
    assert_eq!(stop_err.code, 409);
    assert_eq!(stop_err.message, MSG_UPGRADE_WRITE_ACTIVE);
    let restart_err = h
        .inner
        .restart_process()
        .await
        .expect_err("活动启动器更新期间不得重启进程");
    assert_eq!(restart_err.code, 409);
    assert_eq!(restart_err.message, MSG_UPGRADE_WRITE_ACTIVE);
    let stopped = h.inner.stop_process().await;
    assert_eq!(stopped.state, RunState::Stopped);
    assert_eq!(stopped.pid, None);
    assert_eq!(stopped.error, None);

    assert_eq!(
        h.inner.status(),
        status_before,
        "被拒的进程控制不得改变运行状态/error"
    );
    assert_eq!(h.inner.upgrade_status(), upgrade_before);
    assert_eq!(
        h.inner.lifecycle.registry().snapshot(),
        registry_before,
        "被拒登记不得改变登记表"
    );
    assert_eq!(install.request_count(), 1);

    // 3) 只读接口仍可用且不改变状态。
    let (code, raw) = http_raw(h.port, "GET", "/api/status", &[], None).await;
    assert_eq!(code, 200, "只读 /api/status 应可读：{raw}");
    let status_json = parse_json(&raw);
    assert_eq!(status_json["state"], "stopped");
    assert_eq!(status_json["pid"], Value::Null);
    assert_eq!(status_json["error"], Value::Null);
    assert_eq!(status_json["upgrading"], false);
    let (code, raw) = http_raw(h.port, "GET", "/api/upgrade/status", &[], None).await;
    assert_eq!(code, 200, "只读 /api/upgrade/status 应可读：{raw}");
    let _ = parse_json(&raw);
    let snap = h.snapshot().await;
    assert_blocked_reason(&snap, "blocked-op", MSG_UPDATE_ACTIVE);
    assert_eq!(snap["progress"]["transactionId"], tx.as_str());
    assert_eq!(h.inner.status(), status_before, "只读接口不得改变运行状态");
    assert_eq!(h.inner.lifecycle.registry().snapshot(), registry_before);
    assert_eq!(install.request_count(), 1);

    // 4) 取消释放后不自动重试任何被拒操作，运行状态保持原样。
    let cancelled = h
        .inner
        .update_service()
        .cancel_install(&tx, "测试取消")
        .expect("取消应成功");
    assert!(cancelled.progress.is_none());
    assert_eq!(
        cancelled.result.as_ref().expect("终态结果").outcome,
        InstallOutcome::Cancelled
    );
    h.wait_for(|s| {
        s["progress"].is_null()
            && s["blockedReason"].is_null()
            && s["result"]["outcome"] == "cancelled"
    })
    .await;
    assert!(h.inner.lifecycle.registry().is_empty());
    assert_eq!(install.request_count(), 1);
    assert_eq!(h.inner.status(), status_before);
    assert_eq!(h.inner.upgrade_status(), upgrade_before);
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert!(
        h.inner.lifecycle.registry().is_empty(),
        "取消后不得自动登记被拒操作"
    );
    assert_eq!(install.request_count(), 1, "取消后不得自动重试");
    assert_eq!(h.inner.status(), status_before);

    // 5) 显式调用才恢复：升级登记与进程控制许可重新可用。
    let upgrade_after = h
        .inner
        .begin_operation(NewOperation::upgrade("升级 dsh", "取消后显式开始"))
        .expect("取消后应允许新的升级登记");
    assert!(h.inner.lifecycle.registry().is_upgrading());
    drop(upgrade_after);
    assert!(h.inner.lifecycle.registry().is_empty());
    let permit = h
        .inner
        .lifecycle
        .acquire_process_control()
        .expect("取消后应允许获取进程控制许可");
    drop(permit);
}

#[tokio::test]
async fn lifecycle_phases_block_update_start_with_fixed_reason_and_no_hidden_queue() {
    // (a) ClosePrompt：关闭确认框等待处理。
    {
        let h = harness("admission-phase-close-prompt", false, "9.9.9").await;
        h.ensure_candidate().await;
        let install = PendingInstall::new();
        h.inner
            .update_service()
            .configure_update_install(install.clone());
        let prompt_id = match h.inner.request_main_close(MainCloseAction::Ask) {
            MainCloseOutcome::Prompt { prompt_id, created } => {
                assert!(created, "首次关闭应新建确认框");
                prompt_id
            }
            other => panic!("期望关闭确认框，得到：{other:?}"),
        };
        assert_eq!(h.inner.lifecycle.phase(), LifecyclePhase::ClosePrompt);
        let snap = h.snapshot().await;
        assert_blocked_reason(&snap, "lifecycle", MSG_CLOSE_PROMPT);
        assert!(snap["progress"].is_null());
        let (status, error) = h
            .post("/api/launcher-update/start", &h.start_body().await)
            .await;
        assert_eq!(status, 409, "ClosePrompt 期间应拒绝启动：{error}");
        assert_eq!(
            error,
            json!({"code": "update_blocked", "error": MSG_CLOSE_PROMPT})
        );
        assert_eq!(install.request_count(), 0, "拒绝不得调用安装端口");
        assert!(h.inner.lifecycle.registry().is_empty());
        assert!(h.snapshot().await["progress"].is_null());

        let outcome = h
            .inner
            .lifecycle
            .close_response(&prompt_id, CloseAction::Cancel, false, || Ok(()))
            .expect("取消关闭确认框应成功");
        assert_eq!(outcome, CloseOutcome::Cancelled);
        assert_eq!(h.inner.lifecycle.phase(), LifecyclePhase::Normal);
        let released = h.snapshot().await;
        assert!(
            released["blockedReason"].is_null(),
            "取消确认框后阻止原因应消失：{released}"
        );
        assert!(
            released["progress"].is_null(),
            "取消后不得自动排队启动更新：{released}"
        );
        assert_eq!(
            install.request_count(),
            0,
            "关闭确认期间被拒的启动不得自动重试"
        );
        assert!(h.inner.lifecycle.registry().is_empty());

        let (status, started) = h
            .post("/api/launcher-update/start", &h.start_body().await)
            .await;
        assert_eq!(status, 200, "关闭确认取消后显式启动应成功：{started}");
        let tx = started["progress"]["transactionId"]
            .as_str()
            .expect("应有事务编号")
            .to_string();
        assert!(tx.ends_with("-0001"), "被拒启动不得消耗事务编号：{tx}");
        wait_for_install_requests(&install, 1).await;
        install.complete(InstallOutcome::Success, "finished", "更新成功");
        h.wait_for(|s| {
            s["result"]["outcome"] == "success"
                && s["progress"].is_null()
                && s["blockedReason"].is_null()
        })
        .await;
        assert!(h.inner.lifecycle.registry().is_empty());
    }

    // (b) GuardPending：待确认退出守卫优先于已有操作原因；取消守卫后已有操作继续阻止。
    {
        let h = harness("admission-phase-guard-pending", false, "9.9.9").await;
        h.ensure_candidate().await;
        let install = PendingInstall::new();
        h.inner
            .update_service()
            .configure_update_install(install.clone());
        let placeholder = h
            .inner
            .begin_operation(NewOperation::plugin_write("占位写", "等待退出确认"))
            .expect("应可登记占位插件写");
        let guard_id = match h.inner.try_admit_exit(ExitSource::Tray) {
            ExitAdmission::GuardPending { guard_id, created } => {
                assert!(created, "应有新退出守卫");
                guard_id
            }
            other => panic!("期望 GuardPending，得到：{other:?}"),
        };
        assert_eq!(h.inner.lifecycle.phase(), LifecyclePhase::GuardPending);
        let snap = h.snapshot().await;
        assert_blocked_reason(&snap, "lifecycle", MSG_GUARD);
        assert!(snap["progress"].is_null());
        let (status, error) = h
            .post("/api/launcher-update/start", &h.start_body().await)
            .await;
        assert_eq!(status, 409, "GuardPending 期间应拒绝启动：{error}");
        assert_eq!(error, json!({"code": "update_blocked", "error": MSG_GUARD}));
        assert_eq!(install.request_count(), 0);
        let entries = h.inner.lifecycle.registry().snapshot();
        assert_eq!(entries.len(), 1, "拒绝不得入队新操作：{entries:?}");
        assert_eq!(entries[0].kind, OperationKind::PluginWrite);
        assert!(h.snapshot().await["progress"].is_null());

        h.inner.cancel_guard(&guard_id).expect("取消退出守卫应成功");
        assert_eq!(h.inner.lifecycle.phase(), LifecyclePhase::Normal);
        let after_guard = h.snapshot().await;
        assert_blocked_reason(
            &after_guard,
            "blocked-op",
            "插件写操作「占位写」正在进行，完成或取消后才能更新启动器。",
        );
        let (status, error) = h
            .post("/api/launcher-update/start", &h.start_body().await)
            .await;
        assert_eq!(status, 409, "取消退出守卫后仍被占位写阻止：{error}");
        assert_eq!(error["code"], "update_blocked");
        assert_eq!(
            error["error"],
            "插件写操作「占位写」正在进行，完成或取消后才能更新启动器。"
        );
        assert_eq!(install.request_count(), 0);

        drop(placeholder);
        let released = h.snapshot().await;
        assert!(
            released["blockedReason"].is_null(),
            "占位写释放后阻止原因应消失：{released}"
        );
        assert!(
            released["progress"].is_null(),
            "释放后不得自动启动更新：{released}"
        );
        assert_eq!(install.request_count(), 0);
        assert!(h.inner.lifecycle.registry().is_empty());

        let (status, started) = h
            .post("/api/launcher-update/start", &h.start_body().await)
            .await;
        assert_eq!(status, 200, "全部释放后显式启动应成功：{started}");
        let tx = started["progress"]["transactionId"]
            .as_str()
            .expect("应有事务编号")
            .to_string();
        assert!(tx.ends_with("-0001"), "被拒启动不得消耗事务编号：{tx}");
        wait_for_install_requests(&install, 1).await;
        install.complete(InstallOutcome::Success, "finished", "更新成功");
        h.wait_for(|s| {
            s["result"]["outcome"] == "success"
                && s["progress"].is_null()
                && s["blockedReason"].is_null()
        })
        .await;
        assert!(h.inner.lifecycle.registry().is_empty());
    }

    // (c) Finalizing：已确认退出、正在收尾；中止后不自动启动此前被拒的更新。
    {
        let h = harness("admission-phase-finalizing", false, "9.9.9").await;
        h.ensure_candidate().await;
        let install = PendingInstall::new();
        h.inner
            .update_service()
            .configure_update_install(install.clone());
        let admission = h.inner.try_admit_exit(ExitSource::Tray);
        assert_eq!(
            admission,
            ExitAdmission::Finalizing,
            "无活动操作时应直接进入收尾"
        );
        assert_eq!(h.inner.lifecycle.phase(), LifecyclePhase::Finalizing);
        let snap = h.snapshot().await;
        assert_blocked_reason(&snap, "lifecycle", MSG_FINALIZING);
        assert!(snap["progress"].is_null());
        let (status, error) = h
            .post("/api/launcher-update/start", &h.start_body().await)
            .await;
        assert_eq!(status, 409, "Finalizing 期间应拒绝启动：{error}");
        assert_eq!(
            error,
            json!({"code": "update_blocked", "error": MSG_FINALIZING})
        );
        let err = expect_register_error(
            h.inner
                .begin_operation(NewOperation::upgrade("升级 dsh", "不应登记")),
            "Finalizing 期间登记升级",
        );
        assert_eq!(err, RegisterError::Finalizing);
        assert_eq!(install.request_count(), 0);
        assert!(h.inner.lifecycle.registry().is_empty());
        assert!(h.snapshot().await["progress"].is_null());

        h.inner.abort_finalizing().expect("中止退出收尾应成功");
        assert_eq!(h.inner.lifecycle.phase(), LifecyclePhase::Normal);
        let released = h.snapshot().await;
        assert!(
            released["blockedReason"].is_null(),
            "中止收尾后阻止原因应消失：{released}"
        );
        assert!(
            released["progress"].is_null(),
            "中止收尾后不得自动启动更新：{released}"
        );
        assert_eq!(
            install.request_count(),
            0,
            "Finalizing 期间被拒的启动不得自动重试"
        );
        assert!(h.inner.lifecycle.registry().is_empty());

        let (status, started) = h
            .post("/api/launcher-update/start", &h.start_body().await)
            .await;
        assert_eq!(status, 200, "中止收尾后显式启动应成功：{started}");
        let tx = started["progress"]["transactionId"]
            .as_str()
            .expect("应有事务编号")
            .to_string();
        assert!(tx.ends_with("-0001"), "被拒启动不得消耗事务编号：{tx}");
        wait_for_install_requests(&install, 1).await;
        install.complete(InstallOutcome::Success, "finished", "更新成功");
        h.wait_for(|s| {
            s["result"]["outcome"] == "success"
                && s["progress"].is_null()
                && s["blockedReason"].is_null()
        })
        .await;
        assert!(h.inner.lifecycle.registry().is_empty());
    }

    // (d) Exited：退出后固定原因拒绝，且不产生登记/进度/事务。
    {
        let h = harness("admission-phase-exited", false, "9.9.9").await;
        h.ensure_candidate().await;
        let install = PendingInstall::new();
        h.inner
            .update_service()
            .configure_update_install(install.clone());
        assert_eq!(
            h.inner.try_admit_exit(ExitSource::Tray),
            ExitAdmission::Finalizing
        );
        assert!(h.inner.mark_exited(), "首次标记退出应成功");
        assert_eq!(h.inner.lifecycle.phase(), LifecyclePhase::Exited);
        let snap = h.snapshot().await;
        assert_blocked_reason(&snap, "lifecycle", MSG_EXITED);
        assert!(snap["progress"].is_null());
        let (status, error) = h
            .post("/api/launcher-update/start", &h.start_body().await)
            .await;
        assert_eq!(status, 409, "Exited 期间应拒绝启动：{error}");
        assert_eq!(
            error,
            json!({"code": "update_blocked", "error": MSG_EXITED})
        );
        assert_eq!(install.request_count(), 0);
        let after = h.snapshot().await;
        assert!(
            after["progress"].is_null(),
            "Exited 拒绝不得创建进度：{after}"
        );
        assert!(
            after["result"].is_null(),
            "Exited 拒绝不得创建终态结果：{after}"
        );
        assert!(
            !after.to_string().contains("upd-"),
            "Exited 拒绝不得消耗事务编号：{after}"
        );
        assert!(h.inner.lifecycle.registry().is_empty());
    }
}
#[tokio::test]
async fn transaction_conflicts_and_terminal_outcomes_release_without_double_start_or_auto_retry() {
    let h = harness("admission-transaction", false, "9.9.9").await;
    h.ensure_candidate().await;
    let install = PendingInstall::new();
    h.inner
        .update_service()
        .configure_update_install(install.clone());
    let (status, started) = h
        .post("/api/launcher-update/start", &h.start_body().await)
        .await;
    assert_eq!(status, 200, "启动更新应成功：{started}");
    let tx1 = started["progress"]["transactionId"]
        .as_str()
        .expect("应有事务编号")
        .to_string();
    assert!(tx1.ends_with("-0001"), "首个事务编号应以 0001 结尾：{tx1}");
    assert_progress(
        &started,
        &tx1,
        "9.9.9",
        "starting",
        "正在准备启动器更新",
        None,
        Some(4096),
        true,
    );
    assert!(started["result"].is_null());
    wait_for_install_requests(&install, 1).await;

    let snap = h.snapshot().await;
    assert_blocked_reason(&snap, "blocked-op", MSG_UPDATE_ACTIVE);
    assert_progress(
        &snap,
        &tx1,
        "9.9.9",
        "starting",
        "正在准备启动器更新",
        None,
        Some(4096),
        true,
    );
    let registry_before = h.inner.lifecycle.registry().snapshot();
    assert_eq!(registry_before.len(), 1);
    let id_before = registry_before[0].id.clone();

    // 同版本无 tx：幂等返回当前进度，不二启、不换编号。
    let (status, same) = h
        .post("/api/launcher-update/start", &h.start_body().await)
        .await;
    assert_eq!(status, 200, "同版本重复启动应幂等：{same}");
    assert_eq!(
        same["progress"], snap["progress"],
        "幂等响应应携带同一事务进度"
    );
    assert!(same["result"].is_null());
    assert_eq!(install.request_count(), 1, "幂等不得第二次调用安装端口");
    let entries = h.inner.lifecycle.registry().snapshot();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].id, id_before, "幂等不得更换操作 id");
    assert_eq!(h.snapshot().await["progress"], snap["progress"]);

    // 同版本带正确 tx：幂等。
    let body = json!({"version": "9.9.9", "transactionId": tx1}).to_string();
    let (status, same_tx) = h.post("/api/launcher-update/start", &body).await;
    assert_eq!(status, 200, "同事务重复启动应幂等：{same_tx}");
    assert_eq!(same_tx["progress"], snap["progress"]);
    assert_eq!(install.request_count(), 1);

    // 不同版本 → 409 candidate_stale；错 tx → 409 transaction_stale；均不改状态。
    let (status, error) = h
        .post(
            "/api/launcher-update/start",
            &json!({"version": "8.8.8"}).to_string(),
        )
        .await;
    assert_eq!(status, 409, "不同版本应被拒绝：{error}");
    assert_eq!(
        error,
        json!({"code": "candidate_stale", "error": MSG_CANDIDATE_ACTIVE})
    );
    let wrong = json!({"version": "9.9.9", "transactionId": "upd-wrong-9999"}).to_string();
    let (status, error) = h.post("/api/launcher-update/start", &wrong).await;
    assert_eq!(status, 409, "错误事务编号应被拒绝：{error}");
    assert_eq!(
        error,
        json!({"code": "transaction_stale", "error": MSG_TX_STALE})
    );
    assert_eq!(install.request_count(), 1, "拒绝不得调用安装端口");
    assert_eq!(
        h.inner.lifecycle.registry().snapshot(),
        registry_before,
        "拒绝不得改登记表"
    );
    let unchanged = h.snapshot().await;
    assert_progress(
        &unchanged,
        &tx1,
        "9.9.9",
        "starting",
        "正在准备启动器更新",
        None,
        Some(4096),
        true,
    );
    assert!(unchanged["result"].is_null());

    // 成功终态：释放登记，不自动重试。
    install.complete(InstallOutcome::Success, "finished", "更新成功");
    let finished = h
        .wait_for(|s| {
            s["result"]["outcome"] == "success"
                && s["progress"].is_null()
                && s["blockedReason"].is_null()
                && s["result"]["transactionId"] == tx1.as_str()
        })
        .await;
    assert!(h.inner.lifecycle.registry().is_empty());
    assert_eq!(finished["result"]["version"], "9.9.9");
    assert_eq!(finished["result"]["phase"], "finished");
    assert_eq!(finished["result"]["message"], "更新成功");
    assert_eq!(install.request_count(), 1);

    // 成功后：同版本无 tx、同 tx 均幂等；错 tx / 其它版本+旧 tx 409。
    let (status, again) = h
        .post("/api/launcher-update/start", &h.start_body().await)
        .await;
    assert_eq!(status, 200, "成功后同版本重复启动应幂等：{again}");
    assert_eq!(again["result"], finished["result"]);
    assert!(again["progress"].is_null());
    assert_eq!(install.request_count(), 1);
    let (status, again_tx) = h.post("/api/launcher-update/start", &body).await;
    assert_eq!(status, 200, "成功后携带原 tx 应幂等：{again_tx}");
    assert_eq!(again_tx["result"], finished["result"]);
    let (status, error) = h.post("/api/launcher-update/start", &wrong).await;
    assert_eq!(status, 409, "终态后错 tx 应被拒绝：{error}");
    assert_eq!(
        error,
        json!({"code": "transaction_stale", "error": MSG_TX_STALE})
    );
    let old_other = json!({"version": "8.8.8", "transactionId": tx1}).to_string();
    // 版本与终态记录不匹配的旧 tx 走“事务编号已过期”分支（该分支在候选版本比较之前）。
    let (status, error) = h.post("/api/launcher-update/start", &old_other).await;
    assert_eq!(status, 409, "终态后旧 tx 不应再被接受：{error}");
    assert_eq!(
        error,
        json!({"code": "transaction_stale", "error": MSG_TX_STALE})
    );
    assert_eq!(
        install.request_count(),
        1,
        "终态后旧 tx 拒绝不得调用安装端口"
    );
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_eq!(install.request_count(), 1, "成功终态后不得自动重启");
    assert!(h.inner.lifecycle.registry().is_empty());
    assert_eq!(h.snapshot().await["result"], finished["result"]);

    // 取消释放后显式重启占用新编号；失败终态释放且不自动重试。
    let h2 = harness("admission-transaction-cancel", false, "9.9.9").await;
    h2.ensure_candidate().await;
    let install2 = PendingInstall::new();
    h2.inner
        .update_service()
        .configure_update_install(install2.clone());
    let (status, started2) = h2
        .post("/api/launcher-update/start", &h2.start_body().await)
        .await;
    assert_eq!(status, 200, "启动更新应成功：{started2}");
    let tx2 = started2["progress"]["transactionId"]
        .as_str()
        .expect("应有事务编号")
        .to_string();
    assert!(tx2.ends_with("-0001"), "{tx2}");
    wait_for_install_requests(&install2, 1).await;
    let old_id = launcher_info(&h2).id;
    let cancelled = h2
        .inner
        .update_service()
        .cancel_install(&tx2, "用户取消")
        .expect("取消应成功");
    assert_eq!(
        cancelled.result.as_ref().expect("终态").outcome,
        InstallOutcome::Cancelled
    );
    h2.wait_for(|s| {
        s["result"]["outcome"] == "cancelled"
            && s["progress"].is_null()
            && s["blockedReason"].is_null()
    })
    .await;
    assert!(h2.inner.lifecycle.registry().is_empty());
    let old_tx = json!({"version": "9.9.9", "transactionId": tx2}).to_string();
    let (status, error) = h2.post("/api/launcher-update/start", &old_tx).await;
    assert_eq!(status, 409, "取消后旧 tx 应被拒绝：{error}");
    assert_eq!(
        error,
        json!({"code": "transaction_stale", "error": MSG_TX_ENDED})
    );
    assert_eq!(install2.request_count(), 1);
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_eq!(install2.request_count(), 1, "取消后不得自动重启");
    assert!(h2.inner.lifecycle.registry().is_empty());

    let (status, restarted) = h2
        .post("/api/launcher-update/start", &h2.start_body().await)
        .await;
    assert_eq!(status, 200, "取消后显式重新启动应成功：{restarted}");
    let tx3 = restarted["progress"]["transactionId"]
        .as_str()
        .expect("应有事务编号")
        .to_string();
    assert!(
        tx3.ends_with("-0002"),
        "取消释放后下次显式启动应消耗新编号：{tx3}（旧 {tx2}）"
    );
    assert_ne!(tx3, tx2);
    assert_progress(
        &restarted,
        &tx3,
        "9.9.9",
        "starting",
        "正在准备启动器更新",
        None,
        Some(4096),
        true,
    );
    assert!(restarted["result"].is_null());
    let new_info = launcher_info(&h2);
    assert_ne!(new_info.id, old_id, "重新启动必须使用新的操作 id");
    assert_eq!(new_info.transaction_id.as_deref(), Some(tx3.as_str()));
    wait_for_install_requests(&install2, 2).await;
    install2.complete(InstallOutcome::Failed, "failed", "安装失败");
    let failed = h2
        .wait_for(|s| {
            s["result"]["outcome"] == "failed"
                && s["progress"].is_null()
                && s["blockedReason"].is_null()
                && s["result"]["transactionId"] == tx3.as_str()
        })
        .await;
    assert_eq!(failed["result"]["phase"], "failed");
    assert_eq!(failed["result"]["message"], "安装失败");
    assert!(h2.inner.lifecycle.registry().is_empty());
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_eq!(install2.request_count(), 2, "失败终态后不得自动重试");
    assert!(h2.inner.lifecycle.registry().is_empty());
}

#[tokio::test]
async fn install_progress_mirrors_service_view_and_registry_then_rejects_stale_and_terminal() {
    let h = harness("admission-progress", false, "9.9.9").await;
    h.ensure_candidate().await;
    let install = PendingInstall::new();
    h.inner
        .update_service()
        .configure_update_install(install.clone());

    // 未开始：不存在的事务 → 409 transaction_stale，不创建登记。
    let before_start = expect_action_error(
        h.inner.update_service().update_install_progress(
            "upd-00000000-0001",
            "downloading",
            "未开始",
            Some(0),
            Some(4096),
            true,
        ),
        "未开始更新时推进进度",
    );
    assert_action_error(&before_start, 409, "transaction_stale", MSG_TX_MISSING);
    assert!(h.inner.lifecycle.registry().is_empty());
    assert!(h.snapshot().await["progress"].is_null());

    // 实际生产入口登记（Inner::start_launcher_update）。
    let started = h
        .inner
        .start_launcher_update("9.9.9", None)
        .expect("启动更新应成功");
    let view = started.progress.as_ref().expect("启动后应有进度视图");
    let tx1 = view.transaction_id.clone();
    assert!(tx1.ends_with("-0001"), "{tx1}");
    assert_eq!(view.version, "9.9.9");
    assert_eq!(view.phase, "starting");
    assert_eq!(view.detail, "正在准备启动器更新");
    assert_eq!(view.completed, None);
    assert_eq!(view.total, Some(4096));
    assert!(view.cancellable);
    assert!(started.result.is_none());
    assert!(started.blocked_reason.is_none());
    let info = launcher_info(&h);
    assert_eq!(info.title, "更新启动器");
    assert_eq!(info.transaction_id.as_deref(), Some(tx1.as_str()));
    assert_eq!(info.version.as_deref(), Some("9.9.9"));
    assert_eq!(info.phase.as_deref(), Some("starting"));
    assert_eq!(info.detail, "正在准备启动器更新");
    assert_eq!(info.completed, Some(0));
    assert_eq!(info.total, Some(4096));
    assert_eq!(info.cancellable, Some(true));
    assert_eq!(info.status, OperationStatus::Running);
    wait_for_install_requests(&install, 1).await;
    let snapshot_before = h.snapshot().await;

    // 错误事务编号 → 409，视图/登记不变。
    let err = expect_action_error(
        h.inner.update_service().update_install_progress(
            "upd-wrong-9999",
            "downloading",
            "不应生效",
            Some(1),
            Some(4096),
            true,
        ),
        "错误事务编号推进进度",
    );
    assert_action_error(&err, 409, "transaction_stale", MSG_TX_STALE);
    assert_eq!(launcher_info(&h), info, "错误事务编号不得改动登记元数据");
    assert_eq!(h.snapshot().await["progress"], snapshot_before["progress"]);

    // 空白阶段/说明 → 422 invalid_request，视图/登记不变。
    let err = expect_action_error(
        h.inner.update_service().update_install_progress(
            &tx1,
            "   ",
            "说明",
            Some(1),
            Some(4096),
            true,
        ),
        "空阶段",
    );
    assert_action_error(&err, 422, "invalid_request", MSG_INVALID_PROGRESS);
    let err = expect_action_error(
        h.inner.update_service().update_install_progress(
            &tx1,
            "downloading",
            "  ",
            Some(1),
            Some(4096),
            true,
        ),
        "空说明",
    );
    assert_action_error(&err, 422, "invalid_request", MSG_INVALID_PROGRESS);
    assert_eq!(launcher_info(&h), info);
    assert_eq!(h.snapshot().await["progress"], snapshot_before["progress"]);

    // 合法推进 #1：服务视图与登记镜像一致。
    let advanced = h
        .inner
        .update_service()
        .update_install_progress(
            &tx1,
            "downloading",
            "正在下载更新包",
            Some(1024),
            Some(4096),
            true,
        )
        .expect("合法进度推进应成功");
    let view = advanced.progress.as_ref().expect("进度视图应存在");
    assert_eq!(view.transaction_id, tx1);
    assert_eq!(view.version, "9.9.9");
    assert_eq!(view.phase, "downloading");
    assert_eq!(view.detail, "正在下载更新包");
    assert_eq!(view.completed, Some(1024));
    assert_eq!(view.total, Some(4096));
    assert!(view.cancellable);
    assert!(advanced.result.is_none());
    assert!(
        advanced.blocked_reason.is_none(),
        "服务快照不带 HTTP 层 blockedReason"
    );
    let mirrored = launcher_info(&h);
    assert_eq!(mirrored.id, info.id);
    assert_eq!(mirrored.transaction_id.as_deref(), Some(tx1.as_str()));
    assert_eq!(mirrored.version.as_deref(), Some("9.9.9"));
    assert_eq!(mirrored.phase.as_deref(), Some("downloading"));
    assert_eq!(mirrored.detail, "正在下载更新包");
    assert_eq!(mirrored.completed, Some(1024));
    assert_eq!(mirrored.total, Some(4096));
    assert_eq!(mirrored.cancellable, Some(true));
    assert_eq!(mirrored.status, OperationStatus::Running);
    let snap = h.snapshot().await;
    assert_eq!(snap["progress"]["transactionId"], tx1.as_str());
    assert_eq!(snap["progress"]["version"], "9.9.9");
    assert_eq!(snap["progress"]["phase"], "downloading");
    assert_eq!(snap["progress"]["detail"], "正在下载更新包");
    assert_eq!(snap["progress"]["completed"], 1024);
    assert_eq!(snap["progress"]["total"], 4096);
    assert_eq!(snap["progress"]["cancellable"], true);
    assert_blocked_reason(&snap, "blocked-op", MSG_UPDATE_ACTIVE);
    assert_eq!(install.request_count(), 1);

    // 合法推进 #2：cancellable 可变，事务/版本/id 不变。
    let verifying = h
        .inner
        .update_service()
        .update_install_progress(
            &tx1,
            "verifying",
            "正在校验更新包",
            Some(2048),
            Some(4096),
            false,
        )
        .expect("第二次合法推进应成功");
    let view = verifying.progress.as_ref().expect("进度视图应存在");
    assert_eq!(view.phase, "verifying");
    assert_eq!(view.detail, "正在校验更新包");
    assert_eq!(view.completed, Some(2048));
    assert_eq!(view.total, Some(4096));
    assert!(!view.cancellable);
    assert_eq!(view.transaction_id, tx1);
    assert_eq!(view.version, "9.9.9");
    let mirrored = launcher_info(&h);
    assert_eq!(mirrored.id, info.id);
    assert_eq!(mirrored.phase.as_deref(), Some("verifying"));
    assert_eq!(mirrored.detail, "正在校验更新包");
    assert_eq!(mirrored.completed, Some(2048));
    assert_eq!(mirrored.total, Some(4096));
    assert_eq!(mirrored.cancellable, Some(false));
    let snap = h.snapshot().await;
    assert_eq!(snap["progress"]["phase"], "verifying");
    assert_eq!(snap["progress"]["detail"], "正在校验更新包");
    assert_eq!(snap["progress"]["completed"], 2048);
    assert_eq!(snap["progress"]["cancellable"], false);
    // 推进后的错误 tx 仍被拒且不改最新快照。
    let err = expect_action_error(
        h.inner.update_service().update_install_progress(
            "upd-wrong-9999",
            "finalizing",
            "不应生效",
            Some(4096),
            Some(4096),
            true,
        ),
        "推进后错误 tx",
    );
    assert_action_error(&err, 409, "transaction_stale", MSG_TX_STALE);
    assert_eq!(h.snapshot().await["progress"], snap["progress"]);
    assert_eq!(launcher_info(&h), mirrored);

    // 成功终态：释放登记，终态后推进被 409 拒绝且不复活。
    install.complete(InstallOutcome::Success, "installing", "更新完成");
    let finished = h
        .wait_for(|s| {
            s["result"]["outcome"] == "success"
                && s["progress"].is_null()
                && s["result"]["transactionId"] == tx1.as_str()
        })
        .await;
    assert_eq!(finished["result"]["phase"], "installing");
    assert_eq!(finished["result"]["message"], "更新完成");
    assert_eq!(finished["result"]["version"], "9.9.9");
    assert!(h.inner.lifecycle.registry().is_empty());
    let before_terminal_probe = h.snapshot().await;
    let err = expect_action_error(
        h.inner.update_service().update_install_progress(
            &tx1,
            "finalizing",
            "终态后不应复活",
            Some(4096),
            Some(4096),
            true,
        ),
        "成功后推进进度",
    );
    assert_action_error(&err, 409, "transaction_stale", MSG_TX_MISSING);
    let after_terminal_probe = h.snapshot().await;
    assert_eq!(
        after_terminal_probe["result"],
        before_terminal_probe["result"]
    );
    assert!(
        after_terminal_probe["progress"].is_null(),
        "终态后不得复活进度：{after_terminal_probe}"
    );
    assert!(
        h.inner.lifecycle.registry().is_empty(),
        "终态后不得复活登记"
    );
    assert_eq!(install.request_count(), 1);
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert!(h.inner.lifecycle.registry().is_empty());
    assert!(h.snapshot().await["progress"].is_null());

    // 取消终态（独立 harness）：推进被拒且不复活。
    let h2 = harness("admission-progress-cancel", false, "9.9.9").await;
    h2.ensure_candidate().await;
    let install2 = PendingInstall::new();
    h2.inner
        .update_service()
        .configure_update_install(install2.clone());
    let started2 = h2
        .inner
        .start_launcher_update("9.9.9", None)
        .expect("启动更新应成功");
    let tx2 = started2
        .progress
        .as_ref()
        .expect("应有进度")
        .transaction_id
        .clone();
    wait_for_install_requests(&install2, 1).await;
    let cancelled = h2
        .inner
        .update_service()
        .cancel_install(&tx2, "用户取消")
        .expect("取消应成功");
    assert_eq!(
        cancelled.result.as_ref().expect("终态").outcome,
        InstallOutcome::Cancelled
    );
    h2.wait_for(|s| {
        s["result"]["outcome"] == "cancelled"
            && s["progress"].is_null()
            && s["blockedReason"].is_null()
    })
    .await;
    assert!(h2.inner.lifecycle.registry().is_empty());
    let before_cancel_probe = h2.snapshot().await;
    let err = expect_action_error(
        h2.inner.update_service().update_install_progress(
            &tx2,
            "downloading",
            "取消后不应复活",
            Some(1),
            Some(4096),
            true,
        ),
        "取消后推进进度",
    );
    assert_action_error(&err, 409, "transaction_stale", MSG_TX_MISSING);
    let after_cancel_probe = h2.snapshot().await;
    assert_eq!(after_cancel_probe["result"], before_cancel_probe["result"]);
    assert!(after_cancel_probe["progress"].is_null());
    assert!(h2.inner.lifecycle.registry().is_empty());
    assert_eq!(install2.request_count(), 1);

    // 失败终态（独立 harness）：推进被拒且不复活。
    let h3 = harness("admission-progress-failed", false, "9.9.9").await;
    h3.ensure_candidate().await;
    let install3 = PendingInstall::new();
    h3.inner
        .update_service()
        .configure_update_install(install3.clone());
    let started3 = h3
        .inner
        .start_launcher_update("9.9.9", None)
        .expect("启动更新应成功");
    let tx3 = started3
        .progress
        .as_ref()
        .expect("应有进度")
        .transaction_id
        .clone();
    wait_for_install_requests(&install3, 1).await;
    install3.complete(InstallOutcome::Failed, "failed", "下载失败");
    h3.wait_for(|s| {
        s["result"]["outcome"] == "failed"
            && s["progress"].is_null()
            && s["blockedReason"].is_null()
            && s["result"]["transactionId"] == tx3.as_str()
    })
    .await;
    assert!(h3.inner.lifecycle.registry().is_empty());
    let before_failed_probe = h3.snapshot().await;
    let err = expect_action_error(
        h3.inner.update_service().update_install_progress(
            &tx3,
            "finalizing",
            "失败后不应复活",
            Some(1),
            Some(4096),
            true,
        ),
        "失败后推进进度",
    );
    assert_action_error(&err, 409, "transaction_stale", MSG_TX_MISSING);
    let after_failed_probe = h3.snapshot().await;
    assert_eq!(after_failed_probe["result"], before_failed_probe["result"]);
    assert!(after_failed_probe["progress"].is_null());
    assert!(h3.inner.lifecycle.registry().is_empty());
    assert_eq!(install3.request_count(), 1);
}
