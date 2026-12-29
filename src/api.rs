//! 本地 HTTP API、SSE 与静态资源托管（axum 0.8）。

use crate::config::Config;
use crate::hosttoken::HOST_TOKEN_HEADER;
use crate::lifecycle::{CloseAction, CloseOutcome, ExitResponseOutcome, LifecycleError};
use crate::open::OpenResult;
use crate::process::{AppEvent, Inner, StartError, Status, WindowVisibility};
use crate::upgrade::{self, VersionsResponse};
use axum::body::Bytes;
use axum::extract::{Query, State};
use axum::http::{HeaderMap, Method, StatusCode, Uri, header};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Extension, Json, Router};
use futures_core::Stream;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::json;
use std::collections::HashMap;
use std::convert::Infallible;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context as TaskContext, Poll};
use std::time::Duration;
use tokio::sync::{broadcast, mpsc};
use tower_http::cors::{Any, CorsLayer};

mod embedded_web {
    include!(concat!(env!("OUT_DIR"), "/embedded_web.rs"));
}

/// 构造对外提供的 axum Router。
pub fn build_router(inner: Arc<Inner>) -> Router {
    build_router_with_external_link_opener(inner, Arc::new(crate::open::SystemExternalLinkOpener))
}

/// 测试可注入外部链接打开器，确保验收不会真的启动系统浏览器；生产入口仍是 build_router。
pub fn build_router_with_external_link_opener(
    inner: Arc<Inner>,
    opener: Arc<dyn crate::open::ExternalLinkOpener>,
) -> Router {
    build_router_routes(inner).layer(Extension(opener))
}

fn build_router_routes(inner: Arc<Inner>) -> Router {
    let cors = CorsLayer::new()
        .allow_origin(Any)
        .allow_methods(Any)
        .allow_headers(Any);
    Router::new()
        .route("/api/health", get(health))
        .route("/api/status", get(get_status))
        .route("/api/window/state", get(get_window_state))
        .route(
            "/api/window/close-response",
            post(post_window_close_response),
        )
        .route("/api/window/exit-response", post(post_window_exit_response))
        .route("/api/window/show", post(post_window_show))
        .route("/api/start", post(post_start))
        .route("/api/stop", post(post_stop))
        .route("/api/restart", post(post_restart))
        .route("/api/config", get(get_config).put(put_config))
        .route(
            "/api/launcher-update",
            get(crate::update::routes::get_launcher_update),
        )
        .route(
            "/api/launcher-update/check",
            post(crate::update::routes::post_launcher_update_check),
        )
        .route(
            "/api/launcher-update/ignore",
            post(crate::update::routes::post_launcher_update_ignore),
        )
        .route(
            "/api/launcher-update/start",
            post(crate::update::routes::post_launcher_update_start),
        )
        .route("/api/command-preview", get(get_command_preview))
        .route("/api/local-ips", get(get_local_ips))
        .route("/api/logs", get(get_logs))
        .route("/api/logs/clear", post(clear_logs))
        .route("/api/events", get(events))
        .route("/api/versions", get(get_versions))
        .route("/api/upgrade", post(post_upgrade))
        .route("/api/upgrade/status", get(get_upgrade_status))
        .route("/api/plugins", get(crate::plugins::handle_list))
        .route("/api/plugins/export", get(crate::plugins::handle_export))
        .route(
            "/api/plugins/registry-versions",
            get(crate::plugins::handle_registry_versions),
        )
        .route(
            "/api/plugins/versions",
            get(crate::plugins::handle_versions),
        )
        .route("/api/plugins/enable", post(crate::plugins::handle_enable))
        .route("/api/plugins/disable", post(crate::plugins::handle_disable))
        .route("/api/plugins/remove", post(crate::plugins::handle_remove))
        .route("/api/plugins/upgrade", post(crate::plugins::handle_upgrade))
        .route("/api/plugins/updates", get(crate::plugins::handle_updates))
        .route(
            "/api/plugins/upgrade-batch",
            post(crate::plugins::handle_upgrade_batch),
        )
        .route(
            "/api/plugins/install-batch",
            post(crate::plugins::handle_install_batch),
        )
        .route("/api/open", post(post_open))
        .route("/api/open-external", post(post_open_external_link))
        .layer(cors)
        .fallback(static_handler)
        .with_state(inner)
}

fn json_error(code: StatusCode, message: impl Into<String>) -> Response {
    (code, Json(json!({ "error": message.into() }))).into_response()
}

fn error_from(e: StartError) -> Response {
    let code = StatusCode::from_u16(e.code).unwrap_or(StatusCode::BAD_REQUEST);
    json_error(code, e.message)
}

async fn health(State(inner): State<Arc<Inner>>) -> Json<serde_json::Value> {
    Json(json!({
        "ok": true,
        "version": env!("CARGO_PKG_VERSION"),
        "configPath": inner.config_path.display().to_string()
    }))
}

async fn get_status(State(inner): State<Arc<Inner>>) -> Json<Status> {
    Json(inner.status())
}

/// GET /api/window/state：仅接受宿主 WebView 携带的有效凭据；响应不含凭据本身。
async fn get_window_state(State(inner): State<Arc<Inner>>, headers: HeaderMap) -> Response {
    if !host_authorized(&inner, &headers) {
        return json_error(StatusCode::UNAUTHORIZED, "缺少或无效的宿主鉴权凭据");
    }
    Json(inner.window_state()).into_response()
}

fn host_authorized(inner: &Inner, headers: &HeaderMap) -> bool {
    let mut values = headers.get_all(HOST_TOKEN_HEADER).iter();
    let provided = values.next().and_then(|value| value.to_str().ok());
    values.next().is_none() && inner.host_token().verify_header(provided)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct WindowCloseResponseRequest {
    prompt_id: String,
    action: CloseAction,
    remember: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct WindowExitResponseRequest {
    guard_id: String,
    confirm: bool,
}

fn parse_window_request<T: DeserializeOwned>(body: &Bytes) -> Result<T, Response> {
    serde_json::from_slice(body).map_err(|error| {
        json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            format!("请求字段无效：{error}"),
        )
    })
}

fn lifecycle_error(error: LifecycleError) -> Response {
    let status =
        StatusCode::from_u16(error.http_status()).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    json_error(status, error.to_string())
}

/// POST /api/window/close-response：消费关闭弹框。最小化先落盘再隐藏；退出由协调器
/// 在保存成功后才能进入 Finalizing/GuardPending。
async fn post_window_close_response(
    State(inner): State<Arc<Inner>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if !host_authorized(&inner, &headers) {
        return json_error(StatusCode::UNAUTHORIZED, "缺少或无效的宿主鉴权凭据");
    }
    let request: WindowCloseResponseRequest = match parse_window_request(&body) {
        Ok(request) => request,
        Err(response) => return response,
    };
    if request.prompt_id.trim().is_empty() {
        return json_error(StatusCode::UNPROCESSABLE_ENTITY, "promptId 不能为空");
    }
    match inner.close_response(&request.prompt_id, request.action, request.remember) {
        Ok(CloseOutcome::Cancelled) => {
            Json(json!({ "ok": true, "outcome": "cancelled" })).into_response()
        }
        Ok(CloseOutcome::Minimize { remembered }) => {
            // 协调器已先完成 remember 的原子保存并清除 prompt；之后才请求隐藏。
            inner.set_window_visibility(WindowVisibility::HiddenToTray);
            Json(json!({ "ok": true, "outcome": "minimized", "remembered": remembered }))
                .into_response()
        }
        Ok(CloseOutcome::Finalizing) => {
            Json(json!({ "ok": true, "outcome": "finalizing" })).into_response()
        }
        Ok(CloseOutcome::GuardPending { guard_id }) => {
            Json(json!({ "ok": true, "outcome": "guardPending", "guardId": guard_id }))
                .into_response()
        }
        Ok(CloseOutcome::UpdateRestart { coalesced }) => {
            // 更新已提交：旧关闭弹框动作只合流到专用 UpdateRestart，不隐藏窗口、
            // 不启动普通退出收尾，也不写入 remembered quit。
            Json(json!({ "ok": true, "outcome": "updateRestart", "coalesced": coalesced }))
                .into_response()
        }
        Err(error) => lifecycle_error(error),
    }
}

/// POST /api/window/exit-response：确认或取消退出守卫；rememberQuit 只在确认时落盘。
async fn post_window_exit_response(
    State(inner): State<Arc<Inner>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if !host_authorized(&inner, &headers) {
        return json_error(StatusCode::UNAUTHORIZED, "缺少或无效的宿主鉴权凭据");
    }
    let request: WindowExitResponseRequest = match parse_window_request(&body) {
        Ok(request) => request,
        Err(response) => return response,
    };
    if request.guard_id.trim().is_empty() {
        return json_error(StatusCode::UNPROCESSABLE_ENTITY, "guardId 不能为空");
    }
    match inner.exit_response(&request.guard_id, request.confirm) {
        Ok(ExitResponseOutcome::Cancelled) => {
            Json(json!({ "ok": true, "outcome": "cancelled" })).into_response()
        }
        Ok(ExitResponseOutcome::Finalizing) => {
            Json(json!({ "ok": true, "outcome": "finalizing" })).into_response()
        }
        Err(error) => lifecycle_error(error),
    }
}

/// POST /api/window/show：无凭据的唤醒命令，只把已有主窗口恢复/前置为可见。
/// 无主窗口模式不可伪造窗口能力，返回 409 window_unavailable。
async fn post_window_show(State(inner): State<Arc<Inner>>) -> Response {
    // 先投递显式宿主请求，再同步 HiddenToTray → Visible，避免两次 Show 命令。
    // 已 Visible 时没有状态迁移，但显式请求仍能恢复系统最小化/被遮挡的窗口。
    if !inner.request_host_show() {
        return (
            StatusCode::CONFLICT,
            Json(json!({
                "error": "当前启动器没有可显示的主窗口",
                "code": "window_unavailable"
            })),
        )
            .into_response();
    }
    inner.set_window_visibility(WindowVisibility::Visible);
    Json(json!({ "ok": true })).into_response()
}

async fn get_local_ips() -> Json<crate::netinfo::LocalIpsResponse> {
    match tokio::task::spawn_blocking(crate::netinfo::list_local_ips).await {
        Ok(res) => Json(res),
        Err(_) => Json(crate::netinfo::LocalIpsResponse {
            error: Some("获取本机 IP 地址失败".to_string()),
            ..Default::default()
        }),
    }
}

async fn post_start(State(inner): State<Arc<Inner>>) -> Response {
    match inner.start_process() {
        Ok(st) => Json(st).into_response(),
        Err(e) => error_from(e),
    }
}

async fn post_stop(State(inner): State<Arc<Inner>>) -> Response {
    match inner.stop_process_request().await {
        Ok(st) => Json(st).into_response(),
        Err(e) => error_from(e),
    }
}

async fn post_restart(State(inner): State<Arc<Inner>>) -> Response {
    match inner.restart_process().await {
        Ok(st) => Json(st).into_response(),
        Err(e) => error_from(e),
    }
}

async fn get_config(State(inner): State<Arc<Inner>>) -> Json<Config> {
    Json(inner.current_config())
}

async fn put_config(State(inner): State<Arc<Inner>>, body: Bytes) -> Response {
    let cfg: Config = match serde_json::from_slice(&body) {
        Ok(c) => c,
        Err(e) => return json_error(StatusCode::BAD_REQUEST, format!("配置 JSON 无效：{}", e)),
    };
    match inner.update_config(cfg) {
        Ok(c) => Json(c).into_response(),
        Err(e) => error_from(e),
    }
}

async fn get_command_preview(State(inner): State<Arc<Inner>>) -> Json<crate::args::CommandPreview> {
    Json(inner.config_preview())
}

async fn get_logs(
    State(inner): State<Arc<Inner>>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let after = match q.get("after").map(|s| s.trim()).filter(|s| !s.is_empty()) {
        Some(s) => match s.parse::<u64>() {
            Ok(v) => Some(v),
            Err(_) => return json_error(StatusCode::BAD_REQUEST, "after 必须是非负整数"),
        },
        None => None,
    };
    let limit = match q.get("limit").map(|s| s.trim()).filter(|s| !s.is_empty()) {
        Some(s) => match s.parse::<usize>() {
            Ok(v) => Some(v),
            Err(_) => return json_error(StatusCode::BAD_REQUEST, "limit 必须是非负整数"),
        },
        None => None,
    };
    let (lines, next_seq, total) = {
        let logs = inner.logs.lock().unwrap();
        logs.query(after, limit)
    };
    Json(json!({ "lines": lines, "nextSeq": next_seq, "total": total })).into_response()
}

async fn clear_logs(State(inner): State<Arc<Inner>>) -> Json<serde_json::Value> {
    {
        let mut logs = inner.logs.lock().unwrap();
        logs.clear();
    }
    Json(json!({ "ok": true }))
}

struct SseStream {
    rx: mpsc::UnboundedReceiver<AppEvent>,
    initial: Option<Status>,
}

fn status_event(st: &Status) -> Event {
    Event::default()
        .event("status")
        .data(serde_json::to_string(st).unwrap_or_else(|_| "{}".to_string()))
}

fn app_event_to_sse(ev: AppEvent) -> Event {
    match ev {
        AppEvent::Status(st) => status_event(&st),
        AppEvent::Log(l) => Event::default()
            .event("log")
            .data(serde_json::to_string(&l).unwrap_or_else(|_| "{}".to_string())),
        AppEvent::Upgrade(u) => Event::default()
            .event("upgrade")
            .data(serde_json::to_string(&u).unwrap_or_else(|_| "{}".to_string())),
        AppEvent::WindowState(state) => Event::default()
            .event("window-state")
            .data(serde_json::to_string(&state).unwrap_or_else(|_| "{}".to_string())),
        // 宿主专用控制事件；events() 会过滤，绝不下发给浏览器。
        AppEvent::HostShowRequested => Event::default().comment("host-only"),
        AppEvent::LauncherUpdate => Event::default().event("launcher-update").data("{}"),
    }
}

impl Stream for SseStream {
    type Item = Result<Event, Infallible>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        if let Some(st) = this.initial.take() {
            return Poll::Ready(Some(Ok(status_event(&st))));
        }
        match this.rx.poll_recv(cx) {
            Poll::Ready(Some(ev)) => Poll::Ready(Some(Ok(app_event_to_sse(ev)))),
            Poll::Ready(None) => Poll::Pending,
            Poll::Pending => Poll::Pending,
        }
    }
}

async fn events(
    State(inner): State<Arc<Inner>>,
) -> Sse<impl Stream<Item = Result<Event, Infallible>>> {
    let mut broadcast_rx = inner.events.subscribe();
    let (tx, rx) = mpsc::unbounded_channel::<AppEvent>();
    tokio::spawn(async move {
        loop {
            match broadcast_rx.recv().await {
                Ok(AppEvent::HostShowRequested) => continue,
                Ok(ev) => {
                    if tx.send(ev).is_err() {
                        break;
                    }
                }
                Err(broadcast::error::RecvError::Lagged(_)) => continue,
                Err(broadcast::error::RecvError::Closed) => break,
            }
        }
    });
    let initial = Some(inner.status());
    let stream = SseStream { rx, initial };
    Sse::new(stream).keep_alive(
        KeepAlive::new()
            .interval(Duration::from_secs(15))
            .text("ping"),
    )
}

async fn get_versions(
    State(inner): State<Arc<Inner>>,
    Query(q): Query<HashMap<String, String>>,
) -> Json<VersionsResponse> {
    let refresh = q
        .get("refresh")
        .map(|v| matches!(v.as_str(), "1" | "true" | "yes"))
        .unwrap_or(false);
    Json(upgrade::fetch_versions(&inner, refresh).await)
}

#[derive(Debug, Deserialize)]
struct UpgradeRequest {
    version: Option<String>,
    restart: Option<bool>,
}

async fn post_upgrade(State(inner): State<Arc<Inner>>, body: Bytes) -> Response {
    let req: UpgradeRequest = match serde_json::from_slice(&body) {
        Ok(r) => r,
        Err(e) => return json_error(StatusCode::BAD_REQUEST, format!("请求 JSON 无效：{}", e)),
    };
    let version = match req.version {
        Some(v) => v,
        None => return json_error(StatusCode::BAD_REQUEST, "缺少 version 字段"),
    };
    let restart = req.restart.unwrap_or(true);
    match upgrade::start_upgrade(&inner, version, restart) {
        Ok(()) => (StatusCode::ACCEPTED, Json(json!({ "accepted": true }))).into_response(),
        Err(e) => error_from(e),
    }
}

async fn get_upgrade_status(
    State(inner): State<Arc<Inner>>,
) -> Json<crate::process::UpgradeStatus> {
    Json(inner.upgrade_status())
}

#[derive(Debug, Default, Deserialize)]
struct OpenRequest {
    mode: Option<String>,
}

/// 解析 POST /api/open 的可选请求体：
/// - 空 body / {} / mode 缺省或为空 → Ok(None)，沿用配置 windowMode；
/// - mode="browser" → 明确要求用系统默认浏览器打开；
/// - mode="webview" → 明确要求用内嵌 WebView2 桌面窗口打开；
/// - 其他值或非法 JSON → Err(中文错误信息)。
fn parse_open_request(body: &[u8]) -> Result<Option<String>, String> {
    if body.iter().all(|b| b.is_ascii_whitespace()) {
        return Ok(None);
    }
    let req: OpenRequest =
        serde_json::from_slice(body).map_err(|e| format!("请求 JSON 无效：{}", e))?;
    let Some(raw) = req.mode else {
        return Ok(None);
    };
    let mode = raw.trim().to_ascii_lowercase();
    if mode.is_empty() {
        return Ok(None);
    }
    match mode.as_str() {
        "browser" | "webview" => Ok(Some(mode)),
        _ => Err(format!(
            "不支持的打开方式：{}（仅支持 browser 或 webview）",
            raw.trim()
        )),
    }
}

/// 用内嵌 WebView2 窗口打开 URL；失败写入系统日志并返回 mode=none。
async fn open_webview_window(inner: &Arc<Inner>, url: &str) -> OpenResult {
    let url_for_task = url.to_string();
    let title = crate::window_title();
    let opener =
        tokio::task::spawn_blocking(move || crate::webview::open_window(&url_for_task, &title))
            .await;
    match opener {
        Ok(Ok(())) => OpenResult {
            ok: true,
            mode: "webview".to_string(),
            url: url.to_string(),
        },
        Ok(Err(err)) => {
            inner.add_log("system", format!("打开窗口失败：{}", err));
            OpenResult {
                ok: false,
                mode: "none".to_string(),
                url: url.to_string(),
            }
        }
        Err(e) => {
            inner.add_log("system", format!("打开窗口失败：WebView2 任务异常：{}", e));
            OpenResult {
                ok: false,
                mode: "none".to_string(),
                url: url.to_string(),
            }
        }
    }
}

async fn post_open(State(inner): State<Arc<Inner>>, body: Bytes) -> Response {
    let requested = match parse_open_request(&body) {
        Ok(m) => m,
        Err(msg) => return json_error(StatusCode::BAD_REQUEST, msg),
    };
    let st = inner.status();
    let Some(url) = st.url.clone() else {
        return json_error(
            StatusCode::CONFLICT,
            "当前没有可打开的 URL（dsh 尚未运行或尚未输出 URL）",
        );
    };
    // 低完整性（Low Integrity）：WebView2 会崩溃，Chromium/Edge 也无法从低完整性进程启动
    // （Chrome 退出 0xFFFF7001 / mojo 拒绝访问，ShellExecuteW 可能假成功）。不尝试任何自动打开，
    // 统一返回 409 并提示在浏览器中手动访问。
    if crate::webview::is_low_integrity() {
        let msg = format!(
            "当前进程处于低完整性级别（Low Integrity），无法创建内嵌 WebView2 桌面窗口或启动浏览器；请在浏览器中手动打开：{}",
            url
        );
        inner.add_log(
            "system",
            format!("低完整性环境：未打开窗口或浏览器，请手动访问 {}", url),
        );
        return json_error(StatusCode::CONFLICT, msg);
    }
    // 显式 mode=browser：无论配置与 GUI 模式如何，一律交给系统默认浏览器。
    if requested.as_deref() == Some("browser") {
        let url_for_task = url.clone();
        let result =
            tokio::task::spawn_blocking(move || crate::open::open_url(&url_for_task, "browser"))
                .await
                .unwrap_or_else(|_| OpenResult {
                    ok: false,
                    mode: "none".to_string(),
                    url: url.clone(),
                });
        if !result.ok {
            inner.add_log(
                "system",
                "打开浏览器失败：无法调用系统默认浏览器".to_string(),
            );
        }
        return Json(result).into_response();
    }
    // 显式 mode=webview 直接用内嵌 WebView2；无显式 mode 时沿用配置 windowMode：
    // GUI 模式（非 --no-window）且 windowMode=app 走 WebView2，否则走原 --app/默认浏览器逻辑。
    let explicit_webview = requested.as_deref() == Some("webview");
    if explicit_webview || (st.config.window_mode == "app" && crate::webview::gui_enabled()) {
        return Json(open_webview_window(&inner, &url).await).into_response();
    }
    let mode = st.config.window_mode.clone();
    let url_for_task = url.clone();
    let result = tokio::task::spawn_blocking(move || crate::open::open_url(&url_for_task, &mode))
        .await
        .unwrap_or_else(|_| OpenResult {
            ok: false,
            mode: "none".to_string(),
            url: url.clone(),
        });
    if !result.ok {
        inner.add_log("system", format!("打开窗口失败：{}", result.url));
    }
    Json(result).into_response()
}

const MAX_OPEN_EXTERNAL_REQUEST_BYTES: usize = 8 * 1024;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct OpenExternalRequest {
    url: String,
}

/// POST /api/open-external：发布说明中的外链只允许明确点击后交给系统默认浏览器。
/// 必须带主 WebView 宿主凭据；服务端再次校验 URL，不信任前端或远端说明提供的地址。
async fn post_open_external_link(
    State(inner): State<Arc<Inner>>,
    Extension(opener): Extension<Arc<dyn crate::open::ExternalLinkOpener>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if !host_authorized(&inner, &headers) {
        return json_error(StatusCode::UNAUTHORIZED, "需要启动器主界面凭据");
    }
    if body.len() > MAX_OPEN_EXTERNAL_REQUEST_BYTES {
        return json_error(StatusCode::PAYLOAD_TOO_LARGE, "外部链接请求体过大");
    }
    let request: OpenExternalRequest = match serde_json::from_slice(&body) {
        Ok(request) => request,
        Err(_) => return json_error(StatusCode::UNPROCESSABLE_ENTITY, "请求字段无效"),
    };
    let url = match crate::open::validate_external_url(&request.url) {
        Ok(url) => url,
        Err(message) => return json_error(StatusCode::UNPROCESSABLE_ENTITY, message),
    };
    let opened = tokio::task::spawn_blocking(move || opener.open_external(&url)).await;
    match opened {
        Ok(Ok(())) => Json(json!({ "ok": true })).into_response(),
        Ok(Err(message)) => json_error(
            StatusCode::BAD_GATEWAY,
            format!("无法打开外部浏览器：{}", message),
        ),
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "打开外部链接的任务异常退出",
        ),
    }
}

/// 查找可用于覆盖内嵌前端的外部 web/dist（含 index.html）。
/// 优先级：DSH_LAUNCHER_WEB_DIR > exe/工作目录等常见位置；均未命中时由内嵌资源兜底。
pub fn find_web_dist() -> Option<PathBuf> {
    if let Some(v) = std::env::var_os("DSH_LAUNCHER_WEB_DIR") {
        let p = PathBuf::from(v);
        return if p.join("index.html").is_file() {
            Some(p)
        } else {
            None
        };
    }
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        candidates.push(dir.join("web").join("dist"));
        candidates.push(dir.join("..").join("..").join("web").join("dist"));
        candidates.push(dir.join("..").join("web").join("dist"));
    }
    if let Ok(cwd) = std::env::current_dir() {
        candidates.push(cwd.join("web").join("dist"));
    }
    candidates.push(
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("web")
            .join("dist"),
    );
    candidates
        .into_iter()
        .find(|c| c.join("index.html").is_file())
}

fn mime_for(path: &str) -> &'static str {
    let ext = Path::new(path)
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .unwrap_or_default();
    match ext.as_str() {
        "html" | "htm" => "text/html; charset=utf-8",
        "js" | "mjs" => "text/javascript; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "json" | "map" => "application/json; charset=utf-8",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "ico" => "image/x-icon",
        "woff" => "font/woff",
        "woff2" => "font/woff2",
        "ttf" => "font/ttf",
        "otf" => "font/otf",
        "eot" => "application/vnd.ms-fontobject",
        "wasm" => "application/wasm",
        "txt" => "text/plain; charset=utf-8",
        _ => "application/octet-stream",
    }
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).ok();
            if let Some(b) = hex.and_then(|h| u8::from_str_radix(h, 16).ok()) {
                out.push(b);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).to_string()
}

/// 校验并规范化静态资源相对路径；非法（含 .. / 反斜杠 / NUL / 驱动器）返回 None。
pub fn sanitize_rel_path(uri_path: &str) -> Option<String> {
    let decoded = percent_decode(uri_path);
    let trimmed = decoded.trim_start_matches('/');
    if trimmed.is_empty() {
        return Some("index.html".to_string());
    }
    if trimmed.contains('\\') || trimmed.contains('\0') || trimmed.contains(':') {
        return None;
    }
    let mut parts: Vec<&str> = Vec::new();
    for part in trimmed.split('/') {
        if part.is_empty() || part == "." {
            continue;
        }
        if part == ".." {
            return None;
        }
        parts.push(part);
    }
    if parts.is_empty() {
        return Some("index.html".to_string());
    }
    Some(parts.join("/"))
}

const HINT_PAGE: &str = r#"<!doctype html>
<html lang="zh-CN">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>DSH Web Launcher - 前端资源未找到</title>
<style>
  :root { color-scheme: light dark; }
  body { margin: 0; font-family: "Segoe UI", "Microsoft YaHei", system-ui, sans-serif; background: #0f172a; color: #e2e8f0; display: flex; min-height: 100vh; align-items: center; justify-content: center; }
  .box { max-width: 640px; padding: 32px 36px; border-radius: 16px; background: #1e293b; box-shadow: 0 12px 40px rgba(0,0,0,.35); line-height: 1.75; }
  h1 { font-size: 22px; margin: 0 0 12px; }
  code { background: #0f172a; padding: 2px 6px; border-radius: 6px; color: #7dd3fc; }
  a { color: #7dd3fc; }
  .muted { color: #94a3b8; font-size: 14px; }
</style>
</head>
<body>
  <div class="box">
    <h1>前端资源未找到</h1>
    <p>未找到 <code>web/dist</code> 目录（或其中的 <code>index.html</code>）。</p>
    <p>请先在 <code>web/</code> 目录执行前端构建（<code>npm run build</code>），构建完成后刷新本页。</p>
    <p class="muted">API 服务仍在正常运行，可访问 <a href="/api/health">/api/health</a> 或 <a href="/api/status">/api/status</a> 检查。</p>
  </div>
</body>
</html>
"#;

fn hint_page() -> Response {
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
        HINT_PAGE,
    )
        .into_response()
}

fn static_response(bytes: Bytes, rel_path: &str, head_only: bool) -> Response {
    let length = bytes.len();
    let mime = mime_for(rel_path);
    let cache = if Path::new(rel_path)
        .file_name()
        .and_then(|n| n.to_str())
        .map(|n| n == "index.html")
        .unwrap_or(false)
    {
        "no-cache"
    } else {
        "public, max-age=3600"
    };
    let body = if head_only {
        axum::body::Body::empty()
    } else {
        axum::body::Body::from(bytes)
    };
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, mime)
        .header(header::CACHE_CONTROL, cache)
        .header(header::CONTENT_LENGTH, length.to_string())
        .body(body)
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

async fn file_response(path: &Path, head_only: bool) -> Option<Response> {
    let bytes = tokio::fs::read(path).await.ok()?;
    Some(static_response(
        Bytes::from(bytes),
        &path.to_string_lossy(),
        head_only,
    ))
}

fn embedded_asset(rel_path: &str) -> Option<&'static [u8]> {
    embedded_web::EMBEDDED_WEB
        .iter()
        .find_map(|(path, bytes)| (*path == rel_path).then_some(*bytes))
}

fn embedded_response(rel_path: &str, head_only: bool) -> Option<Response> {
    let bytes = embedded_asset(rel_path)?;
    Some(static_response(
        Bytes::from_static(bytes),
        rel_path,
        head_only,
    ))
}

fn serve_embedded(uri_path: &str, head_only: bool) -> Response {
    let Some(rel) = sanitize_rel_path(uri_path) else {
        return json_error(StatusCode::NOT_FOUND, "资源不存在");
    };
    if let Some(resp) = embedded_response(&rel, head_only) {
        return resp;
    }
    // SPA fallback → 内嵌 index.html
    match embedded_response("index.html", head_only) {
        Some(resp) => resp,
        None => hint_page(),
    }
}

async fn serve_static(inner: &Arc<Inner>, method: &Method, uri_path: &str) -> Response {
    let head_only = *method == Method::HEAD;
    // 外部目录（环境变量或 exe 旁/开发目录）优先；外部目录无效或缺失时才使用编译期内嵌资源。
    if let Some(dist) = inner.web_dist.clone()
        && dist.join("index.html").is_file()
    {
        let Some(rel) = sanitize_rel_path(uri_path) else {
            return json_error(StatusCode::NOT_FOUND, "资源不存在");
        };
        if rel != "index.html" {
            let candidate = dist.join(&rel);
            // 防目录穿越：canonicalize 后必须仍在 dist 下
            if let (Ok(canon_dist), Ok(canon_file)) = (
                tokio::fs::canonicalize(&dist).await,
                tokio::fs::canonicalize(&candidate).await,
            ) && canon_file.starts_with(&canon_dist)
                && canon_file.is_file()
                && let Some(resp) = file_response(&canon_file, head_only).await
            {
                return resp;
            }
        }
        // SPA fallback → 外部目录 index.html
        if let Some(resp) = file_response(&dist.join("index.html"), head_only).await {
            return resp;
        }
    }
    serve_embedded(uri_path, head_only)
}

async fn static_handler(State(inner): State<Arc<Inner>>, method: Method, uri: Uri) -> Response {
    let path = uri.path();
    if path == "/api" || path.starts_with("/api/") {
        return json_error(StatusCode::NOT_FOUND, "API 路由不存在");
    }
    if method != Method::GET && method != Method::HEAD {
        return json_error(StatusCode::METHOD_NOT_ALLOWED, "仅支持 GET/HEAD 请求");
    }
    serve_static(&inner, &method, path).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mime_types() {
        assert_eq!(mime_for("index.html"), "text/html; charset=utf-8");
        assert_eq!(mime_for("assets/a.JS"), "text/javascript; charset=utf-8");
        assert_eq!(mime_for("a.css"), "text/css; charset=utf-8");
        assert_eq!(mime_for("a.svg"), "image/svg+xml");
        assert_eq!(mime_for("a.woff2"), "font/woff2");
        assert_eq!(mime_for("noext"), "application/octet-stream");
    }

    #[test]
    fn rel_path_sanitization() {
        assert_eq!(sanitize_rel_path("/"), Some("index.html".into()));
        assert_eq!(sanitize_rel_path(""), Some("index.html".into()));
        assert_eq!(
            sanitize_rel_path("/assets/app.js"),
            Some("assets/app.js".into())
        );
        assert_eq!(sanitize_rel_path("/a%20b.css"), Some("a b.css".into()));
        assert_eq!(sanitize_rel_path("/../secret"), None);
        assert_eq!(sanitize_rel_path("/assets/../../secret"), None);
        assert_eq!(sanitize_rel_path("/assets\\..\\secret"), None);
        assert_eq!(sanitize_rel_path("/C:/Windows/win.ini"), None);
        assert_eq!(
            sanitize_rel_path("/deep/spa/route"),
            Some("deep/spa/route".into())
        );
    }

    #[test]
    fn parse_open_request_modes() {
        assert_eq!(parse_open_request(b""), Ok(None));
        assert_eq!(parse_open_request(b"  "), Ok(None));
        assert_eq!(parse_open_request(b"{}"), Ok(None));
        assert_eq!(parse_open_request(br#"{"mode":null}"#), Ok(None));
        assert_eq!(parse_open_request(br#"{"mode":""}"#), Ok(None));
        assert_eq!(
            parse_open_request(br#"{"mode":"browser"}"#),
            Ok(Some("browser".to_string()))
        );
        assert_eq!(
            parse_open_request(br#"{"mode":" WEBVIEW "}"#),
            Ok(Some("webview".to_string()))
        );
        let err = parse_open_request(br#"{"mode":"app"}"#).unwrap_err();
        assert!(err.contains("不支持的打开方式"), "{err}");
        let err = parse_open_request(b"{bad").unwrap_err();
        assert!(err.contains("请求 JSON 无效"), "{err}");
    }

    #[test]
    fn hint_page_is_chinese() {
        assert!(HINT_PAGE.contains("前端资源未找到"));
        assert!(HINT_PAGE.contains("web/dist"));
    }

    #[tokio::test]
    async fn static_serves_external_override_and_embedded_fallback() {
        // 临时 dist 目录（放在 target 下，工作区内）
        let base = std::env::current_dir()
            .unwrap()
            .join("target")
            .join("test-tmp-api")
            .join(format!("dist-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("assets")).unwrap();
        std::fs::write(base.join("index.html"), "<html>INDEX-SPA</html>").unwrap();
        std::fs::write(base.join("assets").join("app.js"), "console.log(1)").unwrap();

        let inner = Inner::new(
            PathBuf::from("unused.json"),
            Config::default(),
            17800,
            Some(base.clone()),
        );
        // 直接命中文件
        let resp = serve_static(&inner, &Method::GET, "/assets/app.js").await;
        assert_eq!(resp.status(), StatusCode::OK);
        let ct = resp
            .headers()
            .get(header::CONTENT_TYPE)
            .unwrap()
            .to_str()
            .unwrap()
            .to_string();
        assert!(ct.starts_with("text/javascript"), "{ct}");
        // SPA fallback
        let resp = serve_static(&inner, &Method::GET, "/settings/upgrade").await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body = axum::body::to_bytes(resp.into_body(), 1024 * 1024)
            .await
            .unwrap();
        assert!(String::from_utf8_lossy(&body).contains("INDEX-SPA"));
        // 路径穿越
        let resp = serve_static(&inner, &Method::GET, "/../Cargo.toml").await;
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);

        // 无外部 dist → 使用编译期内嵌 index.html，而非提示页
        let inner_none = Inner::new(PathBuf::from("unused.json"), Config::default(), 17800, None);
        let resp = serve_static(&inner_none, &Method::GET, "/").await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body = axum::body::to_bytes(resp.into_body(), 1024 * 1024)
            .await
            .unwrap();
        assert_eq!(&body[..], include_bytes!("../web/dist/index.html"));

        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn embedded_serves_spa_assets_head_and_rejects_traversal() {
        let inner = Inner::new(PathBuf::from("unused.json"), Config::default(), 17800, None);
        let expected_index = include_bytes!("../web/dist/index.html");
        let expected_icons = include_bytes!("../web/dist/icons.svg");

        // 内嵌 index.html：内容、类型、缓存与长度
        let resp = serve_static(&inner, &Method::GET, "/").await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers().get(header::CONTENT_TYPE).unwrap(),
            "text/html; charset=utf-8"
        );
        assert_eq!(
            resp.headers().get(header::CACHE_CONTROL).unwrap(),
            "no-cache"
        );
        assert_eq!(
            resp.headers().get(header::CONTENT_LENGTH).unwrap(),
            expected_index.len().to_string().as_str()
        );
        let body = axum::body::to_bytes(resp.into_body(), 1024 * 1024)
            .await
            .unwrap();
        assert_eq!(&body[..], expected_index);

        // SPA 路由与缺失静态资源均回退到内嵌 index.html
        for p in ["/plugins", "/deep/spa/route", "/assets/not-found.js"] {
            let resp = serve_static(&inner, &Method::GET, p).await;
            assert_eq!(resp.status(), StatusCode::OK, "{p}");
            let body = axum::body::to_bytes(resp.into_body(), 1024 * 1024)
                .await
                .unwrap();
            assert_eq!(&body[..], expected_index, "{p}");
        }

        // 内嵌静态文件保持正确 MIME 与缓存头
        let resp = serve_static(&inner, &Method::GET, "/icons.svg").await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers().get(header::CONTENT_TYPE).unwrap(),
            "image/svg+xml"
        );
        assert_eq!(
            resp.headers().get(header::CACHE_CONTROL).unwrap(),
            "public, max-age=3600"
        );
        let body = axum::body::to_bytes(resp.into_body(), 1024 * 1024)
            .await
            .unwrap();
        assert_eq!(&body[..], expected_icons);

        // HEAD 不带响应体但保留长度
        let resp = serve_static(&inner, &Method::HEAD, "/").await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers().get(header::CONTENT_LENGTH).unwrap(),
            expected_index.len().to_string().as_str()
        );
        let body = axum::body::to_bytes(resp.into_body(), 1024 * 1024)
            .await
            .unwrap();
        assert!(body.is_empty());

        // 路径穿越仍拒绝，不会回退成 index.html
        let resp = serve_static(&inner, &Method::GET, "/%2e%2e/Cargo.toml").await;
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
        let body = axum::body::to_bytes(resp.into_body(), 1024 * 1024)
            .await
            .unwrap();
        assert!(String::from_utf8_lossy(&body).contains("资源不存在"));

        // 嵌入表包含入口文件
        assert!(embedded_asset("index.html").is_some());
        assert!(embedded_asset("does-not-exist").is_none());
    }

    #[tokio::test]
    async fn window_show_emits_explicit_host_request_even_when_already_visible() {
        let inner = Arc::new(Inner::new(
            PathBuf::from("unused-host-show-api.json"),
            Config::default(),
            0,
            None,
        ));
        let mut rx = inner.events.subscribe();

        // 已 Visible：无 WindowState 广播，但每次 POST 都显式请求宿主恢复/前置。
        let before = inner.window_state();
        let resp = post_window_show(State(Arc::clone(&inner))).await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert!(matches!(
            rx.try_recv().unwrap(),
            AppEvent::HostShowRequested
        ));
        assert_eq!(inner.window_state(), before);
        let resp = post_window_show(State(Arc::clone(&inner))).await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert!(matches!(
            rx.try_recv().unwrap(),
            AppEvent::HostShowRequested
        ));

        // HiddenToTray：先收到显式 Show 请求，再收到 Visible 的状态快照。
        inner.set_window_visibility(WindowVisibility::HiddenToTray);
        while rx.try_recv().is_ok() {}
        let resp = post_window_show(State(Arc::clone(&inner))).await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert!(matches!(
            rx.try_recv().unwrap(),
            AppEvent::HostShowRequested
        ));
        match rx.try_recv().unwrap() {
            AppEvent::WindowState(state) => {
                assert_eq!(state.visibility, WindowVisibility::Visible)
            }
            other => panic!("unexpected event: {other:?}"),
        }
        assert!(rx.try_recv().is_err());

        // Unavailable：409 且不投递显示请求。
        inner.set_window_visibility(WindowVisibility::Unavailable);
        while rx.try_recv().is_ok() {}
        let resp = post_window_show(State(Arc::clone(&inner))).await;
        assert_eq!(resp.status(), StatusCode::CONFLICT);
        assert!(rx.try_recv().is_err());
    }
}
