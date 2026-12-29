//! 更新后的启动判定：严格的重启标记、启动器 OS 租约与更新交接决策。
//!
//! 这里刻意不启动或停止 dsh、不发送信号。重启标记只绑定一次更新事务，
//! 不能写入共享配置；租约是进程存活期间持有的 OS 文件锁，文件存在不表示持锁。
//! CR-30/31 在真正准备重启和确认提交成功后调用本模块的写入/清除入口。

use serde::{Deserialize, Serialize};
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::retention::{self, ProcessIdentity, ProcessObserveError, ProcessObserver};
use crate::timefmt;
use crate::update::handoff::{self, UpdateHandoffStatus};
use crate::update::transaction::{self, TransactionOutcome, TransactionPhase};

/// 当前唯一支持的更新重启标记 schema。
pub const RESTART_MARKER_SCHEMA_VERSION: u32 = 1;
/// 更新重启标记文件名；位于 <配置目录>/updater/，与事务一起隔离于共享配置。
pub const RESTART_MARKER_FILE_NAME: &str = "update-restart.json";
/// 启动器单实例租约文件名；残留文件不是所有权证明。
pub const LAUNCHER_LEASE_FILE_NAME: &str = "launcher.lock";
/// 固定上限，避免异常的大文件拖垮启动路径。
const MAX_MARKER_BYTES: u64 = 64 * 1024;
const LAUNCHER_LEASE_SCHEMA_VERSION: u32 = 1;
static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

fn updater_root(config_path: &Path) -> PathBuf {
    retention::config_dir(config_path).join("updater")
}

/// 更新的重启标记路径；仅描述位置，不创建目录或文件。
pub fn restart_marker_path(config_path: &Path) -> PathBuf {
    updater_root(config_path).join(RESTART_MARKER_FILE_NAME)
}

/// 启动器进程租约路径；仅描述位置，不创建目录或文件。
pub fn launcher_lease_path(config_path: &Path) -> PathBuf {
    updater_root(config_path).join(LAUNCHER_LEASE_FILE_NAME)
}

/// 更新期间跨启动器进程传递的“本次重启正在继续”标记。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct UpdateRestartMarker {
    pub schema_version: u32,
    pub transaction_id: String,
    pub target_version: String,
    pub created_at: String,
}

fn validate_timestamp_utc(value: &str, field: &str) -> Result<(), String> {
    let bytes = value.as_bytes();
    if bytes.len() != 20
        || bytes[4] != b'-'
        || bytes[7] != b'-'
        || bytes[10] != b'T'
        || bytes[13] != b':'
        || bytes[16] != b':'
        || bytes[19] != b'Z'
    {
        return Err(format!("{field} 必须是 YYYY-MM-DDTHH:MM:SSZ 的 UTC 时间戳"));
    }
    let number = |range: std::ops::Range<usize>| -> Option<u32> {
        let mut out = 0u32;
        for &byte in &bytes[range] {
            if !byte.is_ascii_digit() {
                return None;
            }
            out = out * 10 + u32::from(byte - b'0');
        }
        Some(out)
    };
    let (year, month, day, hour, minute, second) = (
        number(0..4),
        number(5..7),
        number(8..10),
        number(11..13),
        number(14..16),
        number(17..19),
    );
    let (Some(year), Some(month), Some(day), Some(hour), Some(minute), Some(second)) =
        (year, month, day, hour, minute, second)
    else {
        return Err(format!("{field} 的日期时间含非数字"));
    };
    let leap = (year % 4 == 0 && year % 100 != 0) || year % 400 == 0;
    let max_day = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if leap {
                29
            } else {
                28
            }
        }
        _ => 0,
    };
    if year == 0 || day == 0 || day > max_day || hour > 23 || minute > 59 || second > 59 {
        return Err(format!("{field} 的日期时间超出有效范围"));
    }
    Ok(())
}

impl UpdateRestartMarker {
    /// 结构、绑定字段和时间戳的严格校验；未知 schema 不得当作当前标记使用。
    pub fn validate(&self) -> Result<(), String> {
        if self.schema_version != RESTART_MARKER_SCHEMA_VERSION {
            return Err(format!(
                "不支持的更新重启标记 schemaVersion {}（仅支持 {}）",
                self.schema_version, RESTART_MARKER_SCHEMA_VERSION
            ));
        }
        handoff::validate_update_handoff_binding(&self.transaction_id, &self.target_version)
            .map_err(|err| format!("更新重启标记无效：{err}"))?;
        validate_timestamp_utc(&self.created_at, "更新重启标记 createdAt")?;
        Ok(())
    }
}

/// 新建一条本次更新的事务绑定标记；此时不落盘。
pub fn new_update_restart_marker(
    transaction_id: &str,
    target_version: &str,
) -> Result<UpdateRestartMarker, String> {
    let marker = UpdateRestartMarker {
        schema_version: RESTART_MARKER_SCHEMA_VERSION,
        transaction_id: transaction_id.to_string(),
        target_version: target_version.to_string(),
        created_at: timefmt::now_rfc3339(),
    };
    marker.validate()?;
    Ok(marker)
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

fn read_bounded(path: &Path, limit: u64, label: &str) -> Result<Vec<u8>, String> {
    let file =
        File::open(path).map_err(|err| format!("读取{label} {} 失败：{err}", path.display()))?;
    let mut bytes = Vec::new();
    file.take(limit + 1)
        .read_to_end(&mut bytes)
        .map_err(|err| format!("读取{label} {} 失败：{err}", path.display()))?;
    if bytes.len() as u64 > limit {
        return Err(format!(
            "{label} {} 超过大小上限 {limit} 字节",
            path.display()
        ));
    }
    Ok(bytes)
}

/// 原子写入标记：同目录独占临时文件 + fsync + rename + 父目录同步。
///
/// 先校验再触碰文件；写入失败不替换旧标记并清理临时文件。成功后 updater 目录
/// 仅新增稳定名称的标记文件，不在配置目录根写草稿。
pub fn save_update_restart_marker(
    config_path: &Path,
    marker: &UpdateRestartMarker,
) -> Result<(), String> {
    marker.validate()?;
    let mut text = serde_json::to_string_pretty(marker)
        .map_err(|err| format!("序列化更新重启标记失败：{err}"))?;
    text.push('\n');
    let destination = restart_marker_path(config_path);
    let parent = destination
        .parent()
        .ok_or_else(|| format!("更新重启标记路径没有父目录：{}", destination.display()))?;
    fs::create_dir_all(parent)
        .map_err(|err| format!("创建 updater 目录 {} 失败：{err}", parent.display()))?;
    let mut last_error = None;
    let mut created = None;
    for _ in 0..16 {
        let nonce = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let temp = parent.join(format!(
            ".restart-marker-{}-{nonce}.tmp",
            std::process::id()
        ));
        let mut options = OpenOptions::new();
        options.read(true).write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        match options.open(&temp) {
            Ok(file) => {
                created = Some((temp, file));
                break;
            }
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
                last_error = Some(err);
                continue;
            }
            Err(err) => return Err(format!("创建更新重启标记临时文件失败：{err}")),
        }
    }
    let (temp, mut file) = created.ok_or_else(|| {
        format!(
            "无法创建唯一的更新重启标记临时文件：{}",
            last_error
                .map(|e| e.to_string())
                .unwrap_or_else(|| "重试耗尽".to_string())
        )
    })?;
    let write_result = (|| -> Result<(), String> {
        file.write_all(text.as_bytes())
            .map_err(|err| format!("写入更新重启标记临时文件失败：{err}"))?;
        file.sync_all()
            .map_err(|err| format!("同步更新重启标记临时文件失败：{err}"))?;
        drop(file);
        fs::rename(&temp, &destination)
            .map_err(|err| format!("原子替换更新重启标记 {} 失败：{err}", destination.display()))?;
        sync_dir(parent).map_err(|err| {
            format!(
                "更新重启标记已替换但同步父目录 {} 失败：{err}",
                parent.display()
            )
        })?;
        Ok(())
    })();
    if write_result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    write_result
}

/// 严格读取标记。缺失返回 Ok(None)；任何存在但损坏/未知的内容返回 Err，绝不忽略。
pub fn load_update_restart_marker(
    config_path: &Path,
) -> Result<Option<UpdateRestartMarker>, String> {
    let path = restart_marker_path(config_path);
    let bytes = match read_bounded(&path, MAX_MARKER_BYTES, "更新重启标记") {
        Ok(bytes) => bytes,
        Err(err) => {
            // 与其它缺失文件一致；仅 NotFound 视为没有标记，其它读取失败保持拒绝。
            if path.exists() {
                return Err(err);
            }
            return Ok(None);
        }
    };
    let text = std::str::from_utf8(&bytes)
        .map_err(|_| format!("更新重启标记 {} 不是合法 UTF-8", path.display()))?;
    let value: serde_json::Value = serde_json::from_str(text)
        .map_err(|err| format!("更新重启标记 {} 解析失败：{err}", path.display()))?;
    let object = value
        .as_object()
        .ok_or_else(|| "更新重启标记必须是 JSON 对象".to_string())?;
    // deny_unknown_fields 还会在反序列化时拒绝额外字段；这里先保证缺字段/未知键都明确拒绝。
    for key in object.keys() {
        if !matches!(
            key.as_str(),
            "schemaVersion" | "transactionId" | "targetVersion" | "createdAt"
        ) {
            return Err(format!("更新重启标记包含未知字段 {key:?}"));
        }
    }
    let marker: UpdateRestartMarker =
        serde_json::from_value(value).map_err(|err| format!("更新重启标记字段无效：{err}"))?;
    marker.validate()?;
    Ok(Some(marker))
}

/// 幂等清除标记；返回本次是否确实移除了一个文件。无效标记不在这里自动删除。
pub fn clear_update_restart_marker(config_path: &Path) -> Result<bool, String> {
    let path = restart_marker_path(config_path);
    match fs::remove_file(&path) {
        Ok(()) => {
            if let Some(parent) = path.parent() {
                sync_dir(parent).map_err(|err| {
                    format!(
                        "更新重启标记已移除但同步父目录 {} 失败：{err}",
                        parent.display()
                    )
                })?;
            }
            Ok(true)
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(format!("移除更新重启标记 {} 失败：{err}", path.display())),
    }
}

// ---------------------------------------------------------------------------
// 启动器级 OS 租约
// ---------------------------------------------------------------------------

/// 写入租约文件的当前持有者身份，用于诊断；是否持锁只看 OS。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct LauncherLeaseRecord {
    pub schema_version: u32,
    pub pid: u32,
    pub identity: ProcessIdentity,
    pub acquired_at: String,
}

impl LauncherLeaseRecord {
    pub fn validate(&self) -> Result<(), String> {
        if self.schema_version != LAUNCHER_LEASE_SCHEMA_VERSION {
            return Err(format!(
                "不支持的启动器租约 schemaVersion {}",
                self.schema_version
            ));
        }
        if self.pid == 0 || !self.identity.is_complete() {
            return Err("启动器租约缺少完整进程身份或有效 PID".to_string());
        }
        validate_timestamp_utc(&self.acquired_at, "启动器租约 acquiredAt")?;
        Ok(())
    }
}

/// 已获得的启动器独占权；持有期间保留锁文件句柄，drop 时由 OS 释放锁。
#[derive(Debug)]
pub struct LauncherLease {
    file: File,
    record: LauncherLeaseRecord,
    path: PathBuf,
}

impl LauncherLease {
    pub fn record(&self) -> &LauncherLeaseRecord {
        &self.record
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// 只释放 OS 锁；保留锁文件及最后的持有者诊断记录（文件存在不代表持锁）。
    pub fn release(self) -> Result<(), String> {
        self.file
            .unlock()
            .map_err(|err| format!("释放启动器租约 {} 失败：{err}", self.path.display()))
    }
}

/// 被其它存活启动器占用时的只读诊断；此时不修改任何文件。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LauncherLeaseStatus {
    pub path: PathBuf,
    pub record: Option<LauncherLeaseRecord>,
    pub record_error: Option<String>,
}

/// 一次非阻塞获取租约的结果。
#[derive(Debug)]
pub enum LauncherLeaseAttempt {
    Acquired(LauncherLease),
    Held(LauncherLeaseStatus),
}

fn read_launcher_lease_record(file: &mut File) -> Result<LauncherLeaseRecord, String> {
    let mut bytes = Vec::new();
    file.seek(SeekFrom::Start(0))
        .map_err(|err| format!("定位启动器租约文件失败：{err}"))?;
    file.take(MAX_MARKER_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|err| format!("读取启动器租约文件失败：{err}"))?;
    if bytes.len() as u64 > MAX_MARKER_BYTES {
        return Err("启动器租约记录超过大小上限".to_string());
    }
    let text =
        std::str::from_utf8(&bytes).map_err(|_| "启动器租约记录不是合法 UTF-8".to_string())?;
    let record: LauncherLeaseRecord =
        serde_json::from_str(text).map_err(|err| format!("启动器租约记录解析失败：{err}"))?;
    record.validate()?;
    Ok(record)
}

fn write_launcher_lease_record(
    file: &mut File,
    record: &LauncherLeaseRecord,
) -> Result<(), String> {
    let mut text = serde_json::to_string_pretty(record)
        .map_err(|err| format!("序列化启动器租约记录失败：{err}"))?;
    text.push('\n');
    file.set_len(0)
        .map_err(|err| format!("清空启动器租约文件失败：{err}"))?;
    file.seek(SeekFrom::Start(0))
        .map_err(|err| format!("定位启动器租约文件失败：{err}"))?;
    file.write_all(text.as_bytes())
        .map_err(|err| format!("写入启动器租约记录失败：{err}"))?;
    file.sync_all()
        .map_err(|err| format!("同步启动器租约记录失败：{err}"))?;
    Ok(())
}

/// 尝试获取启动器 OS 独占锁并用系统进程观察器写入当前完整身份。
pub fn try_acquire_launcher_lease(config_path: &Path) -> Result<LauncherLeaseAttempt, String> {
    try_acquire_launcher_lease_with_observer(config_path, &retention::SystemObserver)
}

/// try_lock 成功即获得独占权，残留内容不阻止新持有者覆盖；WouldBlock 一律拒绝启动，
/// 即使记录里的 PID 已退出或身份不符（避免仅凭可伪造/过期的记录劫持或误杀）。
pub fn try_acquire_launcher_lease_with_observer(
    config_path: &Path,
    observer: &dyn ProcessObserver,
) -> Result<LauncherLeaseAttempt, String> {
    let path = launcher_lease_path(config_path);
    let parent = path
        .parent()
        .ok_or_else(|| format!("启动器租约路径没有父目录：{}", path.display()))?;
    fs::create_dir_all(parent)
        .map_err(|err| format!("创建 updater 目录 {} 失败：{err}", parent.display()))?;
    let existed = path.exists();
    let mut options = OpenOptions::new();
    options.read(true).write(true).create(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options
        .open(&path)
        .map_err(|err| format!("打开启动器租约 {} 失败：{err}", path.display()))?;
    match file.try_lock() {
        Ok(()) => {}
        Err(TryLockError::WouldBlock) => {
            // Windows 强制锁下读记录可能失败；这不改变持锁结论，只记录诊断错误。
            let (record, record_error) = match read_launcher_lease_record(&mut file) {
                Ok(record) => (Some(record), None),
                Err(err) => (None, Some(err)),
            };
            return Ok(LauncherLeaseAttempt::Held(LauncherLeaseStatus {
                path,
                record,
                record_error,
            }));
        }
        Err(TryLockError::Error(err)) => {
            return Err(format!("尝试锁定启动器租约 {} 失败：{err}", path.display()));
        }
    }
    let identity = match observer.observe(std::process::id()) {
        Ok(identity) => identity,
        Err(err) => {
            let _ = file.unlock();
            return Err(format!("无法读取当前启动器进程身份：{err}"));
        }
    };
    let record = LauncherLeaseRecord {
        schema_version: LAUNCHER_LEASE_SCHEMA_VERSION,
        pid: std::process::id(),
        identity,
        acquired_at: timefmt::now_rfc3339(),
    };
    if let Err(err) = record.validate() {
        let _ = file.unlock();
        return Err(err);
    }
    if let Err(err) = write_launcher_lease_record(&mut file, &record) {
        let _ = file.unlock();
        return Err(err);
    }
    if !existed {
        let _ = sync_dir(parent);
    }
    Ok(LauncherLeaseAttempt::Acquired(LauncherLease {
        file,
        record,
        path,
    }))
}

// ---------------------------------------------------------------------------
// 启动判定：先读标记并核验事务，再只读核验更新交接
// ---------------------------------------------------------------------------

/// 对无效更新交接的清理分类；只用于调用对应 Inner 清理方法，绝不用于发信号。
#[derive(Clone, Debug, PartialEq, Eq)]
#[allow(clippy::large_enum_variant)]
pub enum HandoffCleanup {
    /// 不存在记录，无需改动文件。
    None,
    /// 记录不可读/结构无效；只能尽力按原始 JSON 的合法 runId 清理预期日志。
    Invalid,
    /// 有可校验的结构记录，但用途/绑定/身份/日志条件不允许接管。
    Record(retention::RetainedRecord),
}

/// 启动时关于更新标记的只读决定；不写标记、不清理记录、不改变 dsh 状态。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UpdateBootDecision {
    /// 没有更新重启标记：允许既有普通冷启动流程。
    ColdStart,
    /// 标记与事务核验通过（包括已完整回滚后启动恢复的旧版）且交接 Valid：
    /// 只接管这个原 dsh，不自动启动新 dsh。
    Adopt {
        marker: UpdateRestartMarker,
        record: retention::RetainedRecord,
        observed: ProcessIdentity,
    },
    /// 标记有效但交接不可用：保持 Stopped，并禁止 autoStart；清理交给调用方。
    KeepStopped {
        marker: UpdateRestartMarker,
        reason: String,
        cleanup: HandoffCleanup,
    },
}

fn describe_rejected_handoff(status: &UpdateHandoffStatus) -> String {
    match status {
        UpdateHandoffStatus::Absent => "本次更新没有保留的 dsh 交接记录，保持停止".to_string(),
        UpdateHandoffStatus::Legacy { record } => format!(
            "保留记录（PID {}）是普通 legacy 交接，不是本次更新交接，保持停止",
            record.pid
        ),
        UpdateHandoffStatus::Invalid { reason } => format!("更新交接记录无效：{reason}"),
        UpdateHandoffStatus::WrongTransaction { record, expected } => format!(
            "更新交接记录绑定其它事务（期望 {expected}，记录 {:?}），保持停止",
            record.transaction_id
        ),
        UpdateHandoffStatus::WrongVersion { record, expected } => format!(
            "更新交接记录绑定其它目标版本（期望 {expected}，记录 {:?}），保持停止",
            record.target_version
        ),
        UpdateHandoffStatus::Mismatched { record, .. } => format!(
            "PID {} 的 OS 进程身份与更新交接记录不匹配（可能已退出并被重用），保持停止且不发送信号",
            record.pid
        ),
        UpdateHandoffStatus::Dead { record } => {
            format!("更新交接记录中的 PID {} 已退出，保持停止", record.pid)
        }
        UpdateHandoffStatus::Unverifiable { record, reason } => format!(
            "无法确认更新交接 PID {} 的进程身份（{reason}），保持停止且不发送信号",
            record.pid
        ),
        UpdateHandoffStatus::LogUnavailable { record, reason } => format!(
            "更新交接 PID {} 的持久日志不可用（{reason}），保持停止且不发送信号",
            record.pid
        ),
        UpdateHandoffStatus::Valid { .. } => "更新交接有效".to_string(),
    }
}

fn validate_transaction_for_boot(
    view: &transaction::TransactionView,
    marker: &UpdateRestartMarker,
) -> Result<(), String> {
    if view.is_unknown() || view.state_problem.is_some() {
        return Err(format!(
            "更新事务 {} 的状态/变化日志无法可靠判定（stateProblem={:?}, logProblem={:?}）",
            marker.transaction_id, view.state_problem, view.log_problem
        ));
    }
    let state = view
        .state
        .as_ref()
        .ok_or_else(|| format!("更新事务 {} 缺少状态", marker.transaction_id))?;
    if state.transaction_id != marker.transaction_id {
        return Err("事务状态中的 transactionId 与更新重启标记不一致".to_string());
    }
    if state.version != marker.target_version {
        return Err(format!(
            "事务目标版本 {} 与更新重启标记 {} 不一致",
            state.version, marker.target_version
        ));
    }
    match state.phase {
        TransactionPhase::Aborted | TransactionPhase::RollbackFailed => {
            return Err(format!(
                "更新事务 {} 已失败或中止（{}），拒绝按更新重启继续启动",
                marker.transaction_id,
                state.phase.as_str()
            ));
        }
        TransactionPhase::RolledBackSwitchFailed | TransactionPhase::RolledBackHealthFailed => {
            // 回滚终态只允许恢复后的旧版来接管原 dsh；不能把事务当作更新成功或开始新一轮更新。
            let expected = if state.phase == TransactionPhase::RolledBackSwitchFailed {
                TransactionOutcome::ReplacementFailedRolledBack
            } else {
                TransactionOutcome::FirstStartFailedRolledBack
            };
            match state.result.as_ref() {
                Some(result)
                    if result.outcome == expected
                        && result.outcome.terminal_phase() == state.phase =>
                {
                    return Ok(());
                }
                _ => {
                    return Err(format!(
                        "更新事务 {} 的回滚终态 {} 缺少匹配的旧版恢复结果，拒绝继续启动",
                        marker.transaction_id,
                        state.phase.as_str()
                    ));
                }
            }
        }
        TransactionPhase::Unknown => {
            return Err(format!(
                "更新事务 {} 阶段未知，拒绝继续",
                marker.transaction_id
            ));
        }
        _ => {}
    }
    if let Some(result) = &state.result {
        if result.outcome != TransactionOutcome::Success
            || state.phase != TransactionPhase::Committed
            || result.outcome.terminal_phase() != state.phase
        {
            return Err(format!(
                "更新事务 {} 的持久结果不是成功提交（phase={}, outcome={}）",
                marker.transaction_id,
                state.phase.as_str(),
                result.outcome.as_str()
            ));
        }
    } else if state.phase == TransactionPhase::Committed {
        return Err(format!(
            "更新事务 {} 标记已提交但缺少成功的持久结果",
            marker.transaction_id
        ));
    }
    Ok(())
}

/// 纯只读启动判定：无标记保持普通冷启动；有标记必须先通过严格标记校验与事务核验，
/// 再核验更新交接（完整回滚终态只用于恢复旧版接管原 dsh，不表示更新成功）。
/// 事务损坏/中止/回滚失败返回 Err（调用方应拒绝启动），而交接失效返回
/// KeepStopped（允许之后建立控制面显示 Stopped，但永不 autoStart）。
pub fn decide_update_boot(
    config_path: &Path,
    observer: &dyn ProcessObserver,
) -> Result<UpdateBootDecision, String> {
    let Some(marker) = load_update_restart_marker(config_path)? else {
        return Ok(UpdateBootDecision::ColdStart);
    };
    let tx_dir = transaction::transaction_dir(config_path, &marker.transaction_id)
        .map_err(|err| format!("更新重启标记绑定的事务路径无效：{err}"))?;
    let view = transaction::load_transaction(&tx_dir)
        .map_err(|err| format!("读取更新事务 {} 失败：{err}", marker.transaction_id))?;
    validate_transaction_for_boot(&view, &marker)?;
    match handoff::handoff_status(
        config_path,
        &marker.transaction_id,
        &marker.target_version,
        observer,
    ) {
        UpdateHandoffStatus::Valid { record, observed } => Ok(UpdateBootDecision::Adopt {
            marker,
            record,
            observed,
        }),
        UpdateHandoffStatus::Absent => Ok(UpdateBootDecision::KeepStopped {
            reason: describe_rejected_handoff(&UpdateHandoffStatus::Absent),
            marker,
            cleanup: HandoffCleanup::None,
        }),
        UpdateHandoffStatus::Invalid { reason } => {
            let status = UpdateHandoffStatus::Invalid { reason };
            Ok(UpdateBootDecision::KeepStopped {
                reason: describe_rejected_handoff(&status),
                marker,
                cleanup: HandoffCleanup::Invalid,
            })
        }
        status @ (UpdateHandoffStatus::Legacy { .. }
        | UpdateHandoffStatus::WrongTransaction { .. }
        | UpdateHandoffStatus::WrongVersion { .. }
        | UpdateHandoffStatus::Mismatched { .. }
        | UpdateHandoffStatus::Dead { .. }
        | UpdateHandoffStatus::Unverifiable { .. }
        | UpdateHandoffStatus::LogUnavailable { .. }) => {
            let reason = describe_rejected_handoff(&status);
            let record = status
                .record()
                .cloned()
                .ok_or_else(|| "已拒绝的更新交接缺少可校验记录".to_string())?;
            Ok(UpdateBootDecision::KeepStopped {
                reason,
                marker,
                cleanup: HandoffCleanup::Record(record),
            })
        }
    }
}

// ProcessObserveError reference keeps the expected error family documented here
// when extending the lease diagnostics; no observer error is turned into success.
#[allow(dead_code)]
fn _observer_errors_are_not_success(error: &ProcessObserveError) -> bool {
    !matches!(error, ProcessObserveError::NotFound)
}
