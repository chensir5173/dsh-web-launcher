//! 生产原位安装端口：受管预检 → 精确事务 → 校验解包 → 更新交接 → 真实提交入口。
//!
//! 本模块不自行切换、不停止 dsh、不启动或等待监督者；那些边界由 transaction、
//! handoff、switch/supervisor/health/commit 负责。端口只拥有提交前的工作与清理。

use super::archive;
use super::delivery::{self, InstallExpectation};
use super::download::{self, CancelToken, DownloadLimits, DownloadOutcome, DownloadRequest};
use super::handoff::{self, CommittedUpdateHandoff, UpdateHandoffInput};
use super::recovery;
use super::release;
use super::service::{
    InstallCancelFuture, InstallCompletion, InstallFuture, InstallOutcome, InstallRequest,
    UpdateInstall,
};
use super::transaction::{
    self, LaunchContext, TransactionLock, TransactionLockRole, TransactionPath, TransactionPhase,
    TransactionSpec, TransactionStartOutcome,
};
use crate::process::Inner;
use crate::retention::{self, ProcessObserver, SystemObserver};
use std::fs;
use std::fs::OpenOptions;
use std::future::Future;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use tokio::sync::watch;

/// 端口对一个安装尝试的外部副作用边界。生产实现直接调用既有受管协议；
/// 测试可替换这些副作用以验证开始、取消、交接和提交分支，而不触网或启动真实监督者。
/// 事务状态机、尝试独占、锁与取消均不在此 trait 中，始终由真实端口执行。
trait InstallRuntime: Send + Sync {
    fn preflight(&self) -> Result<(PathBuf, &'static str, InstallExpectation), String>;
    fn progress(
        &self,
        inner: Arc<Inner>,
        txid: String,
        phase: &'static str,
        detail: &'static str,
        completed: Option<u64>,
        total: Option<u64>,
    ) -> Pin<Box<dyn Future<Output = Result<(), StageError>> + Send>>;
    fn download(
        &self,
        request: &InstallRequest,
        txdir: &Path,
        token: &CancelToken,
    ) -> Pin<Box<dyn Future<Output = Result<DownloadOutcome, String>> + Send>>;
    fn inspect_extract(
        &self,
        outcome: &DownloadOutcome,
        expected: &InstallExpectation,
        txdir: &Path,
    ) -> Result<(), StageError>;
    fn handoff(
        &self,
        inner: &Arc<Inner>,
        txid: &str,
        target: &str,
    ) -> Result<CommittedUpdateHandoff, StageError>;
    fn commit(
        &self,
        inner: Arc<Inner>,
        txid: String,
        target: String,
    ) -> Pin<Box<dyn Future<Output = Result<(), CommitRejection>> + Send>>;
}

struct CommitRejection {
    code: String,
    message: String,
}

/// 生产唯一实现：每一段都进入既有的下载/归档/交接/提交入口。
struct SystemRuntime;

impl InstallRuntime for SystemRuntime {
    fn preflight(&self) -> Result<(PathBuf, &'static str, InstallExpectation), String> {
        host_preflight()
    }

    fn progress(
        &self,
        inner: Arc<Inner>,
        txid: String,
        phase: &'static str,
        detail: &'static str,
        completed: Option<u64>,
        total: Option<u64>,
    ) -> Pin<Box<dyn Future<Output = Result<(), StageError>> + Send>> {
        Box::pin(async move { progress(&inner, &txid, phase, detail, completed, total) })
    }

    fn download(
        &self,
        request: &InstallRequest,
        txdir: &Path,
        token: &CancelToken,
    ) -> Pin<Box<dyn Future<Output = Result<DownloadOutcome, String>> + Send>> {
        let download = request.download.clone();
        let destination = transaction::package_dir(txdir);
        let token = token.clone();
        Box::pin(async move {
            let downloader = download::system_bound_downloader(DownloadLimits::default())?;
            let outcome = downloader
                .download(&DownloadRequest::new(download, destination), &token)
                .await
                .map_err(|error| format!("下载或摘要校验失败：{error}"))?;
            Ok(outcome)
        })
    }

    fn inspect_extract(
        &self,
        outcome: &DownloadOutcome,
        expected: &InstallExpectation,
        txdir: &Path,
    ) -> Result<(), StageError> {
        let validated = archive::inspect_archive(&outcome.path, expected).map_err(|error| {
            StageError::new("verifying", format!("更新包结构/清单校验失败：{error}"))
        })?;
        if validated.archive_sha256 != outcome.sha256 {
            return Err(StageError::new(
                "verifying",
                "归档自算摘要与下载层已确认摘要不一致".to_string(),
            ));
        }
        archive::extract_validated(&outcome.path, expected, &transaction::unpacked_dir(txdir))
            .map(|_| ())
            .map_err(|error| {
                StageError::new(
                    "unpacked",
                    format!("更新包安全解包/平台签名自洽校验失败：{error}"),
                )
            })
    }

    fn handoff(
        &self,
        inner: &Arc<Inner>,
        txid: &str,
        target: &str,
    ) -> Result<CommittedUpdateHandoff, StageError> {
        let input = UpdateHandoffInput::from_inner(inner, txid, target);
        let observer: &dyn ProcessObserver = &SystemObserver;
        handoff::commit_update_handoff(&input, observer).map_err(|error| {
            StageError::new(
                "handoff-prepared",
                format!("准备或写入更新交接失败：{error}"),
            )
        })
    }

    fn commit(
        &self,
        inner: Arc<Inner>,
        txid: String,
        target: String,
    ) -> Pin<Box<dyn Future<Output = Result<(), CommitRejection>> + Send>> {
        Box::pin(async move {
            inner
                .commit_prepared_update(&txid, &target)
                .await
                .map(|_| ())
                .map_err(|error| CommitRejection {
                    code: error.code.to_string(),
                    message: error.message,
                })
        })
    }
}

/// 组合根创建、在 Inner 启动后台调度和 HTTP 服务之前注入。
///
/// 端口只保留 Inner 的弱引用；启动中的安装任务在开始时 upgrade 并持有 Arc，防止
/// Inner 在提交中途被释放。构造器不创建事务、不联网、不写文件。
pub struct RealInstallPort {
    inner: Weak<Inner>,
    args: Vec<String>,
    runtime: Arc<dyn InstallRuntime>,
    attempts: Mutex<std::collections::HashMap<String, Arc<Attempt>>>,
}

impl RealInstallPort {
    /// args 是重启上下文使用的一次快照；应来自实际启动参数，不能包含凭据。
    pub fn new(inner: &Arc<Inner>, args: Vec<String>) -> Self {
        Self {
            inner: Arc::downgrade(inner),
            args,
            runtime: Arc::new(SystemRuntime),
            attempts: Mutex::new(std::collections::HashMap::new()),
        }
    }
}

/// 端口只对真实的受管且可写安装开放；开发树、只交付安装与写探测失败全部拒绝，
/// 不创建事务或进度。此检查不会改为调用路径，UI 的交付按钮仍由交付层负责。
fn host_preflight() -> Result<(PathBuf, &'static str, InstallExpectation), String> {
    let platform = release::host_platform()?;
    // 原位切换的 Windows 受管白名单已实现；macOS 应用包不能用 Windows 的文件集合
    // 代表，当前端口没有建立其完整 bundle 切换路径，必须在创建事务前进拒绝。
    if platform != "windows-x64" {
        return Err(format!(
            "真实原位安装端口当前只支持 windows-x64，尚不支持 {platform}；不会创建不完整的切换事务"
        ));
    }
    let version = env!("CARGO_PKG_VERSION");
    let expected = InstallExpectation::for_platform(platform, version)?;
    let root = delivery::current_install_root()?;
    let classification = delivery::classify_install_root(&root, &expected);
    if !classification.is_managed() {
        return Err(format!(
            "当前安装不是可原位更新的受管安装：{}",
            classification.reason().unwrap_or("布局不符合受管标准")
        ));
    }
    delivery::probe_install_root_writable(&root)?;
    Ok((root, platform, expected))
}

fn validate_request(
    request: &InstallRequest,
    platform: &str,
) -> Result<InstallExpectation, String> {
    transaction::validate_transaction_id(&request.transaction_id)
        .map_err(|error| format!("更新事务编号无效：{error}"))?;
    request
        .candidate
        .validate()
        .map_err(|error| format!("候选快照无效：{error}"))?;
    request
        .candidate
        .manifest
        .validate()
        .map_err(|error| format!("更新清单无效：{error}"))?;
    let candidate = &request.candidate;
    if candidate.version != candidate.manifest.version
        || candidate.tag != candidate.manifest.tag
        || candidate.tag != request.download.tag
    {
        return Err("候选、清单与下载目标的版本/标签不一致".to_string());
    }
    let package = candidate
        .manifest
        .packages
        .get(platform)
        .ok_or_else(|| format!("候选清单没有当前平台 {platform} 的包"))?;
    let download_target = &request.download;
    if package.file != download_target.file
        || package.size != download_target.size
        || package.sha256 != download_target.sha256
        || candidate.tag != download_target.tag
    {
        return Err("下载目标与已确认候选清单不一致，拒绝下载".to_string());
    }
    if candidate.release_id != Some(download_target.release_id) {
        return Err("候选快照的 releaseId 与下载目标不一致".to_string());
    }
    let expected = InstallExpectation::for_platform(platform, &candidate.version)?;
    if expected.version == env!("CARGO_PKG_VERSION") {
        return Err("目标版本与当前运行版本相同，拒绝回写".to_string());
    }
    Ok(expected)
}

fn managed_paths(root: &Path, platform: &str) -> Result<Vec<TransactionPath>, String> {
    if platform != "windows-x64" {
        return Err(format!(
            "没有为 {platform} 定义完整受管切换路径，拒绝创建空切换事务"
        ));
    }
    Ok(
        ["dsh-web-launcher.exe", "launcher-install.json", "README.md"]
            .into_iter()
            .map(|name| {
                TransactionPath::new(
                    root.join(name).to_string_lossy().into_owned(),
                    format!("unpacked/{name}"),
                    format!("backup/{name}"),
                )
            })
            .collect(),
    )
}

/// 覆盖 retained-dsh.json 之前的原始字节（None 表示原本不存在）。恢复必须使用原字节，
/// 不得通过序列化新记录来近似旧记录。仅在私有状态中由真实端口在交接前捕获。
#[doc(hidden)]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RetainedSnapshot {
    path: PathBuf,
    bytes: Option<Vec<u8>>,
}

/// 只读捕获即将被 handoff 覆盖的记录。符号链接/目录/不可读文件拒绝交接，避免
/// 原子替换后无法确认原对象或恢复失败。不存在是合法的“原无记录”状态。
#[doc(hidden)]
pub fn snapshot_retained(config: &Path) -> Result<RetainedSnapshot, String> {
    let path = retention::record_path(config);
    match fs::symlink_metadata(&path) {
        Ok(meta) if meta.file_type().is_symlink() || !meta.is_file() => {
            return Err(format!(
                "保留记录 {} 不是普通文件，拒绝覆盖并无法保证恢复原字节",
                path.display()
            ));
        }
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(format!("检查原保留记录 {} 失败：{error}", path.display())),
    }
    match fs::read(&path) {
        Ok(bytes) => Ok(RetainedSnapshot {
            path,
            bytes: Some(bytes),
        }),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            Ok(RetainedSnapshot { path, bytes: None })
        }
        Err(error) => Err(format!(
            "读取原保留记录 {} 失败，未开始交接：{error}",
            path.display()
        )),
    }
}

fn sync_retained_dir(parent: &Path) -> Result<(), String> {
    #[cfg(unix)]
    {
        fs::File::open(parent)
            .and_then(|dir| dir.sync_all())
            .map_err(|error| format!("同步保留记录目录 {} 失败：{error}", parent.display()))
    }
    #[cfg(not(unix))]
    {
        let _ = parent;
        Ok(())
    }
}

/// 用同目录临时文件+fsync+rename 还原原始字节；目录同步/回读失败也必须上报 Err。
fn restore_retained_snapshot(snapshot: &RetainedSnapshot) -> Result<(), String> {
    let path = &snapshot.path;
    let parent = path
        .parent()
        .ok_or_else(|| format!("保留记录 {} 没有父目录", path.display()))?;
    match &snapshot.bytes {
        Some(bytes) => {
            static RESTORE_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let tmp = parent.join(format!(
                ".retained-dsh.restore-{}-{}.tmp",
                std::process::id(),
                RESTORE_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            ));
            let written = (|| -> Result<(), String> {
                let mut options = OpenOptions::new();
                options.write(true).create_new(true);
                #[cfg(unix)]
                {
                    use std::os::unix::fs::OpenOptionsExt;
                    options.mode(0o600);
                }
                let mut file = options.open(&tmp).map_err(|error| {
                    format!("创建原记录恢复临时文件 {} 失败：{error}", tmp.display())
                })?;
                file.write_all(bytes).map_err(|error| {
                    format!("写入原记录恢复临时文件 {} 失败：{error}", tmp.display())
                })?;
                file.sync_all().map_err(|error| {
                    format!("同步原记录恢复临时文件 {} 失败：{error}", tmp.display())
                })?;
                drop(file);
                fs::rename(&tmp, path).map_err(|error| {
                    format!("原子恢复原保留记录 {} 失败：{error}", path.display())
                })?;
                sync_retained_dir(parent)?;
                Ok(())
            })();
            if let Err(error) = written {
                let _ = fs::remove_file(&tmp);
                return Err(error);
            }
        }
        None => match fs::remove_file(path) {
            Ok(()) => sync_retained_dir(parent)?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(format!("删除本次错误交接 {} 失败：{error}", path.display())),
        },
    }
    // 恢复不是“调用返回即成功”：必须回读确认原始字节或原始缺失状态确实成立。
    match (&snapshot.bytes, fs::read(path)) {
        (Some(expected), Ok(actual)) if &actual == expected => Ok(()),
        (None, Err(error)) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        (Some(_), Ok(_)) => Err(format!("恢复后回读 {} 与原记录字节不一致", path.display())),
        (None, Ok(_)) => Err(format!(
            "恢复后 {} 仍存在，原状态应为不存在",
            path.display()
        )),
        (_, Err(error)) => Err(format!("恢复后回读 {} 失败：{error}", path.display())),
    }
}

/// 先确认当前对象仍属于本次 handoff，再把保留记录还原到写入前状态。
/// 别人替换、当前缺失而原来有记录、归属不明或缺少快照均不得擅自删除/复活。
fn reconcile_retained(
    expected_path: &Path,
    committed: Option<&CommittedUpdateHandoff>,
    previous: Option<&RetainedSnapshot>,
) -> Result<(), String> {
    let Some(committed) = committed else {
        if let Some(previous) = previous {
            if previous.path != expected_path {
                return Err(format!(
                    "原记录快照路径 {} 与本次配置 {} 不一致",
                    previous.path.display(),
                    expected_path.display()
                ));
            }
            let matches = match (&previous.bytes, fs::read(expected_path)) {
                (None, Err(error)) if error.kind() == std::io::ErrorKind::NotFound => true,
                (Some(old), Ok(current)) => &current == old,
                _ => false,
            };
            if !matches {
                return Err(format!(
                    "交接写入结果不明但 {} 已不同于原记录，拒绝清理或擅自恢复",
                    expected_path.display()
                ));
            }
        }
        return Ok(());
    };
    if committed.record_path != expected_path {
        return Err(format!(
            "交接记录路径 {} 与本次配置不一致，拒绝删除或恢复",
            committed.record_path.display()
        ));
    }
    let Some(previous) = previous else {
        return Err(format!(
            "缺少本次交接前保留记录的原字节快照，拒绝删除或恢复 {}",
            expected_path.display()
        ));
    };
    if previous.path != expected_path {
        return Err(format!(
            "原记录快照路径 {} 与本次配置 {} 不一致",
            previous.path.display(),
            expected_path.display()
        ));
    }
    let current = match fs::read(expected_path) {
        Ok(raw) => Some(raw),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => {
            return Err(format!(
                "读取当前交接记录 {} 失败，无法确认归属：{error}",
                expected_path.display()
            ));
        }
    };
    match current {
        None => match &previous.bytes {
            None => Ok(()),
            Some(_) => Err(format!(
                "本次交接记录 {} 已不存在而原来有记录，拒绝擅自复活旧记录",
                expected_path.display()
            )),
        },
        Some(raw) => {
            if previous
                .bytes
                .as_deref()
                .is_some_and(|old| old == raw.as_slice())
            {
                return Ok(()); // 上次清理已恢复成功但中止落盘失败时允许幂等重试。
            }
            let owned = serde_json::from_slice::<retention::RetainedRecord>(&raw)
                .ok()
                .is_some_and(|record| record == committed.record);
            if !owned {
                return Err(format!(
                    "交接记录 {} 已被其他记录替换，拒绝删除或恢复非本次对象",
                    expected_path.display()
                ));
            }
            restore_retained_snapshot(previous)
        }
    }
}

struct Attempt {
    state: Mutex<AttemptState>,
    changed: watch::Sender<u64>,
}

struct AttemptState {
    // CancelToken 由端口 worker 与取消请求共享；取消请求从不等待持有 state 锁的下载。
    phase: AttemptPhase,
    txdir: Option<PathBuf>,
    handoff: Option<CommittedUpdateHandoff>,
    previous_retained: Option<RetainedSnapshot>,
    completion: Option<InstallCompletion>,
}

enum AttemptPhase {
    Working(CancelToken),
    Cancelling { token: CancelToken, reason: String },
    Claimed,
    Finished { preclaim: bool, clean: bool },
}

impl Attempt {
    fn new() -> Self {
        let (changed, _) = watch::channel(0_u64);
        Self {
            state: Mutex::new(AttemptState {
                phase: AttemptPhase::Working(CancelToken::new()),
                txdir: None,
                handoff: None,
                previous_retained: None,
                completion: None,
            }),
            changed,
        }
    }

    fn lock_state(&self) -> MutexGuard<'_, AttemptState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn notify(&self) {
        self.changed
            .send_modify(|value| *value = value.wrapping_add(1));
    }

    fn token(&self) -> CancelToken {
        match &self.lock_state().phase {
            AttemptPhase::Working(token) | AttemptPhase::Cancelling { token, .. } => token.clone(),
            AttemptPhase::Claimed | AttemptPhase::Finished { .. } => CancelToken::new(),
        }
    }

    fn cancel_reason(&self) -> Option<String> {
        match &self.lock_state().phase {
            AttemptPhase::Cancelling { reason, .. } => Some(reason.clone()),
            _ => None,
        }
    }

    fn record_txdir(&self, txdir: PathBuf) {
        let mut st = self.lock_state();
        if st.txdir.is_none() {
            st.txdir = Some(txdir);
        }
    }

    fn record_handoff(&self, committed: &CommittedUpdateHandoff) {
        self.lock_state().handoff = Some(committed.clone());
    }

    fn record_previous_retained(&self, previous: RetainedSnapshot) {
        self.lock_state().previous_retained = Some(previous);
    }

    fn finish(&self, end: WorkerEnd) {
        let mut st = self.lock_state();
        if matches!(st.phase, AttemptPhase::Finished { .. }) {
            return;
        }
        st.phase = AttemptPhase::Finished {
            preclaim: end.preclaim,
            clean: end.clean,
        };
        st.completion = Some(end.completion);
        drop(st);
        self.notify();
    }

    async fn completion(self: Arc<Self>) -> InstallCompletion {
        let mut changed = self.changed.subscribe();
        loop {
            {
                let st = self.lock_state();
                if matches!(st.phase, AttemptPhase::Finished { .. }) {
                    return st.completion.clone().unwrap_or_else(|| {
                        completion(
                            InstallOutcome::Failed,
                            "failed",
                            "安装任务结束但没有留下完成记录".to_string(),
                        )
                    });
                }
            }
            if changed.changed().await.is_err() {
                return completion(
                    InstallOutcome::Failed,
                    "failed",
                    "安装任务完成通知已关闭，无法确认结果".to_string(),
                );
            }
        }
    }

    fn take_recovery_context(
        &self,
    ) -> (
        Option<PathBuf>,
        Option<CommittedUpdateHandoff>,
        Option<RetainedSnapshot>,
    ) {
        let st = self.lock_state();
        (
            st.txdir.clone(),
            st.handoff.clone(),
            st.previous_retained.clone(),
        )
    }
}

fn completion(outcome: InstallOutcome, phase: &str, message: String) -> InstallCompletion {
    InstallCompletion {
        outcome,
        phase: phase.to_string(),
        message,
    }
}

struct WorkerEnd {
    completion: InstallCompletion,
    /// false 表示已宣称提交意图；此后即使 commit 失败也不得再走取消确认。
    preclaim: bool,
    clean: bool,
}

struct StageError {
    phase: &'static str,
    message: String,
}

impl StageError {
    fn new(phase: &'static str, message: impl Into<String>) -> Self {
        Self {
            phase,
            message: message.into(),
        }
    }
}

enum PrepareEnd {
    Cancelled,
    Claimed,
}

fn progress(
    inner: &Inner,
    txid: &str,
    phase: &str,
    detail: &str,
    completed: Option<u64>,
    total: Option<u64>,
) -> Result<(), StageError> {
    inner
        .update_service()
        .update_install_progress(txid, phase, detail, completed, total, true)
        .map(|_| ())
        .map_err(|error| StageError::new(phase_label(phase), error.message))
}

fn phase_label(phase: &str) -> &'static str {
    match phase {
        "downloading" => "downloading",
        "verifying" => "verifying",
        "unpacked" => "unpacked",
        "handoff-prepared" => "handoff-prepared",
        _ => "preparing",
    }
}

fn advance(txdir: &Path, to: TransactionPhase) -> Result<(), StageError> {
    transaction::advance_transaction_phase(txdir, to, None, None, None)
        .map(|_| ())
        .map_err(|error| StageError::new(to.as_str(), format!("推进事务阶段失败：{error}")))
}

/// 只清理本次已启动且仍未宣称提交意图的事务：它独有的包/解包暂存；若 retained 当前
/// 仍等于本次写入对象，则恢复交接前的原始字节（原本不存在则删除，原本存在旧有效记录
/// 则原子还原，不能以删除代替）；最后持久化提交前 Aborted。保留事务根目录、状态/日志，
/// 不触碰安装根、备份、活 dsh 日志；归属不明或恢复/落盘失败均返回 Err，不报 clean。
#[doc(hidden)]
pub fn cleanup_preclaim(
    config: &Path,
    txdir: &Path,
    handoff: Option<&CommittedUpdateHandoff>,
    previous_retained: Option<&RetainedSnapshot>,
) -> Result<(), String> {
    let mut problems = Vec::new();
    let view = match transaction::load_transaction(txdir) {
        Ok(view) => Some(view),
        Err(error) => {
            problems.push(format!(
                "读取事务 {} 失败，拒绝清理暂存：{error}",
                txdir.display()
            ));
            None
        }
    };
    if let Some(view) = view.as_ref() {
        let phase = view.state.as_ref().map(|state| state.phase);
        let ours_and_precommit = phase.is_some_and(|phase| {
            matches!(
                phase,
                TransactionPhase::Created
                    | TransactionPhase::Downloading
                    | TransactionPhase::Verifying
                    | TransactionPhase::Unpacked
                    | TransactionPhase::HandoffPrepared
                    | TransactionPhase::CommitPending
                    | TransactionPhase::Aborted
            )
        });
        if !ours_and_precommit {
            problems.push(format!(
                "事务 {} 已不处于可清理的提交前阶段（{}），拒绝删除暂存与交接",
                txdir.display(),
                phase.map(|p| p.as_str()).unwrap_or("unknown")
            ));
        } else {
            for dir in [
                transaction::package_dir(txdir),
                transaction::unpacked_dir(txdir),
            ] {
                match fs::symlink_metadata(&dir) {
                    Ok(_) => {
                        if let Err(error) = fs::remove_dir_all(&dir) {
                            problems.push(format!("清理暂存目录 {} 失败：{error}", dir.display()));
                        }
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => {
                        problems.push(format!("检查暂存目录 {} 失败：{error}", dir.display()))
                    }
                }
            }
        }
    }
    // 不能把“删除本次 update 记录”当作恢复：handoff 原子覆盖了原 legacy/update
    // 记录，但活 dsh 仍在运行。先按原字节/原缺失还原，恢复失败不得返回 clean。
    if let Err(error) =
        reconcile_retained(&retention::record_path(config), handoff, previous_retained)
    {
        problems.push(error);
    }
    if let Some(view) = view.as_ref()
        && let Some(state) = view.state.as_ref()
        && state.phase != TransactionPhase::Aborted
        && let Err(error) = recovery::abort_before_commit(
            config,
            txdir,
            "安装端口提交前失败或取消，已尝试清理本次暂存并还原保留记录",
        )
    {
        problems.push(format!(
            "持久化事务 {} 提交前中止失败：{error}",
            txdir.display()
        ));
    }
    if problems.is_empty() {
        Ok(())
    } else {
        Err(problems.join("；"))
    }
}

fn cancel_token_cancelled(token: &CancelToken) -> bool {
    token.is_cancelled()
}

#[allow(clippy::too_many_arguments)]
async fn prepare_and_claim(
    attempt: &Arc<Attempt>,
    runtime: &dyn InstallRuntime,
    inner: &Arc<Inner>,
    request: &InstallRequest,
    txdir: &Path,
    parent_root: &Path,
    platform: &str,
    new_expected: &InstallExpectation,
    lock_slot: &mut Option<TransactionLock>,
    token: &CancelToken,
    launch_args: &[String],
) -> Result<PrepareEnd, StageError> {
    let txid = &request.transaction_id;
    let target_version = &request.candidate.version;
    let cancelled = || cancel_token_cancelled(token);
    if cancelled() {
        return Ok(PrepareEnd::Cancelled);
    }

    // 预检在创建事务之前再跑一次，避免 availability 与 start 之间安装位置被替换。
    let (root, _, _) = runtime
        .preflight()
        .map_err(|error| StageError::new("preflight", error))?;
    if root != parent_root {
        return Err(StageError::new(
            "preflight",
            "安装根在安装期间发生变化，拒绝启动事务".to_string(),
        ));
    }
    let config = &inner.config_path;
    let launch_context =
        LaunchContext::for_current_process(config, env!("CARGO_PKG_VERSION"), launch_args)
            .map_err(|error| StageError::new("preflight", error))?;
    let spec = TransactionSpec {
        transaction_id: Some(txid.clone()),
        version: target_version.clone(),
        install_root: parent_root.to_string_lossy().into_owned(),
        managed_paths: managed_paths(parent_root, platform)
            .map_err(|error| StageError::new("preflight", error))?,
        launch_context,
    };
    let started = transaction::start_transaction(
        config,
        &spec,
        TransactionLockRole::Launcher,
        &SystemObserver,
    )
    .map_err(|error| StageError::new("preflight", error))?;
    let lock = match started {
        TransactionStartOutcome::Started { lock, .. } => lock,
        TransactionStartOutcome::Existing { view, .. } => {
            return Err(StageError::new(
                "preflight",
                format!(
                    "事务 {} 已存在（{}），拒绝覆盖或清理既有事务",
                    txid,
                    view.phase.as_str()
                ),
            ));
        }
    };
    *lock_slot = Some(lock);
    attempt.record_txdir(txdir.to_path_buf());
    if cancelled() {
        return Ok(PrepareEnd::Cancelled);
    }

    runtime
        .progress(
            Arc::clone(inner),
            txid.to_string(),
            "downloading",
            "正在下载已确认的更新包并校验 SHA-256",
            Some(0),
            Some(request.download.size),
        )
        .await?;
    advance(txdir, TransactionPhase::Downloading)?;
    if cancelled() {
        return Ok(PrepareEnd::Cancelled);
    }

    let outcome = runtime
        .download(request, txdir, token)
        .await
        .map_err(|error| StageError::new("downloading", error))?;
    if cancelled() {
        return Ok(PrepareEnd::Cancelled);
    }
    if outcome.sha256 != request.download.sha256 || outcome.bytes != request.download.size {
        return Err(StageError::new(
            "verifying",
            "下载结果摘要或大小与已确认清单不一致".to_string(),
        ));
    }
    runtime
        .progress(
            Arc::clone(inner),
            txid.to_string(),
            "verifying",
            "正在校验更新包结构、清单与受管布局",
            Some(outcome.bytes),
            Some(outcome.bytes),
        )
        .await?;
    advance(txdir, TransactionPhase::Verifying)?;
    if cancelled() {
        return Ok(PrepareEnd::Cancelled);
    }

    runtime.inspect_extract(&outcome, new_expected, txdir)?;
    if cancelled() {
        return Ok(PrepareEnd::Cancelled);
    }
    advance(txdir, TransactionPhase::Unpacked)?;
    runtime
        .progress(
            Arc::clone(inner),
            txid.to_string(),
            "unpacked",
            "更新包已校验并解包，准备持久交接记录",
            Some(outcome.bytes),
            Some(outcome.bytes),
        )
        .await?;
    if cancelled() {
        return Ok(PrepareEnd::Cancelled);
    }

    // 原子交接会覆盖原记录（含仍有效的 legacy/update 记录）。先保存精确字节，
    // 在任何接管/取消/失败清理时都恢复该原状态，而不是删除本次记录冒充恢复。
    let previous = snapshot_retained(&inner.config_path)
        .map_err(|error| StageError::new("handoff-prepared", error))?;
    attempt.record_previous_retained(previous);
    let committed = runtime.handoff(inner, txid, target_version)?;
    attempt.record_handoff(&committed);
    if cancelled() {
        return Ok(PrepareEnd::Cancelled);
    }

    advance(txdir, TransactionPhase::HandoffPrepared)?;
    runtime
        .progress(
            Arc::clone(inner),
            txid.to_string(),
            "handoff-prepared",
            "交接已落盘，准备交由真实提交协议",
            None,
            None,
        )
        .await?;
    if cancelled() {
        return Ok(PrepareEnd::Cancelled);
    }

    // 取消与宣称提交意图在同一把端口锁下择一。持有 state 锁期间释放事务 OS 锁；
    // 此后 cancel() 看到 Claimed 必须立刻返回 Err，不能等待 worker（防与 commit_gate 死锁）。
    let mut st = attempt.lock_state();
    match &st.phase {
        AttemptPhase::Working(_) => {
            let Some(lock) = lock_slot.take() else {
                return Err(StageError::new(
                    "handoff-prepared",
                    "提交前事务锁状态丢失".to_string(),
                ));
            };
            lock.release().map_err(|error| {
                StageError::new(
                    "handoff-prepared",
                    format!("释放事务锁以交给监督者失败：{error}"),
                )
            })?;
            st.phase = AttemptPhase::Claimed;
            drop(st);
            Ok(PrepareEnd::Claimed)
        }
        AttemptPhase::Cancelling { .. } => Ok(PrepareEnd::Cancelled),
        AttemptPhase::Claimed | AttemptPhase::Finished { .. } => Err(StageError::new(
            "handoff-prepared",
            "事务已被其他任务宣称提交意图".to_string(),
        )),
    }
}

async fn run_worker(
    attempt: Arc<Attempt>,
    inner: Arc<Inner>,
    request: InstallRequest,
    args: Vec<String>,
    runtime: Arc<dyn InstallRuntime>,
) -> WorkerEnd {
    let token = attempt.token();
    if token.is_cancelled() {
        let reason = attempt
            .cancel_reason()
            .unwrap_or_else(|| "用户取消更新".to_string());
        return WorkerEnd {
            completion: completion(
                InstallOutcome::Cancelled,
                "cancelled",
                format!("更新已取消：{reason}"),
            ),
            preclaim: true,
            clean: true,
        };
    }
    let (root, platform, _) = match runtime.preflight() {
        Ok(value) => value,
        Err(error) => {
            return WorkerEnd {
                completion: completion(InstallOutcome::Failed, "preflight", error),
                preclaim: true,
                clean: true,
            };
        }
    };
    let new_expected = match validate_request(&request, platform) {
        Ok(value) => value,
        Err(error) => {
            return WorkerEnd {
                completion: completion(InstallOutcome::Failed, "preflight", error),
                preclaim: true,
                clean: true,
            };
        }
    };
    let txid = request.transaction_id.clone();
    let txdir = match transaction::transaction_dir(&inner.config_path, &txid) {
        Ok(dir) => dir,
        Err(error) => {
            return WorkerEnd {
                completion: completion(InstallOutcome::Failed, "preflight", error),
                preclaim: true,
                clean: true,
            };
        }
    };
    // 先构造 launch context 所需的真实原参数。使用构造器捕获的 args，不从请求拼接。
    let mut lock_slot: Option<TransactionLock> = None;
    let stage = prepare_and_claim(
        &attempt,
        runtime.as_ref(),
        &inner,
        &request,
        &txdir,
        &root,
        platform,
        &new_expected,
        &mut lock_slot,
        &token,
        &args,
    )
    .await;

    match stage {
        Ok(PrepareEnd::Claimed) => {
            // 对真实服务入口调用提交；禁止复制准备/确认/发布协议或先行退出。
            let commit_result = runtime
                .commit(
                    Arc::clone(&inner),
                    txid.clone(),
                    request.candidate.version.clone(),
                )
                .await;
            match commit_result {
                Ok(_lease) => WorkerEnd {
                    completion: completion(
                        InstallOutcome::Success,
                        "committing",
                        "监督者已确认持锁，提交已不可取消；请关闭启动器以完成切换".to_string(),
                    ),
                    preclaim: false,
                    clean: true,
                },
                Err(error) => {
                    let message = format!(
                        "真实提交入口未确认成功：{}（{}）",
                        error.code, error.message
                    );
                    let can_clean = matches!(
                        error.code.as_str(),
                        "transaction_stale"
                            | "candidate_stale"
                            | "update_lifecycle_unavailable"
                            | "update_not_ready_for_commit"
                            | "invalid_request"
                    );
                    let tx_state = transaction::load_transaction(&txdir)
                        .ok()
                        .and_then(|view| view.state);
                    let terminal_aborted = tx_state
                        .as_ref()
                        .is_some_and(|state| state.phase == TransactionPhase::Aborted);
                    let (_, handoff, previous_retained) = attempt.take_recovery_context();
                    let clean = if terminal_aborted || can_clean {
                        cleanup_preclaim(
                            &inner.config_path,
                            &txdir,
                            handoff.as_ref(),
                            previous_retained.as_ref(),
                        )
                    } else {
                        Err("事务可能仍有监督者/回滚活动，拒绝删除暂存或交接".to_string())
                    };
                    match clean {
                        Ok(()) => WorkerEnd {
                            completion: completion(InstallOutcome::Failed, "committing", message),
                            preclaim: false,
                            clean: true,
                        },
                        Err(cleanup_error) => WorkerEnd {
                            completion: completion(
                                InstallOutcome::Failed,
                                "committing",
                                format!("{message}；提交失败后的清理未完成：{cleanup_error}"),
                            ),
                            preclaim: false,
                            clean: false,
                        },
                    }
                }
            }
        }
        Ok(PrepareEnd::Cancelled) | Err(_) => {
            let cancelled = token.is_cancelled() || attempt.cancel_reason().is_some();
            let original = match stage {
                Ok(_) => StageError::new("cancelled", String::new()),
                Err(error) => error,
            };
            let (owned_txdir, handoff, previous_retained) = attempt.take_recovery_context();
            let clean = match owned_txdir {
                Some(dir) => cleanup_preclaim(
                    &inner.config_path,
                    &dir,
                    handoff.as_ref(),
                    previous_retained.as_ref(),
                ),
                None => Ok(()),
            };
            // 在 stage 内部已创建的锁由局部 lock_slot drop 前必须释放；显式释放以确认。
            if let Some(lock) = lock_slot.take()
                && let Err(error) = lock.release()
            {
                let msg = format!("提交前释放事务锁失败：{error}");
                return WorkerEnd {
                    completion: completion(
                        InstallOutcome::Failed,
                        original.phase,
                        format!("{}；{msg}", original.message),
                    ),
                    preclaim: true,
                    clean: false,
                };
            }
            match (cancelled, &clean) {
                (true, Ok(())) => {
                    let reason = attempt
                        .cancel_reason()
                        .unwrap_or_else(|| "更新在提交前被取消".to_string());
                    WorkerEnd {
                        completion: completion(
                            InstallOutcome::Cancelled,
                            "cancelled",
                            format!("更新已取消：{reason}"),
                        ),
                        preclaim: true,
                        clean: true,
                    }
                }
                _ => {
                    let message = match &clean {
                        Ok(()) => original.message,
                        Err(error) => format!("{}；清理未完成：{error}", original.message),
                    };
                    let phase = if cancelled {
                        "cancelled"
                    } else {
                        original.phase
                    };
                    WorkerEnd {
                        completion: completion(InstallOutcome::Failed, phase, message),
                        preclaim: true,
                        clean: clean.is_ok(),
                    }
                }
            }
        }
    }
}

async fn recover_from_panic(
    attempt: &Arc<Attempt>,
    inner: &Arc<Inner>,
    request: &InstallRequest,
) -> WorkerEnd {
    let preclaim = !matches!(attempt.lock_state().phase, AttemptPhase::Claimed);
    let phase = "panicked";
    let message = format!(
        "安装任务异常终止，端口未把它当作成功（事务 {}，目标 {}）",
        request.transaction_id, request.candidate.version
    );
    if !preclaim {
        return WorkerEnd {
            completion: completion(InstallOutcome::Failed, phase, message),
            preclaim: false,
            clean: false,
        };
    }
    let (txdir, handoff, previous_retained) = attempt.take_recovery_context();
    let clean = match txdir {
        Some(txdir) => cleanup_preclaim(
            &inner.config_path,
            &txdir,
            handoff.as_ref(),
            previous_retained.as_ref(),
        ),
        None => Ok(()),
    };
    match clean {
        Ok(()) => WorkerEnd {
            completion: completion(InstallOutcome::Failed, phase, message),
            preclaim: true,
            clean: true,
        },
        Err(error) => WorkerEnd {
            completion: completion(
                InstallOutcome::Failed,
                phase,
                format!("{message}；清理未完成：{error}"),
            ),
            preclaim: true,
            clean: false,
        },
    }
}

impl UpdateInstall for RealInstallPort {
    fn availability(&self) -> Result<(), String> {
        host_preflight().map(|_| ())
    }

    fn start(&self, request: InstallRequest) -> InstallFuture {
        let txid = request.transaction_id.clone();
        let attempt = {
            let mut attempts = self
                .attempts
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if attempts.contains_key(&txid) {
                return Box::pin(async move {
                    completion(
                        InstallOutcome::Failed,
                        "rejected",
                        format!("事务 {txid} 已由本端口启动过，拒绝重复启动或覆盖原尝试"),
                    )
                });
            }
            let attempt = Arc::new(Attempt::new());
            attempts.insert(txid.clone(), Arc::clone(&attempt));
            attempt
        };
        let Some(inner) = self.inner.upgrade() else {
            attempt.finish(WorkerEnd {
                completion: completion(
                    InstallOutcome::Failed,
                    "preflight",
                    "启动器实例已结束，无法开始安装".to_string(),
                ),
                preclaim: true,
                clean: true,
            });
            return Box::pin(attempt.completion());
        };
        let args = self.args.clone();
        let outer_attempt = Arc::clone(&attempt);
        let outer_inner = Arc::clone(&inner);
        let worker_runtime = Arc::clone(&self.runtime);
        tokio::spawn(async move {
            let worker_attempt = Arc::clone(&outer_attempt);
            let worker_inner = Arc::clone(&outer_inner);
            let worker_request = request.clone();
            let handled = tokio::spawn(async move {
                run_worker(
                    worker_attempt,
                    worker_inner,
                    worker_request,
                    args,
                    worker_runtime,
                )
                .await
            })
            .await;
            let end = match handled {
                Ok(end) => end,
                Err(join_error) => recover_from_panic(&outer_attempt, &outer_inner, &request)
                    .await
                    .tap_join_error(&join_error),
            };
            outer_attempt.finish(end);
        });
        let waiter = Arc::clone(&attempt);
        Box::pin(async move { waiter.completion().await })
    }

    fn cancel(&self, transaction_id: &str, reason: &str) -> InstallCancelFuture {
        let transaction_id = transaction_id.to_string();
        let attempts = self
            .attempts
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let Some(attempt) = attempts.get(&transaction_id).cloned() else {
            return Box::pin(async move {
                Err(format!(
                    "事务 {transaction_id} 没有由本端口启动的安装尝试，拒绝确认取消"
                ))
            });
        };
        drop(attempts);
        let reason = reason.trim();
        let reason = if reason.is_empty() {
            "用户取消更新".to_string()
        } else {
            reason.to_string()
        };
        let mut changed = attempt.changed.subscribe();
        {
            let mut st = attempt.lock_state();
            match &st.phase {
                AttemptPhase::Working(token) => {
                    let token = token.clone();
                    token.cancel();
                    st.phase = AttemptPhase::Cancelling { token, reason };
                    drop(st);
                    attempt.notify();
                }
                AttemptPhase::Cancelling { .. } => {}
                AttemptPhase::Claimed => {
                    return Box::pin(async move {
                        Err(format!(
                            "事务 {transaction_id} 已宣称提交意图并交由真实监督者协议，拒绝取消；不会清理该事务"
                        ))
                    });
                }
                AttemptPhase::Finished { preclaim, clean } => {
                    if *preclaim && *clean {
                        return Box::pin(async move { Ok(()) });
                    }
                    return Box::pin(async move {
                        Err(format!(
                            "事务 {transaction_id} 已进入不可取消阶段或提交前清理未确认完成，拒绝返回取消成功"
                        ))
                    });
                }
            }
        }
        Box::pin(async move {
            loop {
                {
                    let st = attempt.lock_state();
                    match &st.phase {
                        AttemptPhase::Finished { preclaim, clean } => {
                            if *preclaim && *clean {
                                return Ok(());
                            }
                            return Err(format!(
                                "事务 {transaction_id} 未能在提交前完成清理确认，不能视为已取消"
                            ));
                        }
                        AttemptPhase::Claimed => {
                            return Err(format!(
                                "事务 {transaction_id} 在取消确认前进入了提交意图，拒绝确认取消"
                            ));
                        }
                        AttemptPhase::Working(_) | AttemptPhase::Cancelling { .. } => {}
                    }
                }
                if changed.changed().await.is_err() {
                    return Err(format!("事务 {transaction_id} 的取消确认通知已关闭"));
                }
            }
        })
    }
}

// 仅在 panic 分支使用：保留原始 JoinError 的最后错误位置给诊断字符串，不改结果语义。
trait TapJoinError {
    fn tap_join_error(self, join_error: &tokio::task::JoinError) -> Self;
}
impl TapJoinError for WorkerEnd {
    fn tap_join_error(mut self, join_error: &tokio::task::JoinError) -> Self {
        if !self.clean {
            self.completion.message =
                format!("{}；任务终止：{join_error}", self.completion.message);
        }
        self
    }
}

#[cfg(test)]
mod state_tests {
    use super::*;
    use std::time::Duration;

    fn port_with(txid: &str, attempt: Arc<Attempt>) -> Arc<RealInstallPort> {
        let mut map = std::collections::HashMap::new();
        map.insert(txid.to_string(), attempt);
        Arc::new(RealInstallPort {
            inner: Weak::<Inner>::new(),
            args: Vec::new(),
            runtime: Arc::new(SystemRuntime),
            attempts: Mutex::new(map),
        })
    }

    #[tokio::test]
    async fn cancel_before_claim_sets_token_and_waits_for_cleanup_finish() {
        let attempt = Arc::new(Attempt::new());
        let token = attempt.token();
        let port = port_with("tx-cancel-before-claim", Arc::clone(&attempt));
        let waiter = tokio::spawn(async move {
            port.cancel("tx-cancel-before-claim", "test cancellation")
                .await
        });
        tokio::task::yield_now().await;
        assert!(token.is_cancelled(), "取消请求必须先置位下载 token");
        assert!(
            !waiter.is_finished(),
            "端口未确认清理前，取消 future 不得返回"
        );
        attempt.finish(WorkerEnd {
            completion: completion(InstallOutcome::Cancelled, "cancelled", "clean".to_string()),
            preclaim: true,
            clean: true,
        });
        let result = tokio::time::timeout(Duration::from_secs(1), waiter)
            .await
            .expect("cleanup completion must wake cancel")
            .expect("cancel task must not panic");
        assert!(result.is_ok(), "清理完成后的提交前取消才能确认成功");
    }

    #[tokio::test]
    async fn cancel_must_not_report_success_when_preclaim_cleanup_failed() {
        let attempt = Arc::new(Attempt::new());
        let port = port_with("tx-cancel-dirty", Arc::clone(&attempt));
        let waiter = tokio::spawn(async move { port.cancel("tx-cancel-dirty", "test").await });
        tokio::task::yield_now().await;
        attempt.finish(WorkerEnd {
            completion: completion(
                InstallOutcome::Failed,
                "downloading",
                "cleanup failed".to_string(),
            ),
            preclaim: true,
            clean: false,
        });
        let result = tokio::time::timeout(Duration::from_secs(1), waiter)
            .await
            .expect("failed cleanup completion must wake cancel")
            .expect("cancel task must not panic");
        assert!(result.is_err(), "清理失败必须返回 Err，不能伪装成可退出");
    }

    #[tokio::test]
    async fn claimed_intent_refuses_cancel_immediately_without_waiting_for_worker() {
        let attempt = Arc::new(Attempt::new());
        attempt.lock_state().phase = AttemptPhase::Claimed;
        let port = port_with("tx-claimed", Arc::clone(&attempt));
        // Worker 故意不 finish：若 cancel 等 worker，这里必然超时，模拟与 commit_gate 的死锁。
        let result = tokio::time::timeout(
            Duration::from_millis(500),
            port.cancel("tx-claimed", "too late"),
        )
        .await
        .expect("claimed cancel must return immediately");
        assert!(result.is_err(), "提交意图先到后取消必须拒绝");
        assert!(
            attempt.cancel_reason().is_none(),
            "拒绝取消不得改写 claimed 状态或置取消 token"
        );
    }

    #[tokio::test]
    async fn successfully_committed_attempt_cannot_claim_cancel_success() {
        let attempt = Arc::new(Attempt::new());
        attempt.finish(WorkerEnd {
            completion: completion(
                InstallOutcome::Success,
                "committing",
                "committed".to_string(),
            ),
            preclaim: false,
            clean: true,
        });
        let port = port_with("tx-success", attempt);
        let result = port.cancel("tx-success", "late cancel").await;
        assert!(result.is_err(), "成功提交后即使清理标记为真也不得确认取消");
    }

    #[tokio::test]
    async fn unknown_transaction_is_rejected_not_treated_as_clean() {
        let port = port_with("known", Arc::new(Attempt::new()));
        let result = port.cancel("absent", "cancel").await;
        assert!(result.is_err());
    }
}

#[cfg(test)]
mod port_flow_tests {
    use super::*;
    use crate::config::Config;
    use crate::retention::{ProcessIdentity, RecordPurpose, RetainedRecord};
    use crate::update::model::{CandidateSnapshot, UpdateManifest, UpdatePackage};
    use crate::update::release::DownloadTarget;
    use crate::update::transaction::TransactionPhase;
    use std::collections::BTreeMap;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::time::Duration;
    use tokio::sync::Semaphore;

    static FLOW_SEQ: AtomicU64 = AtomicU64::new(0);
    const TARGET_VERSION: &str = "99.0.0";
    const TARGET_TAG: &str = "v99.0.0";
    const PACKAGE_SHA: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const WAIT: Duration = Duration::from_secs(8);

    struct FlowDir(PathBuf);
    impl FlowDir {
        fn new(label: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "dsh-install-port-flow-{}-{}-{}",
                std::process::id(),
                label,
                FLOW_SEQ.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }
    impl Drop for FlowDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[derive(Clone, Copy)]
    enum DownloadMode {
        Complete,
        WaitForCancel,
        Panic,
    }

    /// 仅替代端口外部的网络、归档、交接与提交副作用。事务与尝试状态机是真实实现。
    struct FakeRuntime {
        root: PathBuf,
        mode: DownloadMode,
        progress: Mutex<Vec<String>>,
        commits: Mutex<Vec<(String, String)>>,
        commit_error: Mutex<Option<(String, String)>>,
        download_started: Arc<Semaphore>,
        commit_started: Arc<Semaphore>,
        commit_release: Arc<Semaphore>,
        inspect_called: AtomicBool,
        fail_progress: Mutex<Option<&'static str>>,
        delete_record_on_progress_failure: AtomicBool,
        handoff_gate: Mutex<Option<(Arc<Semaphore>, Arc<Semaphore>)>>,
    }

    impl FakeRuntime {
        fn new(root: &Path, mode: DownloadMode) -> Arc<Self> {
            Arc::new(Self {
                root: root.to_path_buf(),
                mode,
                progress: Mutex::new(Vec::new()),
                commits: Mutex::new(Vec::new()),
                commit_error: Mutex::new(None),
                download_started: Arc::new(Semaphore::new(0)),
                commit_started: Arc::new(Semaphore::new(0)),
                commit_release: Arc::new(Semaphore::new(1)),
                inspect_called: AtomicBool::new(false),
                fail_progress: Mutex::new(None),
                delete_record_on_progress_failure: AtomicBool::new(false),
                handoff_gate: Mutex::new(None),
            })
        }
    }

    impl InstallRuntime for FakeRuntime {
        fn preflight(&self) -> Result<(PathBuf, &'static str, InstallExpectation), String> {
            Ok((
                self.root.clone(),
                "windows-x64",
                InstallExpectation::for_platform("windows-x64", TARGET_VERSION)?,
            ))
        }
        fn progress(
            &self,
            inner: Arc<Inner>,
            _txid: String,
            phase: &'static str,
            _detail: &'static str,
            _completed: Option<u64>,
            _total: Option<u64>,
        ) -> Pin<Box<dyn Future<Output = Result<(), StageError>> + Send>> {
            self.progress.lock().unwrap().push(phase.to_string());
            let gate = self.handoff_gate.lock().unwrap().clone();
            let failure = self
                .fail_progress
                .lock()
                .unwrap()
                .filter(|configured| *configured == phase);
            let remove_on_failure = self
                .delete_record_on_progress_failure
                .load(Ordering::SeqCst);
            let record_path = retention::record_path(&inner.config_path);
            Box::pin(async move {
                if phase == "handoff-prepared"
                    && let Some((entered, release)) = gate
                {
                    entered.add_permits(1);
                    release.acquire_owned().await.unwrap().forget();
                }
                if let Some(failed) = failure {
                    if remove_on_failure {
                        fs::remove_file(&record_path).unwrap();
                    }
                    return Err(StageError::new(
                        failed,
                        format!("测试注入的 {failed} 进度写入失败"),
                    ));
                }
                Ok(())
            })
        }
        fn download(
            &self,
            request: &InstallRequest,
            txdir: &Path,
            token: &CancelToken,
        ) -> Pin<Box<dyn Future<Output = Result<DownloadOutcome, String>> + Send>> {
            let started = Arc::clone(&self.download_started);
            let mode = self.mode;
            let token = token.clone();
            let path = transaction::package_dir(txdir).join("fake-download.zip");
            let bytes = request.download.size;
            let sha256 = request.download.sha256.clone();
            Box::pin(async move {
                started.add_permits(1);
                match mode {
                    DownloadMode::Complete => Ok(DownloadOutcome {
                        path,
                        bytes,
                        sha256,
                        redirects: 0,
                    }),
                    DownloadMode::WaitForCancel => {
                        while !token.is_cancelled() {
                            tokio::task::yield_now().await;
                        }
                        Err("测试替身观察到真实取消 token 已置位".to_string())
                    }
                    DownloadMode::Panic => panic!("测试注入的下载任务 panic"),
                }
            })
        }
        fn inspect_extract(
            &self,
            _outcome: &DownloadOutcome,
            _expected: &InstallExpectation,
            _txdir: &Path,
        ) -> Result<(), StageError> {
            self.inspect_called.store(true, Ordering::SeqCst);
            Ok(())
        }
        fn handoff(
            &self,
            inner: &Arc<Inner>,
            txid: &str,
            target_version: &str,
        ) -> Result<CommittedUpdateHandoff, StageError> {
            let record = RetainedRecord {
                version: 1,
                state: retention::RETAINED_STATE.to_string(),
                run_id: "fake-port-run".to_string(),
                pid: std::process::id(),
                identity: ProcessIdentity {
                    platform: retention::current_platform().to_string(),
                    start_token: "fake-port-start-token".to_string(),
                    executable: "fake-port-exe".to_string(),
                },
                url: "http://127.0.0.1:1/".to_string(),
                started_at: "2026-01-01T00:00:00Z".to_string(),
                retained_at: "2026-01-01T00:00:01Z".to_string(),
                log_path: inner
                    .config_path
                    .parent()
                    .unwrap()
                    .join("fake-port-dsh.log")
                    .to_string_lossy()
                    .into_owned(),
                purpose: RecordPurpose::Update,
                transaction_id: Some(txid.to_string()),
                target_version: Some(target_version.to_string()),
            };
            let record_path = retention::record_path(&inner.config_path);
            fs::create_dir_all(record_path.parent().unwrap()).unwrap();
            fs::write(&record_path, serde_json::to_vec(&record).unwrap()).unwrap();
            Ok(CommittedUpdateHandoff {
                record,
                record_path,
            })
        }
        fn commit(
            &self,
            _inner: Arc<Inner>,
            txid: String,
            target: String,
        ) -> Pin<Box<dyn Future<Output = Result<(), CommitRejection>> + Send>> {
            self.commits.lock().unwrap().push((txid, target));
            let started = Arc::clone(&self.commit_started);
            let release = Arc::clone(&self.commit_release);
            let error = self.commit_error.lock().unwrap().clone();
            Box::pin(async move {
                started.add_permits(1);
                release.acquire_owned().await.unwrap().forget();
                match error {
                    Some((code, message)) => Err(CommitRejection { code, message }),
                    None => Ok(()),
                }
            })
        }
    }

    fn request() -> InstallRequest {
        let file = format!("dsh-web-launcher-{TARGET_VERSION}-windows-x64.zip");
        let package = UpdatePackage {
            file: file.clone(),
            size: 4096,
            sha256: PACKAGE_SHA.to_string(),
        };
        let mut packages = BTreeMap::new();
        packages.insert("windows-x64".to_string(), package);
        let manifest = UpdateManifest {
            schema_version: 1,
            version: TARGET_VERSION.to_string(),
            tag: TARGET_TAG.to_string(),
            packages,
        };
        let candidate = CandidateSnapshot {
            version: TARGET_VERSION.to_string(),
            tag: TARGET_TAG.to_string(),
            published_at: "2026-12-25T09:00:00Z".to_string(),
            notes: "port flow test".to_string(),
            manifest,
            release_id: Some(42),
        };
        let download = DownloadTarget {
            release_id: 42,
            asset_id: 7,
            tag: TARGET_TAG.to_string(),
            file,
            size: 4096,
            sha256: PACKAGE_SHA.to_string(),
            url: "https://github.com/example/example/releases/download/v99.0.0/fake.zip"
                .to_string(),
        };
        InstallRequest {
            transaction_id: "tx-install-port-flow".to_string(),
            candidate,
            download,
        }
    }

    struct Setup {
        dir: FlowDir,
        inner: Arc<Inner>,
        port: RealInstallPort,
        runtime: Arc<FakeRuntime>,
        config: PathBuf,
        txdir: PathBuf,
    }
    fn setup(label: &str, mode: DownloadMode) -> Setup {
        let dir = FlowDir::new(label);
        let config = dir.0.join("profile").join("config.json");
        fs::create_dir_all(config.parent().unwrap()).unwrap();
        let inner = Inner::new(config.clone(), Config::default(), 0, None);
        let runtime = FakeRuntime::new(&dir.0, mode);
        let port = RealInstallPort {
            inner: Arc::downgrade(&inner),
            args: vec!["--test-instance".to_string()],
            runtime: runtime.clone(),
            attempts: Mutex::new(std::collections::HashMap::new()),
        };
        let txdir = transaction::transaction_dir(&config, "tx-install-port-flow").unwrap();
        Setup {
            dir,
            inner,
            port,
            runtime,
            config,
            txdir,
        }
    }
    async fn release_commit(runtime: &FakeRuntime) {
        runtime.commit_release.add_permits(1);
    }

    /// 写入一条当前确实可载入的 legacy 保留记录，并附加合法空白以区分“原字节恢复”
    /// 与“把解析后的对象重新序列化”。返回原文件逐字节内容。
    fn seed_legacy_record(config: &Path) -> Vec<u8> {
        let run_id = "legacy-running-run";
        let record = RetainedRecord {
            version: 1,
            state: retention::RETAINED_STATE.to_string(),
            run_id: run_id.to_string(),
            pid: std::process::id(),
            identity: ProcessIdentity {
                platform: retention::current_platform().to_string(),
                start_token: "original-dsh-start-token".to_string(),
                executable: "original-dsh-exe".to_string(),
            },
            url: "http://127.0.0.1:43210/".to_string(),
            started_at: "2026-01-01T00:00:00Z".to_string(),
            retained_at: "2026-01-01T00:00:01Z".to_string(),
            log_path: crate::runlog::log_path(config, run_id)
                .unwrap()
                .to_string_lossy()
                .into_owned(),
            purpose: RecordPurpose::LegacyRetained,
            transaction_id: None,
            target_version: None,
        };
        record
            .validate_for_config(config)
            .expect("旧记录夹具必须真实有效");
        retention::save_record(config, &record).unwrap();
        let mut original = b"\n\t".to_vec();
        original.extend(fs::read(retention::record_path(config)).unwrap());
        fs::write(retention::record_path(config), &original).unwrap();
        let loaded = retention::load_record(config)
            .unwrap()
            .expect("带合法空白的原记录仍应可载入");
        assert!(loaded.is_legacy());
        original
    }
    async fn completed(port: &RealInstallPort, request: InstallRequest) -> InstallCompletion {
        tokio::time::timeout(WAIT, port.start(request))
            .await
            .expect("安装端口状态机必须在测试时限内结束")
    }

    #[tokio::test]
    async fn real_port_reaches_handoff_claimed_and_calls_injected_commit_once() {
        let s = setup("commit-ok", DownloadMode::Complete);
        let result = completed(&s.port, request()).await;
        assert_eq!(
            result.outcome,
            InstallOutcome::Success,
            "{}",
            result.message
        );
        assert_eq!(result.phase, "committing");
        assert!(result.message.contains("请关闭启动器"));
        assert_eq!(
            *s.runtime.progress.lock().unwrap(),
            ["downloading", "verifying", "unpacked", "handoff-prepared"]
        );
        assert!(s.runtime.inspect_called.load(Ordering::SeqCst));
        assert_eq!(
            *s.runtime.commits.lock().unwrap(),
            [(
                "tx-install-port-flow".to_string(),
                TARGET_VERSION.to_string()
            )]
        );
        let view = transaction::load_transaction(&s.txdir).unwrap();
        let state = view.state.unwrap();
        assert_eq!(state.phase, TransactionPhase::HandoffPrepared);
        assert!(
            retention::record_path(&s.config).exists(),
            "交接文件应由本次尝试写入并由真实提交接管"
        );
        let duplicate = completed(&s.port, request()).await;
        assert_eq!(
            duplicate.outcome,
            InstallOutcome::Failed,
            "同一事务号不得被重复启动"
        );
        assert_eq!(duplicate.phase, "rejected");
        assert_eq!(
            s.runtime.commits.lock().unwrap().len(),
            1,
            "重复 start 不得再次调用提交入口"
        );
        let late_cancel = tokio::time::timeout(
            Duration::from_millis(500),
            s.port.cancel(&request().transaction_id, "late"),
        )
        .await
        .expect("已宣称提交意图后取消应立即返回");
        assert!(late_cancel.is_err());
        let _ = &s.dir;
        let _ = &s.inner;
    }

    #[tokio::test]
    async fn real_port_commit_in_flight_refuses_cancel_without_deadlock_then_reports_success() {
        let s = setup("commit-race", DownloadMode::Complete);
        // 先占用替身提交门唯一的许可，让提交停在“已宣称意图、尚未返回”的阶段。
        s.runtime.commit_release.acquire().await.unwrap().forget();
        let mut installing = s.port.start(request());
        tokio::time::timeout(WAIT, s.runtime.commit_started.acquire())
            .await
            .expect("端口应调用提交入口")
            .unwrap()
            .forget();
        let while_claimed = tokio::time::timeout(
            Duration::from_millis(500),
            s.port.cancel(&request().transaction_id, "race"),
        )
        .await
        .expect("提交在途不得等 commit_gate 才能拒绝取消");
        assert!(while_claimed.is_err());
        assert_eq!(s.runtime.commits.lock().unwrap().len(), 1);
        release_commit(&s.runtime).await;
        let result = tokio::time::timeout(WAIT, &mut installing)
            .await
            .expect("释放替身提交门后端口应完成且端口 future 不得 panic");
        assert_eq!(result.outcome, InstallOutcome::Success);
        assert_eq!(result.phase, "committing");
        assert!(
            s.port
                .cancel(&request().transaction_id, "after")
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn real_port_cancel_sets_download_token_waits_for_cleanup_and_aborts_transaction() {
        let s = setup("cancel-download", DownloadMode::WaitForCancel);
        let installing = s.port.start(request());
        tokio::time::timeout(WAIT, s.runtime.download_started.acquire())
            .await
            .expect("端口应进入下载阶段")
            .unwrap()
            .forget();
        let pkg = transaction::package_dir(&s.txdir);
        fs::create_dir_all(&pkg).unwrap();
        fs::write(pkg.join("partial.bin"), b"must be removed").unwrap();
        tokio::time::timeout(
            WAIT,
            s.port.cancel(&request().transaction_id, "user cancelled"),
        )
        .await
        .expect("真实取消必须在清理完成后返回")
        .expect("取消清理成功后端口才可确认");
        let result = tokio::time::timeout(WAIT, installing)
            .await
            .expect("取消后安装完成回调不得挂起");
        assert_eq!(
            result.outcome,
            InstallOutcome::Cancelled,
            "{}",
            result.message
        );
        assert_eq!(result.phase, "cancelled");
        assert!(!pkg.exists(), "端口不得在清理确认后继续留下本次暂存");
        let view = transaction::load_transaction(&s.txdir).unwrap();
        assert_eq!(view.state.unwrap().phase, TransactionPhase::Aborted);
        assert!(
            s.runtime.commits.lock().unwrap().is_empty(),
            "下载取消不得宣称提交意图或调用提交"
        );
    }

    #[tokio::test]
    async fn real_port_preclaim_failure_cleans_only_owned_handoff_and_never_claims_success() {
        let s = setup("handler-stale", DownloadMode::Complete);
        *s.runtime.commit_error.lock().unwrap() = Some((
            "transaction_stale".to_string(),
            "candidate replaced".to_string(),
        ));
        let result = completed(&s.port, request()).await;
        assert_eq!(result.outcome, InstallOutcome::Failed);
        assert_eq!(result.phase, "committing");
        assert!(
            result.message.contains("transaction_stale"),
            "{}",
            result.message
        );
        assert_eq!(s.runtime.commits.lock().unwrap().len(), 1);
        let record = retention::record_path(&s.config);
        assert!(
            !record.exists(),
            "已明确未进入提交协议的错误应清理本次错误交接"
        );
        assert_eq!(
            transaction::load_transaction(&s.txdir)
                .unwrap()
                .state
                .unwrap()
                .phase,
            TransactionPhase::Aborted
        );
        assert!(
            s.port
                .cancel(&request().transaction_id, "late")
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn real_port_ambiguous_commit_failure_preserves_handoff_and_refuses_cancel() {
        let s = setup("commit-ambiguous", DownloadMode::Complete);
        *s.runtime.commit_error.lock().unwrap() = Some((
            "update_rollback_failed".to_string(),
            "supervisor state unknown".to_string(),
        ));
        let result = completed(&s.port, request()).await;
        assert_eq!(result.outcome, InstallOutcome::Failed);
        assert_eq!(result.phase, "committing");
        assert!(
            result.message.contains("拒绝删除暂存或交接"),
            "{}",
            result.message
        );
        assert_eq!(s.runtime.commits.lock().unwrap().len(), 1);
        let record = retention::record_path(&s.config);
        assert!(
            record.exists(),
            "不能证明提交协议未运行时，不得删除可能的恢复对象"
        );
        assert_eq!(
            transaction::load_transaction(&s.txdir)
                .unwrap()
                .state
                .unwrap()
                .phase,
            TransactionPhase::HandoffPrepared
        );
        assert!(
            s.port
                .cancel(&request().transaction_id, "late")
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn real_port_panicking_worker_is_reported_failed_and_preclaim_cleanup_runs() {
        let s = setup("panic", DownloadMode::Panic);
        let result = completed(&s.port, request()).await;
        assert_eq!(result.outcome, InstallOutcome::Failed, "{}", result.message);
        assert_eq!(result.phase, "panicked");
        assert!(result.message.contains("异常终止"), "{}", result.message);
        assert!(
            s.runtime.commits.lock().unwrap().is_empty(),
            "panic 不得被记为提交成功"
        );
        assert!(!transaction::package_dir(&s.txdir).exists());
        assert_eq!(
            transaction::load_transaction(&s.txdir)
                .unwrap()
                .state
                .unwrap()
                .phase,
            TransactionPhase::Aborted
        );
        // 端口未宣称提交意图且已亲自确认清理；迟到取消只能确认“已无副作用”，不得改写失败结果。
        assert!(
            s.port
                .cancel(&request().transaction_id, "after panic")
                .await
                .is_ok()
        );
    }

    #[tokio::test]
    async fn real_port_post_handoff_progress_failure_restores_exact_existing_legacy_record() {
        let s = setup("progress-fail-legacy", DownloadMode::Complete);
        let original = seed_legacy_record(&s.config);
        *s.runtime.fail_progress.lock().unwrap() = Some("handoff-prepared");
        let result = completed(&s.port, request()).await;
        assert_eq!(result.outcome, InstallOutcome::Failed, "{}", result.message);
        assert_eq!(result.phase, "handoff-prepared");
        assert!(
            result.message.contains("进度写入失败"),
            "{}",
            result.message
        );
        assert!(
            s.runtime.commits.lock().unwrap().is_empty(),
            "交接后进度写入失败不得进入提交"
        );
        assert_eq!(
            fs::read(retention::record_path(&s.config)).unwrap(),
            original,
            "必须逐字节恢复有效旧记录，不能删除也不能改写格式"
        );
        assert!(
            retention::load_record(&s.config)
                .unwrap()
                .unwrap()
                .is_legacy()
        );
        assert!(!transaction::package_dir(&s.txdir).exists());
        assert!(!transaction::unpacked_dir(&s.txdir).exists());
        assert_eq!(
            transaction::load_transaction(&s.txdir)
                .unwrap()
                .state
                .unwrap()
                .phase,
            TransactionPhase::Aborted
        );
    }

    #[tokio::test]
    async fn real_port_post_handoff_progress_failure_restores_original_absence() {
        let s = setup("progress-fail-absent", DownloadMode::Complete);
        let record = retention::record_path(&s.config);
        assert!(!record.exists());
        *s.runtime.fail_progress.lock().unwrap() = Some("handoff-prepared");
        let result = completed(&s.port, request()).await;
        assert_eq!(result.outcome, InstallOutcome::Failed, "{}", result.message);
        assert_eq!(result.phase, "handoff-prepared");
        assert!(s.runtime.commits.lock().unwrap().is_empty());
        assert!(
            !record.exists(),
            "原本没有记录时清理本次错误交接后应保持不存在"
        );
        assert!(!transaction::package_dir(&s.txdir).exists());
        assert_eq!(
            transaction::load_transaction(&s.txdir)
                .unwrap()
                .state
                .unwrap()
                .phase,
            TransactionPhase::Aborted
        );
    }

    #[tokio::test]
    async fn real_port_cancel_after_handoff_restores_exact_existing_legacy_record_before_confirming()
     {
        let s = setup("cancel-after-legacy", DownloadMode::Complete);
        let original = seed_legacy_record(&s.config);
        let entered = Arc::new(Semaphore::new(0));
        let release = Arc::new(Semaphore::new(0));
        *s.runtime.handoff_gate.lock().unwrap() = Some((entered.clone(), release.clone()));
        let installing = s.port.start(request());
        tokio::time::timeout(WAIT, entered.acquire())
            .await
            .expect("端口应已经写入交接并进入其进度上报")
            .unwrap()
            .forget();
        let replaced = fs::read(retention::record_path(&s.config)).unwrap();
        assert_ne!(replaced, original, "取消窗口测试的前提是交接已覆盖原记录");
        let mut cancel = s
            .port
            .cancel(&request().transaction_id, "user cancelled after handoff");
        assert!(
            tokio::time::timeout(Duration::from_millis(150), &mut cancel)
                .await
                .is_err(),
            "清理完成前取消不得返回"
        );
        release.add_permits(1);
        tokio::time::timeout(WAIT, cancel)
            .await
            .expect("恢复原记录后取消确认必须完成")
            .expect("原记录恢复成功后才可确认取消");
        let result = tokio::time::timeout(WAIT, installing)
            .await
            .expect("取消后安装 future 必须结束");
        assert_eq!(
            result.outcome,
            InstallOutcome::Cancelled,
            "{}",
            result.message
        );
        assert_eq!(
            fs::read(retention::record_path(&s.config)).unwrap(),
            original,
            "原有效记录必须逐字节恢复，不能被删除"
        );
        assert!(s.runtime.commits.lock().unwrap().is_empty());
        assert!(!transaction::package_dir(&s.txdir).exists());
        assert_eq!(
            transaction::load_transaction(&s.txdir)
                .unwrap()
                .state
                .unwrap()
                .phase,
            TransactionPhase::Aborted
        );
    }

    #[tokio::test]
    async fn real_port_cancel_after_handoff_restores_original_absence_before_confirming() {
        let s = setup("cancel-after-absent", DownloadMode::Complete);
        let record = retention::record_path(&s.config);
        let entered = Arc::new(Semaphore::new(0));
        let release = Arc::new(Semaphore::new(0));
        *s.runtime.handoff_gate.lock().unwrap() = Some((entered.clone(), release.clone()));
        let installing = s.port.start(request());
        tokio::time::timeout(WAIT, entered.acquire())
            .await
            .expect("端口应已经写入交接并进入其进度上报")
            .unwrap()
            .forget();
        assert!(
            record.exists(),
            "原记录不存在时，本阶段的记录是本次 handoff 创建的"
        );
        let mut cancel = s
            .port
            .cancel(&request().transaction_id, "user cancelled after handoff");
        assert!(
            tokio::time::timeout(Duration::from_millis(150), &mut cancel)
                .await
                .is_err(),
            "清理完成前取消不得返回"
        );
        release.add_permits(1);
        tokio::time::timeout(WAIT, cancel)
            .await
            .expect("清理后取消确认必须完成")
            .expect("本次记录清理成功后可确认取消");
        let result = tokio::time::timeout(WAIT, installing)
            .await
            .expect("取消后安装 future 必须结束");
        assert_eq!(
            result.outcome,
            InstallOutcome::Cancelled,
            "{}",
            result.message
        );
        assert!(
            !record.exists(),
            "原本不存在时恢复为不存在，而不是遗留 update 记录"
        );
        assert!(s.runtime.commits.lock().unwrap().is_empty());
        assert_eq!(
            transaction::load_transaction(&s.txdir)
                .unwrap()
                .state
                .unwrap()
                .phase,
            TransactionPhase::Aborted
        );
    }

    #[tokio::test]
    async fn real_port_reports_failed_not_clean_when_original_record_cannot_be_restored() {
        let s = setup("restore-failure", DownloadMode::Complete);
        let _original = seed_legacy_record(&s.config);
        *s.runtime.fail_progress.lock().unwrap() = Some("handoff-prepared");
        s.runtime
            .delete_record_on_progress_failure
            .store(true, Ordering::SeqCst);
        let result = completed(&s.port, request()).await;
        assert_eq!(result.outcome, InstallOutcome::Failed, "{}", result.message);
        assert_eq!(result.phase, "handoff-prepared");
        assert!(
            result.message.contains("清理未完成"),
            "恢复/归属不能证明时不得上报清理成功：{}",
            result.message
        );
        assert!(!retention::record_path(&s.config).exists());
        assert!(s.runtime.commits.lock().unwrap().is_empty());
        let late_cancel = s.port.cancel(&request().transaction_id, "late").await;
        assert!(late_cancel.is_err(), "清理未确认完成时端口不得返回取消成功");
    }

    #[test]
    fn atomic_restore_failure_returns_error_instead_of_success() {
        let dir = FlowDir::new("restore-io-failure");
        let snapshot = RetainedSnapshot {
            path: dir.0.join("missing-parent").join("retained-dsh.json"),
            bytes: Some(b"original valid bytes".to_vec()),
        };
        let error = restore_retained_snapshot(&snapshot).expect_err("无法写入原记录时必须上报失败");
        assert!(
            error.contains("创建原记录恢复临时文件") || error.contains("同步原记录恢复临时文件"),
            "{error}"
        );
    }
}
