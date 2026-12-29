//! 更新事务的失败收口：提交前中止、首次启动健康失败回滚、持久结果读取。
//!
//! 本模块不发送进程信号、不取得事务锁。替换失败后的旧式回滚由
//! `switch` 在仍持锁的监督者进程内完成；这里处理的是已经切换成功、但新实例
//! 首次启动失败之后，从完整备份恢复旧安装的事务收口；调用者确认新实例已结束后
//! 才可回滚，再通过单独的启动入口启动一次恢复的旧版。所有终态都先落盘，恢复失败
//! 如实记录 rollback-failed 并保留备份。

use crate::timefmt;
use crate::update::boot;
use crate::update::delivery::{self, InstallExpectation};
use crate::update::health;
use crate::update::platform;
use crate::update::switch::{self, StdSwitchFs, SwitchEntryKind, SwitchFs};
use crate::update::transaction::{
    self as tx, RollbackReason, TransactionOutcome, TransactionPhase, TransactionResult,
    TransactionState,
};
use std::fs::{self, OpenOptions};
use std::io::{Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// 中止请求在事务结果里的原因前缀。
pub const ABORTED_MESSAGE: &str = "安装提交前失败，未改动现有安装";

/// 一次事务收口的持久结果；仅供服务层生成只读视图。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecoveryReceipt {
    pub transaction_id: String,
    pub status: RecoveryStatus,
    pub phase: Option<TransactionPhase>,
    pub message: Option<String>,
    pub warnings: Vec<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RecoveryStatus {
    RolledBack,
    Aborted,
    AlreadyTerminal,
    RollbackFailed,
}

/// 跨重启展示的更新结果（不保存完整事务路径或监督者身份）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PersistedUpdateResult {
    pub transaction_id: String,
    pub version: String,
    pub outcome: TransactionOutcome,
    pub phase: TransactionPhase,
    pub message: String,
    pub at: String,
}

impl PersistedUpdateResult {
    fn from_state(state: &TransactionState) -> Option<Self> {
        let result = state.result.as_ref()?;
        Some(Self {
            transaction_id: state.transaction_id.clone(),
            version: state.version.clone(),
            outcome: result.outcome,
            phase: state.phase,
            message: result.message.clone(),
            at: result.at.clone(),
        })
    }
}

fn clean_text(text: &str, max_chars: usize) -> String {
    let replaced: String = text
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let joined = replaced.split_whitespace().collect::<Vec<_>>().join(" ");
    let bounded: String = joined.chars().take(max_chars).collect();
    if bounded.trim().is_empty() {
        "未提供原因".to_string()
    } else {
        bounded
    }
}

fn audit(txdir: &Path, text: &str) {
    if let Err(err) = tx::append_supervisor_log(txdir, text) {
        eprintln!("更新恢复：写入监督者诊断日志失败：{err}");
    }
}

fn make_result(outcome: TransactionOutcome, message: String) -> TransactionResult {
    TransactionResult {
        outcome,
        message,
        at: timefmt::now_rfc3339(),
    }
}

fn bound_state(config_path: &Path, txdir: &Path) -> Result<TransactionState, String> {
    let view = tx::load_transaction(txdir)?;
    if view.is_unknown() {
        return Err(format!(
            "事务状态不完整：state={:?}; log={:?}",
            view.state_problem, view.log_problem
        ));
    }
    let state = view.state.ok_or_else(|| "事务状态缺失".to_string())?;
    let expected = tx::transaction_dir(config_path, &state.transaction_id)?;
    if expected != txdir {
        return Err(format!(
            "事务目录绑定不一致：期望 {}，实际 {}",
            expected.display(),
            txdir.display()
        ));
    }
    state.validate()?;
    Ok(state)
}

fn receipt(
    state: &TransactionState,
    status: RecoveryStatus,
    warnings: Vec<String>,
) -> RecoveryReceipt {
    RecoveryReceipt {
        transaction_id: state.transaction_id.clone(),
        status,
        phase: Some(state.phase),
        message: state.result.as_ref().map(|r| r.message.clone()),
        warnings,
    }
}

fn existing_terminal(state: &TransactionState) -> Option<RecoveryReceipt> {
    if !state.phase.is_terminal() {
        return None;
    }
    let status = if state.phase == TransactionPhase::RollbackFailed {
        RecoveryStatus::RollbackFailed
    } else {
        RecoveryStatus::AlreadyTerminal
    };
    Some(receipt(state, status, Vec::new()))
}

fn ensure_recovery_terminal_allowed(state: &TransactionState) -> Result<(), String> {
    match state.phase {
        TransactionPhase::Switched | TransactionPhase::HealthChecking => Ok(()),
        TransactionPhase::RollingBack
            if state.rollback_reason == Some(RollbackReason::HealthFailed) =>
        {
            Ok(())
        }
        other => Err(format!(
            "事务 {} 当前阶段 {} 不适用于首次启动失败恢复",
            state.transaction_id,
            other.as_str()
        )),
    }
}

/// 提交前失败：不触碰安装目录、dsh 或备份，只把事务持久中止。
/// 调用者必须保证替换动作尚未开始；Switched 及以后、替换失败回滚链和终态均拒绝。
pub fn abort_before_commit(
    config_path: &Path,
    txdir: &Path,
    reason: &str,
) -> Result<RecoveryReceipt, String> {
    let state = bound_state(config_path, txdir)?;
    if let Some(done) = existing_terminal(&state) {
        return Ok(done);
    }
    if !matches!(
        state.phase,
        TransactionPhase::Created
            | TransactionPhase::Downloading
            | TransactionPhase::Verifying
            | TransactionPhase::Unpacked
            | TransactionPhase::HandoffPrepared
            | TransactionPhase::CommitPending
    ) {
        return Err(format!(
            "事务 {} 的阶段 {} 可能已经改动安装，拒绝按提交前失败中止",
            state.transaction_id,
            state.phase.as_str()
        ));
    }
    let detail = clean_text(reason, 1200);
    let message = format!("{ABORTED_MESSAGE}：{detail}");
    let next = tx::advance_transaction_phase(
        txdir,
        TransactionPhase::Aborted,
        None,
        Some(make_result(TransactionOutcome::Aborted, message)),
        state.supervisor.clone(),
    )?;
    Ok(receipt(&next, RecoveryStatus::Aborted, Vec::new()))
}

fn verify_backup(root: &Path, expectation: &InstallExpectation, label: &str) -> Result<(), String> {
    let classification = delivery::classify_install_root(root, expectation);
    if classification.is_managed() {
        Ok(())
    } else {
        Err(format!(
            "{label} {} 不满足旧版安装约束：{}",
            root.display(),
            classification.reason().unwrap_or("约束不满足")
        ))
    }
}

struct SharedRestoreItem {
    target: PathBuf,
    backup: PathBuf,
    rel: String,
}

fn shared_restore_items(
    state: &TransactionState,
    txdir: &Path,
) -> Result<Vec<SharedRestoreItem>, String> {
    if state.managed_paths.is_empty() {
        return Err("共享安装根事务没有受管文件清单".to_string());
    }
    let root = PathBuf::from(&state.install_root);
    let mut items = Vec::new();
    for entry in &state.managed_paths {
        let (rel, target) = switch::resolve_managed_target(&root, &entry.target)?;
        let expected_backup = format!("backup/{rel}");
        let backup = switch::resolve_transaction_member(txdir, &entry.backup, &expected_backup)?;
        items.push(SharedRestoreItem {
            target,
            backup,
            rel,
        });
    }
    Ok(items)
}

fn restore_shared_with(
    fs: &dyn SwitchFs,
    state: &TransactionState,
    txdir: &Path,
) -> Result<(), Vec<String>> {
    let items = match shared_restore_items(state, txdir) {
        Ok(items) => items,
        Err(err) => return Err(vec![err]),
    };
    let mut problems = Vec::new();
    for item in &items {
        match fs.kind(&item.backup) {
            Ok(SwitchEntryKind::File) => {}
            Ok(other) => {
                problems.push(format!(
                    "备份 {} 不是普通文件（{other:?}）",
                    item.backup.display()
                ));
            }
            Err(err) => {
                problems.push(format!(
                    "读取旧版备份 {} 失败：{err}",
                    item.backup.display()
                ));
            }
        }
    }
    if !problems.is_empty() {
        return Err(problems);
    }

    // 只有事务逐项写下的完整备份全部通过预检，才开始触碰安装位置。
    for item in items.iter().rev() {
        let attempt = (|| -> Result<(), String> {
            let parent = item
                .target
                .parent()
                .ok_or_else(|| format!("目标 {} 没有父目录", item.target.display()))?;
            fs.create_dir(parent)
                .or_else(|err| {
                    if err.kind() == std::io::ErrorKind::AlreadyExists {
                        Ok(())
                    } else {
                        Err(err)
                    }
                })
                .map_err(|err| format!("准备目标目录 {} 失败：{err}", parent.display()))?;
            let temp = switch::unique_sibling_path(
                fs,
                parent,
                switch::SWITCH_TEMP_FILE_PREFIX,
                &state.transaction_id,
            )?;
            fs.copy_file(&item.backup, &temp).map_err(|err| {
                format!(
                    "复制旧版备份 {} 到 {} 失败：{err}",
                    item.backup.display(),
                    temp.display()
                )
            })?;
            if let Err(err) = fs.rename(&temp, &item.target) {
                let _ = fs.remove_file(&temp);
                return Err(format!(
                    "原子恢复旧版目标 {} 失败：{err}",
                    item.target.display()
                ));
            }
            fs.sync_dir(parent)
                .map_err(|err| format!("同步恢复目标目录 {} 失败：{err}", parent.display()))?;
            Ok(())
        })();
        match attempt {
            Ok(()) => {
                if let Err(err) = tx::append_switch_step(
                    txdir,
                    tx::SwitchStepKind::Note,
                    item.target.to_string_lossy().into_owned(),
                    None,
                    Some(item.backup.to_string_lossy().into_owned()),
                    format!("首次启动健康失败，已从完整旧版备份恢复 {}", item.rel),
                ) {
                    problems.push(format!(
                        "已恢复 {}，但记录恢复日志失败：{err}",
                        item.target.display()
                    ));
                }
            }
            Err(err) => problems.push(err),
        }
    }
    if problems.is_empty() {
        Ok(())
    } else {
        Err(problems)
    }
}

fn restore_macos_with(
    fs: &dyn SwitchFs,
    state: &TransactionState,
    txdir: &Path,
) -> Result<(Vec<String>, Vec<String>), Vec<String>> {
    let mut warnings = Vec::new();
    let root = PathBuf::from(&state.install_root);
    let parent = root
        .parent()
        .ok_or_else(|| vec![format!("安装根 {} 没有父目录", root.display())])?
        .to_path_buf();
    let backup_app = tx::backup_dir(txdir).join(delivery::MACOS_APP_BUNDLE_NAME);
    let expectation = match InstallExpectation::for_platform(
        &state.launch_context.platform,
        &state.launch_context.current_version,
    ) {
        Ok(value) => value,
        Err(err) => return Err(vec![format!("旧版安装约束无效：{err}")]),
    };
    if let Err(err) = verify_backup(&backup_app, &expectation, "旧版应用包备份") {
        return Err(vec![err]);
    }
    let stage_parent = switch::unique_sibling_path(
        fs,
        &parent,
        ".dsh-web-launcher-recovery-",
        &state.transaction_id,
    )
    .map_err(|err| vec![err])?;
    let stage_app = stage_parent.join(delivery::MACOS_APP_BUNDLE_NAME);
    if let Err(err) = (|| -> Result<(), String> {
        fs.create_dir(&stage_parent)
            .map_err(|e| format!("创建恢复暂存目录 {} 失败：{e}", stage_parent.display()))?;
        fs.create_dir(&stage_app)
            .map_err(|e| format!("创建旧版暂存应用 {} 失败：{e}", stage_app.display()))?;
        switch::copy_dir_contents(fs, &backup_app, &stage_app)?;
        verify_backup(&stage_app, &expectation, "暂存旧版应用")?;
        fs.sync_dir(&stage_parent)
            .map_err(|e| format!("同步恢复暂存目录失败：{e}"))?;
        Ok(())
    })() {
        let _ = fs.remove_dir_all(&stage_parent);
        return Err(vec![err]);
    }

    let failed_new = match switch::unique_sibling_path(
        fs,
        &parent,
        switch::SWITCH_BUNDLE_FAILED_PREFIX,
        &state.transaction_id,
    ) {
        Ok(path) => path,
        Err(err) => {
            let _ = fs.remove_dir_all(&stage_parent);
            return Err(vec![err]);
        }
    };
    if let Err(err) = fs.rename(&root, &failed_new) {
        let _ = fs.remove_dir_all(&stage_parent);
        return Err(vec![format!(
            "隔离未通过首次启动的新版 {} 失败：{err}",
            root.display()
        )]);
    }
    if let Err(err) = fs.rename(&stage_app, &root) {
        let mut problems = vec![format!("放回旧版应用 {} 失败：{err}", root.display())];
        // 不留下一个缺少安装根的半成品：尝试把未通过健康的新版原位放回，明确报告结果。
        match fs.rename(&failed_new, &root) {
            Ok(()) => {
                problems.push("已把未通过健康检查的新版放回原位；旧版完整备份仍保留".to_string())
            }
            Err(back_err) => problems.push(format!(
                "放回未通过健康检查的新版也失败：{back_err}；新版隔离在 {}，旧版完整备份仍在 {}",
                failed_new.display(),
                backup_app.display()
            )),
        }
        let _ = fs.remove_dir_all(&stage_parent);
        return Err(problems);
    }
    if let Err(err) = fs.sync_dir(&parent) {
        warnings.push(format!("旧版已放回原位，但同步安装父目录失败：{err}"));
    }
    if let Err(err) = fs.remove_dir_all(&failed_new) {
        warnings.push(format!(
            "旧版已恢复，但清理隔离的新版 {} 失败：{err}",
            failed_new.display()
        ));
    }
    if let Err(err) = fs.remove_dir_all(&stage_parent) {
        warnings.push(format!(
            "清理恢复暂存目录 {} 失败：{err}",
            stage_parent.display()
        ));
    }
    if let Err(err) = verify_backup(&root, &expectation, "已恢复的旧版应用") {
        return Err(vec![err]);
    }
    let _ = tx::append_switch_step(
        txdir,
        tx::SwitchStepKind::Note,
        state.install_root.clone(),
        None,
        Some(backup_app.to_string_lossy().into_owned()),
        "首次启动健康失败，已从完整旧版应用备份恢复安装根",
    );
    Ok((warnings, Vec::new()))
}

/// 在已持久记录 rolling-back/health-failed 后，严格从完整备份恢复旧安装。
/// 成功仅表示文件与结果已持久恢复，不代表进程已启动；启动旧版本由调用者继续。
pub fn rollback_after_health_failure(
    config_path: &Path,
    txdir: &Path,
) -> Result<RecoveryReceipt, String> {
    rollback_after_health_failure_with(config_path, txdir, &StdSwitchFs::new())
}

pub fn rollback_after_health_failure_with(
    config_path: &Path,
    txdir: &Path,
    fs: &dyn SwitchFs,
) -> Result<RecoveryReceipt, String> {
    let state = bound_state(config_path, txdir)?;
    if state.phase.is_terminal() {
        if state.phase == TransactionPhase::RolledBackHealthFailed {
            recovered_terminal_phase(&state)?;
            return Ok(receipt(&state, RecoveryStatus::AlreadyTerminal, Vec::new()));
        }
        return Err(format!(
            "事务 {} 已处于终态 {}，不能按首次启动健康失败再次回滚",
            state.transaction_id,
            state.phase.as_str()
        ));
    }
    ensure_recovery_terminal_allowed(&state)?;
    let mut state = if state.phase == TransactionPhase::RollingBack {
        state
    } else {
        tx::advance_transaction_phase(
            txdir,
            TransactionPhase::RollingBack,
            Some(RollbackReason::HealthFailed),
            None,
            state.supervisor.clone(),
        )?
    };
    audit(
        txdir,
        "首次启动健康检查失败：开始仅恢复事务备份中的旧安装；不发送任何进程终止信号",
    );
    let mut warnings = Vec::new();
    let mut problems = Vec::new();
    let platform = state.launch_context.platform.as_str();
    if platform.starts_with("macos-") {
        match restore_macos_with(fs, &state, txdir) {
            Ok((w, _)) => warnings.extend(w),
            Err(mut errors) => problems.append(&mut errors),
        }
    } else if platform == "windows-x64" {
        match restore_shared_with(fs, &state, txdir) {
            Ok(()) => {}
            Err(mut errors) => problems.append(&mut errors),
        }
    } else {
        problems.push(format!(
            "事务记录的安装平台 {platform} 不支持健康失败后的文件恢复"
        ));
    }

    if problems.is_empty() && platform == "windows-x64" {
        let expectation =
            InstallExpectation::for_platform(platform, &state.launch_context.current_version)
                .map_err(|err| format!("旧版安装约束无效：{err}"))?;
        let root = PathBuf::from(&state.install_root);
        if let Err(err) = verify_backup(&root, &expectation, "已恢复的旧版共享安装") {
            problems.push(err);
        }
    }

    if problems.is_empty() {
        let message = format!(
            "首次启动健康检查失败：已恢复旧版 {}，未保留新版为当前安装。{}",
            state.launch_context.current_version,
            if warnings.is_empty() {
                String::new()
            } else {
                format!("清理告警：{}", warnings.join("；"))
            }
        );
        state = tx::advance_transaction_phase(
            txdir,
            TransactionPhase::RolledBackHealthFailed,
            Some(RollbackReason::HealthFailed),
            Some(make_result(
                TransactionOutcome::FirstStartFailedRolledBack,
                clean_text(&message, 1800),
            )),
            state.supervisor.clone(),
        )?;
        audit(
            txdir,
            "首次启动失败回滚完成：旧安装文件与 rolled-back-health-failed 结果已持久化；仍需启动恢复的旧版",
        );
        Ok(receipt(&state, RecoveryStatus::RolledBack, warnings))
    } else {
        let detail = problems.join("；");
        let message = format!("首次启动健康检查失败，且旧安装恢复未完成：{detail}");
        state = tx::advance_transaction_phase(
            txdir,
            TransactionPhase::RollbackFailed,
            Some(RollbackReason::HealthFailed),
            Some(make_result(
                TransactionOutcome::RollbackFailed,
                clean_text(&message, 1800),
            )),
            state.supervisor.clone(),
        )?;
        audit(
            txdir,
            &format!(
                "首次启动失败且回滚未完成，已持久记录 rollback-failed，完整备份必须保留：{detail}"
            ),
        );
        warnings.push(detail);
        Ok(receipt(&state, RecoveryStatus::RollbackFailed, warnings))
    }
}

/// 提交前中止并回读持久结果；目录尚未创建表示旧安装未开始事务（无结果可覆盖）。
/// 仅在能证明提交前失败时写 aborted；其它阶段或损坏返回错误，由调用者保留原结果。
pub fn persist_precommit_abort_if_present(
    config_path: &Path,
    transaction_id: &str,
    reason: &str,
) -> Result<Option<PersistedUpdateResult>, String> {
    let txdir = tx::transaction_dir(config_path, transaction_id)?;
    if !txdir.exists() {
        return Ok(None);
    }
    let receipt = abort_before_commit(config_path, &txdir, reason)?;
    let state = bound_state(config_path, &txdir)?;
    if receipt.status == RecoveryStatus::Aborted
        || receipt.status == RecoveryStatus::AlreadyTerminal
    {
        Ok(PersistedUpdateResult::from_state(&state))
    } else {
        Ok(None)
    }
}

/// 只读扫描事务目录，恢复最近一次已持久终态结果供重启后的界面显示。
/// 损坏或未知事务不会被悄悄忽略，而是作为告警返回且不伪装成成功/失败结果。
pub fn latest_persisted_result(
    config_path: &Path,
) -> Result<(Option<PersistedUpdateResult>, Vec<String>), String> {
    let root = tx::transactions_root(config_path);
    let entries = match fs::read_dir(&root) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok((None, Vec::new())),
        Err(err) => return Err(format!("读取更新事务目录 {} 失败：{err}", root.display())),
    };
    let mut warnings = Vec::new();
    let mut latest: Option<PersistedUpdateResult> = None;
    for entry in entries {
        let entry = match entry {
            Ok(value) => value,
            Err(err) => {
                warnings.push(format!("遍历更新事务目录失败：{err}"));
                continue;
            }
        };
        let name = entry.file_name();
        let Some(id) = name.to_str() else {
            warnings.push("更新事务目录含非 UTF-8 条目".to_string());
            continue;
        };
        if tx::validate_transaction_id(id).is_err() {
            continue;
        }
        let txdir = entry.path();
        if !txdir.is_dir() {
            warnings.push(format!("事务条目 {id} 不是目录，已跳过"));
            continue;
        }
        let view = match tx::load_transaction(&txdir) {
            Ok(view) => view,
            Err(err) => {
                warnings.push(format!("读取历史事务 {id} 失败：{err}"));
                continue;
            }
        };
        if view.is_unknown() {
            warnings.push(format!("历史事务 {id} 状态不完整，拒绝展示其更新结果"));
            continue;
        }
        let Some(state) = view.state.as_ref() else {
            warnings.push(format!("历史事务 {id} 缺少状态"));
            continue;
        };
        if state.transaction_id != id {
            warnings.push(format!("历史事务目录 {id} 与内部事务标识不一致，已跳过"));
            continue;
        }
        if let Err(err) = state.validate() {
            warnings.push(format!("历史事务 {id} 状态校验失败：{err}"));
            continue;
        }
        let candidate = if state.phase.is_terminal() {
            PersistedUpdateResult::from_state(state)
        } else {
            None
        };
        let Some(candidate) = candidate else {
            if state.phase.is_terminal() {
                warnings.push(format!("历史终态事务 {id} 缺少持久结果"));
            }
            continue;
        };
        let replace = match &latest {
            None => true,
            Some(old) => {
                (
                    candidate.at.as_str(),
                    state.updated_at.as_str(),
                    candidate.transaction_id.as_str(),
                ) > (
                    old.at.as_str(),
                    state.updated_at.as_str(),
                    old.transaction_id.as_str(),
                )
            }
        };
        if replace {
            latest = Some(candidate);
        }
    }
    Ok((latest, warnings))
}

/// 回滚终态确实是旧版恢复结果（不是更新成功，也不是尚未完成的阶段）。
fn recovered_terminal_phase(state: &TransactionState) -> Result<(), String> {
    let result = state
        .result
        .as_ref()
        .ok_or_else(|| "已回滚事务缺少持久结果".to_string())?;
    let matches = match state.phase {
        TransactionPhase::RolledBackSwitchFailed => {
            result.outcome == TransactionOutcome::ReplacementFailedRolledBack
        }
        TransactionPhase::RolledBackHealthFailed => {
            result.outcome == TransactionOutcome::FirstStartFailedRolledBack
        }
        _ => false,
    };
    if matches {
        Ok(())
    } else {
        Err(format!(
            "事务 {} 的终态 {} / {} 不是完整回滚，拒绝启动旧版本",
            state.transaction_id,
            state.phase.as_str(),
            result.outcome.as_str()
        ))
    }
}

fn recovery_launch_marker(config_path: &Path, state: &TransactionState) -> Result<(), String> {
    match boot::load_update_restart_marker(config_path)? {
        Some(marker)
            if marker.transaction_id == state.transaction_id
                && marker.target_version == state.version =>
        {
            Ok(())
        }
        Some(marker) => Err(format!(
            "已有其它更新的重启标记（事务 {}，目标 {}）；不覆盖它来启动恢复的旧版本",
            marker.transaction_id, marker.target_version
        )),
        None => boot::save_update_restart_marker(
            config_path,
            &boot::new_update_restart_marker(&state.transaction_id, &state.version)?,
        ),
    }
}

/// 领取启动权的文件先保留占位；结果回填必须从文件起点覆盖，不能只截断后沿用旧游标。
fn rewrite_recovery_claim(claim: &mut fs::File, text: &str) -> std::io::Result<()> {
    claim.set_len(0)?;
    claim.seek(SeekFrom::Start(0))?;
    claim.write_all(text.as_bytes())?;
    claim.sync_all()
}

fn recovered_launcher_command(program: &Path, args: &[String], config_path: &Path) -> Command {
    let mut command = Command::new(program);
    command
        .args(args)
        .env("DSH_LAUNCHER_CONFIG", config_path)
        .env_remove(health::INTERNAL_SUPERVISED_TX_ENV)
        .env_remove(health::INTERNAL_HEALTH_FD_ENV)
        // 监督者入口环境只属于当前监督者；恢复的旧版必须是正常 launcher，不能再次进入角色分支。
        .env_remove(crate::update::supervisor::INTERNAL_SUPERVISOR_ENV)
        .env_remove(crate::update::supervisor::INTERNAL_SUPERVISOR_ID_ENV)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    command
}

/// 启动从完整备份恢复的旧版；返回新进程 pid，不等待也不终止它。
/// 重启标记供旧版按更新交接逻辑接管仍在运行的 dsh；同一事务只允许一次启动尝试，
/// 包括失败尝试在内（保留诊断，不在监督者内形成启动循环）。手动重启仍可走旧版交接。
pub fn launch_recovered_launcher(config_path: &Path, txdir: &Path) -> Result<u32, String> {
    launch_recovered_launcher_with(config_path, txdir, |program, args, config_path| {
        let mut command = recovered_launcher_command(program, args, config_path);
        let child = platform::spawn_detached_supervisor(&mut command)
            .map_err(|err| format!("启动恢复的旧版 {} 失败：{err}", program.display()))?;
        Ok(child.id())
    })
}

/// 可注入的启动入口仅供隔离测试替换进程创建；其前的所有磁盘/事务校验与生产一致。
pub fn launch_recovered_launcher_with<F>(
    config_path: &Path,
    txdir: &Path,
    spawn: F,
) -> Result<u32, String>
where
    F: FnOnce(&Path, &[String], &Path) -> Result<u32, String>,
{
    let state = bound_state(config_path, txdir)?;
    recovered_terminal_phase(&state)?;
    let platform = state.launch_context.platform.as_str();
    let entry = delivery::entrypoint_for_platform(platform)
        .ok_or_else(|| format!("不支持的恢复平台 {platform}"))?;
    let expectation =
        InstallExpectation::for_platform(platform, &state.launch_context.current_version)?;
    let install_root = PathBuf::from(&state.install_root);
    verify_backup(&install_root, &expectation, "恢复的旧版安装")?;
    let program = install_root.join(entry);
    if !program.is_file() {
        return Err(format!("恢复的旧版入口 {} 不是普通文件", program.display()));
    }

    // 先确保手动重启也可接管 dsh，再领取唯一一次自动启动权。
    recovery_launch_marker(config_path, &state)?;
    let claim_path = txdir.join("recovery-relaunch.claimed");
    let mut claim = match OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&claim_path)
    {
        Ok(file) => file,
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
            return Err(format!(
                "事务 {} 已尝试过恢复启动，本次不重复启动",
                state.transaction_id
            ));
        }
        Err(err) => {
            return Err(format!(
                "创建恢复启动凭据 {} 失败：{err}",
                claim_path.display()
            ));
        }
    };
    claim
        .write_all(b"starting\n")
        .and_then(|_| claim.sync_all())
        .map_err(|err| format!("写入恢复启动凭据失败：{err}"))?;
    audit(
        txdir,
        &format!(
            "开始唯一一次启动恢复的旧版本 {}：{}",
            state.launch_context.current_version,
            program.display()
        ),
    );
    match spawn(&program, &state.launch_context.args, config_path) {
        Ok(pid) if pid > 0 => {
            let written = rewrite_recovery_claim(&mut claim, &format!("pid={pid}\n"));
            audit(
                txdir,
                &format!(
                    "已启动恢复的旧版本 {}，pid={pid}；旧版需按更新交接接管 dsh",
                    state.launch_context.current_version
                ),
            );
            if let Err(err) = written {
                audit(
                    txdir,
                    &format!(
                        "恢复启动已发生，但启动凭据回填 pid 失败（保留已领取凭据，不重试启动）：{err}"
                    ),
                );
            }
            Ok(pid)
        }
        Ok(_) => {
            audit(
                txdir,
                "恢复启动返回了无效 pid=0；已消耗本次启动机会，不循环重试",
            );
            Err("恢复启动返回无效 pid=0；已保留诊断，不循环重试".to_string())
        }
        Err(err) => {
            if let Err(claim_err) =
                rewrite_recovery_claim(&mut claim, &format!("spawn failed: {err}\n"))
            {
                audit(
                    txdir,
                    &format!(
                        "恢复启动失败，且启动凭据回填诊断失败（凭据仍占用，不重试启动）：{claim_err}"
                    ),
                );
            }
            audit(
                txdir,
                &format!("启动恢复的旧版本失败（不再自动重试）：{err}"),
            );
            Err(err)
        }
    }
}
