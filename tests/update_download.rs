//! CR-15：有界下载与流式 SHA-256 校验。
//!
//! 测试注入假 transport / writer / clock，不访问真实网络，也不真实等待超时。

#[allow(dead_code)]
#[path = "support/mod.rs"]
mod support;

use dsh_web_launcher::update::download::{
    BoundDownloader, CancelToken, DownloadClock, DownloadError, DownloadLimits, DownloadRequest,
    DownloadWriter, DownloadWriterFactory, FileWriterFactory, download_to_temp,
    system_bound_downloader,
};
use dsh_web_launcher::update::release::{DownloadTarget, canonical_asset_url};
use dsh_web_launcher::update::transport::{
    DownloadBody, DownloadChunkFuture, DownloadHead, DownloadOpenFuture, DownloadTransport,
    DownloadTransportError, HttpRequest,
};
use sha2::{Digest, Sha256};
use std::collections::VecDeque;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use support::TestDir;

const TAG: &str = "v0.2.0";
const FILE: &str = "dsh-web-launcher-0.2.0-macos-arm64.zip";

fn sha256_hex(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn make_target(file: &str, size: u64, sha256: &str) -> DownloadTarget {
    let url = canonical_asset_url(TAG, file).expect("canonical asset url");
    DownloadTarget {
        release_id: 42,
        asset_id: 7,
        tag: TAG.to_string(),
        file: file.to_string(),
        size,
        sha256: sha256.to_string(),
        url,
    }
}

fn target_for(bytes: &[u8]) -> DownloadTarget {
    make_target(FILE, bytes.len() as u64, &sha256_hex(bytes))
}

fn entries(path: &Path) -> Vec<String> {
    match fs::read_dir(path) {
        Ok(read_dir) => {
            let mut names: Vec<String> = read_dir
                .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            names.sort();
            names
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Vec::new(),
        Err(error) => panic!("read_dir {} 失败：{error}", path.display()),
    }
}

// ---------- 假时钟 ----------

struct FakeClock {
    now: Mutex<Duration>,
}

impl FakeClock {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            now: Mutex::new(Duration::ZERO),
        })
    }

    fn advance(&self, ms: u64) {
        if ms == 0 {
            return;
        }
        let mut now = self.now.lock().unwrap();
        *now += Duration::from_millis(ms);
    }
}

impl DownloadClock for FakeClock {
    fn now(&self) -> Duration {
        *self.now.lock().unwrap()
    }
}

// ---------- 假传输 ----------

#[derive(Clone)]
enum Step {
    Chunk {
        bytes: Vec<u8>,
        delay_ms: u64,
        cancel_after: bool,
    },
    Eof {
        delay_ms: u64,
    },
    Error {
        error: DownloadTransportError,
        delay_ms: u64,
    },
}

impl Step {
    fn chunk(bytes: &[u8], delay_ms: u64) -> Self {
        Self::Chunk {
            bytes: bytes.to_vec(),
            delay_ms,
            cancel_after: false,
        }
    }

    fn cancel_after_chunk(bytes: &[u8], delay_ms: u64) -> Self {
        Self::Chunk {
            bytes: bytes.to_vec(),
            delay_ms,
            cancel_after: true,
        }
    }

    fn eof(delay_ms: u64) -> Self {
        Self::Eof { delay_ms }
    }

    fn error(error: DownloadTransportError, delay_ms: u64) -> Self {
        Self::Error { error, delay_ms }
    }
}

#[derive(Clone)]
enum OpenResult {
    Redirect {
        status: u16,
        location: Option<String>,
    },
    Final {
        content_length: Option<u64>,
        steps: Vec<Step>,
    },
    Status {
        status: u16,
    },
    Error(DownloadTransportError),
}

#[derive(Clone)]
struct Hop {
    expect_url: Option<String>,
    open_delay_ms: u64,
    result: OpenResult,
}

impl Hop {
    fn final_hop(content_length: Option<u64>, steps: Vec<Step>) -> Self {
        Self {
            expect_url: None,
            open_delay_ms: 0,
            result: OpenResult::Final {
                content_length,
                steps,
            },
        }
    }

    fn final_hop_delayed(
        open_delay_ms: u64,
        content_length: Option<u64>,
        steps: Vec<Step>,
    ) -> Self {
        Self {
            expect_url: None,
            open_delay_ms,
            result: OpenResult::Final {
                content_length,
                steps,
            },
        }
    }

    fn redirect(status: u16, location: impl Into<String>) -> Self {
        Self {
            expect_url: None,
            open_delay_ms: 0,
            result: OpenResult::Redirect {
                status,
                location: Some(location.into()),
            },
        }
    }

    fn redirect_without_location(status: u16) -> Self {
        Self {
            expect_url: None,
            open_delay_ms: 0,
            result: OpenResult::Redirect {
                status,
                location: None,
            },
        }
    }

    fn status(status: u16) -> Self {
        Self {
            expect_url: None,
            open_delay_ms: 0,
            result: OpenResult::Status { status },
        }
    }

    fn error(error: DownloadTransportError, open_delay_ms: u64) -> Self {
        Self {
            expect_url: None,
            open_delay_ms,
            result: OpenResult::Error(error),
        }
    }

    fn expecting(mut self, url: impl Into<String>) -> Self {
        self.expect_url = Some(url.into());
        self
    }
}

#[derive(Default)]
struct FakeState {
    hops: VecDeque<Hop>,
    requests: Vec<String>,
}

struct FakeTransport {
    clock: Arc<FakeClock>,
    cancel: Option<CancelToken>,
    state: Mutex<FakeState>,
}

impl FakeTransport {
    fn new(clock: Arc<FakeClock>) -> Arc<Self> {
        Arc::new(Self {
            clock,
            cancel: None,
            state: Mutex::new(FakeState::default()),
        })
    }

    fn with_cancel(clock: Arc<FakeClock>, cancel: CancelToken) -> Arc<Self> {
        Arc::new(Self {
            clock,
            cancel: Some(cancel),
            state: Mutex::new(FakeState::default()),
        })
    }

    fn script(&self, hops: Vec<Hop>) {
        let mut state = self.state.lock().unwrap();
        state.hops = hops.into();
        state.requests.clear();
    }

    fn requests(&self) -> Vec<String> {
        self.state.lock().unwrap().requests.clone()
    }

    fn remaining_hops(&self) -> usize {
        self.state.lock().unwrap().hops.len()
    }
}

struct EmptyBody;

impl DownloadBody for EmptyBody {
    fn next_chunk(&mut self) -> DownloadChunkFuture<'_> {
        Box::pin(async { Ok(None) })
    }
}

struct FakeBody {
    steps: VecDeque<Step>,
    clock: Arc<FakeClock>,
    cancel: Option<CancelToken>,
}

impl DownloadBody for FakeBody {
    fn next_chunk(&mut self) -> DownloadChunkFuture<'_> {
        Box::pin(async move {
            let Some(step) = self.steps.pop_front() else {
                return Ok(None);
            };
            match step {
                Step::Chunk {
                    bytes,
                    delay_ms,
                    cancel_after,
                } => {
                    self.clock.advance(delay_ms);
                    if cancel_after && let Some(token) = &self.cancel {
                        token.cancel();
                    }
                    Ok(Some(bytes))
                }
                Step::Eof { delay_ms } => {
                    self.clock.advance(delay_ms);
                    Ok(None)
                }
                Step::Error { error, delay_ms } => {
                    self.clock.advance(delay_ms);
                    Err(error)
                }
            }
        })
    }
}

impl DownloadTransport for FakeTransport {
    fn open(&self, request: HttpRequest) -> DownloadOpenFuture<'_> {
        Box::pin(async move {
            let hop = {
                let mut state = self.state.lock().unwrap();
                state.requests.push(request.url.clone());
                assert!(request.if_none_match.is_none(), "下载请求不应携带条件头");
                state
                    .hops
                    .pop_front()
                    .unwrap_or_else(|| panic!("未预期的下载请求：{}", request.url))
            };
            if let Some(expected) = &hop.expect_url {
                assert_eq!(&request.url, expected, "请求 URL 与脚本不一致");
            }
            self.clock.advance(hop.open_delay_ms);
            match hop.result {
                OpenResult::Redirect { status, location } => Ok((
                    DownloadHead {
                        status,
                        location,
                        content_length: None,
                    },
                    Box::new(EmptyBody) as Box<dyn DownloadBody>,
                )),
                OpenResult::Status { status } => Ok((
                    DownloadHead {
                        status,
                        location: None,
                        content_length: None,
                    },
                    Box::new(EmptyBody) as Box<dyn DownloadBody>,
                )),
                OpenResult::Final {
                    content_length,
                    steps,
                } => Ok((
                    DownloadHead {
                        status: 200,
                        location: None,
                        content_length,
                    },
                    Box::new(FakeBody {
                        steps: steps.into(),
                        clock: Arc::clone(&self.clock),
                        cancel: self.cancel.clone(),
                    }) as Box<dyn DownloadBody>,
                )),
                OpenResult::Error(error) => Err(error),
            }
        })
    }
}

// ---------- 假写入器（真实创建并写入临时文件，可注入失败） ----------

struct WriterState {
    created: Vec<PathBuf>,
    chunks: usize,
    bytes: usize,
    stored: Vec<u8>,
    fail_create: Option<io::ErrorKind>,
    fail_chunk_at: Option<(usize, io::ErrorKind)>,
    fail_finish: Option<io::ErrorKind>,
}

impl WriterState {
    fn new() -> Self {
        Self {
            created: Vec::new(),
            chunks: 0,
            bytes: 0,
            stored: Vec::new(),
            fail_create: None,
            fail_chunk_at: None,
            fail_finish: None,
        }
    }
}

#[derive(Clone)]
struct FakeWriters {
    state: Arc<Mutex<WriterState>>,
}

impl FakeWriters {
    fn new() -> Self {
        Self {
            state: Arc::new(Mutex::new(WriterState::new())),
        }
    }

    fn with_state(configure: impl FnOnce(&mut WriterState)) -> Self {
        let writers = Self::new();
        configure(&mut writers.state.lock().unwrap());
        writers
    }

    fn fail_create(kind: io::ErrorKind) -> Self {
        Self::with_state(|state| state.fail_create = Some(kind))
    }

    fn fail_chunk_at(index: usize, kind: io::ErrorKind) -> Self {
        Self::with_state(|state| state.fail_chunk_at = Some((index, kind)))
    }

    fn fail_finish(kind: io::ErrorKind) -> Self {
        Self::with_state(|state| state.fail_finish = Some(kind))
    }

    fn chunks(&self) -> usize {
        self.state.lock().unwrap().chunks
    }

    fn bytes(&self) -> usize {
        self.state.lock().unwrap().bytes
    }

    fn stored(&self) -> Vec<u8> {
        self.state.lock().unwrap().stored.clone()
    }

    fn created(&self) -> Vec<PathBuf> {
        self.state.lock().unwrap().created.clone()
    }
}

struct FakeFileWriter {
    file: fs::File,
    state: Arc<Mutex<WriterState>>,
}

impl DownloadWriter for FakeFileWriter {
    fn write_chunk(&mut self, chunk: &[u8]) -> io::Result<()> {
        let mut state = self.state.lock().unwrap();
        let index = state.chunks;
        if let Some((at, kind)) = state.fail_chunk_at
            && index == at
        {
            return Err(io::Error::new(
                kind,
                format!("注入的写入失败（第 {index} 块）"),
            ));
        }
        self.file.write_all(chunk)?;
        state.chunks += 1;
        state.bytes += chunk.len();
        state.stored.extend_from_slice(chunk);
        Ok(())
    }

    fn finish(&mut self) -> io::Result<()> {
        let fail_finish = self.state.lock().unwrap().fail_finish;
        if let Some(kind) = fail_finish {
            return Err(io::Error::new(kind, "注入的落盘失败"));
        }
        self.file.flush()
    }
}

impl DownloadWriterFactory for FakeWriters {
    fn create(&self, path: &Path) -> io::Result<Box<dyn DownloadWriter>> {
        let mut state = self.state.lock().unwrap();
        if let Some(kind) = state.fail_create {
            return Err(io::Error::new(kind, "注入的创建临时文件失败"));
        }
        let file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)?;
        state.created.push(path.to_path_buf());
        drop(state);
        Ok(Box::new(FakeFileWriter {
            file,
            state: Arc::clone(&self.state),
        }))
    }
}

fn make_downloader(
    transport: Arc<dyn DownloadTransport>,
    clock: Arc<FakeClock>,
    writers: FakeWriters,
    limits: DownloadLimits,
) -> BoundDownloader {
    BoundDownloader::new(transport, clock, Arc::new(writers), limits)
}

fn expect_write_error(error: &DownloadError, disk_full: bool) {
    if disk_full {
        assert!(
            matches!(error, DownloadError::DiskFull(_)),
            "期望 DiskFull，实际 {error:?}"
        );
    } else {
        assert!(
            matches!(error, DownloadError::WriteFailed(_)),
            "期望 WriteFailed，实际 {error:?}"
        );
    }
}

// ---------- 成功路径 ----------

#[tokio::test]
async fn downloads_through_allowed_github_redirect_and_streams_verified_temp_file() {
    let dir = TestDir::new("update-download-success");
    let destination = dir.join("transactions/tx-1");
    let payload = b"PK\x03\x04launcher-package-payload-0123456789".to_vec();
    let target = target_for(&payload);
    let clock = FakeClock::new();
    let transport = FakeTransport::new(Arc::clone(&clock));
    let redirect_url = "https://release-assets.githubusercontent.com/github-production-release-asset-123?sp=r&sv=2024-01-01";
    transport.script(vec![
        Hop::redirect(302, redirect_url).expecting(target.url.clone()),
        Hop::final_hop(
            Some(payload.len() as u64),
            vec![
                Step::chunk(&payload[..8], 10),
                Step::chunk(&payload[8..20], 10),
                Step::chunk(&payload[20..], 10),
                Step::eof(0),
            ],
        )
        .expecting(redirect_url),
    ]);
    let writers = FakeWriters::new();
    let downloader = make_downloader(
        transport.clone(),
        clock.clone(),
        writers.clone(),
        DownloadLimits::default(),
    );
    let outcome = downloader
        .download(
            &DownloadRequest::new(target.clone(), &destination),
            &CancelToken::new(),
        )
        .await
        .expect("合法下载应成功");
    assert_eq!(outcome.bytes, payload.len() as u64);
    assert_eq!(outcome.sha256, target.sha256);
    assert_eq!(outcome.redirects, 1);
    assert_eq!(outcome.path.parent(), Some(destination.as_path()));
    let temp_name = outcome
        .path
        .file_name()
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    assert!(
        temp_name.starts_with(&format!(".{}.", target.file)),
        "临时文件名：{temp_name}"
    );
    assert!(temp_name.ends_with(".part"), "临时文件名：{temp_name}");
    assert_eq!(writers.chunks(), 3);
    assert_eq!(writers.bytes(), payload.len());
    assert_eq!(writers.stored(), payload);
    assert_eq!(fs::read(&outcome.path).unwrap(), payload);
    assert_eq!(
        transport.requests(),
        vec![target.url.clone(), redirect_url.to_string()]
    );
    assert_eq!(transport.remaining_hops(), 0);
    assert_eq!(entries(&destination), vec![temp_name]);
}

#[tokio::test]
async fn exact_manifest_size_with_zero_extra_bytes_limit_succeeds() {
    let dir = TestDir::new("update-download-exact-size");
    let destination = dir.join("tx");
    let payload = b"exact-ten!".to_vec();
    assert_eq!(payload.len(), 10);
    let target = target_for(&payload);
    let clock = FakeClock::new();
    let transport = FakeTransport::new(Arc::clone(&clock));
    transport.script(vec![Hop::final_hop(
        Some(target.size),
        vec![
            Step::chunk(&payload[..5], 0),
            Step::chunk(&payload[5..], 0),
            Step::eof(0),
        ],
    )]);
    let writers = FakeWriters::new();
    let limits = DownloadLimits {
        max_extra_bytes: 0,
        ..DownloadLimits::default()
    };
    let downloader = make_downloader(transport, clock, writers.clone(), limits);
    let outcome = downloader
        .download(
            &DownloadRequest::new(target.clone(), &destination),
            &CancelToken::new(),
        )
        .await
        .expect("声明长度恰好等于上限且实收等于清单时允许");
    assert_eq!(outcome.bytes, 10);
    assert_eq!(outcome.sha256, target.sha256);
    assert_eq!(writers.bytes(), 10);
    assert_eq!(fs::read(&outcome.path).unwrap(), payload);
}

#[tokio::test]
async fn download_to_temp_helper_writes_real_file_without_content_length() {
    let dir = TestDir::new("update-download-helper");
    let destination = dir.join("tx");
    let payload = b"convenience-payload-0123456789".to_vec();
    let target = target_for(&payload);
    let clock = FakeClock::new();
    let transport = FakeTransport::new(Arc::clone(&clock));
    transport.script(vec![Hop::final_hop(
        None,
        vec![Step::chunk(&payload[..7], 0), Step::chunk(&payload[7..], 0)],
    )]);
    let outcome = download_to_temp(
        transport,
        &DownloadRequest::new(target.clone(), &destination),
        &CancelToken::new(),
    )
    .await
    .expect("无 Content-Length 时按实收字节与摘要校验");
    assert_eq!(outcome.bytes, target.size);
    assert_eq!(outcome.sha256, target.sha256);
    assert_eq!(outcome.redirects, 0);
    assert_eq!(fs::read(&outcome.path).unwrap(), payload);
    assert_eq!(
        entries(&destination),
        vec![
            outcome
                .path
                .file_name()
                .unwrap()
                .to_string_lossy()
                .into_owned()
        ]
    );
}

// ---------- 截断 / 大小不符 / 超限 ----------

#[tokio::test]
async fn truncated_body_is_rejected_and_partial_file_removed() {
    let dir = TestDir::new("update-download-truncated");
    let destination = dir.join("tx");
    let expected = b"0123456789";
    let target = make_target(FILE, 10, &sha256_hex(expected));
    let clock = FakeClock::new();
    let transport = FakeTransport::new(Arc::clone(&clock));
    transport.script(vec![Hop::final_hop(
        Some(10),
        vec![Step::chunk(b"0123", 0), Step::chunk(b"4", 0), Step::eof(0)],
    )]);
    let writers = FakeWriters::new();
    let downloader = make_downloader(transport, clock, writers.clone(), DownloadLimits::default());
    let error = downloader
        .download(
            &DownloadRequest::new(target, &destination),
            &CancelToken::new(),
        )
        .await
        .expect_err("截断响应必须失败");
    assert_eq!(
        error,
        DownloadError::Truncated {
            expected: 10,
            actual: 5
        }
    );
    assert!(error.to_string().contains("截断"));
    assert_eq!(writers.bytes(), 5);
    assert_eq!(entries(&destination), Vec::<String>::new());
}

#[tokio::test]
async fn declared_content_length_mismatch_is_rejected_before_creating_writer() {
    let expected = b"0123456789";
    let cases = [
        (
            Some(5u64),
            DownloadError::Truncated {
                expected: 10,
                actual: 5,
            },
        ),
        (
            Some(12u64),
            DownloadError::SizeMismatch {
                expected: 10,
                actual: 12,
            },
        ),
    ];
    for (declared, expected_error) in cases {
        let dir = TestDir::new("update-download-declared-mismatch");
        let destination = dir.join("tx");
        let target = make_target(FILE, 10, &sha256_hex(expected));
        let clock = FakeClock::new();
        let transport = FakeTransport::new(Arc::clone(&clock));
        transport.script(vec![Hop::final_hop(
            declared,
            vec![Step::chunk(expected, 0)],
        )]);
        let writers = FakeWriters::new();
        let downloader =
            make_downloader(transport, clock, writers.clone(), DownloadLimits::default());
        let error = downloader
            .download(
                &DownloadRequest::new(target, &destination),
                &CancelToken::new(),
            )
            .await
            .expect_err("声明的 Content-Length 与清单不符必须失败");
        assert_eq!(error, expected_error);
        assert!(writers.created().is_empty());
        assert_eq!(entries(&destination), Vec::<String>::new());
    }
}

#[tokio::test]
async fn declared_length_over_byte_limit_is_rejected_before_creating_writer() {
    let dir = TestDir::new("update-download-declared-limit");
    let destination = dir.join("tx");
    let expected = b"0123456789";
    let target = make_target(FILE, 10, &sha256_hex(expected));
    let clock = FakeClock::new();
    let transport = FakeTransport::new(Arc::clone(&clock));
    transport.script(vec![Hop::final_hop(
        Some(15),
        vec![Step::chunk(expected, 0)],
    )]);
    let writers = FakeWriters::new();
    let limits = DownloadLimits {
        max_extra_bytes: 4,
        ..DownloadLimits::default()
    };
    let downloader = make_downloader(transport, clock, writers.clone(), limits);
    let error = downloader
        .download(
            &DownloadRequest::new(target, &destination),
            &CancelToken::new(),
        )
        .await
        .expect_err("声明长度超过 size+max_extra 必须拒绝");
    assert_eq!(
        error,
        DownloadError::ResponseTooLarge {
            limit: 14,
            declared: Some(15)
        }
    );
    assert!(writers.created().is_empty());
    assert_eq!(entries(&destination), Vec::<String>::new());
}

#[tokio::test]
async fn body_bytes_at_limit_boundary_are_size_mismatch_and_beyond_are_too_large() {
    let expected = b"0123456789";
    let dir = TestDir::new("update-download-boundary-equal");
    let destination = dir.join("tx");
    let target = make_target(FILE, 10, &sha256_hex(expected));
    let clock = FakeClock::new();
    let transport = FakeTransport::new(Arc::clone(&clock));
    transport.script(vec![Hop::final_hop(
        None,
        vec![
            Step::chunk(b"0123456789", 0),
            Step::chunk(b"1234", 0),
            Step::eof(0),
        ],
    )]);
    let writers = FakeWriters::new();
    let limits = DownloadLimits {
        max_extra_bytes: 4,
        ..DownloadLimits::default()
    };
    let downloader = make_downloader(transport, clock, writers.clone(), limits.clone());
    let error = downloader
        .download(
            &DownloadRequest::new(target.clone(), &destination),
            &CancelToken::new(),
        )
        .await
        .expect_err("多出 4 字节但未超限应报大小不符");
    assert_eq!(
        error,
        DownloadError::SizeMismatch {
            expected: 10,
            actual: 14
        }
    );
    assert_eq!(writers.bytes(), 14);
    assert_eq!(entries(&destination), Vec::<String>::new());

    let dir = TestDir::new("update-download-boundary-over");
    let destination = dir.join("tx");
    let clock = FakeClock::new();
    let transport = FakeTransport::new(Arc::clone(&clock));
    transport.script(vec![Hop::final_hop(
        None,
        vec![
            Step::chunk(b"0123456789", 0),
            Step::chunk(b"12345", 0),
            Step::eof(0),
        ],
    )]);
    let writers = FakeWriters::new();
    let downloader = make_downloader(transport, clock, writers.clone(), limits);
    let error = downloader
        .download(
            &DownloadRequest::new(target, &destination),
            &CancelToken::new(),
        )
        .await
        .expect_err("实收超过 size+max_extra 必须报超限");
    assert_eq!(
        error,
        DownloadError::ResponseTooLarge {
            limit: 14,
            declared: None
        }
    );
    assert_eq!(writers.chunks(), 1);
    assert_eq!(writers.bytes(), 10);
    assert_eq!(entries(&destination), Vec::<String>::new());
}

#[tokio::test]
async fn zero_extra_bytes_limit_rejects_one_extra_byte() {
    let dir = TestDir::new("update-download-zero-extra");
    let destination = dir.join("tx");
    let expected = b"0123456789";
    let target = make_target(FILE, 10, &sha256_hex(expected));
    let clock = FakeClock::new();
    let transport = FakeTransport::new(Arc::clone(&clock));
    transport.script(vec![Hop::final_hop(
        None,
        vec![Step::chunk(b"0123456789", 0), Step::chunk(b"x", 0)],
    )]);
    let writers = FakeWriters::new();
    let limits = DownloadLimits {
        max_extra_bytes: 0,
        ..DownloadLimits::default()
    };
    let downloader = make_downloader(transport, clock, writers.clone(), limits);
    let error = downloader
        .download(
            &DownloadRequest::new(target, &destination),
            &CancelToken::new(),
        )
        .await
        .expect_err("max_extra=0 时多 1 字节即超限");
    assert_eq!(
        error,
        DownloadError::ResponseTooLarge {
            limit: 10,
            declared: None
        }
    );
    assert_eq!(writers.bytes(), 10);
    assert_eq!(entries(&destination), Vec::<String>::new());
}

// ---------- 慢响应 / 超时 ----------

#[tokio::test]
async fn slow_chunk_response_hits_idle_timeout_and_removes_partial_file() {
    let dir = TestDir::new("update-download-idle");
    let destination = dir.join("tx");
    let expected = b"0123456789";
    let target = make_target(FILE, 10, &sha256_hex(expected));
    let clock = FakeClock::new();
    let transport = FakeTransport::new(Arc::clone(&clock));
    transport.script(vec![Hop::final_hop_delayed(
        50,
        Some(10),
        vec![
            Step::chunk(b"0123", 300),
            Step::chunk(b"4567", 300),
            Step::chunk(b"89", 301),
            Step::eof(0),
        ],
    )]);
    let writers = FakeWriters::new();
    let limits = DownloadLimits {
        connect_timeout: Duration::from_millis(1_000),
        idle_timeout: Duration::from_millis(300),
        total_timeout: Duration::from_millis(5_000),
        max_redirects: 5,
        max_extra_bytes: 0,
    };
    let downloader = make_downloader(transport, clock, writers.clone(), limits);
    let error = downloader
        .download(
            &DownloadRequest::new(target, &destination),
            &CancelToken::new(),
        )
        .await
        .expect_err("慢响应必须命中闲置超时");
    assert!(
        matches!(error, DownloadError::IdleTimeout(_)),
        "实际错误：{error:?}"
    );
    assert_eq!(writers.chunks(), 2);
    assert_eq!(writers.bytes(), 8);
    assert_eq!(entries(&destination), Vec::<String>::new());
}

#[tokio::test]
async fn slow_response_head_hits_connect_timeout_without_creating_writer() {
    let dir = TestDir::new("update-download-connect");
    let destination = dir.join("tx");
    let expected = b"0123456789";
    let target = target_for(expected);
    let clock = FakeClock::new();
    let transport = FakeTransport::new(Arc::clone(&clock));
    transport.script(vec![
        Hop::final_hop_delayed(501, Some(10), vec![Step::chunk(expected, 0)])
            .expecting(target.url.clone()),
    ]);
    let writers = FakeWriters::new();
    let limits = DownloadLimits {
        connect_timeout: Duration::from_millis(500),
        idle_timeout: Duration::from_millis(500),
        total_timeout: Duration::from_millis(5_000),
        max_redirects: 5,
        max_extra_bytes: 0,
    };
    let downloader = make_downloader(transport.clone(), clock, writers.clone(), limits);
    let error = downloader
        .download(
            &DownloadRequest::new(target, &destination),
            &CancelToken::new(),
        )
        .await
        .expect_err("响应头超时必须失败");
    assert!(
        matches!(error, DownloadError::ConnectTimeout(_)),
        "实际错误：{error:?}"
    );
    assert_eq!(transport.requests().len(), 1);
    assert!(writers.created().is_empty());
    assert_eq!(entries(&destination), Vec::<String>::new());
}

#[tokio::test]
async fn total_timeout_bounds_whole_download_across_chunks() {
    let dir = TestDir::new("update-download-total-timeout");
    let destination = dir.join("tx");
    let payload = vec![b'a'; 90];
    let target = target_for(&payload);
    let clock = FakeClock::new();
    let transport = FakeTransport::new(Arc::clone(&clock));
    transport.script(vec![Hop::final_hop_delayed(
        100,
        Some(90),
        vec![
            Step::chunk(&payload[..30], 400),
            Step::chunk(&payload[30..60], 400),
            Step::chunk(&payload[60..], 400),
            Step::eof(0),
        ],
    )]);
    let writers = FakeWriters::new();
    let limits = DownloadLimits {
        connect_timeout: Duration::from_millis(1_000),
        idle_timeout: Duration::from_millis(600),
        total_timeout: Duration::from_millis(1_000),
        max_redirects: 5,
        max_extra_bytes: 0,
    };
    let downloader = make_downloader(transport, clock, writers.clone(), limits);
    let error = downloader
        .download(
            &DownloadRequest::new(target, &destination),
            &CancelToken::new(),
        )
        .await
        .expect_err("总时耗超时必须失败");
    assert!(
        matches!(error, DownloadError::TotalTimeout(_)),
        "实际错误：{error:?}"
    );
    assert_eq!(writers.chunks(), 2);
    assert_eq!(writers.bytes(), 60);
    assert_eq!(entries(&destination), Vec::<String>::new());
}

#[tokio::test]
async fn transport_errors_are_classified_and_failures_clean_up() {
    let open_cases = [
        (
            DownloadTransportError::Timeout("connect timed out".into()),
            DownloadError::ConnectTimeout("connect timed out".into()),
        ),
        (
            DownloadTransportError::Idle("head stalled".into()),
            DownloadError::IdleTimeout("head stalled".into()),
        ),
        (
            DownloadTransportError::Failed("dns failure".into()),
            DownloadError::TransportFailed("dns failure".into()),
        ),
    ];
    let expected_bytes = b"0123456789";
    for (transport_error, expected_error) in open_cases {
        let dir = TestDir::new("update-download-open-error");
        let destination = dir.join("tx");
        let target = target_for(expected_bytes);
        let clock = FakeClock::new();
        let transport = FakeTransport::new(Arc::clone(&clock));
        transport.script(vec![Hop::error(transport_error, 0)]);
        let writers = FakeWriters::new();
        let downloader =
            make_downloader(transport, clock, writers.clone(), DownloadLimits::default());
        let error = downloader
            .download(
                &DownloadRequest::new(target.clone(), &destination),
                &CancelToken::new(),
            )
            .await
            .expect_err("传输打开失败必须上报");
        assert_eq!(error, expected_error);
        assert!(writers.created().is_empty());
        assert_eq!(entries(&destination), Vec::<String>::new());
    }

    let body_cases = [
        (
            DownloadTransportError::Idle("stalled body".into()),
            DownloadError::IdleTimeout("stalled body".into()),
        ),
        (
            DownloadTransportError::Failed("connection reset".into()),
            DownloadError::TransportFailed("connection reset".into()),
        ),
    ];
    for (transport_error, expected_error) in body_cases {
        let dir = TestDir::new("update-download-body-error");
        let destination = dir.join("tx");
        let target = target_for(expected_bytes);
        let clock = FakeClock::new();
        let transport = FakeTransport::new(Arc::clone(&clock));
        transport.script(vec![Hop::final_hop(
            Some(10),
            vec![Step::chunk(b"0123", 0), Step::error(transport_error, 0)],
        )]);
        let writers = FakeWriters::new();
        let downloader =
            make_downloader(transport, clock, writers.clone(), DownloadLimits::default());
        let error = downloader
            .download(
                &DownloadRequest::new(target, &destination),
                &CancelToken::new(),
            )
            .await
            .expect_err("读取响应体失败必须上报");
        assert_eq!(error, expected_error);
        assert_eq!(writers.bytes(), 4);
        assert_eq!(entries(&destination), Vec::<String>::new());
    }
}

// ---------- 重定向 ----------

#[tokio::test]
async fn cross_host_redirects_are_rejected_before_contacting_new_host() {
    let payload = b"0123456789";
    let cases = [
        ("https://evil.example/asset.zip", "evil.example"),
        (
            "https://github.com.evil.example/chensir5173/dsh-web-launcher/releases/download/v0.2.0/file.zip",
            "github.com.evil.example",
        ),
        (
            "https://raw.githubusercontent.com/chensir5173/dsh-web-launcher/main/file.zip",
            "raw.githubusercontent.com",
        ),
        (
            "https://release-assets.githubusercontent.com.evil.example/x",
            "release-assets.githubusercontent.com.evil.example",
        ),
        (
            "https://objects.githubusercontent.com.evil.example/x",
            "objects.githubusercontent.com.evil.example",
        ),
    ];
    for (location, to_host) in cases {
        let dir = TestDir::new("update-download-cross-host");
        let destination = dir.join("tx");
        let target = target_for(payload);
        let clock = FakeClock::new();
        let transport = FakeTransport::new(Arc::clone(&clock));
        transport.script(vec![
            Hop::redirect(302, location).expecting(target.url.clone()),
        ]);
        let writers = FakeWriters::new();
        let downloader = make_downloader(
            transport.clone(),
            clock,
            writers.clone(),
            DownloadLimits::default(),
        );
        let error = downloader
            .download(
                &DownloadRequest::new(target.clone(), &destination),
                &CancelToken::new(),
            )
            .await
            .expect_err("跨主机重定向必须拒绝");
        assert_eq!(
            error,
            DownloadError::CrossHostRedirect {
                from_host: "github.com".into(),
                to_host: to_host.into(),
            }
        );
        assert_eq!(
            transport.requests(),
            vec![target.url.clone()],
            "不得联系未允许主机"
        );
        assert!(writers.created().is_empty());
        assert_eq!(entries(&destination), Vec::<String>::new());
    }
}

#[tokio::test]
async fn redirects_to_non_https_credentials_ports_or_other_repo_paths_are_rejected() {
    let payload = b"0123456789";
    let cases = [
        "http://release-assets.githubusercontent.com/github-production-release-asset/1",
        "https://user:secret@release-assets.githubusercontent.com/github-production-release-asset/1",
        "https://release-assets.githubusercontent.com:444/github-production-release-asset/1",
        "https://github.com/chensir5173/another-repo/releases/download/v0.2.0/file.zip",
        "https://github.com/chensir5173/dsh-web-launcher/releases/tag/v0.2.0",
        "https://github.com/chensir5173/dsh-web-launcher/releases/download/v0.2.0/file.zip?token=1",
        "https://github.com/chensir5173/dsh-web-launcher/releases/download/v0.2.0/file.zip#frag",
        "javascript:alert(1)",
    ];
    for location in cases {
        let dir = TestDir::new("update-download-bad-redirect");
        let destination = dir.join("tx");
        let target = target_for(payload);
        let clock = FakeClock::new();
        let transport = FakeTransport::new(Arc::clone(&clock));
        transport.script(vec![
            Hop::redirect(302, location).expecting(target.url.clone()),
        ]);
        let writers = FakeWriters::new();
        let downloader = make_downloader(
            transport.clone(),
            clock,
            writers.clone(),
            DownloadLimits::default(),
        );
        let result = downloader
            .download(
                &DownloadRequest::new(target.clone(), &destination),
                &CancelToken::new(),
            )
            .await;
        let error = match result {
            Ok(_) => panic!("Location {location:?} 应被拒绝"),
            Err(error) => error,
        };
        assert!(
            matches!(error, DownloadError::RedirectRejected(_)),
            "Location {location:?} 应被 RedirectRejected 拒绝，实际：{error:?}"
        );
        assert_eq!(transport.requests(), vec![target.url.clone()]);
        assert!(writers.created().is_empty());
        assert_eq!(entries(&destination), Vec::<String>::new());
    }

    let dir = TestDir::new("update-download-missing-location");
    let destination = dir.join("tx");
    let target = target_for(payload);
    let clock = FakeClock::new();
    let transport = FakeTransport::new(Arc::clone(&clock));
    transport.script(vec![Hop::redirect_without_location(302)]);
    let writers = FakeWriters::new();
    let downloader = make_downloader(transport, clock, writers.clone(), DownloadLimits::default());
    let error = downloader
        .download(
            &DownloadRequest::new(target, &destination),
            &CancelToken::new(),
        )
        .await
        .expect_err("缺少 Location 的重定向必须拒绝");
    assert!(
        matches!(error, DownloadError::RedirectRejected(_)),
        "实际错误：{error:?}"
    );
    assert!(writers.created().is_empty());
}

#[tokio::test]
async fn redirect_count_is_bounded_and_exact_max_succeeds() {
    let payload = b"0123456789";
    let dir = TestDir::new("update-download-redirect-exact");
    let destination = dir.join("tx");
    let target = target_for(payload);
    let clock = FakeClock::new();
    let transport = FakeTransport::new(Arc::clone(&clock));
    let asset_url = "https://objects.githubusercontent.com/github-production-release-asset/1";
    let first_url = target.url.clone();
    transport.script(vec![
        Hop::redirect(302, first_url.clone()),
        Hop::redirect(307, asset_url),
        Hop::final_hop(None, vec![Step::chunk(payload, 0), Step::eof(0)]),
    ]);
    let writers = FakeWriters::new();
    let limits = DownloadLimits {
        max_redirects: 2,
        ..DownloadLimits::default()
    };
    let downloader = make_downloader(transport.clone(), clock, writers.clone(), limits.clone());
    let outcome = downloader
        .download(
            &DownloadRequest::new(target.clone(), &destination),
            &CancelToken::new(),
        )
        .await
        .expect("恰好达到重定向上限应成功");
    assert_eq!(outcome.redirects, 2);
    assert_eq!(outcome.bytes, 10);
    assert_eq!(
        transport.requests(),
        vec![first_url.clone(), first_url, asset_url.to_string()]
    );
    assert_eq!(fs::read(&outcome.path).unwrap(), payload);

    let dir = TestDir::new("update-download-redirect-over");
    let destination = dir.join("tx");
    let target = target_for(payload);
    let clock = FakeClock::new();
    let transport = FakeTransport::new(Arc::clone(&clock));
    transport.script(vec![
        Hop::redirect(302, asset_url),
        Hop::redirect(302, asset_url),
        Hop::redirect(302, asset_url),
    ]);
    let writers = FakeWriters::new();
    let downloader = make_downloader(transport.clone(), clock, writers.clone(), limits);
    let error = downloader
        .download(
            &DownloadRequest::new(target.clone(), &destination),
            &CancelToken::new(),
        )
        .await
        .expect_err("超过重定向上限必须拒绝");
    assert_eq!(error, DownloadError::TooManyRedirects { max_redirects: 2 });
    assert_eq!(transport.requests().len(), 3);
    assert!(writers.created().is_empty());
    assert_eq!(entries(&destination), Vec::<String>::new());

    let dir = TestDir::new("update-download-redirect-zero");
    let destination = dir.join("tx");
    let target = target_for(payload);
    let clock = FakeClock::new();
    let transport = FakeTransport::new(Arc::clone(&clock));
    transport.script(vec![Hop::redirect(301, asset_url)]);
    let writers = FakeWriters::new();
    let limits = DownloadLimits {
        max_redirects: 0,
        ..DownloadLimits::default()
    };
    let downloader = make_downloader(transport, clock, writers.clone(), limits);
    let error = downloader
        .download(
            &DownloadRequest::new(target, &destination),
            &CancelToken::new(),
        )
        .await
        .expect_err("max_redirects=0 时重定向必须拒绝");
    assert_eq!(error, DownloadError::TooManyRedirects { max_redirects: 0 });
    assert!(writers.created().is_empty());
}

// ---------- 摘要、状态码、写失败、取消 ----------

#[tokio::test]
async fn digest_mismatch_is_rejected_and_real_temp_file_is_removed() {
    let dir = TestDir::new("update-download-digest");
    let destination = dir.join("tx");
    let payload = b"payload-bytes";
    let wrong = b"PAYLOAD-BYTES";
    assert_eq!(payload.len(), wrong.len());
    let target = make_target(FILE, payload.len() as u64, &sha256_hex(payload));
    let clock = FakeClock::new();
    let transport = FakeTransport::new(Arc::clone(&clock));
    transport.script(vec![Hop::final_hop(
        Some(wrong.len() as u64),
        vec![
            Step::chunk(&wrong[..5], 0),
            Step::chunk(&wrong[5..], 0),
            Step::eof(0),
        ],
    )]);
    let downloader = BoundDownloader::new(
        transport,
        clock,
        Arc::new(FileWriterFactory),
        DownloadLimits::default(),
    );
    let error = downloader
        .download(
            &DownloadRequest::new(target.clone(), &destination),
            &CancelToken::new(),
        )
        .await
        .expect_err("摘要不符必须失败");
    assert_eq!(
        error,
        DownloadError::DigestMismatch {
            expected: target.sha256.clone(),
            actual: sha256_hex(wrong),
        }
    );
    assert!(error.to_string().contains("SHA-256"));
    assert_eq!(entries(&destination), Vec::<String>::new());
}

#[tokio::test]
async fn non_200_status_is_reported() {
    let payload = b"0123456789";
    for status in [204u16, 403, 404, 500] {
        let dir = TestDir::new("update-download-status");
        let destination = dir.join("tx");
        let target = target_for(payload);
        let clock = FakeClock::new();
        let transport = FakeTransport::new(Arc::clone(&clock));
        transport.script(vec![Hop::status(status)]);
        let writers = FakeWriters::new();
        let downloader =
            make_downloader(transport, clock, writers.clone(), DownloadLimits::default());
        let error = downloader
            .download(
                &DownloadRequest::new(target, &destination),
                &CancelToken::new(),
            )
            .await
            .expect_err("非 200 状态必须失败");
        assert_eq!(error, DownloadError::HttpStatus { status });
        assert!(writers.created().is_empty());
        assert_eq!(entries(&destination), Vec::<String>::new());
    }
}

#[tokio::test]
async fn write_failures_and_disk_full_remove_partial_file() {
    let payload = b"0123456789";
    let cases: Vec<(&str, FakeWriters, bool)> = vec![
        (
            "create failed",
            FakeWriters::fail_create(io::ErrorKind::Other),
            false,
        ),
        (
            "create disk full",
            FakeWriters::fail_create(io::ErrorKind::StorageFull),
            true,
        ),
        (
            "chunk 1 write failed",
            FakeWriters::fail_chunk_at(1, io::ErrorKind::Other),
            false,
        ),
        (
            "chunk 1 disk full",
            FakeWriters::fail_chunk_at(1, io::ErrorKind::StorageFull),
            true,
        ),
        (
            "chunk 0 disk full",
            FakeWriters::fail_chunk_at(0, io::ErrorKind::StorageFull),
            true,
        ),
        (
            "finish failed",
            FakeWriters::fail_finish(io::ErrorKind::Other),
            false,
        ),
        (
            "finish disk full",
            FakeWriters::fail_finish(io::ErrorKind::StorageFull),
            true,
        ),
    ];
    for (label, writers, disk_full) in cases {
        let dir = TestDir::new("update-download-write-fail");
        let destination = dir.join("tx");
        let target = target_for(payload);
        let clock = FakeClock::new();
        let transport = FakeTransport::new(Arc::clone(&clock));
        transport.script(vec![Hop::final_hop(
            Some(10),
            vec![
                Step::chunk(&payload[..5], 0),
                Step::chunk(&payload[5..], 0),
                Step::eof(0),
            ],
        )]);
        let downloader =
            make_downloader(transport, clock, writers.clone(), DownloadLimits::default());
        let error = downloader
            .download(
                &DownloadRequest::new(target, &destination),
                &CancelToken::new(),
            )
            .await
            .expect_err("写失败必须上报");
        expect_write_error(&error, disk_full);
        assert_eq!(
            entries(&destination),
            Vec::<String>::new(),
            "{label}: 半成品必须清理"
        );
    }
}

#[tokio::test]
async fn write_failed_destination_path_is_rejected() {
    let dir = TestDir::new("update-download-dest-file");
    let blocked = dir.write("blocked", "not a directory");
    let payload = b"0123456789";
    let target = target_for(payload);
    let clock = FakeClock::new();
    let transport = FakeTransport::new(Arc::clone(&clock));
    transport.script(vec![Hop::final_hop(
        Some(10),
        vec![Step::chunk(payload, 0)],
    )]);
    let writers = FakeWriters::new();
    let downloader = make_downloader(transport, clock, writers.clone(), DownloadLimits::default());
    let error = downloader
        .download(&DownloadRequest::new(target, &blocked), &CancelToken::new())
        .await
        .expect_err("暂存目录不可创建时必须报写失败");
    expect_write_error(&error, false);
    assert!(writers.created().is_empty());
    assert_eq!(entries(dir.path()), vec!["blocked".to_string()]);
    assert_eq!(fs::read_to_string(&blocked).unwrap(), "not a directory");
}

struct DirWriterFactory;

struct FailingDirWriter;

impl DownloadWriter for FailingDirWriter {
    fn write_chunk(&mut self, _chunk: &[u8]) -> io::Result<()> {
        Err(io::Error::other("注入的写入失败"))
    }

    fn finish(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl DownloadWriterFactory for DirWriterFactory {
    fn create(&self, path: &Path) -> io::Result<Box<dyn DownloadWriter>> {
        fs::create_dir(path)?;
        Ok(Box::new(FailingDirWriter))
    }
}

#[tokio::test]
async fn cleanup_failure_reports_original_error_and_leaves_isolated_partial() {
    let dir = TestDir::new("update-download-cleanup-fail");
    let destination = dir.join("tx");
    let payload = b"0123456789";
    let target = target_for(payload);
    let clock = FakeClock::new();
    let transport = FakeTransport::new(Arc::clone(&clock));
    transport.script(vec![Hop::final_hop(
        Some(10),
        vec![Step::chunk(payload, 0)],
    )]);
    let downloader = BoundDownloader::new(
        transport,
        clock,
        Arc::new(DirWriterFactory),
        DownloadLimits::default(),
    );
    let error = downloader
        .download(
            &DownloadRequest::new(target, &destination),
            &CancelToken::new(),
        )
        .await
        .expect_err("写失败且清理失败必须报 CleanupFailed");
    match &error {
        DownloadError::CleanupFailed(message) => {
            assert!(message.contains("写入下载临时文件"), "{message}");
            assert!(message.contains("清理半成品"), "{message}");
            assert!(
                message.contains(&destination.display().to_string()),
                "{message}"
            );
        }
        other => panic!("期望 CleanupFailed，实际：{other:?}"),
    }
    let names = entries(&destination);
    assert_eq!(names.len(), 1);
    assert!(names[0].ends_with(".part"));
    assert!(destination.join(&names[0]).is_dir());
}

#[tokio::test]
async fn cancelled_download_cleans_temp_and_never_writes() {
    let dir = TestDir::new("update-download-cancel-pre");
    let destination = dir.join("tx");
    let payload = b"0123456789";
    let target = target_for(payload);
    let clock = FakeClock::new();
    let transport = FakeTransport::new(Arc::clone(&clock));
    let cancel = CancelToken::new();
    cancel.cancel();
    let writers = FakeWriters::new();
    let downloader = make_downloader(
        transport.clone(),
        clock.clone(),
        writers.clone(),
        DownloadLimits::default(),
    );
    let error = downloader
        .download(&DownloadRequest::new(target.clone(), &destination), &cancel)
        .await
        .expect_err("预取消必须返回 Cancelled");
    assert_eq!(error, DownloadError::Cancelled);
    assert!(transport.requests().is_empty());
    assert!(writers.created().is_empty());
    assert!(!destination.exists());
    assert_eq!(entries(&destination), Vec::<String>::new());

    let dir = TestDir::new("update-download-cancel-stream");
    let destination = dir.join("tx");
    let target = target_for(payload);
    let clock = FakeClock::new();
    let cancel = CancelToken::new();
    let transport = FakeTransport::with_cancel(Arc::clone(&clock), cancel.clone());
    transport.script(vec![Hop::final_hop(
        Some(10),
        vec![
            Step::chunk(b"0123", 0),
            Step::cancel_after_chunk(b"4567", 0),
            Step::chunk(b"89", 0),
            Step::eof(0),
        ],
    )]);
    let writers = FakeWriters::new();
    let downloader = make_downloader(transport, clock, writers.clone(), DownloadLimits::default());
    let error = downloader
        .download(&DownloadRequest::new(target, &destination), &cancel)
        .await
        .expect_err("流中取消必须返回 Cancelled");
    assert_eq!(error, DownloadError::Cancelled);
    assert_eq!(writers.chunks(), 1);
    assert_eq!(writers.bytes(), 4);
    assert_eq!(entries(&destination), Vec::<String>::new());
}

// ---------- 目标校验与字节算术边界 ----------

#[tokio::test]
async fn invalid_targets_and_forbidden_urls_never_reach_transport() {
    let dir = TestDir::new("update-download-invalid");
    let destination = dir.join("tx");
    let valid = target_for(b"0123456789");
    let mut cases: Vec<(&str, DownloadTarget, bool)> = Vec::new();

    let mut invalid_tag = valid.clone();
    invalid_tag.tag = "1.2.3".to_string();
    cases.push(("tag without v", invalid_tag, false));
    let mut prerelease_tag = valid.clone();
    prerelease_tag.tag = "v0.2.0-rc.1".to_string();
    cases.push(("prerelease tag", prerelease_tag, false));

    for bad_file in ["../evil.zip", "a/b.zip", "a\\b.zip", "evil\n.zip", ""] {
        let mut target = valid.clone();
        target.file = bad_file.to_string();
        cases.push(("unsafe file", target, false));
    }
    let mut upper_sha = valid.clone();
    upper_sha.sha256 = upper_sha.sha256.to_uppercase();
    cases.push(("uppercase sha", upper_sha, false));
    let mut short_sha = valid.clone();
    short_sha.sha256.truncate(63);
    cases.push(("short sha", short_sha, false));
    let mut bad_hex_sha = valid.clone();
    bad_hex_sha.sha256 = "g".repeat(64);
    cases.push(("non-hex sha", bad_hex_sha, false));
    let mut zero_size = valid.clone();
    zero_size.size = 0;
    cases.push(("zero size", zero_size, false));

    let mut http_url = valid.clone();
    http_url.url = valid.url.replace("https://", "http://");
    cases.push(("http url", http_url, true));
    let mut query_url = valid.clone();
    query_url.url = format!("{}?token=1", valid.url);
    cases.push(("query url", query_url, true));
    let mut port_url = valid.clone();
    port_url.url = valid
        .url
        .replace("https://github.com/", "https://github.com:444/");
    cases.push(("port url", port_url, true));
    let mut creds_url = valid.clone();
    creds_url.url = valid
        .url
        .replace("https://github.com/", "https://token@github.com/");
    cases.push(("credentials url", creds_url, true));
    let mut other_repo_url = valid.clone();
    other_repo_url.url = valid
        .url
        .replace("chensir5173/dsh-web-launcher", "attacker/other");
    cases.push(("other repo url", other_repo_url, true));
    let mut api_url = valid.clone();
    api_url.url = "https://api.github.com/repos/chensir5173/dsh-web-launcher/releases".to_string();
    cases.push(("api url", api_url, true));
    let mut wrong_file_url = valid.clone();
    wrong_file_url.url = canonical_asset_url(TAG, "other.zip").unwrap();
    cases.push(("different asset url", wrong_file_url, true));

    for (label, target, expect_forbidden_url) in cases {
        let clock = FakeClock::new();
        let transport = FakeTransport::new(Arc::clone(&clock));
        let writers = FakeWriters::new();
        let downloader = make_downloader(
            transport.clone(),
            clock,
            writers.clone(),
            DownloadLimits::default(),
        );
        let mut request = DownloadRequest::new(target, &destination);
        request.target.url = request.target.url.clone();
        let result = downloader.download(&request, &CancelToken::new()).await;
        let error = match result {
            Ok(_) => panic!("{label}: 应失败"),
            Err(error) => error,
        };
        if expect_forbidden_url {
            assert!(
                matches!(error, DownloadError::ForbiddenUrl(_)),
                "{label}: 实际 {error:?}"
            );
        } else {
            assert!(
                matches!(error, DownloadError::InvalidTarget(_)),
                "{label}: 实际 {error:?}"
            );
        }
        assert!(transport.requests().is_empty(), "{label}: 不应发起请求");
        assert!(writers.created().is_empty(), "{label}: 不应创建临时文件");
        assert!(!destination.exists(), "{label}: 不应创建暂存目录");
    }
}

#[test]
fn byte_limit_arithmetic_saturates_and_is_inclusive_bound() {
    let limits = DownloadLimits {
        max_extra_bytes: 4,
        ..DownloadLimits::default()
    };
    assert_eq!(limits.response_byte_limit(10), 14);
    assert_eq!(limits.response_byte_limit(u64::MAX - 1), u64::MAX);
    assert_eq!(limits.response_byte_limit(u64::MAX), u64::MAX);
    assert_eq!(
        DownloadLimits::default().response_byte_limit(0),
        1024 * 1024
    );
}

#[test]
fn reqwest_download_transport_builds_offline() {
    let transport = DownloadLimits::default()
        .build_reqwest_transport()
        .expect("reqwest rustls 下载客户端应可在离线构建");
    let _downloader = BoundDownloader::with_system_defaults(transport);
    assert!(system_bound_downloader(DownloadLimits::default()).is_ok());
}
