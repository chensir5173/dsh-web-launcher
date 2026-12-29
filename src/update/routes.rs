//! 启动器自更新 HTTP 控制面：只有这里解析动作请求。
//!
//! GET 是只读快照；POST 只接受宿主主 WebView 凭据，解析失败零副作用。
//! `instanceId` 仅用于同一页面实例内区分，不是秘密，也不进入 URL 或日志。

use std::sync::Arc;

use axum::Json;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use serde_json::json;

use super::service::{LauncherUpdateSnapshot, UpdateActionError};
use crate::hosttoken::HOST_TOKEN_HEADER;
use crate::process::Inner;

const MAX_UPDATE_REQUEST_BYTES: usize = 8 * 1024;

fn require_host(inner: &Inner, headers: &HeaderMap) -> Result<(), Response> {
    // HeaderMap::get_all 是大小写不敏感的；必须恰好一个值且常量时间校验。
    let mut values = headers.get_all(HOST_TOKEN_HEADER).iter();
    let authorized = match (values.next(), values.next()) {
        (Some(value), None) => value
            .to_str()
            .map(|token| inner.host_token().verify_header(Some(token)))
            .unwrap_or(false),
        _ => false,
    };
    if authorized {
        Ok(())
    } else {
        Err((
            StatusCode::UNAUTHORIZED,
            Json(json!({"code": "host_token_required", "error": "需要启动器主界面凭据"})),
        )
            .into_response())
    }
}

fn json_error(status: StatusCode, code: &'static str, message: impl Into<String>) -> Response {
    (status, Json(json!({"code": code, "error": message.into()}))).into_response()
}

fn invalid_request(message: impl Into<String>) -> Response {
    json_error(StatusCode::UNPROCESSABLE_ENTITY, "invalid_request", message)
}

fn action_error(error: UpdateActionError) -> Response {
    let status = StatusCode::from_u16(error.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    json_error(status, error.code, error.message)
}

fn parse_json<T: for<'de> Deserialize<'de>>(body: &Bytes) -> Result<T, Response> {
    if body.len() > MAX_UPDATE_REQUEST_BYTES {
        return Err(json_error(
            StatusCode::PAYLOAD_TOO_LARGE,
            "request_too_large",
            "更新请求体超过允许大小",
        ));
    }
    serde_json::from_slice::<T>(body).map_err(|_| invalid_request("更新请求格式无效"))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EmptyRequest {}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct IgnoreRequest {
    version: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct StartRequest {
    version: String,
    transaction_id: Option<String>,
}

fn with_blocker(inner: &Inner, mut snapshot: LauncherUpdateSnapshot) -> LauncherUpdateSnapshot {
    snapshot.blocked_reason = inner.launcher_update_blocker();
    snapshot
}

/// GET /api/launcher-update：只读，初始加载与 SSE 重连对账都不触发检查或安装。
pub async fn get_launcher_update(State(inner): State<Arc<Inner>>) -> Json<LauncherUpdateSnapshot> {
    Json(inner.launcher_update_snapshot())
}

/// POST /api/launcher-update/check：手动检查，不受自动检查开关限制，不排队。
pub async fn post_launcher_update_check(
    State(inner): State<Arc<Inner>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Err(response) = require_host(&inner, &headers) {
        return response;
    }
    if body.len() > MAX_UPDATE_REQUEST_BYTES {
        return json_error(
            StatusCode::PAYLOAD_TOO_LARGE,
            "request_too_large",
            "更新请求体超过允许大小",
        );
    }
    let empty: EmptyRequest = match if body.iter().all(|byte| byte.is_ascii_whitespace()) {
        serde_json::from_str("{}").map_err(|_| invalid_request("更新请求格式无效"))
    } else {
        parse_json::<EmptyRequest>(&body)
    } {
        Ok(empty) => empty,
        Err(response) => return response,
    };
    let _ = empty;
    inner.update_service().request_manual_check();
    Json(inner.launcher_update_snapshot()).into_response()
}

/// POST /api/launcher-update/ignore：只忽略精确的已确认候选版本；写盘成功才生效。
pub async fn post_launcher_update_ignore(
    State(inner): State<Arc<Inner>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Err(response) = require_host(&inner, &headers) {
        return response;
    }
    let request: IgnoreRequest = match parse_json(&body) {
        Ok(v) => v,
        Err(response) => return response,
    };
    match inner.update_service().ignore_candidate(&request.version) {
        Ok(snapshot) => Json(with_blocker(&inner, snapshot)).into_response(),
        Err(error) => action_error(error),
    }
}

/// POST /api/launcher-update/start：不排队；只有确认候选/平台包可用与统一状态允许时才启动一次。
pub async fn post_launcher_update_start(
    State(inner): State<Arc<Inner>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Err(response) = require_host(&inner, &headers) {
        return response;
    }
    let request: StartRequest = match parse_json(&body) {
        Ok(v) => v,
        Err(response) => return response,
    };
    match inner.start_launcher_update(&request.version, request.transaction_id.as_deref()) {
        Ok(snapshot) => Json(with_blocker(&inner, snapshot)).into_response(),
        Err(error) => action_error(error),
    }
}
