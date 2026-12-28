//! 上一版受管安装的备份索引与成功轮换（CR-23）。
//!
//! 设计要点（design §6.3、G3）：
//! - 备份索引独立保存在每用户更新根：<config_dir(config_path)>/updater/backup-index.json，
//!   记录最近一次健康提交成功后保留的上一版完整旧安装、来源事务、原安装位置、可启动入口、
//!   平台与轮换时间（schemaVersion = 1）。
//! - 上一版完整备份位于 <config_dir(config_path)>/updater/previous-version/install-root/
//!   （即“上一版目录”）；它不依赖任何事务目录，清理或损坏事务都不会改动它。
//! - 只有“健康提交成功”的事务（phase = committed 且 result.outcome = success，状态与变化
//!   日志完整一致）才允许轮换；进行中、失败回滚、回滚失败、中止、缺失、损坏或未知的事务
//!   一律拒绝，且绝不触碰既有索引与备份。
//! - 轮换只保留最近上一版；连续成功时旧备份被原子替换并清理，成功与失败交错时保留此前
//!   成功的完整上一版。
//! - 同一事务重复 promote 幂等：返回 AlreadyPromoted，不重写索引、不产生第二份备份、不破坏
//!   既定备份。
//! - 事务备份区（transactions/<id>/backup/）是旧版安装根的完整镜像；兼容其下仅有一个含
//!   可启动入口的完整旧版根目录的布局。备份必须含平台规范入口文件（Unix 还要有执行位），
//!   因此备份目录本身可以独立启动或运行旧版。
//! - 写入索引使用同目录 0600 临时文件 + fsync + rename + 父目录同步的原子写；可通过
//!   BackupIndexWriter 注入写失败，写失败时回滚新备份、保留原索引与原备份并可重试。

use crate::timefmt;
use crate::update::delivery;
use crate::update::store;
use crate::update::transaction as tx;
use serde::{Deserialize, Serialize};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

/// 备份索引文件 schema 版本。
pub const BACKUP_INDEX_SCHEMA_VERSION: u32 = 1;
/// 备份索引文件名（位于 <config_dir>/updater/ 下）。
pub const BACKUP_INDEX_FILE: &str = "backup-index.json";
/// 上一版备份目录名（位于 <config_dir>/updater/ 下）。
pub const PREVIOUS_VERSION_DIR: &str = "previous-version";
/// 上一版完整安装根在上一版目录下的固定名称。
pub const PREVIOUS_INSTALL_ROOT_DIR: &str = "install-root";

static BACKUP_IO_LOCK: Mutex<()> = Mutex::new(());
static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

fn lock_io() -> std::sync::MutexGuard<'static, ()> {
    BACKUP_IO_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

// ---------------------------------------------------------------------------
// 路径
// ---------------------------------------------------------------------------

/// 备份索引路径：<config_dir(config_path)>/updater/backup-index.json。
pub fn backup_index_path(config_path: &Path) -> PathBuf {
    store::root(config_path).join(BACKUP_INDEX_FILE)
}

/// 上一版目录：<config_dir(config_path)>/updater/previous-version。
pub fn previous_version_root(config_path: &Path) -> PathBuf {
    store::root(config_path).join(PREVIOUS_VERSION_DIR)
}

/// 上一版完整旧安装根（备份目录）：<config_dir(config_path)>/updater/previous-version/install-root。
/// 它是完整受管安装根（如 macOS 的 .app 或 Windows 安装目录）的副本，可直接启动或人工恢复。
pub fn previous_install_root(config_path: &Path) -> PathBuf {
    previous_version_root(config_path).join(PREVIOUS_INSTALL_ROOT_DIR)
}

// ---------------------------------------------------------------------------
// 索引数据结构
// ---------------------------------------------------------------------------

/// 最近一次健康提交成功后保留的上一版备份记录。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct BackupRecord {
    /// 被替换的旧版启动器版本（来源事务的 launchContext.currentVersion）。
    pub version: String,
    /// 产生这次轮换的成功事务编号（事务目录名）。
    pub source_transaction_id: String,
    /// 被替换的旧版安装位置（事务的 installRoot，即人工恢复的目标安装根）。
    pub install_root: String,
    /// 上一版完整备份所在的安装根目录（绝对路径，指向上一版目录中的 install-root）。
    pub backup_root: String,
    /// 相对 backup_root 的可启动入口路径（平台规范入口，如 Contents/MacOS/dsh-web-launcher）。
    pub entrypoint: String,
    /// 平台标识（windows-x64 / macos-x64 / macos-arm64）。
    pub platform: String,
    /// 本次备份成功轮换登记的时间（RFC3339 UTC）。
    pub promoted_at: String,
}

impl BackupRecord {
    /// 校验全部字段：版本文本、事务编号、绝对路径、平台规范入口与时间戳。
    pub fn validate(&self) -> Result<(), String> {
        validate_version_text(&self.version, "备份记录 version")?;
        tx::validate_transaction_id(&self.source_transaction_id)
            .map_err(|err| format!("备份记录 sourceTransactionId 无效：{err}"))?;
        validate_absolute_path(&self.install_root, "备份记录 installRoot")?;
        validate_absolute_path(&self.backup_root, "备份记录 backupRoot")?;
        let expected_entry = delivery::entrypoint_for_platform(&self.platform)
            .ok_or_else(|| format!("备份记录 platform 不受支持：{}", self.platform))?;
        if expected_entry != self.entrypoint {
            return Err(format!(
                "备份记录 entrypoint {} 与平台 {} 的规范入口 {} 不一致",
                self.entrypoint, self.platform, expected_entry
            ));
        }
        validate_timestamp(&self.promoted_at, "备份记录 promotedAt")?;
        Ok(())
    }

    /// 可启动入口的完整路径：backupRoot/entrypoint。
    pub fn entrypoint_path(&self) -> PathBuf {
        Path::new(&self.backup_root).join(&self.entrypoint)
    }
}

/// 备份索引文件内容（schemaVersion = 1）。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct BackupIndex {
    pub schema_version: u32,
    /// 最近一次成功轮换保留的上一版记录（索引文件存在即必有）。
    pub previous: BackupRecord,
}

impl BackupIndex {
    /// 校验 schema 版本与 previous 记录。
    pub fn validate(&self) -> Result<(), String> {
        if self.schema_version != BACKUP_INDEX_SCHEMA_VERSION {
            return Err(format!(
                "不支持的备份索引 schemaVersion {}（仅支持 {}）",
                self.schema_version, BACKUP_INDEX_SCHEMA_VERSION
            ));
        }
        self.previous.validate()
    }
}

/// promote 的结果。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PromoteOutcome {
    /// 本次完成轮换（或首次登记）；warning 非空表示索引已提交但存在持久性/清理告警。
    Promoted {
        record: BackupRecord,
        warning: Option<String>,
    },
    /// 同一事务此前已成功登记，本次幂等返回，未改动任何磁盘内容。
    AlreadyPromoted { record: BackupRecord },
}

impl PromoteOutcome {
    pub fn record(&self) -> &BackupRecord {
        match self {
            Self::Promoted { record, .. } | Self::AlreadyPromoted { record } => record,
        }
    }

    pub fn is_already_promoted(&self) -> bool {
        matches!(self, Self::AlreadyPromoted { .. })
    }
}

/// 清理过时事务目录的结果。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CleanupOutcome {
    /// 已删除的终态事务编号。
    pub removed_transaction_ids: Vec<String>,
    /// 因在保留列表中而未删除的事务编号。
    pub kept_transaction_ids: Vec<String>,
    /// 因仍进行中、损坏或状态无法确定而保留（不删诊断现场）的事务编号。
    pub skipped_transaction_ids: Vec<String>,
}

// ---------------------------------------------------------------------------
// 索引写入抽象（便于注入失败）
// ---------------------------------------------------------------------------

/// 原子写索引的结果。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum IndexWriteResult {
    /// 已落盘并同步。
    Written,
    /// 索引已替换但附带持久性告警（例如父目录同步失败）。
    WrittenWithWarning(String),
}

/// 备份索引写入器。返回 Err 时调用方保证未发生“已替换”，promote 会回滚新备份并保留旧索引。
pub trait BackupIndexWriter: Send + Sync {
    fn write_index(&self, destination: &Path, index: &BackupIndex) -> Result<IndexWriteResult, String>;
}

/// 默认的原子索引写入器：同目录 0600 临时文件 + fsync + rename + 父目录同步。
#[derive(Clone, Copy, Debug, Default)]
pub struct AtomicBackupIndexWriter;

impl BackupIndexWriter for AtomicBackupIndexWriter {
    fn write_index(&self, destination: &Path, index: &BackupIndex) -> Result<IndexWriteResult, String> {
        index.validate()?;
        write_index_atomic(destination, index)
    }
}

fn write_index_atomic(destination: &Path, index: &BackupIndex) -> Result<IndexWriteResult, String> {
    let parent = destination
        .parent()
        .ok_or_else(|| format!("备份索引路径没有父目录：{}", destination.display()))?;
    fs::create_dir_all(parent)
        .map_err(|err| format!("创建备份索引目录 {} 失败：{err}", parent.display()))?;
    let mut text = serde_json::to_string_pretty(index)
        .map_err(|err| format!("序列化备份索引失败：{err}"))?;
    text.push('\n');
    let (tmp, mut file) = create_temp(destination)?;
    if let Err(err) = file.write_all(text.as_bytes()) {
        drop(file);
        let _ = fs::remove_file(&tmp);
        return Err(format!("写入备份索引临时文件 {} 失败：{err}", tmp.display()));
    }
    if let Err(err) = file.sync_all() {
        drop(file);
        let _ = fs::remove_file(&tmp);
        return Err(format!("同步备份索引临时文件 {} 失败：{err}", tmp.display()));
    }
    drop(file);
    if let Err(err) = fs::rename(&tmp, destination) {
        let _ = fs::remove_file(&tmp);
        return Err(format!("原子替换备份索引 {} 失败：{err}", destination.display()));
    }
    match sync_dir(parent) {
        Ok(()) => Ok(IndexWriteResult::Written),
        Err(err) => Ok(IndexWriteResult::WrittenWithWarning(format!(
            "备份索引 {} 已替换，但同步父目录 {} 失败：{err}",
            destination.display(),
            parent.display()
        ))),
    }
}

fn sync_dir(dir: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        File::open(dir)?.sync_all()
    }
    #[cfg(not(unix))]
    {
        let _ = dir;
        Ok(())
    }
}

/// 在目标同目录创建 0600 临时文件（create_new 防碰撞）。
fn create_temp(destination: &Path) -> Result<(PathBuf, File), String> {
    let parent = destination
        .parent()
        .ok_or_else(|| format!("备份索引路径没有父目录：{}", destination.display()))?;
    let file_name = destination
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| format!("备份索引路径没有合法文件名：{}", destination.display()))?;
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    for _ in 0..32 {
        let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let tmp = parent.join(format!(
            ".{file_name}.{}.{nanos}.{seq}.tmp",
            std::process::id()
        ));
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        match options.open(&tmp) {
            Ok(file) => return Ok((tmp, file)),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(err) => {
                return Err(format!("创建备份索引临时文件 {} 失败：{err}", tmp.display()));
            }
        }
    }
    Err(format!(
        "无法为备份索引 {} 创建唯一临时文件",
        destination.display()
    ))
}

fn unique_hidden_path(parent: &Path, label: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    parent.join(format!(
        ".{label}.{}.{nanos}.{seq}",
        std::process::id()
    ))
}

// ---------------------------------------------------------------------------
// 读取与校验
// ---------------------------------------------------------------------------

/// 读取备份索引：不存在返回 Ok(None)；内容为空、非法 JSON、未知字段、schema 版本不符或
/// 记录字段无效均返回 Err（不静默丢弃、不改写文件）。
pub fn load_backup_index(config_path: &Path) -> Result<Option<BackupIndex>, String> {
    let path = backup_index_path(config_path);
    let bytes = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(format!("读取备份索引 {} 失败：{err}", path.display())),
    };
    if bytes.iter().all(|byte| byte.is_ascii_whitespace()) {
        return Err(format!("备份索引 {} 为空", path.display()));
    }
    let index: BackupIndex = serde_json::from_slice(&bytes)
        .map_err(|err| format!("备份索引 {} 解析失败：{err}", path.display()))?;
    index
        .validate()
        .map_err(|err| format!("备份索引 {} 校验失败：{err}", path.display()))?;
    Ok(Some(index))
}

/// 校验某条备份记录指向的备份目录存在且包含可启动入口（文件存在；Unix 要求执行位）。
pub fn verify_backup_available(record: &BackupRecord) -> Result<(), String> {
    record.validate()?;
    let root = Path::new(&record.backup_root);
    if !root.is_dir() {
        return Err(format!("上一版备份目录不存在：{}", root.display()));
    }
    snapshot_entry_status(root, &record.entrypoint)
        .map_err(|err| format!("上一版备份不可启动：{err}"))
}

/// 检查某个快照根内的平台入口存在、是普通文件；Unix 还要求可执行。
fn snapshot_entry_status(root: &Path, entrypoint: &str) -> Result<(), String> {
    let entry = root.join(entrypoint);
    let meta = fs::metadata(&entry).map_err(|err| {
        format!(
            "快照 {} 缺少可启动入口 {}：{err}",
            root.display(),
            entry.display()
        )
    })?;
    if !meta.is_file() {
        return Err(format!(
            "快照 {} 的入口 {} 不是普通文件",
            root.display(),
            entry.display()
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if meta.permissions().mode() & 0o111 == 0 {
            return Err(format!(
                "快照 {} 的入口 {} 没有可执行权限",
                root.display(),
                entry.display()
            ));
        }
    }
    Ok(())
}

fn entry_is_launchable(root: &Path, entrypoint: &str) -> bool {
    snapshot_entry_status(root, entrypoint).is_ok()
}

/// 在事务备份区内定位完整旧版安装根：
/// 优先把 backup/ 目录本身作为旧版安装根镜像；否则在 backup/ 的唯一一个含可启动入口的
/// 子目录中定位（兼容 backup/install-root/ 或 backup/<安装根名>/ 等布局）。
fn locate_snapshot_root(backup_dir: &Path, entrypoint: &str) -> Result<PathBuf, String> {
    if !backup_dir.is_dir() {
        return Err(format!(
            "事务备份区 {} 不存在或不是目录，拒绝轮换备份",
            backup_dir.display()
        ));
    }
    if entry_is_launchable(backup_dir, entrypoint) {
        return Ok(backup_dir.to_path_buf());
    }
    let mut candidates: Vec<PathBuf> = Vec::new();
    let entries = fs::read_dir(backup_dir)
        .map_err(|err| format!("读取事务备份区 {} 失败：{err}", backup_dir.display()))?;
    for entry in entries {
        let entry = entry.map_err(|err| format!("读取事务备份区条目失败：{err}"))?;
        let path = entry.path();
        let is_dir = fs::symlink_metadata(&path)
            .map(|meta| meta.file_type().is_dir())
            .unwrap_or(false);
        if is_dir && entry_is_launchable(&path, entrypoint) {
            candidates.push(path);
        }
    }
    candidates.sort();
    match candidates.len() {
        1 => Ok(candidates.remove(0)),
        0 => Err(format!(
            "事务备份区 {} 中未找到可启动入口 {}，拒绝轮换备份",
            backup_dir.display(),
            entrypoint
        )),
        count => Err(format!(
            "事务备份区 {} 中有 {count} 个目录包含入口 {entrypoint}，无法确定完整旧版快照，拒绝轮换备份",
            backup_dir.display()
        )),
    }
}

// ---------------------------------------------------------------------------
// 事务健康提交校验
// ---------------------------------------------------------------------------

/// 校验事务属于当前配置的事务根，且已健康提交成功、状态与变化日志完整一致。
/// 任何非 Committed/Success、进行中、回滚中/已回滚、中止、损坏、未知、缺失均返回 Err。
fn validate_committed_transaction(
    config_path: &Path,
    transaction_dir: &Path,
) -> Result<(String, tx::TransactionState), String> {
    if !transaction_dir.is_dir() {
        return Err(format!("事务目录不存在：{}", transaction_dir.display()));
    }
    let tx_root = tx::transactions_root(config_path);
    let absolute_dir =
        std::path::absolute(transaction_dir).unwrap_or_else(|_| transaction_dir.to_path_buf());
    if absolute_dir.parent() != Some(tx_root.as_path()) {
        return Err(format!(
            "事务目录 {} 不属于当前配置的事务根 {}",
            transaction_dir.display(),
            tx_root.display()
        ));
    }
    let tx_id = absolute_dir
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| format!("事务目录缺少合法目录名：{}", transaction_dir.display()))?
        .to_string();
    tx::validate_transaction_id(&tx_id)?;
    let view = tx::load_transaction(transaction_dir)?;
    let mut reasons: Vec<String> = Vec::new();
    if let Some(problem) = &view.state_problem {
        reasons.push(format!("状态文件问题：{problem}"));
    }
    if let Some(problem) = &view.log_problem {
        reasons.push(format!("变化日志问题：{problem}"));
    }
    if view.is_unknown() || view.phase != tx::TransactionPhase::Committed || !reasons.is_empty() {
        let detail = if reasons.is_empty() {
            String::new()
        } else {
            format!("（{}）", reasons.join("；"))
        };
        return Err(format!(
            "事务 {} 尚未健康提交或状态损坏/未知（phase={}）{}，拒绝轮换备份",
            tx_id,
            view.phase.as_str(),
            detail
        ));
    }
    let state = view
        .state
        .ok_or_else(|| format!("事务 {} 缺少完整状态，拒绝轮换备份", tx_id))?;
    state.validate()?;
    if state.transaction_id != tx_id {
        return Err(format!(
            "事务 {} 的状态归属为 {}，拒绝轮换备份",
            tx_id, state.transaction_id
        ));
    }
    match &state.result {
        Some(result) if result.outcome == tx::TransactionOutcome::Success => {}
        Some(result) => {
            return Err(format!(
                "事务 {} 结果为 {} 而非成功，拒绝轮换备份",
                tx_id,
                result.outcome.as_str()
            ));
        }
        None => {
            return Err(format!("事务 {} 缺少终态结果，拒绝轮换备份", tx_id));
        }
    }
    Ok((tx_id, state))
}

// ---------------------------------------------------------------------------
// promote：成功后的幂等备份轮换
// ---------------------------------------------------------------------------

/// 健康提交成功后登记上一版备份并轮换索引（默认原子写入器）。
///
/// 调用方（CR-21 监督者）只应在首次启动健康检查通过、事务已持久提交为 Committed/Success
/// 之后调用。非健康提交事务返回 Err 且不修改任何备份或索引；同一事务重复调用幂等返回
/// AlreadyPromoted；写索引失败时回滚新备份并保留原索引与原备份，可重试。
pub fn promote_successful_backup(
    config_path: &Path,
    transaction_dir: &Path,
) -> Result<PromoteOutcome, String> {
    promote_successful_backup_with_writer(config_path, transaction_dir, &AtomicBackupIndexWriter)
}

/// 通过事务编号调用 promote_successful_backup（事务目录由 config_path 与事务编号推导）。
pub fn promote_successful_backup_for_transaction(
    config_path: &Path,
    transaction_id: &str,
) -> Result<PromoteOutcome, String> {
    let dir = tx::transaction_dir(config_path, transaction_id)?;
    promote_successful_backup(config_path, &dir)
}

/// 可注入索引写入器的 promote（测试注入写失败时使用）。
pub fn promote_successful_backup_with_writer<W: BackupIndexWriter + ?Sized>(
    config_path: &Path,
    transaction_dir: &Path,
    writer: &W,
) -> Result<PromoteOutcome, String> {
    let _guard = lock_io();
    promote_under_lock(config_path, transaction_dir, writer)
}

fn promote_under_lock<W: BackupIndexWriter + ?Sized>(
    config_path: &Path,
    transaction_dir: &Path,
    writer: &W,
) -> Result<PromoteOutcome, String> {
    let (tx_id, state) = validate_committed_transaction(config_path, transaction_dir)?;

    // 索引损坏时保守拒绝，绝不覆盖既有索引或备份目录（保留现场供诊断）。
    let existing = load_backup_index(config_path)
        .map_err(|err| format!("备份索引损坏，拒绝轮换以免覆盖先前成功备份：{err}"))?;
    if let Some(index) = &existing {
        if index.previous.source_transaction_id == tx_id {
            return Ok(PromoteOutcome::AlreadyPromoted {
                record: index.previous.clone(),
            });
        }
    }

    let platform = state.launch_context.platform.clone();
    let entrypoint = delivery::entrypoint_for_platform(&platform)
        .ok_or_else(|| format!("事务平台 {} 不受支持，无法确定可启动入口", platform))?
        .to_string();
    let version = state.launch_context.current_version.clone();
    validate_version_text(&version, "旧版版本")?;

    let backup_area = tx::backup_dir(transaction_dir);
    let source_root = locate_snapshot_root(&backup_area, &entrypoint)?;

    let prev_root = previous_version_root(config_path);
    let install_root = previous_install_root(config_path);
    let backup_root_text = install_root.to_string_lossy().into_owned();
    let record = BackupRecord {
        version,
        source_transaction_id: tx_id.clone(),
        install_root: state.install_root.clone(),
        backup_root: backup_root_text,
        entrypoint,
        platform,
        promoted_at: timefmt::now_rfc3339(),
    };
    record.validate()?;
    let index = BackupIndex {
        schema_version: BACKUP_INDEX_SCHEMA_VERSION,
        previous: record.clone(),
    };
    index.validate()?;

    // 1. 先复制完整旧版快照到上一版目录下的隐藏暂存目录，校验入口可启动。
    fs::create_dir_all(&prev_root)
        .map_err(|err| format!("创建上一版备份目录 {} 失败：{err}", prev_root.display()))?;
    let staging = unique_hidden_path(&prev_root, "staging");
    if let Err(err) = copy_tree(&source_root, &staging) {
        let _ = fs::remove_dir_all(&staging);
        return Err(format!("复制旧版完整备份失败：{err}"));
    }
    if let Err(err) = snapshot_entry_status(&staging, &record.entrypoint) {
        let _ = fs::remove_dir_all(&staging);
        return Err(format!("新备份不完整，拒绝轮换：{err}"));
    }
    let _ = sync_dir(&prev_root);

    // 2. 原子换入新备份：旧备份先移走，暂存目录改名到固定的 install-root。
    let had_old = fs::symlink_metadata(&install_root).is_ok();
    let old_path = unique_hidden_path(&prev_root, "old");
    if had_old {
        if let Err(err) = fs::rename(&install_root, &old_path) {
            let _ = fs::remove_dir_all(&staging);
            return Err(format!(
                "移走旧备份 {} 失败，未改动原索引：{err}",
                install_root.display()
            ));
        }
    }
    if let Err(err) = fs::rename(&staging, &install_root) {
        if had_old {
            let _ = fs::rename(&old_path, &install_root);
        }
        let _ = fs::remove_dir_all(&staging);
        let _ = sync_dir(&prev_root);
        return Err(format!(
            "安装新备份到 {} 失败，已恢复原索引与原备份：{err}",
            install_root.display()
        ));
    }

    // 3. 原子提交索引。写失败时回滚新备份、恢复旧备份并保留原索引字节。
    let index_path = backup_index_path(config_path);
    match writer.write_index(&index_path, &index) {
        Ok(IndexWriteResult::Written) => Ok(finish_promotion(
            &prev_root,
            &old_path,
            had_old,
            record,
            None,
        )),
        Ok(IndexWriteResult::WrittenWithWarning(warning)) => Ok(finish_promotion(
            &prev_root,
            &old_path,
            had_old,
            record,
            Some(warning),
        )),
        Err(err) => {
            let problems = rollback_failed_promotion(&prev_root, &install_root, &old_path, had_old);
            if problems.is_empty() {
                Err(format!(
                    "写入备份索引失败，已保留原备份索引与原备份目录：{err}"
                ))
            } else {
                Err(format!(
                    "写入备份索引失败（{err}），且回滚备份时出错：{}；原备份保留在 {}，请勿继续自动更新",
                    problems.join("；"),
                    old_path.display()
                ))
            }
        }
    }
}

fn finish_promotion(
    prev_root: &Path,
    old_path: &Path,
    had_old: bool,
    record: BackupRecord,
    mut warning: Option<String>,
) -> PromoteOutcome {
    if had_old {
        if let Err(err) = fs::remove_dir_all(old_path) {
            append_warning(
                &mut warning,
                format!("旧备份目录 {} 清理失败：{err}", old_path.display()),
            );
        }
    }
    if let Err(err) = sync_dir(prev_root) {
        append_warning(
            &mut warning,
            format!("同步上一版备份目录 {} 失败：{err}", prev_root.display()),
        );
    }
    PromoteOutcome::Promoted { record, warning }
}

fn append_warning(slot: &mut Option<String>, message: String) {
    match slot {
        Some(existing) => existing.push_str(&format!("；{message}")),
        None => *slot = Some(message),
    }
}

/// 索引写失败时把磁盘恢复到此前的成功备份（首次轮换则恢复为“无备份”）。
/// 返回非空列表表示回滚未完全成功，需要显式披露而非谎报恢复。
fn rollback_failed_promotion(
    prev_root: &Path,
    install_root: &Path,
    old_path: &Path,
    had_old: bool,
) -> Vec<String> {
    let mut problems = Vec::new();
    let failed_new = unique_hidden_path(prev_root, "failed");
    let mut new_cleared = false;
    match fs::rename(install_root, &failed_new) {
        Ok(()) => {
            new_cleared = true;
            let _ = fs::remove_dir_all(&failed_new);
        }
        Err(rename_err) => match fs::remove_dir_all(install_root) {
            Ok(()) => new_cleared = true,
            Err(remove_err) => problems.push(format!(
                "移走/删除新备份 {} 失败：{rename_err}；{remove_err}",
                install_root.display()
            )),
        },
    }
    if had_old {
        if new_cleared {
            if let Err(err) = fs::rename(old_path, install_root) {
                problems.push(format!(
                    "恢复原备份目录 {} 失败：{err}",
                    old_path.display()
                ));
            }
        } else {
            problems.push(format!(
                "原备份仍保留在 {}，但新备份占据 {}",
                old_path.display(),
                install_root.display()
            ));
        }
    } else if !new_cleared {
        problems.push(format!("首次备份未能清理 {}", install_root.display()));
    }
    let _ = sync_dir(prev_root);
    problems
}

// ---------------------------------------------------------------------------
// 文件树复制
// ---------------------------------------------------------------------------

/// 递归复制完整安装根快照到 destination（destination 必须尚不存在）。
/// 普通文件保留权限；Unix 支持符号链接；目录权限在子项复制完成后恢复；特殊文件拒绝。
fn copy_tree(src: &Path, dest: &Path) -> Result<(), String> {
    let src_meta = fs::symlink_metadata(src)
        .map_err(|err| format!("读取备份源 {} 元数据失败：{err}", src.display()))?;
    if !src_meta.file_type().is_dir() {
        return Err(format!("备份源 {} 不是目录", src.display()));
    }
    fs::create_dir(dest)
        .map_err(|err| format!("创建备份目录 {} 失败：{err}", dest.display()))?;
    let mut entries: Vec<fs::DirEntry> = Vec::new();
    for entry in fs::read_dir(src)
        .map_err(|err| format!("读取备份源目录 {} 失败：{err}", src.display()))?
    {
        entries.push(entry.map_err(|err| format!("读取备份源目录条目失败：{err}"))?);
    }
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        let name = entry.file_name();
        let src_child = entry.path();
        let dest_child = dest.join(&name);
        let meta = fs::symlink_metadata(&src_child)
            .map_err(|err| format!("读取备份条目 {} 失败：{err}", src_child.display()))?;
        let file_type = meta.file_type();
        if file_type.is_dir() {
            copy_tree(&src_child, &dest_child)?;
        } else if file_type.is_file() {
            fs::copy(&src_child, &dest_child).map_err(|err| {
                format!(
                    "复制备份文件 {} 到 {} 失败：{err}",
                    src_child.display(),
                    dest_child.display()
                )
            })?;
            fs::set_permissions(&dest_child, meta.permissions()).map_err(|err| {
                format!("恢复备份文件权限 {} 失败：{err}", dest_child.display())
            })?;
            #[cfg(unix)]
            {
                if let Ok(file) = File::open(&dest_child) {
                    let _ = file.sync_all();
                }
            }
        } else if file_type.is_symlink() {
            copy_symlink(&src_child, &dest_child)?;
        } else {
            return Err(format!(
                "备份源包含不支持的条目类型（非普通文件/目录/符号链接）：{}",
                src_child.display()
            ));
        }
    }
    fs::set_permissions(dest, src_meta.permissions())
        .map_err(|err| format!("恢复备份目录权限 {} 失败：{err}", dest.display()))?;
    Ok(())
}

#[cfg(unix)]
fn copy_symlink(src: &Path, dest: &Path) -> Result<(), String> {
    let target = fs::read_link(src)
        .map_err(|err| format!("读取备份符号链接 {} 失败：{err}", src.display()))?;
    std::os::unix::fs::symlink(&target, dest)
        .map_err(|err| format!("创建备份符号链接 {} 失败：{err}", dest.display()))
}

#[cfg(not(unix))]
fn copy_symlink(src: &Path, _dest: &Path) -> Result<(), String> {
    Err(format!(
        "备份源包含符号链接，当前平台尚不支持复制：{}",
        src.display()
    ))
}

// ---------------------------------------------------------------------------
// 清理过时事务（绝不触碰上一版备份）
// ---------------------------------------------------------------------------

/// 清理事务根下过时的终态事务目录，仅保留 keep_transaction_ids 指定的编号。
///
/// 只删除能完整加载、状态与变化日志一致且处于已知终态的目录；进行中、损坏、未知或
/// 非法目录名一律跳过（保留诊断现场）。本函数只操作 transactions/ 子目录，
/// 绝不修改上一版备份目录与备份索引。
pub fn cleanup_stale_transactions(
    config_path: &Path,
    keep_transaction_ids: &[&str],
) -> Result<CleanupOutcome, String> {
    let _guard = lock_io();
    let root = tx::transactions_root(config_path);
    let mut outcome = CleanupOutcome::default();
    let entries = match fs::read_dir(&root) {
        Ok(entries) => entries,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(outcome),
        Err(err) => return Err(format!("读取事务根 {} 失败：{err}", root.display())),
    };
    let mut dirs: Vec<(String, PathBuf)> = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|err| format!("读取事务根条目失败：{err}"))?;
        let path = entry.path();
        let is_dir = fs::symlink_metadata(&path)
            .map(|meta| meta.file_type().is_dir())
            .unwrap_or(false);
        if !is_dir {
            continue;
        }
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        if tx::validate_transaction_id(name).is_err() {
            continue;
        }
        dirs.push((name.to_string(), path));
    }
    dirs.sort_by(|a, b| a.0.cmp(&b.0));
    for (tx_id, path) in dirs {
        if keep_transaction_ids.contains(&tx_id.as_str()) {
            outcome.kept_transaction_ids.push(tx_id);
            continue;
        }
        let removable = match tx::load_transaction(&path) {
            Ok(view) => {
                view.state.is_some()
                    && view.phase.is_terminal()
                    && view.phase != tx::TransactionPhase::Unknown
                    && view.state_problem.is_none()
                    && view.log_problem.is_none()
            }
            Err(_) => false,
        };
        if removable {
            fs::remove_dir_all(&path)
                .map_err(|err| format!("删除过时事务目录 {} 失败：{err}", path.display()))?;
            outcome.removed_transaction_ids.push(tx_id);
        } else {
            outcome.skipped_transaction_ids.push(tx_id);
        }
    }
    if !outcome.removed_transaction_ids.is_empty() {
        let _ = sync_dir(&root);
    }
    Ok(outcome)
}

// ---------------------------------------------------------------------------
// 字段校验（与事务状态校验规则一致）
// ---------------------------------------------------------------------------

fn validate_no_control(value: &str, field: &str) -> Result<(), String> {
    if value.is_empty() || value.chars().any(|c| c.is_control()) {
        return Err(format!("{field} 必须是非空且不含控制字符的字符串"));
    }
    Ok(())
}

fn validate_absolute_path(value: &str, field: &str) -> Result<(), String> {
    validate_no_control(value, field)?;
    if !Path::new(value).is_absolute() {
        return Err(format!("{field} 必须是绝对路径：{value}"));
    }
    Ok(())
}

fn validate_version_text(value: &str, field: &str) -> Result<(), String> {
    if value.is_empty() || value.len() > 256 {
        return Err(format!("{field} 长度必须为 1..=256"));
    }
    if value.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(format!("{field} 不能包含空白或控制字符"));
    }
    Ok(())
}

fn validate_timestamp(value: &str, field: &str) -> Result<(), String> {
    if value.is_empty() || value.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(format!("{field} 必须是非空且不含空白/控制字符的时间戳"));
    }
    Ok(())
}
