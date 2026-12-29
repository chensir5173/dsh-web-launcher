//! 启动器更新发现所用的公网 HTTP 传输边界。
//!
//! 业务层只构造固定仓库的 URL；传输层负责网络、超时与响应体积上限，并把
//! 条件请求和限流相关头返回给调用方。测试可注入 `HttpTransport` 假实现。

use std::future::Future;
use std::pin::Pin;
use std::time::Duration;

/// 每次 HTTP 请求最多读取的响应体字节数。
pub const MAX_RESPONSE_BYTES: usize = 16 * 1024 * 1024;
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
pub const REQUEST_USER_AGENT: &str = "dsh-web-launcher-updater/0.1";
pub const GITHUB_ACCEPT: &str = "application/vnd.github+json";
pub const GITHUB_API_VERSION: &str = "2022-11-28";

/// 传给传输实现的只读请求描述。当前只支持 GET（可带条件 ETag）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HttpRequest {
    pub url: String,
    pub if_none_match: Option<String>,
}

impl HttpRequest {
    pub fn get(url: impl Into<String>) -> Self {
        Self {
            url: url.into(),
            if_none_match: None,
        }
    }

    pub fn conditional(url: impl Into<String>, etag: Option<&str>) -> Self {
        Self {
            url: url.into(),
            if_none_match: etag.map(str::to_string),
        }
    }
}

/// 传输层的最小响应视图；非 200/304 由业务层按状态码描述错误。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HttpReply {
    pub status: u16,
    pub etag: Option<String>,
    pub link: Option<String>,
    pub rate_limit_remaining: Option<String>,
    pub retry_after: Option<String>,
    pub body: Vec<u8>,
}

pub type HttpFuture<'a> = Pin<Box<dyn Future<Output = Result<HttpReply, String>> + Send + 'a>>;

/// 公网 GET 的注入边界。实现必须不跟随未知域名、不返回不受限的响应体。
pub trait HttpTransport: Send + Sync {
    fn get(&self, request: HttpRequest) -> HttpFuture<'_>;
}

/// 流式下载响应头：只含下载层需要判定的状态、重定向与声明长度。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DownloadHead {
    pub status: u16,
    pub location: Option<String>,
    pub content_length: Option<u64>,
}

/// 流式下载传输错误的分类；下载层据此区分连接超时、闲置超时与其它失败。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DownloadTransportError {
    /// 建立连接或等待响应头超时。
    Timeout(String),
    /// 已建立响应后，读取下一块响应体闲置超时。
    Idle(String),
    /// 连接失败、响应头/响应体读取失败等非超时错误。
    Failed(String),
}

impl std::fmt::Display for DownloadTransportError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Timeout(message) | Self::Idle(message) | Self::Failed(message) => {
                f.write_str(message)
            }
        }
    }
}

impl std::error::Error for DownloadTransportError {}

/// 流式响应体的下一块读取结果：`Ok(None)` 表示正常结束（EOF）。
pub type DownloadChunkFuture<'a> =
    Pin<Box<dyn Future<Output = Result<Option<Vec<u8>>, DownloadTransportError>> + Send + 'a>>;

/// 逐块读取下载响应体的抽象，供下载层边读边写临时文件并更新 SHA-256。
pub trait DownloadBody: Send {
    fn next_chunk(&mut self) -> DownloadChunkFuture<'_>;
}

/// 一次打开下载响应（含响应头与响应体）的结果。
pub type DownloadOpenFuture<'a> = Pin<
    Box<
        dyn Future<Output = Result<(DownloadHead, Box<dyn DownloadBody>), DownloadTransportError>>
            + Send
            + 'a,
    >,
>;

/// 流式下载的注入边界。
///
/// 实现 MUST NOT 自动跟随重定向：由下载层逐跳校验 `Location` 的 HTTPS、允许主机
/// 与重定向次数；MUST NOT 附带任何 GitHub 凭据（鉴权头、Cookie 等）。
pub trait DownloadTransport: Send + Sync {
    fn open(&self, request: HttpRequest) -> DownloadOpenFuture<'_>;
}

struct ReqwestDownloadBody {
    response: reqwest::Response,
}

impl DownloadBody for ReqwestDownloadBody {
    fn next_chunk(&mut self) -> DownloadChunkFuture<'_> {
        Box::pin(async move {
            match self.response.chunk().await {
                Ok(Some(bytes)) => Ok(Some(bytes.to_vec())),
                Ok(None) => Ok(None),
                Err(error) if error.is_timeout() => Err(DownloadTransportError::Idle(format!(
                    "下载响应读取超时：{}",
                    error.without_url()
                ))),
                Err(error) => Err(DownloadTransportError::Failed(format!(
                    "读取下载响应失败：{}",
                    error.without_url()
                ))),
            }
        })
    }
}

/// 基于 reqwest + rustls 的流式下载传输实现。
///
/// 与 `ReqwestTransport` 分离：下载阶段不跟随重定向（由下载层逐跳校验），
/// 只使用单一值请求超时，不使用任何 GitHub API 头或凭据；连接、单次读取闲置与
/// 整个请求的时耗上限在创建客户端时设定。`reqwest` 的 `timeout` 覆盖单次请求
/// （包含连接），`read_timeout` 覆盖每次响应体读取的闲置超时。
pub struct ReqwestDownloadTransport {
    client: reqwest::Client,
}

impl ReqwestDownloadTransport {
    pub fn new(
        connect_timeout: Duration,
        idle_timeout: Duration,
        total_timeout: Duration,
    ) -> Result<Self, String> {
        let client = reqwest::Client::builder()
            .user_agent(REQUEST_USER_AGENT)
            .connect_timeout(connect_timeout)
            .read_timeout(idle_timeout)
            .timeout(total_timeout)
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|error| format!("无法初始化下载 HTTP 客户端：{error}"))?;
        Ok(Self { client })
    }
}

impl DownloadTransport for ReqwestDownloadTransport {
    fn open(&self, request: HttpRequest) -> DownloadOpenFuture<'_> {
        Box::pin(async move {
            let response = self
                .client
                .get(&request.url)
                .send()
                .await
                .map_err(|error| {
                    if error.is_timeout() {
                        DownloadTransportError::Timeout(format!(
                            "下载请求超时：{}",
                            error.without_url()
                        ))
                    } else {
                        DownloadTransportError::Failed(format!(
                            "下载请求失败：{}",
                            error.without_url()
                        ))
                    }
                })?;
            let status = response.status().as_u16();
            let headers = response.headers();
            let location = headers
                .get(reqwest::header::LOCATION)
                .and_then(|value| value.to_str().ok())
                .map(str::to_string);
            let content_length = headers
                .get(reqwest::header::CONTENT_LENGTH)
                .and_then(|value| value.to_str().ok())
                .and_then(|value| value.trim().parse::<u64>().ok());
            Ok((
                DownloadHead {
                    status,
                    location,
                    content_length,
                },
                Box::new(ReqwestDownloadBody { response }) as Box<dyn DownloadBody>,
            ))
        })
    }
}

/// 基于 reqwest + rustls（webpki roots）的生产传输实现。
pub struct ReqwestTransport {
    client: reqwest::Client,
}

impl ReqwestTransport {
    pub fn new() -> Result<Self, String> {
        let client = reqwest::Client::builder()
            .user_agent(REQUEST_USER_AGENT)
            .connect_timeout(CONNECT_TIMEOUT)
            .timeout(REQUEST_TIMEOUT)
            .redirect(reqwest::redirect::Policy::limited(5))
            .build()
            .map_err(|error| format!("无法初始化更新 HTTP 客户端：{error}"))?;
        Ok(Self { client })
    }
}

impl HttpTransport for ReqwestTransport {
    fn get(&self, request: HttpRequest) -> HttpFuture<'_> {
        Box::pin(async move {
            let mut builder = self
                .client
                .get(&request.url)
                .header(reqwest::header::ACCEPT, GITHUB_ACCEPT)
                .header("X-GitHub-Api-Version", GITHUB_API_VERSION);
            if let Some(etag) = &request.if_none_match {
                builder = builder.header(reqwest::header::IF_NONE_MATCH, etag);
            }
            let response = builder
                .send()
                .await
                .map_err(|error| format!("公网请求失败：{error}"))?;
            let status = response.status().as_u16();
            let headers = response.headers();
            let header_string = |name: &str| -> Option<String> {
                headers
                    .get(name)
                    .and_then(|value| value.to_str().ok())
                    .map(str::to_string)
            };
            let declared_length =
                header_string("content-length").and_then(|value| value.trim().parse::<u64>().ok());
            if declared_length.is_some_and(|length| length > MAX_RESPONSE_BYTES as u64) {
                return Err(format!(
                    "公网响应体过大（Content-Length {declared_length:?} 字节，上限 {MAX_RESPONSE_BYTES} 字节）"
                ));
            }
            let etag = header_string("etag");
            let link = header_string("link");
            let rate_limit_remaining = header_string("x-ratelimit-remaining");
            let retry_after = header_string("retry-after");
            let body = response
                .bytes()
                .await
                .map_err(|error| format!("读取公网响应失败：{error}"))?;
            if body.len() > MAX_RESPONSE_BYTES {
                return Err(format!(
                    "公网响应体过大（{} 字节，上限 {MAX_RESPONSE_BYTES} 字节）",
                    body.len()
                ));
            }
            Ok(HttpReply {
                status,
                etag,
                link,
                rate_limit_remaining,
                retry_after,
                body: body.to_vec(),
            })
        })
    }
}
