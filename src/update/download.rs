//! 更新包的限时下载、大小上限与流式 SHA-256 校验。
//!
//! 本模块只做一件事：把固定仓库 Release 的安装包下载到调用方指定的暂存目录里的临时文件，
//! 在流式写入的同时计算 SHA-256，并且只有实收字节数与清单 `size` 完全一致、摘要与清单
//! `sha256` 完全一致时才返回 [`DownloadOutcome`] 交给下一阶段（ZIP 校验/安装）。任何失败
//! （截断、超限、超时、跨主机重定向、摘要不符、写失败/磁盘不足、取消）都会删除半成品临时
//! 文件，绝不触碰安装树、可执行文件或运行中的 dsh。
//!
//! ## 信任边界与有界性
//! - 初始 URL 必须是 [`crate::update::release::canonical_asset_url`] 生成的固定仓库
//!   `https://github.com/chensir5173/dsh-web-launcher/releases/download/<tag>/<file>`；
//!   目标标签、普通文件名、正大小与 64 位小写十六进制摘要都要在进网前校验。
//! - 传输层不自动跟随重定向；下载层逐跳检查 `https`、无凭据/非默认端口/fragment、允许主机
//!   （`github.com` 仅限本仓库 Release 下载路径，或 GitHub 资产重定向主机
//!   `release-assets.githubusercontent.com`、`objects.githubusercontent.com`），并限制跳数。
//!   其他主机一律 [`DownloadError::CrossHostRedirect`]；任何一跳都不携带 GitHub 凭据。
//! - 响应字节上限为 `清单 size + limits.max_extra_bytes`；声明的 `Content-Length` 和实收
//!   字节都不能超过它，超限立即失败。声明或实收与清单大小不一致分别报 `Truncated` /
//!   `SizeMismatch`。
//! - 连接、单块读取闲置与整个下载过程（含全部重定向跳）分别受 `connect_timeout`、
//!   `idle_timeout`、`total_timeout` 约束；生产传输另有 reqwest 自身的连接/读取/请求超时。
//!
//! ## 可注入性（供测试与后续 CR-16/CR-18/CR-20 复用）
//! [`BoundDownloader`] 注入 [`DownloadTransport`]（流式传输）、[`DownloadWriterFactory`]
//! （临时文件写入）、[`DownloadClock`]（单调时钟）与 [`DownloadLimits`]；取消通过
//! [`CancelToken`] 协作检查。生产入口可用 [`DownloadLimits::build_reqwest_transport`] 配合
//! [`BoundDownloader::with_system_defaults`] 或直接调用 [`download_to_temp`]。
//! 测试用假 transport/writer/clock，不访问网络、不真实等待超时。

use crate::update::release::{DownloadTarget, canonical_asset_url};
use crate::update::semver::SemVer;
use crate::update::transport::{
    DownloadTransport, DownloadTransportError, HttpRequest, ReqwestDownloadTransport,
};
use sha2::{Digest, Sha256};
use std::error::Error;
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

/// 连接（及等待响应头）默认上限。
pub const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// 响应体相邻两块之间默认闲置上限。
pub const DEFAULT_IDLE_TIMEOUT: Duration = Duration::from_secs(30);
/// 单次下载（含所有重定向跳与响应体）默认总时耗上限。
pub const DEFAULT_TOTAL_TIMEOUT: Duration = Duration::from_secs(10 * 60);
/// 默认允许跟随的最大重定向次数。
pub const DEFAULT_MAX_REDIRECTS: usize = 5;
/// 默认在清单 size 之外允许的额外字节上限；超过 `size + 该值` 立即判为超限。
pub const DEFAULT_MAX_EXTRA_BYTES: u64 = 1024 * 1024;
/// GitHub Release 资产重定向允许的官方主机（仅 HTTPS）。
pub const ALLOWED_ASSET_REDIRECT_HOSTS: [&str; 2] = [
    "release-assets.githubusercontent.com",
    "objects.githubusercontent.com",
];
/// 固定仓库在 github.com 上的 Release 下载路径前缀。
const RELEASE_DOWNLOAD_PATH_PREFIX: &str = "/chensir5173/dsh-web-launcher/releases/download/";

/// 下载边界参数。默认值见本模块常量；调用方（及测试）可逐项覆盖。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DownloadLimits {
    /// 单跳连接并等待响应头的上限。
    pub connect_timeout: Duration,
    /// 响应体相邻两块读取之间的闲置上限。
    pub idle_timeout: Duration,
    /// 整个下载过程（所有重定向跳 + 响应体）的总时耗上限。
    pub total_timeout: Duration,
    /// 允许跟随的最大重定向次数（`0` 表示拒绝任何重定向）。
    pub max_redirects: usize,
    /// 响应字节上限 = 清单 `size` + 该额外字节数。
    pub max_extra_bytes: u64,
}

impl Default for DownloadLimits {
    fn default() -> Self {
        Self {
            connect_timeout: DEFAULT_CONNECT_TIMEOUT,
            idle_timeout: DEFAULT_IDLE_TIMEOUT,
            total_timeout: DEFAULT_TOTAL_TIMEOUT,
            max_redirects: DEFAULT_MAX_REDIRECTS,
            max_extra_bytes: DEFAULT_MAX_EXTRA_BYTES,
        }
    }
}

impl DownloadLimits {
    /// 使用这些超时参数构造基于 reqwest + rustls 的生产下载传输。
    pub fn build_reqwest_transport(&self) -> Result<Arc<dyn DownloadTransport>, String> {
        let transport = ReqwestDownloadTransport::new(
            self.connect_timeout,
            self.idle_timeout,
            self.total_timeout,
        )?;
        Ok(Arc::new(transport))
    }

    /// 清单 `size` 对应的响应字节上限（`size + max_extra_bytes`，溢出时饱和到 `u64::MAX`）。
    pub fn response_byte_limit(&self, manifest_size: u64) -> u64 {
        manifest_size.saturating_add(self.max_extra_bytes)
    }
}

/// 一次下载请求：已校验的 Release 下载目标 + 安装位置之外的暂存目录。
///
/// `destination_dir` 由调用方保证是这次更新事务的暂存目录（例如 `updater/transactions/<id>/`），
/// 不能是安装树或 dsh 数据目录；本模块只会在该目录内创建/删除临时文件，不会遍历或执行任何内容。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DownloadRequest {
    pub target: DownloadTarget,
    pub destination_dir: PathBuf,
}

impl DownloadRequest {
    pub fn new(target: DownloadTarget, destination_dir: impl Into<PathBuf>) -> Self {
        Self {
            target,
            destination_dir: destination_dir.into(),
        }
    }
}

/// 下载与校验全部通过后的结果，供 CR-16（ZIP 校验）与后续安装阶段消费。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DownloadOutcome {
    /// 完整包临时文件的绝对/调用方路径（位于 `destination_dir` 内）；失败时不会返回它。
    pub path: PathBuf,
    /// 实收字节数（已与清单 `size` 一致）。
    pub bytes: u64,
    /// 实算的 64 位小写十六进制 SHA-256（已与清单 `sha256` 一致）。
    pub sha256: String,
    /// 跟随的重定向次数（0 表示未重定向）。
    pub redirects: usize,
}

/// 下载失败分类；全部属于可重试错误（不自动无限重试），失败后不会留下半成品。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DownloadError {
    /// 下载目标字段非法：标签、文件名、大小或摘要格式错误。
    InvalidTarget(String),
    /// 初始 URL 不是固定仓库的 HTTPS Release 资产（含带凭据、非默认端口、查询串等）。
    ForbiddenUrl(String),
    /// 重定向到未允许的主机。
    CrossHostRedirect { from_host: String, to_host: String },
    /// 重定向本身不允许：非 HTTPS、带凭据/端口/fragment、非本仓库 Release 路径或缺少 Location。
    RedirectRejected(String),
    /// 重定向次数超过配置上限。
    TooManyRedirects { max_redirects: usize },
    /// 最终响应不是 200。
    HttpStatus { status: u16 },
    /// 声明长度或实收字节超过 `size + max_extra_bytes`。
    ResponseTooLarge { limit: u64, declared: Option<u64> },
    /// 实收（或声明的 Content-Length）小于清单 `size`。
    Truncated { expected: u64, actual: u64 },
    /// 实收（或声明的 Content-Length）大于清单 `size`（未超过字节上限）。
    SizeMismatch { expected: u64, actual: u64 },
    /// 实收字节数正确，但 SHA-256 与清单不一致。
    DigestMismatch { expected: String, actual: String },
    /// 连接/等待响应头超过上限。
    ConnectTimeout(String),
    /// 读取响应体闲置超过上限。
    IdleTimeout(String),
    /// 整个下载过程总时耗超过上限。
    TotalTimeout(String),
    /// 调用方在下载前或下载途中取消。
    Cancelled,
    /// 传输层非超时失败（连接失败、读取失败等）。
    TransportFailed(String),
    /// 写临时文件、创建暂存目录或落盘失败。
    WriteFailed(String),
    /// 写入临时文件时空间不足。
    DiskFull(String),
    /// 主错误之外，清理半成品临时文件也失败（半成品路径与原因在消息里）。
    CleanupFailed(String),
}

impl fmt::Display for DownloadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidTarget(message) => write!(f, "下载目标无效：{message}"),
            Self::ForbiddenUrl(message) => write!(f, "下载 URL 不被允许：{message}"),
            Self::CrossHostRedirect { from_host, to_host } => {
                write!(f, "拒绝跨主机重定向：{from_host} -> {to_host}")
            }
            Self::RedirectRejected(message) => write!(f, "拒绝重定向：{message}"),
            Self::TooManyRedirects { max_redirects } => {
                write!(f, "重定向次数过多（上限 {max_redirects}）")
            }
            Self::HttpStatus { status } => write!(f, "下载响应状态码异常：HTTP {status}"),
            Self::ResponseTooLarge { limit, declared } => match declared {
                Some(declared) => {
                    write!(f, "下载响应过大（声明 {declared} 字节，上限 {limit} 字节）")
                }
                None => write!(f, "下载响应过大（实收超过上限 {limit} 字节）"),
            },
            Self::Truncated { expected, actual } => {
                write!(
                    f,
                    "下载内容被截断（期望 {expected} 字节，实际 {actual} 字节）"
                )
            }
            Self::SizeMismatch { expected, actual } => {
                write!(
                    f,
                    "下载大小与清单不一致（期望 {expected} 字节，实际 {actual} 字节）"
                )
            }
            Self::DigestMismatch { expected, actual } => {
                write!(
                    f,
                    "下载内容 SHA-256 与清单不一致（期望 {expected}，实际 {actual}）"
                )
            }
            Self::ConnectTimeout(message) => write!(f, "连接超时：{message}"),
            Self::IdleTimeout(message) => write!(f, "读取闲置超时：{message}"),
            Self::TotalTimeout(message) => write!(f, "下载总时耗超时：{message}"),
            Self::Cancelled => write!(f, "下载已取消"),
            Self::TransportFailed(message) => write!(f, "下载传输失败：{message}"),
            Self::WriteFailed(message) => write!(f, "写入下载临时文件失败：{message}"),
            Self::DiskFull(message) => write!(f, "磁盘空间不足：{message}"),
            Self::CleanupFailed(message) => write!(f, "清理下载半成品失败：{message}"),
        }
    }
}

impl Error for DownloadError {}

/// 可注入的单调时钟抽象；返回自任意固定原点起的单调时长，只用于比较差值。
pub trait DownloadClock: Send + Sync {
    fn now(&self) -> Duration;
}

/// 生产用单调时钟（进程内共享 `Instant` 原点）。
#[derive(Clone, Copy, Debug, Default)]
pub struct SystemClock;

impl DownloadClock for SystemClock {
    fn now(&self) -> Duration {
        static ORIGIN: OnceLock<Instant> = OnceLock::new();
        ORIGIN.get_or_init(Instant::now).elapsed()
    }
}

/// 流式写入临时文件的抽象；每收到一块响应体就调用一次 [`DownloadWriter::write_chunk`]。
pub trait DownloadWriter: Send {
    /// 追加写入一块字节；失败时下载层删除半成品并返回写错误。
    fn write_chunk(&mut self, chunk: &[u8]) -> io::Result<()>;
    /// 所有字节写入并校验通过后的收尾（flush/sync）；失败同样删除临时文件。
    fn finish(&mut self) -> io::Result<()>;
}

/// 创建临时文件写入器的抽象；测试可注入失败/记录写入器。
pub trait DownloadWriterFactory: Send + Sync {
    fn create(&self, path: &Path) -> io::Result<Box<dyn DownloadWriter>>;
}

/// 生产写入器工厂：独占新建临时文件（Unix 0600），逐块写真实文件。
#[derive(Clone, Copy, Debug, Default)]
pub struct FileWriterFactory;

struct FileWriter {
    file: File,
}

impl DownloadWriter for FileWriter {
    fn write_chunk(&mut self, chunk: &[u8]) -> io::Result<()> {
        self.file.write_all(chunk)
    }

    fn finish(&mut self) -> io::Result<()> {
        self.file.flush()?;
        self.file.sync_all()
    }
}

impl DownloadWriterFactory for FileWriterFactory {
    fn create(&self, path: &Path) -> io::Result<Box<dyn DownloadWriter>> {
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let file = options.open(path)?;
        Ok(Box::new(FileWriter { file }))
    }
}

/// 协作式取消标记；调用方置位后，下载层在打开响应前、每块读取前后和收尾前检查并清理半成品。
#[derive(Clone, Debug, Default)]
pub struct CancelToken {
    flag: Arc<AtomicBool>,
}

impl CancelToken {
    pub fn new() -> Self {
        Self::default()
    }

    /// 标记取消（幂等）。
    pub fn cancel(&self) {
        self.flag.store(true, Ordering::SeqCst);
    }

    pub fn is_cancelled(&self) -> bool {
        self.flag.load(Ordering::SeqCst)
    }
}

/// 有界下载器：组合传输、时钟、写入器与边界参数。
///
/// 典型生产用法：
/// ```ignore
/// let limits = DownloadLimits::default();
/// let transport = limits.build_reqwest_transport()?;
/// let downloader = BoundDownloader::with_system_defaults(transport); // 使用默认 limits
/// // 若需自定义 limits：BoundDownloader::new(transport, Arc::new(SystemClock), Arc::new(FileWriterFactory), limits)
/// let outcome = downloader.download(&request, &cancel).await?;
/// ```
pub struct BoundDownloader {
    transport: Arc<dyn DownloadTransport>,
    clock: Arc<dyn DownloadClock>,
    writers: Arc<dyn DownloadWriterFactory>,
    limits: DownloadLimits,
}

impl BoundDownloader {
    pub fn new(
        transport: Arc<dyn DownloadTransport>,
        clock: Arc<dyn DownloadClock>,
        writers: Arc<dyn DownloadWriterFactory>,
        limits: DownloadLimits,
    ) -> Self {
        Self {
            transport,
            clock,
            writers,
            limits,
        }
    }

    /// 使用 `SystemClock`、`FileWriterFactory` 与默认 [`DownloadLimits`]。
    pub fn with_system_defaults(transport: Arc<dyn DownloadTransport>) -> Self {
        Self::new(
            transport,
            Arc::new(SystemClock),
            Arc::new(FileWriterFactory),
            DownloadLimits::default(),
        )
    }

    pub fn limits(&self) -> &DownloadLimits {
        &self.limits
    }

    /// 执行一次有界下载并流式校验 SHA-256。
    ///
    /// 成功时返回指向暂存目录内完整临时文件的 [`DownloadOutcome`]；任何失败都会尝试删除
    /// 本次创建的临时文件（清理失败会返回 [`DownloadError::CleanupFailed`] 并在消息里保留原错误
    /// 与半成品路径），不会留下可被误当作安装包的半文件。
    pub async fn download(
        &self,
        request: &DownloadRequest,
        cancel: &CancelToken,
    ) -> Result<DownloadOutcome, DownloadError> {
        let mut temp_path: Option<PathBuf> = None;
        let result = self.download_inner(request, cancel, &mut temp_path).await;
        match result {
            Ok(outcome) => Ok(outcome),
            Err(error) => {
                if let Some(path) = temp_path.as_deref()
                    && let Err(cleanup_error) = discard_temp(path)
                {
                    return Err(DownloadError::CleanupFailed(format!(
                        "{error}；清理半成品 {} 失败：{cleanup_error}",
                        path.display()
                    )));
                }
                Err(error)
            }
        }
    }

    async fn download_inner(
        &self,
        request: &DownloadRequest,
        cancel: &CancelToken,
        temp_path: &mut Option<PathBuf>,
    ) -> Result<DownloadOutcome, DownloadError> {
        let target = &request.target;
        validate_target(target)?;
        if cancel.is_cancelled() {
            return Err(DownloadError::Cancelled);
        }
        let mut current_url = parse_initial_url(target)?;
        let clock = self.clock.as_ref();
        let started = clock.now();
        let limit = self.limits.response_byte_limit(target.size);
        let mut redirects = 0usize;

        loop {
            if cancel.is_cancelled() {
                return Err(DownloadError::Cancelled);
            }
            let before_open = clock.now();
            let total_before_open = before_open.saturating_sub(started);
            if total_before_open > self.limits.total_timeout {
                return Err(DownloadError::TotalTimeout(format!(
                    "耗时 {} ms，上限 {} ms",
                    duration_ms(total_before_open),
                    duration_ms(self.limits.total_timeout)
                )));
            }
            let hop_started = before_open;
            let open_result = self
                .transport
                .open(HttpRequest::get(current_url.as_str()))
                .await;
            let after_open = clock.now();
            if cancel.is_cancelled() {
                return Err(DownloadError::Cancelled);
            }
            let hop_elapsed = after_open.saturating_sub(hop_started);
            if hop_elapsed > self.limits.connect_timeout {
                return Err(DownloadError::ConnectTimeout(format!(
                    "耗时 {} ms，上限 {} ms",
                    duration_ms(hop_elapsed),
                    duration_ms(self.limits.connect_timeout)
                )));
            }
            let total_after_open = after_open.saturating_sub(started);
            if total_after_open > self.limits.total_timeout {
                return Err(DownloadError::TotalTimeout(format!(
                    "耗时 {} ms，上限 {} ms",
                    duration_ms(total_after_open),
                    duration_ms(self.limits.total_timeout)
                )));
            }
            let (head, mut body) = match open_result {
                Ok(pair) => pair,
                Err(DownloadTransportError::Timeout(message)) => {
                    return Err(DownloadError::ConnectTimeout(message));
                }
                Err(DownloadTransportError::Idle(message)) => {
                    return Err(DownloadError::IdleTimeout(message));
                }
                Err(DownloadTransportError::Failed(message)) => {
                    return Err(DownloadError::TransportFailed(message));
                }
            };

            if is_redirect_status(head.status) {
                let Some(location) = head.location.as_deref() else {
                    return Err(DownloadError::RedirectRejected(format!(
                        "HTTP {} 重定向缺少 Location",
                        head.status
                    )));
                };
                if redirects >= self.limits.max_redirects {
                    return Err(DownloadError::TooManyRedirects {
                        max_redirects: self.limits.max_redirects,
                    });
                }
                let next_url = resolve_redirect(&current_url, location)?;
                drop(body);
                redirects += 1;
                current_url = next_url;
                continue;
            }
            if head.status != 200 {
                return Err(DownloadError::HttpStatus {
                    status: head.status,
                });
            }

            if let Some(declared) = head.content_length {
                if declared > limit {
                    return Err(DownloadError::ResponseTooLarge {
                        limit,
                        declared: Some(declared),
                    });
                }
                if declared < target.size {
                    return Err(DownloadError::Truncated {
                        expected: target.size,
                        actual: declared,
                    });
                }
                if declared > target.size {
                    return Err(DownloadError::SizeMismatch {
                        expected: target.size,
                        actual: declared,
                    });
                }
            }

            if cancel.is_cancelled() {
                return Err(DownloadError::Cancelled);
            }
            fs::create_dir_all(&request.destination_dir).map_err(|error| {
                map_write_error(
                    &format!("无法创建下载暂存目录 {}", request.destination_dir.display()),
                    error,
                )
            })?;
            let path = unique_temp_path(&request.destination_dir, &target.file);
            *temp_path = Some(path.clone());
            let mut writer = self.writers.create(&path).map_err(|error| {
                map_write_error(&format!("无法创建下载临时文件 {}", path.display()), error)
            })?;

            let mut hasher = Sha256::new();
            let mut received: u64 = 0;
            let mut last_activity = clock.now();
            loop {
                if cancel.is_cancelled() {
                    return Err(DownloadError::Cancelled);
                }
                let before_read = clock.now();
                let total_before_read = before_read.saturating_sub(started);
                if total_before_read > self.limits.total_timeout {
                    return Err(DownloadError::TotalTimeout(format!(
                        "耗时 {} ms，上限 {} ms",
                        duration_ms(total_before_read),
                        duration_ms(self.limits.total_timeout)
                    )));
                }
                let idle_before_read = before_read.saturating_sub(last_activity);
                if idle_before_read > self.limits.idle_timeout {
                    return Err(DownloadError::IdleTimeout(format!(
                        "耗时 {} ms，上限 {} ms",
                        duration_ms(idle_before_read),
                        duration_ms(self.limits.idle_timeout)
                    )));
                }
                let chunk_result = body.next_chunk().await;
                let now = clock.now();
                if cancel.is_cancelled() {
                    return Err(DownloadError::Cancelled);
                }
                let idle_elapsed = now.saturating_sub(last_activity);
                if idle_elapsed > self.limits.idle_timeout {
                    return Err(DownloadError::IdleTimeout(format!(
                        "耗时 {} ms，上限 {} ms",
                        duration_ms(idle_elapsed),
                        duration_ms(self.limits.idle_timeout)
                    )));
                }
                let total_elapsed = now.saturating_sub(started);
                if total_elapsed > self.limits.total_timeout {
                    return Err(DownloadError::TotalTimeout(format!(
                        "耗时 {} ms，上限 {} ms",
                        duration_ms(total_elapsed),
                        duration_ms(self.limits.total_timeout)
                    )));
                }
                last_activity = now;
                let chunk = match chunk_result {
                    Ok(chunk) => chunk,
                    Err(DownloadTransportError::Timeout(message)) => {
                        return Err(DownloadError::IdleTimeout(message));
                    }
                    Err(DownloadTransportError::Idle(message)) => {
                        return Err(DownloadError::IdleTimeout(message));
                    }
                    Err(DownloadTransportError::Failed(message)) => {
                        return Err(DownloadError::TransportFailed(message));
                    }
                };
                let Some(chunk) = chunk else {
                    break;
                };
                if chunk.is_empty() {
                    continue;
                }
                let chunk_len = chunk.len() as u64;
                let Some(new_received) = received.checked_add(chunk_len) else {
                    return Err(DownloadError::ResponseTooLarge {
                        limit,
                        declared: None,
                    });
                };
                if new_received > limit {
                    return Err(DownloadError::ResponseTooLarge {
                        limit,
                        declared: None,
                    });
                }
                writer.write_chunk(&chunk).map_err(|error| {
                    map_write_error(&format!("写入下载临时文件 {} 失败", path.display()), error)
                })?;
                hasher.update(&chunk);
                received = new_received;
            }

            if cancel.is_cancelled() {
                return Err(DownloadError::Cancelled);
            }
            if received != target.size {
                if received < target.size {
                    return Err(DownloadError::Truncated {
                        expected: target.size,
                        actual: received,
                    });
                }
                return Err(DownloadError::SizeMismatch {
                    expected: target.size,
                    actual: received,
                });
            }
            let actual_sha256 = format!("{:x}", hasher.finalize());
            if actual_sha256 != target.sha256 {
                return Err(DownloadError::DigestMismatch {
                    expected: target.sha256.clone(),
                    actual: actual_sha256,
                });
            }
            writer.finish().map_err(|error| {
                map_write_error(&format!("落盘下载临时文件 {} 失败", path.display()), error)
            })?;
            *temp_path = None;
            return Ok(DownloadOutcome {
                path,
                bytes: received,
                sha256: actual_sha256,
                redirects,
            });
        }
    }
}

/// 便捷入口：使用系统时钟、真实文件写入器与默认 [`DownloadLimits`] 执行一次有界下载。
pub async fn download_to_temp(
    transport: Arc<dyn DownloadTransport>,
    request: &DownloadRequest,
    cancel: &CancelToken,
) -> Result<DownloadOutcome, DownloadError> {
    BoundDownloader::with_system_defaults(transport)
        .download(request, cancel)
        .await
}

/// 构造生产用有界下载器：按 `limits` 创建 reqwest 传输，并注入系统时钟与真实文件写入。
pub fn system_bound_downloader(limits: DownloadLimits) -> Result<BoundDownloader, String> {
    let transport = limits.build_reqwest_transport()?;
    Ok(BoundDownloader::new(
        transport,
        Arc::new(SystemClock),
        Arc::new(FileWriterFactory),
        limits,
    ))
}

fn duration_ms(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

fn validate_target(target: &DownloadTarget) -> Result<(), DownloadError> {
    SemVer::parse_strict_tag(&target.tag).map_err(|error| {
        DownloadError::InvalidTarget(format!("标签 {:?} 无效：{error}", target.tag))
    })?;
    if target.file.is_empty()
        || target.file.contains('/')
        || target.file.contains('\\')
        || target.file.chars().any(char::is_control)
        || Path::new(&target.file)
            .file_name()
            .and_then(|name| name.to_str())
            != Some(target.file.as_str())
    {
        return Err(DownloadError::InvalidTarget(format!(
            "资产文件名 {:?} 不安全",
            target.file
        )));
    }
    if target.size == 0 {
        return Err(DownloadError::InvalidTarget(
            "清单包大小必须大于 0".to_string(),
        ));
    }
    if target.sha256.len() != 64
        || !target
            .sha256
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return Err(DownloadError::InvalidTarget(
            "清单 sha256 必须是 64 位小写十六进制字符串".to_string(),
        ));
    }
    let canonical =
        canonical_asset_url(&target.tag, &target.file).map_err(DownloadError::InvalidTarget)?;
    if target.url != canonical {
        return Err(DownloadError::ForbiddenUrl(format!(
            "下载 URL 不是固定仓库 Release 资产：{:?}",
            target.url
        )));
    }
    Ok(())
}

fn parse_initial_url(target: &DownloadTarget) -> Result<reqwest::Url, DownloadError> {
    let url = reqwest::Url::parse(&target.url)
        .map_err(|error| DownloadError::ForbiddenUrl(format!("下载 URL 无法解析：{error}")))?;
    check_url_shape(&url, "初始下载 URL")?;
    let host = url.host_str().unwrap_or("").to_ascii_lowercase();
    if host != "github.com" {
        return Err(DownloadError::ForbiddenUrl(format!(
            "下载初始主机必须是 github.com，实际 {host:?}"
        )));
    }
    if !url.path().starts_with(RELEASE_DOWNLOAD_PATH_PREFIX) {
        return Err(DownloadError::ForbiddenUrl(format!(
            "下载路径不是本仓库 Release 资产：{:?}",
            url.path()
        )));
    }
    if url.query().is_some() || url.fragment().is_some() {
        return Err(DownloadError::ForbiddenUrl(
            "初始下载 URL 不允许查询串或 fragment".to_string(),
        ));
    }
    Ok(url)
}

fn check_url_shape(url: &reqwest::Url, context: &str) -> Result<(), DownloadError> {
    if url.scheme() != "https" {
        return Err(DownloadError::ForbiddenUrl(format!(
            "{context} 必须是 HTTPS：{url}"
        )));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(DownloadError::ForbiddenUrl(format!(
            "{context} 不允许携带凭据"
        )));
    }
    if url.port().is_some() {
        return Err(DownloadError::ForbiddenUrl(format!(
            "{context} 不允许非默认端口：{url}"
        )));
    }
    Ok(())
}

fn resolve_redirect(current: &reqwest::Url, location: &str) -> Result<reqwest::Url, DownloadError> {
    let next = current
        .join(location)
        .map_err(|error| DownloadError::RedirectRejected(format!("Location 无效：{error}")))?;
    validate_redirect_url(current, next)
}

fn validate_redirect_url(
    current: &reqwest::Url,
    next: reqwest::Url,
) -> Result<reqwest::Url, DownloadError> {
    let from_host = current.host_str().unwrap_or("").to_ascii_lowercase();
    let to_host = next.host_str().unwrap_or("").to_ascii_lowercase();
    if next.scheme() != "https" {
        return Err(DownloadError::RedirectRejected(format!(
            "拒绝非 HTTPS 重定向：{next}"
        )));
    }
    if !next.username().is_empty() || next.password().is_some() {
        return Err(DownloadError::RedirectRejected(
            "拒绝携带凭据的重定向".to_string(),
        ));
    }
    if next.port().is_some() {
        return Err(DownloadError::RedirectRejected(format!(
            "拒绝非默认端口的重定向：{next}"
        )));
    }
    if next.fragment().is_some() {
        return Err(DownloadError::RedirectRejected(
            "拒绝带 fragment 的重定向".to_string(),
        ));
    }
    if ALLOWED_ASSET_REDIRECT_HOSTS.contains(&to_host.as_str()) {
        return Ok(next);
    }
    if to_host == "github.com" {
        if next.path().starts_with(RELEASE_DOWNLOAD_PATH_PREFIX) && next.query().is_none() {
            return Ok(next);
        }
        return Err(DownloadError::RedirectRejected(format!(
            "拒绝重定向到非本仓库 Release 下载路径：{}",
            next.path()
        )));
    }
    Err(DownloadError::CrossHostRedirect { from_host, to_host })
}

fn is_redirect_status(status: u16) -> bool {
    matches!(status, 301 | 302 | 303 | 307 | 308)
}

static TEMP_SEQUENCE: AtomicU64 = AtomicU64::new(0);

fn unique_temp_path(destination_dir: &Path, file_name: &str) -> PathBuf {
    let sequence = TEMP_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    destination_dir.join(format!(".{file_name}.{pid}.{sequence}.part"))
}

#[cfg(not(unix))]
fn is_disk_full(error: &io::Error) -> bool {
    matches!(error.kind(), io::ErrorKind::StorageFull)
}

#[cfg(unix)]
fn is_disk_full(error: &io::Error) -> bool {
    // ENOSPC（28）在部分 Unix 上未必映射为 StorageFull，需要再按原始错误码兜底。
    matches!(error.kind(), io::ErrorKind::StorageFull) || error.raw_os_error() == Some(28)
}

fn map_write_error(context: &str, error: io::Error) -> DownloadError {
    if is_disk_full(&error) {
        DownloadError::DiskFull(format!("{context}：{error}"))
    } else {
        DownloadError::WriteFailed(format!("{context}：{error}"))
    }
}

fn discard_temp(path: &Path) -> Result<(), String> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(format!("{}（{}）", error, path.display())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn response_byte_limit_saturates_instead_of_wrapping() {
        let limits = DownloadLimits {
            max_extra_bytes: 8,
            ..DownloadLimits::default()
        };
        assert_eq!(limits.response_byte_limit(10), 18);
        assert_eq!(limits.response_byte_limit(u64::MAX), u64::MAX);
    }

    #[test]
    fn response_limit_defaults_are_bounded() {
        let limits = DownloadLimits::default();
        assert_eq!(limits.max_redirects, 5);
        assert_eq!(limits.response_byte_limit(0), DEFAULT_MAX_EXTRA_BYTES);
        assert!(limits.connect_timeout > Duration::ZERO);
        assert!(limits.idle_timeout > Duration::ZERO);
        assert!(limits.total_timeout >= limits.connect_timeout);
    }
}
