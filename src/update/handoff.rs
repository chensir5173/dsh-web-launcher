//! 更新期间 dsh 后台保留与事务关联的接管。
//!
//! 本模块只提供纯准备、提交与只读核验 API：不启动、不停止、不发送信号。
//! 记录仍写入同一 `<配置目录>/retained-dsh.json`，只在该 v1 schema 上添加
//! `purpose=update` 与 `transactionId`/`targetVersion` 绑定，不另建第二份记录。

use std::fs::OpenOptions;
use std::path::{Path, PathBuf};

use crate::process::{DshRun, Inner, RunState};
use crate::retention::{self, IdentityCheck, ProcessIdentity, ProcessObserver, RetainedRecord};
use crate::runlog;
use crate::update::transaction;

/// 校验一次更新交接绑定的 `transactionId` 与目标版本字段。
pub fn validate_update_handoff_binding(
    transaction_id: &str,
    target_version: &str,
) -> Result<(), String> {
    transaction::validate_transaction_id(transaction_id)
        .map_err(|err| format!("更新交接的 transactionId 无效：{err}"))?;
    if target_version.is_empty() || target_version.len() > 256 {
        return Err("更新交接的 targetVersion 长度必须为 1..=256".to_string());
    }
    if target_version
        .chars()
        .any(|c| c.is_whitespace() || c.is_control())
    {
        return Err("更新交接的 targetVersion 不能包含空白或控制字符".to_string());
    }
    Ok(())
}

/// 准备更新交接所需的只读运行快照（不触碰进程或文件）。
#[derive(Clone, Debug)]
pub struct UpdateHandoffInput {
    pub config_path: PathBuf,
    pub transaction_id: String,
    pub target_version: String,
    pub state: RunState,
    pub pid: Option<u32>,
    pub run: Option<DshRun>,
    pub url: Option<String>,
}

impl UpdateHandoffInput {
    /// 从现有 `Inner` 读取状态与运行对象快照；只读，不触发停止/启动/文件写入。
    pub fn from_inner(inner: &Inner, transaction_id: &str, target_version: &str) -> Self {
        let status = inner.status();
        let run = inner.dsh_run();
        Self {
            config_path: inner.config_path.clone(),
            transaction_id: transaction_id.to_string(),
            target_version: target_version.to_string(),
            state: status.state,
            pid: status.pid,
            run,
            url: status.url,
        }
    }
}

fn probe_log_writable(log_path: &Path) -> Result<(), String> {
    OpenOptions::new()
        .append(true)
        .open(log_path)
        .map(|_| ())
        .map_err(|error| format!("dsh 持久运行日志不可写 {}：{error}", log_path.display()))
}

/// 已通过全部前置校验、尚未落盘的更新交接记录。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PreparedUpdateHandoff {
    config_path: PathBuf,
    record: RetainedRecord,
    observed: ProcessIdentity,
}

impl PreparedUpdateHandoff {
    pub fn record(&self) -> &RetainedRecord {
        &self.record
    }

    pub fn observed_identity(&self) -> &ProcessIdentity {
        &self.observed
    }

    /// 记录将写入的固定路径；准备阶段不创建文件或目录。
    pub fn record_path(&self) -> PathBuf {
        retention::record_path(&self.config_path)
    }

    /// 在提交前再次核验身份、绑定、日志可写，再原子写入 `retained-dsh.json`。
    ///
    /// 任一校验或写入失败都返回 Err 且不替换已有记录、不遗留临时文件；调用方不得在 Err 后
    /// 继续替换安装文件或停止 dsh。
    pub fn commit(&self, observer: &dyn ProcessObserver) -> Result<CommittedUpdateHandoff, String> {
        self.record.validate_for_config(&self.config_path)?;
        if !self.record.is_update() {
            return Err("待提交记录不是 update 用途的保留交接记录".to_string());
        }
        let transaction_id = self
            .record
            .transaction_id
            .as_deref()
            .ok_or_else(|| "待提交更新交接记录缺少 transactionId".to_string())?;
        let target_version = self
            .record
            .target_version
            .as_deref()
            .ok_or_else(|| "待提交更新交接记录缺少 targetVersion".to_string())?;
        validate_update_handoff_binding(transaction_id, target_version)?;
        match retention::verify_identity(&self.record, observer) {
            IdentityCheck::Matched { .. } => {}
            IdentityCheck::Mismatched { .. } => {
                return Err(format!(
                    "提交前 dsh 进程身份校验失败（PID {}），拒绝提交更新交接",
                    self.record.pid
                ));
            }
            IdentityCheck::Dead => {
                return Err(format!(
                    "提交前 dsh 进程（PID {}）已退出，拒绝提交更新交接",
                    self.record.pid
                ));
            }
            IdentityCheck::Unverifiable { reason } => {
                return Err(format!(
                    "提交前无法确认 dsh 进程身份（PID {}）：{reason}",
                    self.record.pid
                ));
            }
        }
        probe_log_writable(Path::new(&self.record.log_path))?;
        let record_path = retention::save_record(&self.config_path, &self.record)?;
        Ok(CommittedUpdateHandoff {
            record: self.record.clone(),
            record_path,
        })
    }
}

/// 已提交更新交接记录的结果。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommittedUpdateHandoff {
    pub record: RetainedRecord,
    pub record_path: PathBuf,
}

impl CommittedUpdateHandoff {
    pub fn into_record(self) -> RetainedRecord {
        self.record
    }
}

/// 纯准备：核验 Running + URL + 当前 OS 进程身份 + 持久日志可写 + 独立生命周期
/// （process group/Job），构造待提交的 update 交接记录。
///
/// 本函数只读 OS 进程身份并对现有日志做零写入的 append 打开探测；不写记录文件、
/// 不创建目录、不启动/停止 dsh。任一条件不满足即返回 Err 且无任何副作用。
pub fn prepare_update_handoff(
    input: &UpdateHandoffInput,
    observer: &dyn ProcessObserver,
) -> Result<PreparedUpdateHandoff, String> {
    validate_update_handoff_binding(&input.transaction_id, &input.target_version)?;
    if input.state != RunState::Running {
        return Err(format!(
            "dsh 当前状态不是 Running（{}），不能准备更新交接",
            input.state.as_str()
        ));
    }
    let run = input
        .run
        .as_ref()
        .ok_or_else(|| "缺少当前 dsh 运行对象，不能准备更新交接".to_string())?;
    if input.pid != Some(run.pid) {
        return Err(format!(
            "dsh 运行对象 PID（{}）与当前状态 PID（{:?}）不一致，不能准备更新交接",
            run.pid, input.pid
        ));
    }
    if run.pid == 0 {
        return Err("dsh PID 必须大于 0，不能准备更新交接".to_string());
    }
    if !run.is_group_isolated() {
        return Err(format!(
            "当前 dsh（PID {}）没有独立进程组/Job，无法保证脱离启动器后继续运行",
            run.pid
        ));
    }
    let url = input
        .url
        .as_deref()
        .ok_or_else(|| "dsh 尚未发布可用 URL，不能准备更新交接".to_string())?;
    let run_url = run
        .url
        .as_deref()
        .ok_or_else(|| "dsh 运行对象缺少 URL，不能准备更新交接".to_string())?;
    if run_url != url {
        return Err(format!(
            "dsh 运行对象 URL 与当前状态不一致：{} != {}",
            run_url, url
        ));
    }
    let known = run
        .identity
        .as_ref()
        .ok_or_else(|| "启动时未记录 dsh 进程身份，无法验证交接目标".to_string())?;
    if known.platform != retention::current_platform() {
        return Err(format!(
            "dsh 进程身份平台 {} 与当前平台 {} 不一致，不能准备更新交接",
            known.platform,
            retention::current_platform()
        ));
    }
    let observed = match observer.observe(run.pid) {
        Ok(observed) => observed,
        Err(retention::ProcessObserveError::NotFound) => {
            return Err(format!(
                "dsh 进程（PID {}）不存在或已退出，不能准备更新交接",
                run.pid
            ));
        }
        Err(retention::ProcessObserveError::Inaccessible(reason)) => {
            return Err(format!(
                "无法读取 dsh 进程身份（PID {}）：{reason}",
                run.pid
            ));
        }
    };
    if observed.platform != retention::current_platform()
        || !observed.is_complete()
        || !observed.matches(known)
    {
        return Err(format!(
            "dsh 进程身份校验失败（PID {}），不能准备更新交接",
            run.pid
        ));
    }
    let expected_log = runlog::log_path(&input.config_path, &run.run_id)?;
    if run.log_path != expected_log {
        return Err(format!(
            "当前运行日志 {} 与配置目录约定路径 {} 不一致，拒绝更新交接",
            run.log_path.display(),
            expected_log.display()
        ));
    }
    probe_log_writable(&run.log_path)?;
    let record = RetainedRecord::new_update_handoff(
        &input.config_path,
        &run.run_id,
        run.pid,
        observed.clone(),
        url,
        run.started_at.clone(),
        &input.transaction_id,
        &input.target_version,
    )?;
    record.validate_for_config(&input.config_path)?;
    if Path::new(&record.log_path) != run.log_path.as_path() {
        return Err(format!(
            "当前运行日志 {} 与配置目录约定路径 {} 不一致，拒绝更新交接",
            run.log_path.display(),
            record.log_path
        ));
    }
    Ok(PreparedUpdateHandoff {
        config_path: input.config_path.clone(),
        record,
        observed,
    })
}

/// 准备并立即提交更新交接（两步的便捷入口，任一步失败均中止且不替换已有记录）。
pub fn commit_update_handoff(
    input: &UpdateHandoffInput,
    observer: &dyn ProcessObserver,
) -> Result<CommittedUpdateHandoff, String> {
    let prepared = prepare_update_handoff(input, observer)?;
    prepared.commit(observer)
}

/// 只读核验更新交接记录的完整结果；只有 `Valid` 可作为更新接管依据。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UpdateHandoffStatus {
    /// 没有记录文件。
    Absent,
    /// 旧版/普通保留记录（含旧 v1 缺少 purpose 字段的记录），不能作为更新交接。
    Legacy { record: RetainedRecord },
    /// 记录无法读取、解析或未通过字段/schema/日志路径校验（含伪记录）。
    Invalid { reason: String },
    /// update 记录绑定的事务 ID 与期望不一致。
    WrongTransaction {
        record: RetainedRecord,
        expected: String,
    },
    /// update 记录绑定的目标版本与期望不一致。
    WrongVersion {
        record: RetainedRecord,
        expected: String,
    },
    /// 记录 PID 上运行着身份不符的进程（PID 重用/篡改）。
    Mismatched {
        record: RetainedRecord,
        observed: ProcessIdentity,
    },
    /// 记录 PID 的进程已退出。
    Dead { record: RetainedRecord },
    /// 进程存在但无法确认身份。
    Unverifiable {
        record: RetainedRecord,
        reason: String,
    },
    /// 持久日志路径不可写或不可用。
    LogUnavailable {
        record: RetainedRecord,
        reason: String,
    },
    /// purpose、事务绑定、URL、日志路径/可写、平台与进程身份全部一致。
    Valid {
        record: RetainedRecord,
        observed: ProcessIdentity,
    },
}

impl UpdateHandoffStatus {
    /// 仅 Valid 返回记录；其它结果一律 None。
    pub fn valid_record(&self) -> Option<&RetainedRecord> {
        match self {
            Self::Valid { record, .. } => Some(record),
            _ => None,
        }
    }

    /// 若已读到结构有效的记录，返回其引用（含 legacy/非候选）。
    pub fn record(&self) -> Option<&RetainedRecord> {
        match self {
            Self::Legacy { record }
            | Self::WrongTransaction { record, .. }
            | Self::WrongVersion { record, .. }
            | Self::Mismatched { record, .. }
            | Self::Dead { record }
            | Self::Unverifiable { record, .. }
            | Self::LogUnavailable { record, .. }
            | Self::Valid { record, .. } => Some(record),
            Self::Absent | Self::Invalid { .. } => None,
        }
    }
}

/// 只读检查当前配置目录的更新交接记录：不发送信号、不修改记录/日志。
///
/// 仅当记录是显式 `purpose=update`、与期望事务/目标版本绑定一致、URL 合法、
/// 日志路径属于当前配置目录且当前可写、记录平台与当前 OS 进程身份全部精确匹配时
/// 才返回 `Valid`。旧 v1 缺字段记录只归类为 `Legacy`，绝不算有效更新交接。
pub fn handoff_status(
    config_path: &Path,
    transaction_id: &str,
    target_version: &str,
    observer: &dyn ProcessObserver,
) -> UpdateHandoffStatus {
    if let Err(reason) = validate_update_handoff_binding(transaction_id, target_version) {
        return UpdateHandoffStatus::Invalid { reason };
    }
    let record = match retention::load_record(config_path) {
        Ok(Some(record)) => record,
        Ok(None) => return UpdateHandoffStatus::Absent,
        Err(reason) => return UpdateHandoffStatus::Invalid { reason },
    };
    if record.is_legacy() {
        return UpdateHandoffStatus::Legacy { record };
    }
    if record.transaction_id.as_deref() != Some(transaction_id) {
        return UpdateHandoffStatus::WrongTransaction {
            record,
            expected: transaction_id.to_string(),
        };
    }
    if record.target_version.as_deref() != Some(target_version) {
        return UpdateHandoffStatus::WrongVersion {
            record,
            expected: target_version.to_string(),
        };
    }
    let observed = match retention::verify_identity(&record, observer) {
        IdentityCheck::Matched { observed } => observed,
        IdentityCheck::Mismatched { observed } => {
            return UpdateHandoffStatus::Mismatched { record, observed };
        }
        IdentityCheck::Dead => return UpdateHandoffStatus::Dead { record },
        IdentityCheck::Unverifiable { reason } => {
            return UpdateHandoffStatus::Unverifiable { record, reason };
        }
    };
    if let Err(reason) = probe_log_writable(Path::new(&record.log_path)) {
        return UpdateHandoffStatus::LogUnavailable { record, reason };
    }
    UpdateHandoffStatus::Valid { record, observed }
}

/// 通过全部校验的更新交接记录。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VerifiedUpdateHandoff {
    record: RetainedRecord,
    observed: ProcessIdentity,
}

impl VerifiedUpdateHandoff {
    pub fn record(&self) -> &RetainedRecord {
        &self.record
    }

    pub fn observed_identity(&self) -> &ProcessIdentity {
        &self.observed
    }

    pub fn into_record(self) -> RetainedRecord {
        self.record
    }
}

/// 只读核验更新交接记录；不是合法、完整、匹配的 update 交接时返回 Err（含原因）。
pub fn verify_update_handoff(
    config_path: &Path,
    transaction_id: &str,
    target_version: &str,
    observer: &dyn ProcessObserver,
) -> Result<VerifiedUpdateHandoff, String> {
    match handoff_status(config_path, transaction_id, target_version, observer) {
        UpdateHandoffStatus::Valid { record, observed } => {
            Ok(VerifiedUpdateHandoff { record, observed })
        }
        other => Err(describe_invalid_status(&other)),
    }
}

fn describe_invalid_status(status: &UpdateHandoffStatus) -> String {
    match status {
        UpdateHandoffStatus::Absent => "没有保留记录，不存在更新交接".to_string(),
        UpdateHandoffStatus::Legacy { .. } => {
            "保留记录是 legacy-retained 用途，不能作为更新交接".to_string()
        }
        UpdateHandoffStatus::Invalid { reason } => format!("保留记录无效：{reason}"),
        UpdateHandoffStatus::WrongTransaction { record, expected } => format!(
            "更新交接记录绑定的事务 ID 与期望不一致（期望 {expected}，记录 {:?}）",
            record.transaction_id
        ),
        UpdateHandoffStatus::WrongVersion { record, expected } => format!(
            "更新交接记录绑定的目标版本与期望不一致（期望 {expected}，记录 {:?}）",
            record.target_version
        ),
        UpdateHandoffStatus::Mismatched { record, .. } => format!(
            "更新交接记录的进程身份与当前 OS 进程不匹配（PID {}），拒绝接管",
            record.pid
        ),
        UpdateHandoffStatus::Dead { record } => {
            format!("更新交接记录的进程已退出（PID {}", record.pid)
        }
        UpdateHandoffStatus::Unverifiable { record, reason } => format!(
            "无法确认更新交接记录的进程身份（PID {}）：{reason}",
            record.pid
        ),
        UpdateHandoffStatus::LogUnavailable { reason, .. } => {
            format!("更新交接记录的持久日志不可用：{reason}")
        }
        UpdateHandoffStatus::Valid { .. } => "更新交接记录有效".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::process::DshRunOrigin;
    use crate::retention::{ProcessObserveError, RecordPurpose};
    use crate::runlog::{RunLogFile, new_run_id};
    use std::cell::Cell;
    use std::fs;

    struct TempDir(PathBuf);
    impl TempDir {
        fn new(tag: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "dsh-launcher-handoff-{}-{}-{}",
                std::process::id(),
                tag,
                crate::timefmt::now_rfc3339().replace(':', "-")
            ));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn identity(token: &str) -> ProcessIdentity {
        ProcessIdentity {
            platform: retention::current_platform().to_string(),
            start_token: token.to_string(),
            executable: "/opt/dsh/bin/dsh".to_string(),
        }
    }

    struct FakeObserver {
        result: Result<ProcessIdentity, ProcessObserveError>,
        seen: Cell<u32>,
    }
    impl ProcessObserver for FakeObserver {
        fn observe(&self, pid: u32) -> Result<ProcessIdentity, ProcessObserveError> {
            self.seen.set(pid);
            self.result.clone()
        }
    }

    fn input_for(dir: &TempDir, origin: DshRunOrigin) -> (UpdateHandoffInput, String, String) {
        let config_path = dir.0.join("config.json");
        let run_id = new_run_id();
        let log = RunLogFile::create(&config_path, &run_id).unwrap();
        let log_path = log.path().to_path_buf();
        drop(log);
        let pid = 4242;
        let run = DshRun {
            run_id: run_id.clone(),
            pid,
            identity: Some(identity("1700000000.123456")),
            url: Some("http://127.0.0.1:43127/?token=abc".to_string()),
            started_at: "2026-12-24T09:00:00Z".to_string(),
            log_path: log_path.clone(),
            origin,
            process_group: Some(pid),
            job_assigned: false,
            log_position: 0,
        };
        let input = UpdateHandoffInput {
            config_path,
            transaction_id: "upd-0123456789abcdef0123456789abcdef".to_string(),
            target_version: "0.4.0".to_string(),
            state: RunState::Running,
            pid: Some(pid),
            run: Some(run),
            url: Some("http://127.0.0.1:43127/?token=abc".to_string()),
        };
        (input, run_id, log_path.to_string_lossy().into_owned())
    }

    #[test]
    fn prepare_requires_full_conditions_and_has_no_side_effects() {
        let dir = TempDir::new("prepare-ok");
        let (input, run_id, log_path) = input_for(&dir, DshRunOrigin::Managed);
        let observer = FakeObserver {
            result: Ok(identity("1700000000.123456")),
            seen: Cell::new(0),
        };
        let prepared = prepare_update_handoff(&input, &observer).expect("should prepare");
        assert_eq!(observer.seen.get(), 4242);
        assert_eq!(prepared.record().purpose, RecordPurpose::Update);
        assert_eq!(prepared.record().run_id, run_id);
        assert_eq!(prepared.record().log_path, log_path);
        assert_eq!(
            prepared.record().transaction_id.as_deref(),
            Some(input.transaction_id.as_str())
        );
        assert_eq!(prepared.record().target_version.as_deref(), Some("0.4.0"));
        assert_eq!(
            prepared.record_path(),
            retention::record_path(&input.config_path)
        );
        assert!(
            !retention::record_path(&input.config_path).exists(),
            "prepare must not write the record"
        );
        let names: Vec<String> = fs::read_dir(retention::config_dir(&input.config_path))
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            names,
            vec!["runs".to_string()],
            "prepare must not create record/tmp"
        );

        // 未满足条件时全部拒绝且零副作用。
        let mut no_url = input.clone();
        no_url.url = None;
        assert!(
            prepare_update_handoff(&no_url, &observer)
                .unwrap_err()
                .contains("URL")
        );
        let mut bad_url = input.clone();
        bad_url.url = Some("not-a-url".to_string());
        assert!(prepare_update_handoff(&bad_url, &observer).is_err());
        let mut stopped = input.clone();
        stopped.state = RunState::Stopped;
        assert!(
            prepare_update_handoff(&stopped, &observer)
                .unwrap_err()
                .contains("Running")
        );
        let mut unisolated = input.clone();
        unisolated.run.as_mut().unwrap().process_group = None;
        unisolated.run.as_mut().unwrap().job_assigned = false;
        assert!(
            prepare_update_handoff(&unisolated, &observer)
                .unwrap_err()
                .contains("独立进程组")
        );
        let mut wrong_pid = input.clone();
        wrong_pid.pid = Some(9999);
        assert!(prepare_update_handoff(&wrong_pid, &observer).is_err());
        let mut wrong_identity = input.clone();
        wrong_identity.run.as_mut().unwrap().identity = Some(identity("other"));
        assert!(
            prepare_update_handoff(&wrong_identity, &observer)
                .unwrap_err()
                .contains("身份")
        );
        let mut bad_tx = input.clone();
        bad_tx.transaction_id = "bad id".to_string();
        assert!(prepare_update_handoff(&bad_tx, &observer).is_err());
        let mut bad_version = input.clone();
        bad_version.target_version = "".to_string();
        assert!(prepare_update_handoff(&bad_version, &observer).is_err());

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&log_path, fs::Permissions::from_mode(0o400)).unwrap();
            let err = prepare_update_handoff(&input, &observer).unwrap_err();
            assert!(
                err.contains("日志不可写") || err.contains("不可写"),
                "{err}"
            );
            fs::set_permissions(&log_path, fs::Permissions::from_mode(0o600)).unwrap();
        }
        assert!(!retention::record_path(&input.config_path).exists());
    }

    #[test]
    fn commit_failure_preserves_existing_record_and_leaves_no_tmp() {
        let dir = TempDir::new("commit-fail");
        let (input, _run_id, _log_path) = input_for(&dir, DshRunOrigin::Managed);
        let observer = FakeObserver {
            result: Ok(identity("1700000000.123456")),
            seen: Cell::new(0),
        };
        let prepared = prepare_update_handoff(&input, &observer).unwrap();
        let blocked_tmp = retention::config_dir(&input.config_path)
            .join(format!("retained-dsh.json.{}.tmp", std::process::id()));
        fs::create_dir(&blocked_tmp).unwrap();
        let err = prepared.commit(&observer).unwrap_err();
        assert!(err.contains("创建临时保留记录"), "{err}");
        assert!(!retention::record_path(&input.config_path).exists());
        assert!(blocked_tmp.is_dir());
        fs::remove_dir(&blocked_tmp).unwrap();

        // 提交前身份失效（PID 重用）：拒绝且不写记录。
        let reused = FakeObserver {
            result: Ok(identity("1700000000.999999")),
            seen: Cell::new(0),
        };
        assert!(prepared.commit(&reused).unwrap_err().contains("身份"));
        assert!(!retention::record_path(&input.config_path).exists());
    }

    #[test]
    fn committed_update_record_validates_and_rejects_legacy_or_forged() {
        let dir = TempDir::new("status");
        let (input, run_id, log_path) = input_for(&dir, DshRunOrigin::Managed);
        let observer = FakeObserver {
            result: Ok(identity("1700000000.123456")),
            seen: Cell::new(0),
        };
        let committed = commit_update_handoff(&input, &observer).expect("commit");
        assert_eq!(
            committed.record_path,
            retention::record_path(&input.config_path)
        );
        let raw: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&committed.record_path).unwrap()).unwrap();
        assert_eq!(raw["version"].as_u64(), Some(1));
        assert_eq!(raw["purpose"].as_str(), Some("update"));
        assert_eq!(
            raw["transactionId"].as_str(),
            Some(input.transaction_id.as_str())
        );
        assert_eq!(raw["targetVersion"].as_str(), Some("0.4.0"));
        assert_eq!(raw["runId"].as_str(), Some(run_id.as_str()));
        assert_eq!(raw["logPath"].as_str(), Some(log_path.as_str()));
        assert!(raw.get("transaction_id").is_none());
        assert!(raw.get("target_version").is_none());

        assert_eq!(
            handoff_status(
                &input.config_path,
                &input.transaction_id,
                "0.4.0",
                &observer
            ),
            UpdateHandoffStatus::Valid {
                record: committed.record.clone(),
                observed: identity("1700000000.123456"),
            }
        );
        assert!(
            verify_update_handoff(
                &input.config_path,
                &input.transaction_id,
                "0.4.0",
                &observer
            )
            .is_ok()
        );

        // 事务 ID / 版本不符。
        assert!(matches!(
            handoff_status(&input.config_path, "upd-other", "0.4.0", &observer),
            UpdateHandoffStatus::WrongTransaction { .. }
        ));
        assert!(matches!(
            handoff_status(
                &input.config_path,
                &input.transaction_id,
                "0.5.0",
                &observer
            ),
            UpdateHandoffStatus::WrongVersion { .. }
        ));

        // PID 重用：同 PID 身份不符不算有效，身份校验不可绕过。
        let reused = FakeObserver {
            result: Ok(identity("1700000000.777777")),
            seen: Cell::new(0),
        };
        assert!(matches!(
            handoff_status(&input.config_path, &input.transaction_id, "0.4.0", &reused),
            UpdateHandoffStatus::Mismatched { .. }
        ));
        assert!(
            verify_update_handoff(&input.config_path, &input.transaction_id, "0.4.0", &reused)
                .unwrap_err()
                .contains("身份")
        );
        let dead = FakeObserver {
            result: Err(ProcessObserveError::NotFound),
            seen: Cell::new(0),
        };
        assert!(matches!(
            handoff_status(&input.config_path, &input.transaction_id, "0.4.0", &dead),
            UpdateHandoffStatus::Dead { .. }
        ));
        let unverifiable = FakeObserver {
            result: Err(ProcessObserveError::Inaccessible("denied".to_string())),
            seen: Cell::new(0),
        };
        assert!(matches!(
            handoff_status(
                &input.config_path,
                &input.transaction_id,
                "0.4.0",
                &unverifiable
            ),
            UpdateHandoffStatus::Unverifiable { .. }
        ));

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&log_path, fs::Permissions::from_mode(0o400)).unwrap();
            assert!(matches!(
                handoff_status(
                    &input.config_path,
                    &input.transaction_id,
                    "0.4.0",
                    &observer
                ),
                UpdateHandoffStatus::LogUnavailable { .. }
            ));
            fs::set_permissions(&log_path, fs::Permissions::from_mode(0o600)).unwrap();
        }

        // 旧 v1 记录（没有 purpose 字段）仍按 legacy 读取与接管，但绝不能通过 update 校验。
        let legacy = RetainedRecord::new_retained(
            &input.config_path,
            &run_id,
            4242,
            identity("1700000000.123456"),
            "http://127.0.0.1:43127/?token=abc",
            "2026-12-24T09:00:00Z",
        )
        .unwrap();
        retention::save_record(&input.config_path, &legacy).unwrap();
        let path = retention::record_path(&input.config_path);
        let mut legacy_raw: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        legacy_raw.as_object_mut().unwrap().remove("purpose");
        fs::write(&path, serde_json::to_vec_pretty(&legacy_raw).unwrap()).unwrap();
        let loaded = retention::load_record(&input.config_path).unwrap().unwrap();
        assert_eq!(loaded.purpose, RecordPurpose::LegacyRetained);
        let legacy_observer = FakeObserver {
            result: Ok(identity("1700000000.123456")),
            seen: Cell::new(0),
        };
        assert!(matches!(
            handoff_status(
                &input.config_path,
                &input.transaction_id,
                "0.4.0",
                &legacy_observer
            ),
            UpdateHandoffStatus::Legacy { .. }
        ));
        assert!(
            verify_update_handoff(
                &input.config_path,
                &input.transaction_id,
                "0.4.0",
                &legacy_observer
            )
            .unwrap_err()
            .contains("legacy-retained")
        );
    }

    #[test]
    fn binding_switch_reuses_same_record_and_log_without_new_process_or_log() {
        let dir = TempDir::new("rebind");
        let (input, run_id, log_path) = input_for(&dir, DshRunOrigin::Adopted);
        let observer = FakeObserver {
            result: Ok(identity("1700000000.123456")),
            seen: Cell::new(0),
        };
        // 先已有一条普通 legacy 保留记录（同一 dsh 的既有日志）。
        let legacy = RetainedRecord::new_retained(
            &input.config_path,
            &run_id,
            4242,
            identity("1700000000.123456"),
            "http://127.0.0.1:43127/?token=abc",
            "2026-12-24T09:00:00Z",
        )
        .unwrap();
        retention::save_record(&input.config_path, &legacy).unwrap();
        let runs_before: Vec<String> =
            fs::read_dir(retention::config_dir(&input.config_path).join("runs"))
                .unwrap()
                .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
        let committed = commit_update_handoff(&input, &observer).unwrap();
        assert_eq!(committed.record.purpose, RecordPurpose::Update);
        assert_eq!(committed.record.pid, 4242);
        assert_eq!(committed.record.url, "http://127.0.0.1:43127/?token=abc");
        assert_eq!(committed.record.log_path, log_path);
        let runs_after: Vec<String> =
            fs::read_dir(retention::config_dir(&input.config_path).join("runs"))
                .unwrap()
                .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
        assert_eq!(runs_before, runs_after, "重新绑定不得新建日志");
        let names: Vec<String> = fs::read_dir(retention::config_dir(&input.config_path))
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            names.len(),
            2,
            "只应有 runs 与 retained-dsh.json：{names:?}"
        );
        assert!(names.contains(&"retained-dsh.json".to_string()));
        assert!(!names.iter().any(|n| n.ends_with(".tmp")));
        let loaded = retention::load_record(&input.config_path).unwrap().unwrap();
        assert_eq!(
            loaded.transaction_id.as_deref(),
            Some(input.transaction_id.as_str())
        );
        assert_eq!(loaded.target_version.as_deref(), Some("0.4.0"));
    }
}
