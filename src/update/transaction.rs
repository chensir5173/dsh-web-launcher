//! 每用户 updater/ 事务日志、状态、阶段与 OS 独占锁。
//!
//! 事务权威目录是 `updater/transactions/<id>/`，包含：
//! - `package/`：本次验证包的暂存位置（由下载阶段写入）；
//! - `unpacked/`：验证后解包目录；
//! - `backup/`：旧版快照（文件级旧版副本）；
//! - `state.json`：稳定状态 JSON（临时文件 + fsync + 同目录 rename + 父目录同步）；
//! - `changes.log`：变化日志（单行 JSON append + fsync，每条带完整状态快照）；
//! - `switch.log`：切换步骤日志（append + fsync，供失败逆序恢复）；
//! - `supervisor.log` / `supervisor.json`：监督者运行日志与状态；
//! - `lock`：OS 文件独占锁与持有者身份记录。
//!
//! 写入协议（写前日志）：先 append/fsync 变化日志（携带下一条完整状态），再原子写
//! `state.json`。若进程在两步之间或者写 `state.json` 时被截断，读取方按「最后完整状态 +
//! 日志连续阶段链」恢复；日志链断裂、状态文件损坏且日志无完整记录时标记为 `Unknown`，
//! 绝不把后面的阶段当作成立。事务阶段只能沿 `can_transition` 的边前进，不跳阶段。
//! 崩溃/断电窗口不宣称跨文件硬原子：本模块只承诺可判定的恢复或 Unknown。
//!
//! 锁语义与平台差异：
//! - 通过统一 helper 加锁：Unix 为 `std::fs::File::try_lock`（flock 类 advisory 锁，
//!   macOS/Linux 同进程不同打开描述符也互斥，读不受阻）；Windows 为 LockFileEx
//!   mandatory 范围锁，只锁记录区外的一个固定守卫字节，记录区仍可被 inspect 只读核验。
//!   所有访问事务的可写角色必须合作使用本模块加锁。
//! - `lock` 文件存在不等于持锁：残留的锁文件（例如崩溃后）在 OS 锁可用时可被新持有者
//!   覆盖；真正的互斥以 OS 锁是否被占用为准。
//! - 过期锁不能当无锁：若 OS 锁被占用（try_lock_transaction_file 返回 WouldBlock），即使锁文件里的 PID
//!   已死亡或身份不符，也一律拒绝并报告持有者核验结果，绝不视为可接管。
//! - 持有者身份独立核验：锁记录与监督者记录都包含 `ProcessIdentity`（platform、
//!   startToken、executable），用 `ProcessObserver` 查询实际进程身份精确匹配；PID 单独
//!   不构成依据。锁文件本身不因某条旧记录的 PID 失效而释放。
//! - 写锁记录必须在已持有 OS 锁的同一文件句柄上原地清空并写入，不能 rename 替换锁
//!   文件 inode，否则会丢失锁语义。
//! - Windows 真机锁行为由 CR-35 验收；Unix 分支在本机可测。

use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::retention::{
    self, ProcessIdentity, ProcessObserveError, ProcessObserver, SystemObserver,
};
use crate::timefmt;

/// 事务状态/日志 schema 版本；字段变化时递增。
pub const TRANSACTION_SCHEMA_VERSION: u32 = 1;
/// 事务根目录名（位于每用户 updater/ 之下）。
pub const TRANSACTIONS_DIR: &str = "transactions";
/// 稳定状态 JSON 文件名。
pub const STATE_FILE: &str = "state.json";
/// 变化日志文件名（单行 JSON，append + fsync）。
pub const CHANGE_LOG_FILE: &str = "changes.log";
/// 切换步骤日志文件名（单行 JSON，append + fsync）。
pub const SWITCH_LOG_FILE: &str = "switch.log";
/// OS 文件独占锁与持有者记录。
pub const LOCK_FILE: &str = "lock";
/// 监督者运行日志文件名。
pub const SUPERVISOR_LOG_FILE: &str = "supervisor.log";
/// 监督者状态 JSON 文件名。
pub const SUPERVISOR_STATE_FILE: &str = "supervisor.json";
pub const PACKAGE_DIR: &str = "package";
pub const UNPACKED_DIR: &str = "unpacked";
pub const BACKUP_DIR: &str = "backup";
/// 事务 ID、监督者 ID 的最长长度。
pub const MAX_IDENTIFIER_LEN: usize = 128;

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

// ---------------------------------------------------------------------------
// 路径与标识
// ---------------------------------------------------------------------------

/// 事务根目录：`<配置目录>/updater/transactions`。
pub fn transactions_root(config_path: &Path) -> PathBuf {
    crate::update::store::root(config_path).join(TRANSACTIONS_DIR)
}

/// 校验事务 ID：仅允许 ASCII 字母、数字、`-`、`_`，长度 1..=128，可安全作为目录名。
pub fn validate_transaction_id(transaction_id: &str) -> Result<(), String> {
    validate_identifier(transaction_id, "transactionId")
}

fn validate_identifier(value: &str, field: &str) -> Result<(), String> {
    if value.is_empty() || value.len() > MAX_IDENTIFIER_LEN {
        return Err(format!("{field} 长度必须为 1..={MAX_IDENTIFIER_LEN}"));
    }
    if !value
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err(format!("{field} 只能包含 ASCII 字母、数字、'-'、'_'"));
    }
    Ok(())
}

/// 计算事务目录：`<配置目录>/updater/transactions/<id>`；先校验 ID。
pub fn transaction_dir(config_path: &Path, transaction_id: &str) -> Result<PathBuf, String> {
    validate_transaction_id(transaction_id)?;
    Ok(transactions_root(config_path).join(transaction_id))
}

/// 生成新的唯一事务 ID：`upd-<32 位随机 hex>`。
pub fn new_transaction_id() -> String {
    format!("upd-{}", crate::runlog::new_run_id())
}

/// 生成新的唯一监督者 ID：`sup-<32 位随机 hex>`。
pub fn new_supervisor_id() -> String {
    format!("sup-{}", crate::runlog::new_run_id())
}

pub fn state_path(transaction_dir: &Path) -> PathBuf {
    transaction_dir.join(STATE_FILE)
}
pub fn changes_log_path(transaction_dir: &Path) -> PathBuf {
    transaction_dir.join(CHANGE_LOG_FILE)
}
pub fn switch_log_path(transaction_dir: &Path) -> PathBuf {
    transaction_dir.join(SWITCH_LOG_FILE)
}
pub fn lock_path(transaction_dir: &Path) -> PathBuf {
    transaction_dir.join(LOCK_FILE)
}
pub fn supervisor_log_path(transaction_dir: &Path) -> PathBuf {
    transaction_dir.join(SUPERVISOR_LOG_FILE)
}
pub fn supervisor_state_path(transaction_dir: &Path) -> PathBuf {
    transaction_dir.join(SUPERVISOR_STATE_FILE)
}
pub fn package_dir(transaction_dir: &Path) -> PathBuf {
    transaction_dir.join(PACKAGE_DIR)
}
pub fn unpacked_dir(transaction_dir: &Path) -> PathBuf {
    transaction_dir.join(UNPACKED_DIR)
}
pub fn backup_dir(transaction_dir: &Path) -> PathBuf {
    transaction_dir.join(BACKUP_DIR)
}

// ---------------------------------------------------------------------------
// 阶段、结果与状态结构
// ---------------------------------------------------------------------------

/// 事务阶段；序列化为 kebab-case。
///
/// `RollingBack` 只是「正在恢复」，不是已回滚；只有 `RolledBack*` 才代表实际恢复完成，
/// 回滚未完成时不得设置对应的已回滚结果。`Unknown` 只用于读取结果（状态无法判定），
/// 不能写回状态文件。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum TransactionPhase {
    Created,
    Downloading,
    Verifying,
    Unpacked,
    HandoffPrepared,
    CommitPending,
    Switching,
    Switched,
    HealthChecking,
    Committed,
    RollingBack,
    RolledBackSwitchFailed,
    RolledBackHealthFailed,
    RollbackFailed,
    Aborted,
    Unknown,
}

impl TransactionPhase {
    /// 稳定字符串名（与 JSON 序列化一致），供视图/日志使用。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Created => "created",
            Self::Downloading => "downloading",
            Self::Verifying => "verifying",
            Self::Unpacked => "unpacked",
            Self::HandoffPrepared => "handoff-prepared",
            Self::CommitPending => "commit-pending",
            Self::Switching => "switching",
            Self::Switched => "switched",
            Self::HealthChecking => "health-checking",
            Self::Committed => "committed",
            Self::RollingBack => "rolling-back",
            Self::RolledBackSwitchFailed => "rolled-back-switch-failed",
            Self::RolledBackHealthFailed => "rolled-back-health-failed",
            Self::RollbackFailed => "rollback-failed",
            Self::Aborted => "aborted",
            Self::Unknown => "unknown",
        }
    }

    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            Self::Committed
                | Self::RolledBackSwitchFailed
                | Self::RolledBackHealthFailed
                | Self::RollbackFailed
                | Self::Aborted
                | Self::Unknown
        )
    }
}

/// 允许的阶段迁移边（含终态边）；恢复校验与持久化共用，保证绝不跳阶段。
pub fn can_transition(from: TransactionPhase, to: TransactionPhase) -> bool {
    use TransactionPhase::*;
    matches!(
        (from, to),
        (
            Created,
            Downloading | Verifying | Unpacked | HandoffPrepared | CommitPending | Aborted,
        ) | (Downloading, Verifying | Aborted)
            | (Verifying, Unpacked | Aborted)
            | (Unpacked, HandoffPrepared | CommitPending | Aborted)
            | (HandoffPrepared, CommitPending | Aborted)
            | (CommitPending, Switching | Aborted)
            | (Switching, Switched | RollingBack)
            | (Switched, HealthChecking | RollingBack)
            | (HealthChecking, Committed | RollingBack)
            | (
                RollingBack,
                RolledBackSwitchFailed | RolledBackHealthFailed | RollbackFailed
            )
    )
}

/// 事务终态结果；序列化为 kebab-case。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum TransactionOutcome {
    Success,
    ReplacementFailedRolledBack,
    FirstStartFailedRolledBack,
    RollbackFailed,
    Aborted,
}

impl TransactionOutcome {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Success => "success",
            Self::ReplacementFailedRolledBack => "replacement-failed-rolled-back",
            Self::FirstStartFailedRolledBack => "first-start-failed-rolled-back",
            Self::RollbackFailed => "rollback-failed",
            Self::Aborted => "aborted",
        }
    }

    /// 结果唯一允许的终态阶段。
    pub fn terminal_phase(self) -> TransactionPhase {
        match self {
            Self::Success => TransactionPhase::Committed,
            Self::ReplacementFailedRolledBack => TransactionPhase::RolledBackSwitchFailed,
            Self::FirstStartFailedRolledBack => TransactionPhase::RolledBackHealthFailed,
            Self::RollbackFailed => TransactionPhase::RollbackFailed,
            Self::Aborted => TransactionPhase::Aborted,
        }
    }

    /// 已回滚类结果必须匹配对应的回滚原因。
    pub fn required_rollback_reason(self) -> Option<RollbackReason> {
        match self {
            Self::ReplacementFailedRolledBack => Some(RollbackReason::SwitchFailed),
            Self::FirstStartFailedRolledBack => Some(RollbackReason::HealthFailed),
            _ => None,
        }
    }
}

/// 回滚触发原因：替换失败或首次启动健康失败。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RollbackReason {
    SwitchFailed,
    HealthFailed,
}

impl RollbackReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::SwitchFailed => "switch-failed",
            Self::HealthFailed => "health-failed",
        }
    }
}

/// 一个受管路径的切换三元组：新版来源、旧版备份、安装目标。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TransactionPath {
    /// 安装根内要替换的受管目标路径（或相对安装根的受管路径）。
    pub target: String,
    /// 新版来源（事务解包区内的相对/绝对路径）。
    pub source: String,
    /// 旧版备份位置（事务备份区内的路径）。
    pub backup: String,
}

impl TransactionPath {
    pub fn new(
        target: impl Into<String>,
        source: impl Into<String>,
        backup: impl Into<String>,
    ) -> Self {
        Self {
            target: target.into(),
            source: source.into(),
            backup: backup.into(),
        }
    }

    pub fn validate(&self) -> Result<(), String> {
        validate_path_text(&self.target, "受管路径 target")?;
        validate_path_text(&self.source, "受管路径 source")?;
        validate_path_text(&self.backup, "受管路径 backup")?;
        Ok(())
    }
}

/// 启动上下文：旧启动器启动时的可执行文件、参数、配置位置与平台。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LaunchContext {
    pub executable: String,
    pub args: Vec<String>,
    pub config_path: String,
    pub platform: String,
    /// 发起更新时运行的启动器版本（被替换的旧版）。
    pub current_version: String,
    pub pid: u32,
    pub started_at: String,
}

impl LaunchContext {
    /// 用当前进程信息构造启动上下文（不承诺平台身份可读；平台名取编译目标）。
    pub fn for_current_process(
        config_path: &Path,
        current_version: &str,
        args: &[String],
    ) -> Result<Self, String> {
        let exe =
            std::env::current_exe().map_err(|err| format!("读取当前可执行文件路径失败：{err}"))?;
        let context = Self {
            executable: exe.to_string_lossy().into_owned(),
            args: args.to_vec(),
            config_path: config_path.to_string_lossy().into_owned(),
            platform: retention::current_platform().to_string(),
            current_version: current_version.to_string(),
            pid: std::process::id(),
            started_at: timefmt::now_rfc3339(),
        };
        context.validate()?;
        Ok(context)
    }

    pub fn validate(&self) -> Result<(), String> {
        validate_path_text(&self.executable, "启动上下文 executable")?;
        for (index, arg) in self.args.iter().enumerate() {
            if arg.chars().any(|c| c.is_control()) {
                return Err(format!("启动上下文 args[{index}] 不能包含控制字符"));
            }
        }
        validate_path_text(&self.config_path, "启动上下文 configPath")?;
        validate_path_text(&self.platform, "启动上下文 platform")?;
        validate_version_text(&self.current_version, "启动上下文 currentVersion")?;
        if self.pid == 0 {
            return Err("启动上下文 pid 必须大于 0".to_string());
        }
        validate_timestamp(&self.started_at, "启动上下文 startedAt")?;
        Ok(())
    }
}

/// 监督者身份记录：唯一 supervisorId + PID + OS 进程身份 + 事务内复制件路径。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SupervisorRecord {
    pub supervisor_id: String,
    pub transaction_id: String,
    pub pid: u32,
    pub identity: ProcessIdentity,
    pub executable: String,
    pub started_at: String,
}

impl SupervisorRecord {
    pub fn new(
        transaction_id: &str,
        pid: u32,
        identity: ProcessIdentity,
        executable: impl Into<String>,
    ) -> Result<Self, String> {
        let record = Self {
            supervisor_id: new_supervisor_id(),
            transaction_id: transaction_id.to_string(),
            pid,
            identity,
            executable: executable.into(),
            started_at: timefmt::now_rfc3339(),
        };
        record.validate()?;
        Ok(record)
    }

    pub fn validate(&self) -> Result<(), String> {
        validate_identifier(&self.supervisor_id, "supervisorId")?;
        validate_transaction_id(&self.transaction_id)?;
        if self.pid == 0 {
            return Err("监督者 pid 必须大于 0".to_string());
        }
        if !self.identity.is_complete() {
            return Err(
                "监督者记录缺少完整的进程身份（platform/startToken/executable）".to_string(),
            );
        }
        validate_path_text(&self.executable, "监督者 executable")?;
        validate_timestamp(&self.started_at, "监督者 startedAt")?;
        Ok(())
    }
}

/// supervisor.json 中的监督者状态类别。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SupervisorStatus {
    NotStarted,
    Starting,
    Running,
    Exited,
    Failed,
}

impl SupervisorStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::NotStarted => "not-started",
            Self::Starting => "starting",
            Self::Running => "running",
            Self::Exited => "exited",
            Self::Failed => "failed",
        }
    }
}

/// supervisor.json 内容：监督者日志/状态中的状态记录。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SupervisorState {
    pub schema_version: u32,
    pub transaction_id: String,
    pub status: SupervisorStatus,
    pub supervisor: Option<SupervisorRecord>,
    pub updated_at: String,
    pub detail: String,
}

impl SupervisorState {
    pub fn initial(transaction_id: &str, at: &str) -> Self {
        Self {
            schema_version: TRANSACTION_SCHEMA_VERSION,
            transaction_id: transaction_id.to_string(),
            status: SupervisorStatus::NotStarted,
            supervisor: None,
            updated_at: at.to_string(),
            detail: String::new(),
        }
    }

    pub fn validate(&self) -> Result<(), String> {
        if self.schema_version != TRANSACTION_SCHEMA_VERSION {
            return Err(format!(
                "不支持的监督者状态 schemaVersion {}（仅支持 {}）",
                self.schema_version, TRANSACTION_SCHEMA_VERSION
            ));
        }
        validate_transaction_id(&self.transaction_id)?;
        validate_timestamp(&self.updated_at, "监督者状态 updatedAt")?;
        if self.detail.chars().any(|c| c.is_control()) {
            return Err("监督者状态 detail 不能包含控制字符".to_string());
        }
        match (&self.status, &self.supervisor) {
            (SupervisorStatus::NotStarted, Some(_)) => {
                return Err("监督者状态 not-started 不应带监督者身份".to_string());
            }
            (
                SupervisorStatus::Running | SupervisorStatus::Exited | SupervisorStatus::Failed,
                None,
            ) => {
                return Err("监督者已开始后必须记录监督者身份".to_string());
            }
            _ => {}
        }
        if let Some(record) = &self.supervisor {
            record.validate()?;
            if record.transaction_id != self.transaction_id {
                return Err("监督者身份记录归属其它事务".to_string());
            }
        }
        Ok(())
    }
}

/// 持久化终态结果：结果与终态阶段一一对应。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TransactionResult {
    pub outcome: TransactionOutcome,
    pub message: String,
    pub at: String,
}

impl TransactionResult {
    pub fn validate(&self) -> Result<(), String> {
        if self.message.trim().is_empty() {
            return Err("事务结果 message 不能为空".to_string());
        }
        if self.message.chars().any(|c| c.is_control()) {
            return Err("事务结果 message 不能包含控制字符".to_string());
        }
        validate_timestamp(&self.at, "事务结果 at")?;
        Ok(())
    }
}

/// 事务稳定状态（state.json）。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TransactionState {
    pub schema_version: u32,
    pub transaction_id: String,
    /// 目标/候选版本。
    pub version: String,
    /// 安装根（绝对路径）。
    pub install_root: String,
    /// 要切换的受管路径及 source/backup/target。
    pub managed_paths: Vec<TransactionPath>,
    pub launch_context: LaunchContext,
    /// 唯一监督者身份；启动前为 None。
    pub supervisor: Option<SupervisorRecord>,
    pub phase: TransactionPhase,
    /// 进入回滚时记录原因；非回滚阶段为 None。
    pub rollback_reason: Option<RollbackReason>,
    /// 终态结果；非终态为 None。
    pub result: Option<TransactionResult>,
    /// 状态修订号，每次持久化变化 +1，等于变化日志 seq。
    pub revision: u64,
    pub created_at: String,
    pub updated_at: String,
}

impl TransactionState {
    pub fn validate(&self) -> Result<(), String> {
        if self.schema_version != TRANSACTION_SCHEMA_VERSION {
            return Err(format!(
                "不支持的事务状态 schemaVersion {}（仅支持 {}）",
                self.schema_version, TRANSACTION_SCHEMA_VERSION
            ));
        }
        validate_transaction_id(&self.transaction_id)?;
        validate_version_text(&self.version, "事务 version")?;
        validate_absolute_path_text(&self.install_root, "事务 installRoot")?;
        let mut seen_targets = std::collections::BTreeSet::new();
        for path in &self.managed_paths {
            path.validate()?;
            if !seen_targets.insert(path.target.as_str()) {
                return Err(format!("受管路径 target 重复：{}", path.target));
            }
        }
        self.launch_context.validate()?;
        if let Some(record) = &self.supervisor {
            record.validate()?;
            if record.transaction_id != self.transaction_id {
                return Err("监督者身份记录归属其它事务".to_string());
            }
        }
        if self.phase == TransactionPhase::Unknown {
            return Err("unknown 阶段只用于读取结果，不能持久化".to_string());
        }
        if self.revision == 0 {
            return Err("事务 revision 必须大于 0".to_string());
        }
        validate_timestamp(&self.created_at, "事务 createdAt")?;
        validate_timestamp(&self.updated_at, "事务 updatedAt")?;
        if let Some(result) = &self.result {
            result.validate()?;
        }
        self.validate_phase_result_consistency()?;
        Ok(())
    }

    fn validate_phase_result_consistency(&self) -> Result<(), String> {
        use TransactionPhase::*;
        let expected_outcome = match self.phase {
            Committed => Some(TransactionOutcome::Success),
            RolledBackSwitchFailed => Some(TransactionOutcome::ReplacementFailedRolledBack),
            RolledBackHealthFailed => Some(TransactionOutcome::FirstStartFailedRolledBack),
            RollbackFailed => Some(TransactionOutcome::RollbackFailed),
            Aborted => Some(TransactionOutcome::Aborted),
            _ => None,
        };
        match (expected_outcome, &self.result) {
            (Some(expected), Some(result)) => {
                if result.outcome != expected {
                    return Err(format!(
                        "阶段 {} 与结果 {} 不匹配（应为 {}）",
                        self.phase.as_str(),
                        result.outcome.as_str(),
                        expected.as_str()
                    ));
                }
            }
            (Some(expected), None) => {
                return Err(format!(
                    "终态阶段 {} 缺少结果（应为 {}）",
                    self.phase.as_str(),
                    expected.as_str()
                ));
            }
            (None, Some(_)) => {
                return Err(format!("非终态阶段 {} 不应带结果", self.phase.as_str()));
            }
            (None, None) => {}
        }
        if matches!(
            self.phase,
            RollingBack | RolledBackSwitchFailed | RolledBackHealthFailed | RollbackFailed
        ) {
            if self.rollback_reason.is_none() {
                return Err(format!("阶段 {} 缺少 rollbackReason", self.phase.as_str()));
            }
        } else if self.rollback_reason.is_some() {
            return Err(format!(
                "非回滚阶段 {} 不应带 rollbackReason",
                self.phase.as_str()
            ));
        }
        if self.phase == RolledBackSwitchFailed
            && self.rollback_reason != Some(RollbackReason::SwitchFailed)
        {
            return Err("替换失败已回滚状态必须对应 switch-failed 原因".to_string());
        }
        if self.phase == RolledBackHealthFailed
            && self.rollback_reason != Some(RollbackReason::HealthFailed)
        {
            return Err("首次启动失败已回滚状态必须对应 health-failed 原因".to_string());
        }
        Ok(())
    }
}

fn validate_no_control(value: &str, field: &str) -> Result<(), String> {
    if value.is_empty() || value.chars().any(|c| c.is_control()) {
        return Err(format!("{field} 必须是非空且不含控制字符的字符串"));
    }
    Ok(())
}

fn validate_path_text(value: &str, field: &str) -> Result<(), String> {
    validate_no_control(value, field)
}

fn validate_absolute_path_text(value: &str, field: &str) -> Result<(), String> {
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

/// 新建事务的输入参数；事务 ID 可省略（自动生成唯一 ID）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TransactionSpec {
    pub transaction_id: Option<String>,
    pub version: String,
    pub install_root: String,
    pub managed_paths: Vec<TransactionPath>,
    pub launch_context: LaunchContext,
}

impl TransactionSpec {
    pub fn validate(&self) -> Result<(), String> {
        if let Some(id) = &self.transaction_id {
            validate_transaction_id(id)?;
        }
        validate_version_text(&self.version, "事务 version")?;
        validate_absolute_path_text(&self.install_root, "事务 installRoot")?;
        let mut seen_targets = std::collections::BTreeSet::new();
        for path in &self.managed_paths {
            path.validate()?;
            if !seen_targets.insert(path.target.as_str()) {
                return Err(format!("受管路径 target 重复：{}", path.target));
            }
        }
        self.launch_context.validate()?;
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// 原子写与目录同步
// ---------------------------------------------------------------------------

fn sync_dir(dir: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        File::open(dir)?.sync_all()
    }
    #[cfg(not(unix))]
    {
        // Windows 没有可移植的目录 fsync；rename 本身原子，崩溃持久性由 OS 负责。
        let _ = dir;
        Ok(())
    }
}

/// 在目标同目录创建 0600 临时文件（create_new 防碰撞）。
fn create_temp(destination: &Path, label: &str) -> Result<(PathBuf, File), String> {
    let parent = destination
        .parent()
        .ok_or_else(|| format!("{label}路径没有父目录：{}", destination.display()))?;
    let file_name = destination
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| format!("{label}路径没有合法文件名：{}", destination.display()))?;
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
                return Err(format!("创建{label}临时文件 {} 失败：{err}", tmp.display()));
            }
        }
    }
    Err(format!(
        "无法为{label} {} 创建唯一临时文件",
        destination.display()
    ))
}

/// 原子写入文本：临时文件 + sync_all + 同目录 rename + 父目录 sync。
/// rename 前失败会清理临时文件并保持原文件字节不变；rename 后父目录同步失败返回显式告警式错误。
fn write_text_atomic(destination: &Path, text: &str, label: &str) -> Result<(), String> {
    let parent = destination
        .parent()
        .ok_or_else(|| format!("{label}路径没有父目录：{}", destination.display()))?;
    fs::create_dir_all(parent)
        .map_err(|err| format!("创建{label}目录 {} 失败：{err}", parent.display()))?;
    let (tmp, mut file) = create_temp(destination, label)?;
    if let Err(err) = file.write_all(text.as_bytes()) {
        drop(file);
        let _ = fs::remove_file(&tmp);
        return Err(format!("写入{label}临时文件 {} 失败：{err}", tmp.display()));
    }
    if let Err(err) = file.sync_all() {
        drop(file);
        let _ = fs::remove_file(&tmp);
        return Err(format!("同步{label}临时文件 {} 失败：{err}", tmp.display()));
    }
    drop(file);
    if let Err(err) =
        crate::update::fs_retry::with_transient_fs_retry(|| fs::rename(&tmp, destination))
    {
        let _ = fs::remove_file(&tmp);
        return Err(format!(
            "原子替换{label} {} 失败：{err}",
            destination.display()
        ));
    }
    if let Err(err) = sync_dir(parent) {
        return Err(format!(
            "{label} {} 已替换，但同步父目录 {} 失败：{err}",
            destination.display(),
            parent.display()
        ));
    }
    Ok(())
}

/// 原子写入 JSON（pretty + 末尾换行）。
fn write_json_atomic<T: Serialize>(
    destination: &Path,
    value: &T,
    label: &str,
) -> Result<(), String> {
    let mut text =
        serde_json::to_string_pretty(value).map_err(|err| format!("序列化{label}失败：{err}"))?;
    text.push('\n');
    write_text_atomic(destination, &text, label)
}

/// 追加单行并 fsync；若文件尾部残留未换行的半行（截断），先截到最后一个换行使新行不粘连。
fn append_line_fsync(path: &Path, line: &str, label: &str) -> Result<(), String> {
    if !line.ends_with('\n') {
        return Err(format!("{label}追加内容必须以换行结尾"));
    }
    let existing = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == io::ErrorKind::NotFound => Vec::new(),
        Err(err) => return Err(format!("读取{label} {} 失败：{err}", path.display())),
    };
    if !existing.is_empty() && existing.last() != Some(&b'\n') {
        let cut = existing
            .iter()
            .rposition(|&byte| byte == b'\n')
            .map(|index| index + 1)
            .unwrap_or(0);
        let file = OpenOptions::new()
            .write(true)
            .open(path)
            .map_err(|err| format!("打开{label} {} 截断半行失败：{err}", path.display()))?;
        file.set_len(cut as u64)
            .map_err(|err| format!("截断{label} {} 半行失败：{err}", path.display()))?;
        file.sync_all()
            .map_err(|err| format!("同步{label} {} 截断失败：{err}", path.display()))?;
    }
    let mut options = OpenOptions::new();
    options.append(true).create(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options
        .open(path)
        .map_err(|err| format!("打开{label} {} 失败：{err}", path.display()))?;
    file.write_all(line.as_bytes())
        .map_err(|err| format!("追加{label} {} 失败：{err}", path.display()))?;
    file.sync_all()
        .map_err(|err| format!("同步{label} {} 失败：{err}", path.display()))?;
    Ok(())
}

// ---------------------------------------------------------------------------
// 稳定状态 JSON
// ---------------------------------------------------------------------------

/// 原子同步写入 state.json（校验后临时文件 + fsync + rename + 父目录同步）。
/// 只写稳定状态，不追加变化日志；阶段推进应使用 `persist_transaction_state`。
pub fn write_state_atomic(transaction_dir: &Path, state: &TransactionState) -> Result<(), String> {
    state.validate()?;
    write_json_atomic(&state_path(transaction_dir), state, "事务状态")
}

fn read_state_json(
    transaction_dir: &Path,
) -> Result<(Option<TransactionState>, Option<String>), String> {
    let path = state_path(transaction_dir);
    let bytes = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok((None, None)),
        Err(err) => return Err(format!("读取事务状态 {} 失败：{err}", path.display())),
    };
    if bytes.iter().all(|byte| byte.is_ascii_whitespace()) {
        return Ok((None, Some("state.json 为空".to_string())));
    }
    let state: TransactionState = match serde_json::from_slice(&bytes) {
        Ok(state) => state,
        Err(err) => {
            return Ok((
                None,
                Some(format!("state.json 解析失败（可能被截断）：{err}")),
            ));
        }
    };
    if let Err(err) = state.validate() {
        return Ok((None, Some(format!("state.json 校验失败：{err}"))));
    }
    Ok((Some(state), None))
}

// ---------------------------------------------------------------------------
// 变化日志（append/fsync，每条携带完整状态，用于恢复与阶段链核验）
// ---------------------------------------------------------------------------

/// 变化日志单条记录。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChangeLogEntry {
    pub schema_version: u32,
    /// 与 state.revision 相同，必须从 1 连续递增。
    pub seq: u64,
    pub at: String,
    pub state: TransactionState,
}

/// 读取变化日志的结果：只保留可验证的完整前缀，尾部截断/损坏单独报告。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChangeLogData {
    pub entries: Vec<ChangeLogEntry>,
    /// 最后一行没有换行且无法解析为完整记录（截断残尾）。
    pub truncated_tail: bool,
    /// 完整行中出现解析/校验/阶段链断裂问题时记录原因；此前的前缀仍有效。
    pub problem: Option<String>,
}

/// 追加一条变化日志并 fsync（写前日志：在 state.json 原子替换前记录下一条完整状态）。
/// 只做结构校验，不强制与当前 state.json 的关系；阶段推进请用 `persist_transaction_state`。
pub fn append_change_log(transaction_dir: &Path, state: &TransactionState) -> Result<(), String> {
    state.validate()?;
    let entry = ChangeLogEntry {
        schema_version: TRANSACTION_SCHEMA_VERSION,
        seq: state.revision,
        at: timefmt::now_rfc3339(),
        state: state.clone(),
    };
    let mut line =
        serde_json::to_string(&entry).map_err(|err| format!("序列化变化日志失败：{err}"))?;
    line.push('\n');
    append_line_fsync(&changes_log_path(transaction_dir), &line, "变化日志")
}

/// 只读变化日志，验证 seq 连续、state 合法、阶段迁移合法；不修改任何文件。
pub fn read_change_log(transaction_dir: &Path) -> Result<ChangeLogData, String> {
    let path = changes_log_path(transaction_dir);
    let bytes = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            return Ok(ChangeLogData {
                entries: Vec::new(),
                truncated_tail: false,
                problem: None,
            });
        }
        Err(err) => return Err(format!("读取变化日志 {} 失败：{err}", path.display())),
    };
    let mut data = ChangeLogData {
        entries: Vec::new(),
        truncated_tail: false,
        problem: None,
    };
    if bytes.is_empty() {
        return Ok(data);
    }
    let ends_with_newline = bytes.last() == Some(&b'\n');
    let mut segments: Vec<&[u8]> = bytes.split(|&byte| byte == b'\n').collect();
    // split 在末尾换行后会产生一个空段；非末尾换行时的最后一段是未完成行。
    if ends_with_newline {
        segments.pop();
    }
    let segment_count = segments.len();
    for (index, segment) in segments.into_iter().enumerate() {
        let is_last = index + 1 == segment_count;
        if segment.is_empty() {
            continue;
        }
        let text = match std::str::from_utf8(segment) {
            Ok(text) => text,
            Err(_) => {
                if is_last && !ends_with_newline {
                    data.truncated_tail = true;
                } else {
                    data.problem = Some(format!("变化日志第 {} 行不是合法 UTF-8", index + 1));
                }
                break;
            }
        };
        let entry: ChangeLogEntry = match serde_json::from_str(text) {
            Ok(entry) => entry,
            Err(err) => {
                if is_last && !ends_with_newline {
                    data.truncated_tail = true;
                } else {
                    data.problem = Some(format!("变化日志第 {} 行解析失败：{err}", index + 1));
                }
                break;
            }
        };
        let expected_seq = data.entries.len() as u64 + 1;
        if entry.schema_version != TRANSACTION_SCHEMA_VERSION {
            data.problem = Some(format!(
                "变化日志第 {} 行 schemaVersion {} 不支持（仅支持 {}）",
                index + 1,
                entry.schema_version,
                TRANSACTION_SCHEMA_VERSION
            ));
            break;
        }
        if entry.seq != expected_seq {
            data.problem = Some(format!(
                "变化日志 seq 不连续：期望 {expected_seq}，实际 {}",
                entry.seq
            ));
            break;
        }
        if entry.state.revision != entry.seq {
            data.problem = Some(format!(
                "变化日志 seq {} 与 state.revision {} 不一致",
                entry.seq, entry.state.revision
            ));
            break;
        }
        if let Err(err) = entry.state.validate() {
            data.problem = Some(format!("变化日志第 {} 行状态无效：{err}", index + 1));
            break;
        }
        match data.entries.last() {
            None => {
                if entry.state.phase != TransactionPhase::Created || entry.state.revision != 1 {
                    data.problem = Some(format!(
                        "变化日志首条必须是 created/revision 1，实际 {} / {}",
                        entry.state.phase.as_str(),
                        entry.state.revision
                    ));
                    break;
                }
            }
            Some(previous) => {
                if previous.state.transaction_id != entry.state.transaction_id {
                    data.problem = Some("变化日志中混入了其它事务的记录".to_string());
                    break;
                }
                if previous.state.version != entry.state.version
                    || previous.state.install_root != entry.state.install_root
                    || previous.state.managed_paths != entry.state.managed_paths
                    || previous.state.launch_context != entry.state.launch_context
                    || previous.state.created_at != entry.state.created_at
                {
                    data.problem = Some(format!(
                        "变化日志第 {} 行修改了事务不可变字段（version/installRoot/managedPaths/launchContext/createdAt）",
                        index + 1
                    ));
                    break;
                }
                if previous.state.supervisor.is_some()
                    && previous.state.supervisor != entry.state.supervisor
                {
                    data.problem = Some(format!(
                        "变化日志第 {} 行替换了已确定的监督者身份",
                        index + 1
                    ));
                    break;
                }
                if previous.state.phase.is_terminal() {
                    data.problem = Some(format!(
                        "变化日志在终态 {} 后仍出现记录（seq {}）",
                        previous.state.phase.as_str(),
                        entry.seq
                    ));
                    break;
                }
                if previous.state.phase != entry.state.phase
                    && !can_transition(previous.state.phase, entry.state.phase)
                {
                    data.problem = Some(format!(
                        "变化日志阶段迁移非法：{} -> {}（seq {}）",
                        previous.state.phase.as_str(),
                        entry.state.phase.as_str(),
                        entry.seq
                    ));
                    break;
                }
            }
        }
        data.entries.push(entry);
    }
    Ok(data)
}

// ---------------------------------------------------------------------------
// 切换步骤日志（append/fsync，供失败时逆序恢复）
// ---------------------------------------------------------------------------

/// 切换步骤类别；序列化为 kebab-case。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SwitchStepKind {
    /// 旧版备份/快照已保存。
    Backup,
    /// 受管目标已被 source 替换（旧版在 backup）。
    Replace,
    /// 新版本残留项已移除/隔离。
    Remove,
    /// 仅记录说明，不构成逆序恢复动作。
    Note,
}

impl SwitchStepKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Backup => "backup",
            Self::Replace => "replace",
            Self::Remove => "remove",
            Self::Note => "note",
        }
    }
}

/// 单条切换步骤记录。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SwitchStep {
    pub schema_version: u32,
    pub seq: u64,
    pub kind: SwitchStepKind,
    pub target: String,
    pub source: Option<String>,
    pub backup: Option<String>,
    pub detail: String,
    pub recorded_at: String,
}

impl SwitchStep {
    pub fn validate(&self) -> Result<(), String> {
        if self.schema_version != TRANSACTION_SCHEMA_VERSION {
            return Err(format!(
                "不支持的切换步骤 schemaVersion {}（仅支持 {}）",
                self.schema_version, TRANSACTION_SCHEMA_VERSION
            ));
        }
        if self.seq == 0 {
            return Err("切换步骤 seq 必须大于 0".to_string());
        }
        validate_no_control(&self.target, "切换步骤 target")?;
        if let Some(source) = &self.source {
            validate_no_control(source, "切换步骤 source")?;
        }
        if let Some(backup) = &self.backup {
            validate_no_control(backup, "切换步骤 backup")?;
        }
        if self.detail.chars().any(|c| c.is_control()) {
            return Err("切换步骤 detail 不能包含控制字符".to_string());
        }
        validate_timestamp(&self.recorded_at, "切换步骤 recordedAt")?;
        Ok(())
    }
}

/// 读取切换步骤日志；尾部截断的半行被忽略，完整行损坏时返回错误（不静默丢步骤）。
pub fn read_switch_log(transaction_dir: &Path) -> Result<Vec<SwitchStep>, String> {
    let path = switch_log_path(transaction_dir);
    let bytes = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(format!("读取切换日志 {} 失败：{err}", path.display())),
    };
    let ends_with_newline = bytes.last() == Some(&b'\n');
    let mut segments: Vec<&[u8]> = bytes.split(|&byte| byte == b'\n').collect();
    if ends_with_newline {
        segments.pop();
    }
    let segment_count = segments.len();
    let mut steps = Vec::new();
    for (index, segment) in segments.into_iter().enumerate() {
        let is_last = index + 1 == segment_count;
        if segment.is_empty() {
            continue;
        }
        let text = match std::str::from_utf8(segment) {
            Ok(text) => text,
            Err(_) => {
                if is_last && !ends_with_newline {
                    break;
                }
                return Err(format!("切换日志第 {} 行不是合法 UTF-8", index + 1));
            }
        };
        let step: SwitchStep = match serde_json::from_str(text) {
            Ok(step) => step,
            Err(err) => {
                if is_last && !ends_with_newline {
                    break;
                }
                return Err(format!("切换日志第 {} 行解析失败：{err}", index + 1));
            }
        };
        step.validate()?;
        let expected_seq = steps.len() as u64 + 1;
        if step.seq != expected_seq {
            return Err(format!(
                "切换日志 seq 不连续：期望 {expected_seq}，实际 {}",
                step.seq
            ));
        }
        steps.push(step);
    }
    Ok(steps)
}

/// 追加一条切换步骤并 fsync；自动分配下一个 seq 与时间戳，返回写入的步骤。
/// 若日志尾部有截断残行，先修复为完整前缀再追加；完整行损坏时拒绝追加。
pub fn append_switch_step(
    transaction_dir: &Path,
    kind: SwitchStepKind,
    target: impl Into<String>,
    source: Option<String>,
    backup: Option<String>,
    detail: impl Into<String>,
) -> Result<SwitchStep, String> {
    let path = switch_log_path(transaction_dir);
    let steps = read_switch_log(transaction_dir)?;
    let last_byte = fs::read(&path).ok().and_then(|bytes| bytes.last().copied());
    if last_byte.is_some() && last_byte != Some(b'\n') {
        let mut repaired = String::new();
        for step in &steps {
            let mut line =
                serde_json::to_string(step).map_err(|err| format!("序列化切换日志失败：{err}"))?;
            line.push('\n');
            repaired.push_str(&line);
        }
        write_text_atomic(&path, &repaired, "切换日志")?;
    }
    let step = SwitchStep {
        schema_version: TRANSACTION_SCHEMA_VERSION,
        seq: steps.len() as u64 + 1,
        kind,
        target: target.into(),
        source,
        backup,
        detail: detail.into(),
        recorded_at: timefmt::now_rfc3339(),
    };
    step.validate()?;
    let mut line =
        serde_json::to_string(&step).map_err(|err| format!("序列化切换步骤失败：{err}"))?;
    line.push('\n');
    append_line_fsync(&path, &line, "切换日志")?;
    Ok(step)
}

// ---------------------------------------------------------------------------
// 监督者状态与运行日志
// ---------------------------------------------------------------------------

/// 原子写入 supervisor.json（校验后临时文件 + fsync + rename + 父目录同步）。
pub fn save_supervisor_state(
    transaction_dir: &Path,
    state: &SupervisorState,
) -> Result<(), String> {
    state.validate()?;
    write_json_atomic(&supervisor_state_path(transaction_dir), state, "监督者状态")
}

/// 读取 supervisor.json；缺失返回 None，损坏返回 Err（不改写文件）。
pub fn load_supervisor_state(transaction_dir: &Path) -> Result<Option<SupervisorState>, String> {
    let path = supervisor_state_path(transaction_dir);
    let bytes = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(format!("读取监督者状态 {} 失败：{err}", path.display())),
    };
    if bytes.iter().all(|byte| byte.is_ascii_whitespace()) {
        return Err(format!("监督者状态 {} 为空或被截断", path.display()));
    }
    let state: SupervisorState = serde_json::from_slice(&bytes).map_err(|err| {
        format!(
            "解析监督者状态 {} 失败（可能被截断）：{err}",
            path.display()
        )
    })?;
    state
        .validate()
        .map_err(|err| format!("监督者状态 {} 无效：{err}", path.display()))?;
    Ok(Some(state))
}

/// 追加监督者运行日志一行（`[RFC3339] message`，append + fsync）。
pub fn append_supervisor_log(transaction_dir: &Path, message: &str) -> Result<(), String> {
    let sanitized: String = message
        .chars()
        .map(|c| if c == '\n' || c == '\r' { ' ' } else { c })
        .collect();
    let line = format!("[{}] {}\n", timefmt::now_rfc3339(), sanitized);
    append_line_fsync(&supervisor_log_path(transaction_dir), &line, "监督者日志")
}

/// 以追加只写 0600 方式打开 supervisor.log，供子进程 stdout/stderr 直接重定向写入。
pub fn open_supervisor_log_append(transaction_dir: &Path) -> Result<File, String> {
    let path = supervisor_log_path(transaction_dir);
    let mut options = OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options
        .open(&path)
        .map_err(|err| format!("打开监督者日志 {} 失败：{err}", path.display()))
}
// ---------------------------------------------------------------------------
// OS 独占锁与身份核验
// ---------------------------------------------------------------------------

/// 锁持有者角色（只作记录与审计，不改变互斥语义）。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum TransactionLockRole {
    Supervisor,
    Launcher,
    Recoverer,
}

impl TransactionLockRole {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Supervisor => "supervisor",
            Self::Launcher => "launcher",
            Self::Recoverer => "recoverer",
        }
    }
}

/// 锁文件内记录的持有者身份。
///
/// 写入要求：必须在已经持有 OS 独占锁的同一文件句柄上原地清空/写入/fsync，
/// 不能 rename 替换锁文件（否则锁语义丢失）。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TransactionLockRecord {
    pub schema_version: u32,
    pub transaction_id: String,
    pub role: TransactionLockRole,
    pub pid: u32,
    pub identity: ProcessIdentity,
    pub acquired_at: String,
    pub supervisor_id: Option<String>,
}

impl TransactionLockRecord {
    pub fn validate(&self) -> Result<(), String> {
        if self.schema_version != TRANSACTION_SCHEMA_VERSION {
            return Err(format!(
                "不支持的锁记录 schemaVersion {}（仅支持 {}）",
                self.schema_version, TRANSACTION_SCHEMA_VERSION
            ));
        }
        validate_transaction_id(&self.transaction_id)?;
        if self.pid == 0 {
            return Err("锁持有者 pid 必须大于 0".to_string());
        }
        if !self.identity.is_complete() {
            return Err("锁持有者缺少完整的进程身份（platform/startToken/executable）".to_string());
        }
        validate_timestamp(&self.acquired_at, "锁记录 acquiredAt")?;
        if let Some(id) = &self.supervisor_id {
            validate_identifier(id, "supervisorId")?;
        }
        Ok(())
    }
}

/// 独立核验结果：不只看 PID，还比对平台、启动标识与可执行文件。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum IdentityVerification {
    Verified,
    Exited,
    Mismatch(ProcessIdentity),
    Unverifiable(String),
}

/// 用可注入的 `ProcessObserver` 独立核验 `pid` 是否就是 `expected` 记录的进程。
pub fn verify_process_identity(
    pid: u32,
    expected: &ProcessIdentity,
    observer: &dyn ProcessObserver,
) -> IdentityVerification {
    if pid == 0 || !expected.is_complete() {
        return IdentityVerification::Unverifiable("记录缺少完整进程身份".to_string());
    }
    match observer.observe(pid) {
        Ok(observed) => {
            if expected.matches(&observed) {
                IdentityVerification::Verified
            } else {
                IdentityVerification::Mismatch(observed)
            }
        }
        Err(ProcessObserveError::NotFound) => IdentityVerification::Exited,
        Err(ProcessObserveError::Inaccessible(reason)) => {
            IdentityVerification::Unverifiable(reason)
        }
    }
}

/// 核验监督者记录（PID + 完整 OS 进程身份）；不凭进程名/端口判断。
pub fn verify_supervisor_record(
    record: &SupervisorRecord,
    observer: &dyn ProcessObserver,
) -> IdentityVerification {
    verify_process_identity(record.pid, &record.identity, observer)
}

/// 锁持有者身份核验结果（无记录时单独分辨，不把残留锁文件当持锁）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LockHolderVerification {
    Verified,
    Exited,
    Mismatch(ProcessIdentity),
    Unverifiable(String),
    NoRecord,
}

fn lock_holder_verification(
    record: Option<&TransactionLockRecord>,
    observer: &dyn ProcessObserver,
) -> LockHolderVerification {
    let Some(record) = record else {
        return LockHolderVerification::NoRecord;
    };
    match verify_process_identity(record.pid, &record.identity, observer) {
        IdentityVerification::Verified => LockHolderVerification::Verified,
        IdentityVerification::Exited => LockHolderVerification::Exited,
        IdentityVerification::Mismatch(observed) => LockHolderVerification::Mismatch(observed),
        IdentityVerification::Unverifiable(reason) => LockHolderVerification::Unverifiable(reason),
    }
}

/// 只读检查锁状态：`held` 由 OS 独占锁是否被占用决定；锁文件存在本身不代表持锁。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TransactionLockStatus {
    pub held: bool,
    pub record: Option<TransactionLockRecord>,
    pub record_error: Option<String>,
    pub verification: LockHolderVerification,
}

/// 已持有的事务独占锁句柄；drop 关闭文件即释放 OS 锁。
#[derive(Debug)]
pub struct TransactionLock {
    file: File,
    record: TransactionLockRecord,
    transaction_dir: PathBuf,
}

impl TransactionLock {
    pub fn record(&self) -> &TransactionLockRecord {
        &self.record
    }

    pub fn transaction_dir(&self) -> &Path {
        &self.transaction_dir
    }

    /// 显式释放：清空记录并 unlock。锁文件仍保留（锁文件存在不等于持锁）。
    pub fn release(self) -> Result<(), String> {
        let _ = self.file.set_len(0);
        let _ = self.file.sync_all();
        unlock_transaction_file(&self.file).map_err(|err| {
            format!(
                "释放事务锁 {} 失败：{err}",
                lock_path(&self.transaction_dir).display()
            )
        })
    }
}

/// 尝试获取 OS 独占锁的结果。`Held` 携带只读现状，调用方此时不得修改任何文件。
#[derive(Debug)]
pub enum AcquireLockOutcome {
    Acquired(TransactionLock),
    Held(TransactionLockStatus),
}

fn read_lock_record_from_file(
    file: &mut File,
) -> Result<(Option<TransactionLockRecord>, Option<String>), String> {
    file.seek(SeekFrom::Start(0))
        .map_err(|err| format!("定位锁文件失败：{err}"))?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)
        .map_err(|err| format!("读取锁文件失败：{err}"))?;
    if bytes.iter().all(|byte| byte.is_ascii_whitespace()) {
        return Ok((None, None));
    }
    let text = match std::str::from_utf8(&bytes) {
        Ok(text) => text,
        Err(_) => return Ok((None, Some("锁文件记录不是合法 UTF-8".to_string()))),
    };
    match serde_json::from_str::<TransactionLockRecord>(text) {
        Ok(record) => match record.validate() {
            Ok(()) => Ok((Some(record), None)),
            Err(err) => Ok((None, Some(format!("锁文件记录无效：{err}")))),
        },
        Err(err) => Ok((
            None,
            Some(format!("锁文件记录解析失败（可能被截断）：{err}")),
        )),
    }
}

fn write_lock_record_in_place(
    file: &mut File,
    record: &TransactionLockRecord,
) -> Result<(), String> {
    let mut text =
        serde_json::to_string_pretty(record).map_err(|err| format!("序列化锁记录失败：{err}"))?;
    text.push('\n');
    file.set_len(0)
        .map_err(|err| format!("清空锁文件失败：{err}"))?;
    file.seek(SeekFrom::Start(0))
        .map_err(|err| format!("定位锁文件失败：{err}"))?;
    file.write_all(text.as_bytes())
        .map_err(|err| format!("写入锁文件失败：{err}"))?;
    file.sync_all()
        .map_err(|err| format!("同步锁文件失败：{err}"))?;
    Ok(())
}

fn open_lock_file_read_write(path: &Path, create: bool) -> Result<File, io::Error> {
    let mut options = OpenOptions::new();
    options.read(true).write(true).create(create);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)
}

// 持锁身份必须可被其它进程只读核验。Unix 的 flock 不妨碍读取；Windows 的
// LockFileEx 是 mandatory，锁住记录区会让 inspect 读不到 record。因此 Windows
// 统一只锁记录区之外的一个固定守卫字节，记录仍可读，互斥仍由 OS 锁保证。
// 所有事务锁角色/检查/释放都必须经过下面两个 helper，禁止混用整文件 try_lock。
#[cfg(not(windows))]
fn try_lock_transaction_file(file: &File) -> Result<(), TryLockError> {
    file.try_lock()
}

#[cfg(not(windows))]
fn unlock_transaction_file(file: &File) -> io::Result<()> {
    file.unlock()
}

#[cfg(windows)]
const TRANSACTION_LOCK_GUARD_OFFSET: u64 = 1 << 30;

#[cfg(windows)]
fn transaction_lock_guard_overlapped() -> windows_sys::Win32::System::IO::OVERLAPPED {
    let mut overlapped = windows_sys::Win32::System::IO::OVERLAPPED::default();
    overlapped.Anonymous.Anonymous.Offset = TRANSACTION_LOCK_GUARD_OFFSET as u32;
    overlapped.Anonymous.Anonymous.OffsetHigh = (TRANSACTION_LOCK_GUARD_OFFSET >> 32) as u32;
    overlapped
}

#[cfg(windows)]
fn try_lock_transaction_file(file: &File) -> Result<(), TryLockError> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Foundation::{ERROR_LOCK_VIOLATION, ERROR_SHARING_VIOLATION};
    use windows_sys::Win32::Storage::FileSystem::{
        LOCKFILE_EXCLUSIVE_LOCK, LOCKFILE_FAIL_IMMEDIATELY, LockFileEx,
    };
    let mut overlapped = transaction_lock_guard_overlapped();
    // OVERLAPPED 只在本次同步调用期间使用，调用返回前不得移动/释放。
    let ok = unsafe {
        LockFileEx(
            file.as_raw_handle(),
            LOCKFILE_EXCLUSIVE_LOCK | LOCKFILE_FAIL_IMMEDIATELY,
            0,
            1,
            0,
            &mut overlapped,
        )
    };
    if ok != 0 {
        Ok(())
    } else {
        let err = io::Error::last_os_error();
        match err.raw_os_error() {
            Some(code)
                if code == ERROR_LOCK_VIOLATION as i32
                    || code == ERROR_SHARING_VIOLATION as i32 =>
            {
                Err(TryLockError::WouldBlock)
            }
            _ => Err(TryLockError::Error(err)),
        }
    }
}

#[cfg(windows)]
fn unlock_transaction_file(file: &File) -> io::Result<()> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::UnlockFileEx;
    let mut overlapped = transaction_lock_guard_overlapped();
    let ok = unsafe { UnlockFileEx(file.as_raw_handle(), 0, 1, 0, &mut overlapped) };
    if ok != 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// 只读检查事务锁现状（不创建文件、不改写字节）。
///
/// `held` 由一次瞬时 `try_lock_transaction_file` 判定；若成功立即解锁（`held=false`）。这会存在
/// 极短的观察竞争，调用方若要落实互斥必须改用 `try_acquire_transaction_lock`。
pub fn inspect_transaction_lock(
    transaction_dir: &Path,
    observer: &dyn ProcessObserver,
) -> Result<TransactionLockStatus, String> {
    let path = lock_path(transaction_dir);
    let mut file = match open_lock_file_read_write(&path, false) {
        Ok(file) => file,
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            return Ok(TransactionLockStatus {
                held: false,
                record: None,
                record_error: None,
                verification: LockHolderVerification::NoRecord,
            });
        }
        Err(err) => return Err(format!("打开事务锁 {} 失败：{err}", path.display())),
    };
    let held = match try_lock_transaction_file(&file) {
        Ok(()) => {
            let _ = unlock_transaction_file(&file);
            false
        }
        Err(TryLockError::WouldBlock) => true,
        Err(TryLockError::Error(err)) => {
            return Err(format!("检查事务锁 {} 失败：{err}", path.display()));
        }
    };
    let (record, record_error) = match read_lock_record_from_file(&mut file) {
        Ok(pair) => pair,
        Err(err) => (None, Some(err)),
    };
    let verification = lock_holder_verification(record.as_ref(), observer);
    Ok(TransactionLockStatus {
        held,
        record,
        record_error,
        verification,
    })
}

/// 尝试获取事务 OS 独占锁（使用系统进程观察器核验其它持有者）。
pub fn try_acquire_transaction_lock(
    transaction_dir: &Path,
    role: TransactionLockRole,
    supervisor_id: Option<&str>,
) -> Result<AcquireLockOutcome, String> {
    try_acquire_transaction_lock_with_observer(
        transaction_dir,
        role,
        supervisor_id,
        &SystemObserver,
    )
}

/// 尝试获取事务 OS 独占锁（可注入 `ProcessObserver` 做身份核验测试）。
///
/// 语义：`try_lock_transaction_file` 成功即获得独占权，无论锁文件里残留什么旧记录（锁文件存在
/// 不等于持锁）；若返回 WouldBlock，即使锁文件里的 PID 已退出或
/// 身份不符（过期/残留记录），也一律返回 `Held` 并附核验结果，绝不视为可接管。
/// 被拒路径只读，不修改锁文件、状态或日志。
pub fn try_acquire_transaction_lock_with_observer(
    transaction_dir: &Path,
    role: TransactionLockRole,
    supervisor_id: Option<&str>,
    observer: &dyn ProcessObserver,
) -> Result<AcquireLockOutcome, String> {
    if !transaction_dir.is_dir() {
        return Err(format!("事务目录不存在：{}", transaction_dir.display()));
    }
    let tx_id = transaction_dir
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| format!("事务目录缺少合法目录名：{}", transaction_dir.display()))?
        .to_string();
    validate_transaction_id(&tx_id)?;
    if let Some(id) = supervisor_id {
        validate_identifier(id, "supervisorId")?;
    }
    let path = lock_path(transaction_dir);
    let existed = path.exists();
    let mut file = open_lock_file_read_write(&path, true)
        .map_err(|err| format!("打开事务锁 {} 失败：{err}", path.display()))?;
    match try_lock_transaction_file(&file) {
        Ok(()) => {}
        Err(TryLockError::WouldBlock) => {
            // Windows mandatory 锁可能让其它进程读锁文件记录失败；此时仍返回 Held，
            // 只把读取问题放进 record_error，绝不把「读不到记录」当成「无锁」。
            let (record, record_error) = match read_lock_record_from_file(&mut file) {
                Ok(pair) => pair,
                Err(err) => (None, Some(err)),
            };
            let verification = lock_holder_verification(record.as_ref(), observer);
            return Ok(AcquireLockOutcome::Held(TransactionLockStatus {
                held: true,
                record,
                record_error,
                verification,
            }));
        }
        Err(TryLockError::Error(err)) => {
            return Err(format!("尝试锁定事务锁 {} 失败：{err}", path.display()));
        }
    }
    let identity = match observer.observe(std::process::id()) {
        Ok(identity) => identity,
        Err(err) => {
            let _ = unlock_transaction_file(&file);
            return Err(format!("无法读取当前进程身份：{err}"));
        }
    };
    let record = TransactionLockRecord {
        schema_version: TRANSACTION_SCHEMA_VERSION,
        transaction_id: tx_id,
        role,
        pid: std::process::id(),
        identity,
        acquired_at: timefmt::now_rfc3339(),
        supervisor_id: supervisor_id.map(str::to_string),
    };
    if let Err(err) = record.validate() {
        let _ = unlock_transaction_file(&file);
        return Err(err);
    }
    if let Err(err) = write_lock_record_in_place(&mut file, &record) {
        let _ = unlock_transaction_file(&file);
        return Err(err);
    }
    if !existed {
        let _ = sync_dir(transaction_dir);
    }
    Ok(AcquireLockOutcome::Acquired(TransactionLock {
        file,
        record,
        transaction_dir: transaction_dir.to_path_buf(),
    }))
}

// ---------------------------------------------------------------------------
// 事务生命周期：开始、加载、恢复与阶段推进
// ---------------------------------------------------------------------------

/// 状态来源：稳定状态文件、变化日志恢复、或无法判定。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TransactionStateSource {
    StateJson,
    ChangeLog,
    None,
}

/// 只读加载视图：`state` 为最后完整状态；无法判定时 `phase=Unknown`。
/// 两者都不可用时 `state=None`；变化日志链断裂时可能仍保留最后可读状态供诊断，
/// 但 `phase=Unknown` 且 `is_unknown()` 为真，调用方不得据此推进或改写。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TransactionView {
    pub state: Option<TransactionState>,
    pub phase: TransactionPhase,
    pub source: TransactionStateSource,
    pub state_problem: Option<String>,
    pub log_problem: Option<String>,
    pub truncated_log_tail: bool,
    pub last_log_seq: u64,
}

impl TransactionView {
    pub fn is_unknown(&self) -> bool {
        self.phase == TransactionPhase::Unknown
            || self.state.is_none()
            || self.log_problem.is_some()
    }
}

/// 只读加载事务：取「最后完整状态」——稳定状态文件与变化日志中修订号更高者。
/// 变化日志先写（携带下一条完整状态）再原子替换 state.json；因此若 state.json
/// 被截断/落后，可由日志最后完整条目恢复；若两者都不可用则标 Unknown，不跳阶段。
pub fn load_transaction(transaction_dir: &Path) -> Result<TransactionView, String> {
    if !transaction_dir.is_dir() {
        return Err(format!("事务目录不存在：{}", transaction_dir.display()));
    }
    let (state_opt, mut state_problem) = read_state_json(transaction_dir)?;
    let log = read_change_log(transaction_dir)?;
    let last_log_seq = log.entries.last().map(|entry| entry.seq).unwrap_or(0);
    let last_log_state = log.entries.last().map(|entry| entry.state.clone());
    let mut log_problem = log.problem;
    let (chosen, source) = match (state_opt, last_log_state) {
        (Some(state), Some(log_state)) => {
            if log_state.revision > state.revision {
                (Some(log_state), TransactionStateSource::ChangeLog)
            } else if log_state.revision == state.revision {
                if state != log_state {
                    let note = "变化日志与 state.json 同一修订内容不一致，暂以 state.json 为准"
                        .to_string();
                    state_problem = Some(match state_problem {
                        Some(existing) => format!("{existing}；{note}"),
                        None => note,
                    });
                }
                (Some(state), TransactionStateSource::StateJson)
            } else {
                (Some(state), TransactionStateSource::StateJson)
            }
        }
        (Some(state), None) => (Some(state), TransactionStateSource::StateJson),
        (None, Some(log_state)) => (Some(log_state), TransactionStateSource::ChangeLog),
        (None, None) => (None, TransactionStateSource::None),
    };
    // 写前日志协议要求每条 state.json 修订在变化日志里有对应完整条目。若稳定状态
    // 的修订号高于日志最后完整 seq，说明日志尾部缺失/被截断：保留稳定状态供读取，
    // 但记录日志问题，调用方不得在断裂的日志后继续追加（避免制造 seq 空洞或跳阶段）。
    if source == TransactionStateSource::StateJson
        && let Some(chosen_state) = chosen.as_ref()
        && chosen_state.revision > last_log_seq
    {
        let note = format!(
            "state.json 修订 {} 缺少变化日志对应完整记录（日志最后完整 seq {}）",
            chosen_state.revision, last_log_seq
        );
        log_problem = Some(match log_problem {
            Some(existing) => format!("{existing}；{note}"),
            None => note,
        });
    }
    match chosen {
        Some(state) => Ok(TransactionView {
            phase: if log_problem.is_some() {
                TransactionPhase::Unknown
            } else {
                state.phase
            },
            state: Some(state),
            source,
            state_problem,
            log_problem,
            truncated_log_tail: log.truncated_tail,
            last_log_seq,
        }),
        None => Ok(TransactionView {
            state: None,
            phase: TransactionPhase::Unknown,
            source: TransactionStateSource::None,
            state_problem: state_problem.or_else(|| Some("state.json 缺失".to_string())),
            log_problem,
            truncated_log_tail: log.truncated_tail,
            last_log_seq,
        }),
    }
}

/// 恢复事务状态：若 state.json 损坏/落后而日志有最后完整状态，则原子写回 state.json；
/// 变化日志链条断裂（`log_problem`，例如 state.json 修订高于日志最后完整条目、日志
/// 整行损坏或阶段/身份被篡改）或两者都不可用时返回 `Unknown`，不改写任何文件、
/// 绝不跳阶段。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RecoveryOutcome {
    Intact(TransactionState),
    Recovered {
        state: TransactionState,
        previous_problem: String,
        truncated_log_tail: bool,
    },
    Unknown(TransactionView),
}

pub fn recover_transaction_state(transaction_dir: &Path) -> Result<RecoveryOutcome, String> {
    let view = load_transaction(transaction_dir)?;
    if view.log_problem.is_some() {
        return Ok(RecoveryOutcome::Unknown(view));
    }
    let state = match view.state.clone() {
        Some(state) if view.phase != TransactionPhase::Unknown => state,
        _ => return Ok(RecoveryOutcome::Unknown(view)),
    };
    match view.source {
        TransactionStateSource::StateJson => Ok(RecoveryOutcome::Intact(state)),
        TransactionStateSource::ChangeLog => {
            write_state_atomic(transaction_dir, &state)?;
            let previous_problem = view
                .state_problem
                .unwrap_or_else(|| "state.json 落后或损坏".to_string());
            Ok(RecoveryOutcome::Recovered {
                state,
                previous_problem,
                truncated_log_tail: view.truncated_log_tail,
            })
        }
        TransactionStateSource::None => Ok(RecoveryOutcome::Unknown(view)),
    }
}

/// 校验并持久化下一个完整状态：先 append/fsync changes.log，再原子写 state.json。
/// 约束：事务身份字段不可变；revision 必须 +1；阶段只能相同或沿 `can_transition` 前进；
/// 当前状态 Unknown 时拒绝继续（绝不跳阶段）。
pub fn persist_transaction_state(
    transaction_dir: &Path,
    next: &TransactionState,
) -> Result<TransactionState, String> {
    next.validate()?;
    let view = load_transaction(transaction_dir)?;
    if view.phase == TransactionPhase::Unknown {
        return Err("事务当前状态未知（Unknown），拒绝继续推进以免跳阶段".to_string());
    }
    if let Some(problem) = &view.log_problem {
        return Err(format!(
            "变化日志不完整（{problem}），拒绝继续推进以免在断裂日志后追加"
        ));
    }
    let Some(current) = view.state.clone() else {
        return Err("事务当前状态缺失，拒绝继续推进".to_string());
    };
    if current.phase.is_terminal() {
        return Err(format!(
            "事务已处于终态 {}，拒绝继续写入变化日志或状态",
            current.phase.as_str()
        ));
    }
    if current.transaction_id != next.transaction_id {
        return Err("事务 ID 不可变或归属不一致".to_string());
    }
    if current.version != next.version {
        return Err("事务 version 不可变".to_string());
    }
    if current.install_root != next.install_root {
        return Err("事务 installRoot 不可变".to_string());
    }
    if current.managed_paths != next.managed_paths {
        return Err("事务 managedPaths 不可变".to_string());
    }
    if current.launch_context != next.launch_context {
        return Err("事务 launchContext 不可变".to_string());
    }
    if current.created_at != next.created_at {
        return Err("事务 createdAt 不可变".to_string());
    }
    if current.supervisor.is_some() && current.supervisor != next.supervisor {
        return Err("监督者身份确定后不可替换".to_string());
    }
    if next.revision != current.revision + 1 {
        return Err(format!(
            "事务 revision 必须递增 1：当前 {}，下一状态 {}",
            current.revision, next.revision
        ));
    }
    if next.phase != current.phase && !can_transition(current.phase, next.phase) {
        return Err(format!(
            "非法事务阶段迁移：{} -> {}（禁止跳阶段）",
            current.phase.as_str(),
            next.phase.as_str()
        ));
    }
    append_change_log(transaction_dir, next)?;
    write_state_atomic(transaction_dir, next)?;
    Ok(next.clone())
}

/// 便捷推进阶段：读取当前状态、应用目标阶段/回滚原因/结果/监督者记录、revision+1，
/// 再经 `persist_transaction_state` 写前日志并原子持久化。
pub fn advance_transaction_phase(
    transaction_dir: &Path,
    to: TransactionPhase,
    rollback_reason: Option<RollbackReason>,
    result: Option<TransactionResult>,
    supervisor: Option<SupervisorRecord>,
) -> Result<TransactionState, String> {
    let view = load_transaction(transaction_dir)?;
    if view.phase == TransactionPhase::Unknown {
        return Err("事务当前状态未知（Unknown），拒绝推进阶段".to_string());
    }
    if let Some(problem) = &view.log_problem {
        return Err(format!("变化日志不完整（{problem}），拒绝推进阶段"));
    }
    let Some(current) = view.state.clone() else {
        return Err("事务当前状态缺失，拒绝推进阶段".to_string());
    };
    let old_revision = current.revision;
    let mut next = current;
    next.phase = to;
    next.rollback_reason = rollback_reason;
    next.result = result;
    if supervisor.is_some() {
        next.supervisor = supervisor;
    }
    next.revision = old_revision + 1;
    next.updated_at = timefmt::now_rfc3339();
    persist_transaction_state(transaction_dir, &next)
}

fn create_transaction_layout(transaction_dir: &Path) -> Result<(), String> {
    fs::create_dir_all(transaction_dir)
        .map_err(|err| format!("创建事务目录 {} 失败：{err}", transaction_dir.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(transaction_dir, fs::Permissions::from_mode(0o700));
    }
    for dir in [
        package_dir(transaction_dir),
        unpacked_dir(transaction_dir),
        backup_dir(transaction_dir),
    ] {
        fs::create_dir_all(&dir)
            .map_err(|err| format!("创建事务子目录 {} 失败：{err}", dir.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&dir, fs::Permissions::from_mode(0o700));
        }
    }
    Ok(())
}

fn create_transaction_contents(
    transaction_dir: &Path,
    spec: &TransactionSpec,
    transaction_id: &str,
) -> Result<TransactionState, String> {
    create_transaction_layout(transaction_dir)?;
    let now = timefmt::now_rfc3339();
    let state = TransactionState {
        schema_version: TRANSACTION_SCHEMA_VERSION,
        transaction_id: transaction_id.to_string(),
        version: spec.version.clone(),
        install_root: spec.install_root.clone(),
        managed_paths: spec.managed_paths.clone(),
        launch_context: spec.launch_context.clone(),
        supervisor: None,
        phase: TransactionPhase::Created,
        rollback_reason: None,
        result: None,
        revision: 1,
        created_at: now.clone(),
        updated_at: now,
    };
    state.validate()?;
    append_change_log(transaction_dir, &state)?;
    write_state_atomic(transaction_dir, &state)?;
    sync_dir(transaction_dir).map_err(|err| format!("同步事务目录失败：{err}"))?;
    Ok(state)
}

/// 新建事务（要求事务目录不存在）：创建 package/unpacked/backup 目录，
/// 写 changes.log 首条（created/revision 1）并原子写 state.json。
pub fn begin_transaction(
    config_path: &Path,
    spec: &TransactionSpec,
) -> Result<TransactionState, String> {
    spec.validate()?;
    let transaction_id = spec
        .transaction_id
        .clone()
        .unwrap_or_else(new_transaction_id);
    let dir = transaction_dir(config_path, &transaction_id)?;
    fs::create_dir_all(transactions_root(config_path))
        .map_err(|err| format!("创建事务根目录失败：{err}"))?;
    match fs::create_dir(&dir) {
        Ok(()) => {}
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
            return Err(format!("事务目录已存在：{}", dir.display()));
        }
        Err(err) => return Err(format!("创建事务目录 {} 失败：{err}", dir.display())),
    }
    match create_transaction_contents(&dir, spec, &transaction_id) {
        Ok(state) => Ok(state),
        Err(err) => {
            let _ = fs::remove_dir_all(&dir);
            Err(err)
        }
    }
}

/// `start_transaction` 的结果：首次创建并持锁，或同事务已存在（只读返回现状）。
#[derive(Debug)]
pub enum TransactionStartOutcome {
    Started {
        state: TransactionState,
        lock: TransactionLock,
    },
    Existing {
        view: TransactionView,
        lock_status: TransactionLockStatus,
    },
}

/// 幂等启动：若同事务目录已存在（同事务第二启动/并发启动），只读返回现状与锁状态，
/// 不修改任何文件；若不存在则原子创建目录（`create_dir` 抢占）、初始化状态与日志、
/// 并尝试取得 OS 独占锁。
pub fn start_transaction(
    config_path: &Path,
    spec: &TransactionSpec,
    role: TransactionLockRole,
    observer: &dyn ProcessObserver,
) -> Result<TransactionStartOutcome, String> {
    spec.validate()?;
    let transaction_id = spec
        .transaction_id
        .clone()
        .unwrap_or_else(new_transaction_id);
    let dir = transaction_dir(config_path, &transaction_id)?;
    fs::create_dir_all(transactions_root(config_path))
        .map_err(|err| format!("创建事务根目录失败：{err}"))?;
    match fs::create_dir(&dir) {
        Ok(()) => {
            let lock = match try_acquire_transaction_lock_with_observer(&dir, role, None, observer)?
            {
                AcquireLockOutcome::Acquired(lock) => lock,
                AcquireLockOutcome::Held(lock_status) => {
                    let view = load_transaction(&dir)?;
                    return Ok(TransactionStartOutcome::Existing { view, lock_status });
                }
            };
            let state = match create_transaction_contents(&dir, spec, &transaction_id) {
                Ok(state) => state,
                Err(err) => {
                    drop(lock);
                    let _ = fs::remove_dir_all(&dir);
                    return Err(err);
                }
            };
            Ok(TransactionStartOutcome::Started { state, lock })
        }
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
            // 另一启动者可能刚创建目录、尚未写完首条状态；若锁仍被占用，短暂等待
            // 初始化落稳（只读，不改任何文件），避免把「正在初始化」误报成 Unknown。
            let deadline = Instant::now() + Duration::from_secs(3);
            loop {
                let view_result = load_transaction(&dir);
                let lock_result = inspect_transaction_lock(&dir, observer);
                match (view_result, lock_result) {
                    (Ok(view), Ok(lock_status)) => {
                        let files_touched =
                            state_path(&dir).exists() || changes_log_path(&dir).exists();
                        let settled = view.state.is_some() || (files_touched && !lock_status.held);
                        if settled || Instant::now() >= deadline {
                            return Ok(TransactionStartOutcome::Existing { view, lock_status });
                        }
                    }
                    (Err(err), _) | (_, Err(err)) => {
                        if Instant::now() >= deadline {
                            return Err(err);
                        }
                    }
                }
                std::thread::sleep(Duration::from_millis(20));
            }
        }
        Err(err) => Err(format!("创建事务目录 {} 失败：{err}", dir.display())),
    }
}
