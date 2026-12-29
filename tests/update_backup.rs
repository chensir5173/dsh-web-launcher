#![cfg(unix)]
#![allow(dead_code)]
//! CR-23：成功备份索引轮换与失败保护（tests/update_backup.rs）。
//!
//! 约定（与 src/update/backup.rs 一致）：
//! - 备份索引：`<config_dir>/updater/backup-index.json`（schemaVersion = 1，camelCase）。
//! - 上一版完整备份：`<config_dir>/updater/previous-version/install-root`。
//! - 事务备份区 `transactions/<id>/backup/` 是旧版安装根的完整镜像；也接受其下唯一
//!   一个含可启动入口的子目录（见 `promote_snapshot_layout_accepts_unique_nested_and_rejects_invalid`）。
//! - 只有 Committed + Success、状态/变化日志一致的事务才允许轮换；其余一律拒绝且不改动
//!   既有备份与索引。

#[path = "support/mod.rs"]
mod support;

use dsh_web_launcher::retention::config_dir;
use dsh_web_launcher::update::backup::{
    self, AtomicBackupIndexWriter, BackupIndex, BackupIndexWriter, IndexWriteResult, PromoteOutcome,
};
use dsh_web_launcher::update::delivery::entrypoint_for_platform;
use dsh_web_launcher::update::transaction as tx;
use serde_json::{Value, json};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;
use support::TestDir;

// ---------------------------------------------------------------------------
// 夹具与辅助函数
// ---------------------------------------------------------------------------

type TreeEntry = (String, u8, u32, Vec<u8>);

#[derive(Clone, Debug, PartialEq, Eq)]
struct BackupSnapshot {
    index: Option<Vec<u8>>,
    backup_tree: Vec<TreeEntry>,
    prev_entries: Vec<String>,
}

fn config_path(temp: &TestDir) -> PathBuf {
    temp.join("config.json")
}

fn test_platform() -> &'static str {
    if cfg!(target_os = "macos") {
        if cfg!(target_arch = "aarch64") {
            "macos-arm64"
        } else {
            "macos-x64"
        }
    } else {
        // 非 macOS Unix 主机继续使用受支持的平台标识（入口路径相同）。
        "macos-arm64"
    }
}

fn entrypoint_rel(platform: &str) -> &'static str {
    entrypoint_for_platform(platform).expect("测试平台必须有规范入口")
}

fn create_tx(
    temp: &TestDir,
    transaction_id: &str,
    old_version: &str,
    new_version: &str,
) -> PathBuf {
    let config = config_path(temp);
    let platform = test_platform();
    let entry = entrypoint_rel(platform);
    let install_root = temp.join("install-root");
    let executable = install_root.join(entry).to_string_lossy().into_owned();
    let spec = tx::TransactionSpec {
        transaction_id: Some(transaction_id.to_string()),
        version: new_version.to_string(),
        install_root: install_root.to_string_lossy().into_owned(),
        managed_paths: vec![tx::TransactionPath::new(
            executable.clone(),
            format!("unpacked/{entry}"),
            format!("backup/{entry}"),
        )],
        launch_context: tx::LaunchContext {
            executable,
            args: vec!["serve".to_string()],
            config_path: config.to_string_lossy().into_owned(),
            platform: platform.to_string(),
            current_version: old_version.to_string(),
            pid: std::process::id(),
            started_at: "2026-12-26T01:00:00Z".to_string(),
        },
    };
    tx::begin_transaction(&config, &spec).expect("begin_transaction");
    tx::transaction_dir(&config, transaction_id).expect("事务目录")
}

/// 在 root 写入一份完整旧版安装根夹具：可执行入口脚本 + 受管标识文件 + README。
/// 参数 root 可以是事务 backup/ 本身（完整镜像）或其下某个子目录。
fn write_snapshot(root: &Path, version: &str) {
    let entry = entrypoint_rel(test_platform());
    let entry_path = root.join(entry);
    fs::create_dir_all(entry_path.parent().expect("入口父目录"))
        .unwrap_or_else(|err| panic!("创建入口目录失败：{err}"));
    fs::write(
        &entry_path,
        format!("#!/bin/sh\nprintf '%s\\n' 'old-{version}'\n"),
    )
    .expect("写入入口脚本");
    fs::set_permissions(&entry_path, fs::Permissions::from_mode(0o755)).expect("入口执行位");
    let marker = root.join("Contents/Resources/launcher-install.json");
    fs::create_dir_all(marker.parent().expect("标识父目录")).expect("创建标识目录");
    fs::write(
        &marker,
        format!("{{{{\"version\":\"{version}\",\"entrypoint\":\"{entry}\"}}}}\n"),
    )
    .expect("写入标识文件");
    fs::write(
        root.join("README.txt"),
        format!("DSH Web Launcher {version} 旧版备份夹具\n"),
    )
    .expect("写入 README");
}

fn result_for(outcome: tx::TransactionOutcome) -> tx::TransactionResult {
    tx::TransactionResult {
        outcome,
        message: "CR-23 测试事务结果".to_string(),
        at: "2026-12-26T01:06:00Z".to_string(),
    }
}

fn advance(
    dir: &Path,
    phase: tx::TransactionPhase,
    rollback_reason: Option<tx::RollbackReason>,
    outcome: Option<tx::TransactionOutcome>,
) -> tx::TransactionState {
    tx::advance_transaction_phase(dir, phase, rollback_reason, outcome.map(result_for), None)
        .unwrap_or_else(|err| panic!("推进阶段 {} 失败：{err}", phase.as_str()))
}

fn advance_plain(dir: &Path, phase: tx::TransactionPhase) {
    advance(dir, phase, None, None);
}

fn advance_until_switching(dir: &Path) {
    for phase in [
        tx::TransactionPhase::Downloading,
        tx::TransactionPhase::Verifying,
        tx::TransactionPhase::Unpacked,
        tx::TransactionPhase::HandoffPrepared,
        tx::TransactionPhase::CommitPending,
        tx::TransactionPhase::Switching,
    ] {
        advance_plain(dir, phase);
    }
}

fn drive_to_health_checking(dir: &Path) {
    advance_until_switching(dir);
    advance_plain(dir, tx::TransactionPhase::Switched);
    advance_plain(dir, tx::TransactionPhase::HealthChecking);
}

fn commit_success(dir: &Path) {
    drive_to_health_checking(dir);
    let state = advance(
        dir,
        tx::TransactionPhase::Committed,
        None,
        Some(tx::TransactionOutcome::Success),
    );
    assert_eq!(state.phase, tx::TransactionPhase::Committed);
}

fn finish_aborted(dir: &Path) {
    let state = advance(
        dir,
        tx::TransactionPhase::Aborted,
        None,
        Some(tx::TransactionOutcome::Aborted),
    );
    assert_eq!(state.phase, tx::TransactionPhase::Aborted);
}

fn finish_rolled_back_switch_failed(dir: &Path) {
    advance_until_switching(dir);
    advance(
        dir,
        tx::TransactionPhase::RollingBack,
        Some(tx::RollbackReason::SwitchFailed),
        None,
    );
    advance(
        dir,
        tx::TransactionPhase::RolledBackSwitchFailed,
        Some(tx::RollbackReason::SwitchFailed),
        Some(tx::TransactionOutcome::ReplacementFailedRolledBack),
    );
}

fn finish_rolled_back_health_failed(dir: &Path) {
    drive_to_health_checking(dir);
    advance(
        dir,
        tx::TransactionPhase::RollingBack,
        Some(tx::RollbackReason::HealthFailed),
        None,
    );
    advance(
        dir,
        tx::TransactionPhase::RolledBackHealthFailed,
        Some(tx::RollbackReason::HealthFailed),
        Some(tx::TransactionOutcome::FirstStartFailedRolledBack),
    );
}

fn finish_rollback_failed(dir: &Path) {
    advance_until_switching(dir);
    advance(
        dir,
        tx::TransactionPhase::RollingBack,
        Some(tx::RollbackReason::SwitchFailed),
        None,
    );
    advance(
        dir,
        tx::TransactionPhase::RollbackFailed,
        Some(tx::RollbackReason::SwitchFailed),
        Some(tx::TransactionOutcome::RollbackFailed),
    );
}

fn tree_snapshot(root: &Path) -> Vec<TreeEntry> {
    fn walk(root: &Path, current: &Path, out: &mut Vec<TreeEntry>) {
        let mut paths: Vec<PathBuf> = fs::read_dir(current)
            .unwrap_or_else(|err| panic!("读取目录 {} 失败：{err}", current.display()))
            .map(|entry| entry.expect("目录项").path())
            .collect();
        paths.sort();
        for path in paths {
            let rel = path
                .strip_prefix(root)
                .expect("相对路径")
                .to_string_lossy()
                .into_owned();
            let meta = fs::symlink_metadata(&path).expect("读取元数据");
            let mode = meta.permissions().mode() & 0o777;
            let file_type = meta.file_type();
            if file_type.is_dir() {
                out.push((format!("{rel}/"), 0, mode, Vec::new()));
                walk(root, &path, out);
            } else if file_type.is_file() {
                out.push((rel, 1, mode, fs::read(&path).expect("读取文件内容")));
            } else if file_type.is_symlink() {
                let target = fs::read_link(&path).expect("读取符号链接");
                out.push((
                    rel,
                    2,
                    0,
                    target.to_string_lossy().into_owned().into_bytes(),
                ));
            } else {
                panic!("不支持的条目类型：{}", path.display());
            }
        }
    }
    if !root.exists() {
        return Vec::new();
    }
    let mut out = Vec::new();
    walk(root, root, &mut out);
    out
}

fn previous_entries(config: &Path) -> Vec<String> {
    let root = backup::previous_version_root(config);
    let mut names: Vec<String> = match fs::read_dir(&root) {
        Ok(entries) => entries
            .map(|entry| {
                entry
                    .expect("目录项")
                    .file_name()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect(),
        Err(_) => Vec::new(),
    };
    names.sort();
    names
}

fn backup_snapshot(config: &Path) -> BackupSnapshot {
    let index_path = backup::backup_index_path(config);
    let backup_root = backup::previous_install_root(config);
    BackupSnapshot {
        index: fs::read(&index_path).ok(),
        backup_tree: if backup_root.is_dir() {
            tree_snapshot(&backup_root)
        } else {
            Vec::new()
        },
        prev_entries: previous_entries(config),
    }
}

fn run_backup_entry(entry: &Path) -> String {
    let output = Command::new(entry)
        .output()
        .unwrap_or_else(|err| panic!("启动旧版入口 {} 失败：{err}", entry.display()));
    assert!(
        output.status.success(),
        "旧版入口 {} 退出失败：stderr={}",
        entry.display(),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout)
        .expect("stdout UTF-8")
        .trim()
        .to_string()
}

#[derive(Default)]
struct FailingWriter {
    calls: Mutex<Vec<(PathBuf, BackupIndex)>>,
}

impl FailingWriter {
    fn calls(&self) -> std::sync::MutexGuard<'_, Vec<(PathBuf, BackupIndex)>> {
        self.calls.lock().expect("失败写入器锁")
    }
}

impl BackupIndexWriter for FailingWriter {
    fn write_index(
        &self,
        destination: &Path,
        index: &BackupIndex,
    ) -> Result<IndexWriteResult, String> {
        self.calls
            .lock()
            .expect("失败写入器锁")
            .push((destination.to_path_buf(), index.clone()));
        Err("注入：备份索引写入失败".to_string())
    }
}

#[derive(Default)]
struct WarningWriter {
    inner: AtomicBackupIndexWriter,
}

impl BackupIndexWriter for WarningWriter {
    fn write_index(
        &self,
        destination: &Path,
        index: &BackupIndex,
    ) -> Result<IndexWriteResult, String> {
        match self.inner.write_index(destination, index)? {
            IndexWriteResult::Written | IndexWriteResult::WrittenWithWarning(_) => Ok(
                IndexWriteResult::WrittenWithWarning("注入：父目录同步告警".to_string()),
            ),
        }
    }
}

// ---------------------------------------------------------------------------
// 1. 路径与初始状态
// ---------------------------------------------------------------------------

#[test]
fn index_paths_and_initial_state_follow_updater_root() {
    let temp = TestDir::new("backup-paths");
    let config = config_path(&temp);
    assert_eq!(
        backup::backup_index_path(&config),
        temp.path().join("updater").join("backup-index.json")
    );
    assert_eq!(
        backup::backup_index_path(&config),
        config_dir(&config)
            .join("updater")
            .join("backup-index.json")
    );
    assert_eq!(
        backup::previous_version_root(&config),
        temp.path().join("updater").join("previous-version")
    );
    assert_eq!(
        backup::previous_install_root(&config),
        temp.path()
            .join("updater")
            .join("previous-version")
            .join("install-root")
    );
    assert_eq!(
        backup::load_backup_index(&config).expect("读取空索引"),
        None
    );
    assert_eq!(
        backup_snapshot(&config),
        BackupSnapshot {
            index: None,
            backup_tree: Vec::new(),
            prev_entries: Vec::new(),
        }
    );
    assert!(!backup::backup_index_path(&config).exists());
    assert!(!backup::previous_version_root(&config).exists());
}

// ---------------------------------------------------------------------------
// 2. 健康提交成功 → schemaVersion=1 索引 + 完整可启动备份
// ---------------------------------------------------------------------------

#[test]
fn promote_committed_success_writes_schema_one_index_and_complete_backup() {
    let temp = TestDir::new("backup-promote-success");
    let config = config_path(&temp);
    let id = "upd-cr23-success";
    let dir = create_tx(&temp, id, "1.0.0", "0.2.0");
    let source = tx::backup_dir(&dir);
    write_snapshot(&source, "1.0.0");
    commit_success(&dir);

    let outcome = backup::promote_successful_backup(&config, &dir).expect("首次成功轮换");
    let record = match &outcome {
        PromoteOutcome::Promoted { record, warning } => {
            assert!(warning.is_none(), "warning={warning:?}");
            record.clone()
        }
        other => panic!("应返回 Promoted，实际：{other:?}"),
    };
    assert_eq!(record.version, "1.0.0");
    assert_eq!(record.source_transaction_id, id);
    assert_eq!(
        record.install_root,
        temp.join("install-root").to_string_lossy().into_owned()
    );
    assert_eq!(
        record.backup_root,
        backup::previous_install_root(&config)
            .to_string_lossy()
            .into_owned()
    );
    assert_eq!(record.entrypoint, entrypoint_rel(test_platform()));
    assert_eq!(record.platform, test_platform());
    assert_eq!(record.promoted_at.len(), 20);
    assert!(record.promoted_at.ends_with('Z'));

    let loaded = backup::load_backup_index(&config)
        .expect("读取索引")
        .expect("索引应存在");
    assert_eq!(loaded.schema_version, backup::BACKUP_INDEX_SCHEMA_VERSION);
    assert_eq!(loaded.schema_version, 1);
    assert_eq!(loaded.previous, record);
    assert_eq!(
        loaded.previous.entrypoint_path(),
        backup::previous_install_root(&config).join(&record.entrypoint)
    );
    backup::verify_backup_available(&loaded.previous).expect("备份入口应可启动");
    assert_eq!(
        tree_snapshot(&backup::previous_install_root(&config)),
        tree_snapshot(&source)
    );
    assert_eq!(previous_entries(&config), vec!["install-root".to_string()]);
    assert_eq!(
        run_backup_entry(&loaded.previous.entrypoint_path()),
        "old-1.0.0"
    );

    // 原始索引 JSON：schemaVersion=1、camelCase 字段、无额外字段、无未知字段。
    let raw = fs::read(backup::backup_index_path(&config)).expect("读取索引文件");
    let value: Value = serde_json::from_slice(&raw).expect("索引 JSON");
    let object = value.as_object().expect("索引对象");
    let mut keys: Vec<&str> = object.keys().map(String::as_str).collect();
    keys.sort();
    assert_eq!(keys, vec!["previous", "schemaVersion"]);
    assert_eq!(object["schemaVersion"].as_u64(), Some(1));
    let previous = object["previous"].as_object().expect("previous 对象");
    let mut previous_keys: Vec<&str> = previous.keys().map(String::as_str).collect();
    previous_keys.sort();
    assert_eq!(
        previous_keys,
        vec![
            "backupRoot",
            "entrypoint",
            "installRoot",
            "platform",
            "promotedAt",
            "sourceTransactionId",
            "version",
        ]
    );
    assert_eq!(previous["version"].as_str(), Some("1.0.0"));
    assert_eq!(previous["sourceTransactionId"].as_str(), Some(id));
    assert_eq!(
        previous["installRoot"].as_str(),
        Some(record.install_root.as_str())
    );
    assert_eq!(
        previous["backupRoot"].as_str(),
        Some(record.backup_root.as_str())
    );
    assert_eq!(
        previous["entrypoint"].as_str(),
        Some(record.entrypoint.as_str())
    );
    assert_eq!(previous["platform"].as_str(), Some(test_platform()));
    assert_eq!(
        previous["promotedAt"].as_str(),
        Some(record.promoted_at.as_str())
    );
}

// ---------------------------------------------------------------------------
// 3. 只有 Committed+Success 才轮换；失败/非终态不触碰既有备份
// ---------------------------------------------------------------------------

#[test]
fn only_committed_success_rotates_and_non_committed_never_touches_backup() {
    let temp = TestDir::new("backup-only-committed");
    let config = config_path(&temp);

    // 尚无备份时，进行中的事务也必须拒绝且不留下任何备份/索引。
    let running_dir = create_tx(&temp, "upd-cr23-running", "1.0.0", "0.2.0");
    write_snapshot(&tx::backup_dir(&running_dir), "1.0.0");
    drive_to_health_checking(&running_dir);
    let err =
        backup::promote_successful_backup(&config, &running_dir).expect_err("非终态事务必须拒绝");
    assert!(err.contains("拒绝轮换备份"), "err={err}");
    assert_eq!(
        backup_snapshot(&config),
        BackupSnapshot {
            index: None,
            backup_tree: Vec::new(),
            prev_entries: Vec::new(),
        }
    );
    assert!(!backup::backup_index_path(&config).exists());
    assert!(!backup::previous_install_root(&config).exists());

    // 建立一份成功备份作为稳定基线。
    let ok_dir = create_tx(&temp, "upd-cr23-base", "1.0.0", "0.2.0");
    write_snapshot(&tx::backup_dir(&ok_dir), "1.0.0");
    commit_success(&ok_dir);
    let first = backup::promote_successful_backup(&config, &ok_dir).expect("基线成功轮换");
    assert!(!first.is_already_promoted());
    let stable = backup_snapshot(&config);

    // 中止：拒绝且不改动。
    let aborted_dir = create_tx(&temp, "upd-cr23-aborted", "1.0.0", "0.2.0");
    write_snapshot(&tx::backup_dir(&aborted_dir), "0.9.0");
    finish_aborted(&aborted_dir);
    let err =
        backup::promote_successful_backup(&config, &aborted_dir).expect_err("中止事务必须拒绝");
    assert!(err.contains("拒绝轮换备份"), "err={err}");
    assert_eq!(backup_snapshot(&config), stable, "中止事务不得替换备份");

    // 替换失败已回滚：拒绝且不改动。
    let switch_failed_dir = create_tx(&temp, "upd-cr23-switch-failed", "1.0.0", "0.2.0");
    write_snapshot(&tx::backup_dir(&switch_failed_dir), "0.8.0");
    finish_rolled_back_switch_failed(&switch_failed_dir);
    let err = backup::promote_successful_backup(&config, &switch_failed_dir)
        .expect_err("替换失败已回滚必须拒绝");
    assert!(err.contains("拒绝轮换备份"), "err={err}");
    assert_eq!(backup_snapshot(&config), stable, "替换失败不得替换备份");

    // 健康失败已回滚：拒绝且不改动。
    let health_failed_dir = create_tx(&temp, "upd-cr23-health-failed", "1.0.0", "0.2.0");
    write_snapshot(&tx::backup_dir(&health_failed_dir), "0.7.0");
    finish_rolled_back_health_failed(&health_failed_dir);
    let err = backup::promote_successful_backup(&config, &health_failed_dir)
        .expect_err("健康失败已回滚必须拒绝");
    assert!(err.contains("拒绝轮换备份"), "err={err}");
    assert_eq!(backup_snapshot(&config), stable, "健康失败不得替换备份");

    // 回滚失败：拒绝且不改动。
    let rollback_failed_dir = create_tx(&temp, "upd-cr23-rollback-failed", "1.0.0", "0.2.0");
    write_snapshot(&tx::backup_dir(&rollback_failed_dir), "0.6.0");
    finish_rollback_failed(&rollback_failed_dir);
    let err = backup::promote_successful_backup(&config, &rollback_failed_dir)
        .expect_err("回滚失败事务必须拒绝");
    assert!(err.contains("拒绝轮换备份"), "err={err}");
    assert_eq!(backup_snapshot(&config), stable, "回滚失败不得替换备份");
}

// ---------------------------------------------------------------------------
// 4. 损坏事务（state.json / changes.log）不替换既有备份
// ---------------------------------------------------------------------------

#[test]
fn corrupt_transaction_state_or_log_never_replaces_existing_backup() {
    let temp = TestDir::new("backup-corrupt-tx");
    let config = config_path(&temp);
    let ok_dir = create_tx(&temp, "upd-cr23-corrupt-base", "1.0.0", "0.2.0");
    write_snapshot(&tx::backup_dir(&ok_dir), "1.0.0");
    commit_success(&ok_dir);
    backup::promote_successful_backup(&config, &ok_dir).expect("基线轮换");
    let stable = backup_snapshot(&config);

    // state.json 损坏：读视图报 state_problem，必须拒绝且不替换备份。
    let bad_state_dir = create_tx(&temp, "upd-cr23-bad-state", "1.0.0", "0.2.0");
    write_snapshot(&tx::backup_dir(&bad_state_dir), "0.7.0");
    commit_success(&bad_state_dir);
    fs::write(tx::state_path(&bad_state_dir), "{ 这不是合法 JSON").expect("破坏 state.json");
    let err = backup::promote_successful_backup(&config, &bad_state_dir)
        .expect_err("state.json 损坏必须拒绝");
    assert!(err.contains("状态文件问题"), "err={err}");
    assert!(err.contains("拒绝轮换备份"), "err={err}");
    assert_eq!(
        backup_snapshot(&config),
        stable,
        "state.json 损坏不得替换备份"
    );

    // changes.log 损坏：日志问题使事务为 Unknown，必须拒绝且不替换备份。
    let bad_log_dir = create_tx(&temp, "upd-cr23-bad-log", "1.0.0", "0.2.0");
    write_snapshot(&tx::backup_dir(&bad_log_dir), "0.6.0");
    commit_success(&bad_log_dir);
    fs::write(tx::changes_log_path(&bad_log_dir), "not-json\n").expect("破坏 changes.log");
    let err = backup::promote_successful_backup(&config, &bad_log_dir)
        .expect_err("changes.log 损坏必须拒绝");
    assert!(err.contains("变化日志问题"), "err={err}");
    assert!(err.contains("拒绝轮换备份"), "err={err}");
    assert_eq!(
        backup_snapshot(&config),
        stable,
        "changes.log 损坏不得替换备份"
    );
}

// ---------------------------------------------------------------------------
// 5. 事务目录删除/不属于本配置根不替换备份与索引
// ---------------------------------------------------------------------------

#[test]
fn deleted_transaction_directory_never_replaces_backup_or_index() {
    let temp = TestDir::new("backup-deleted-tx");
    let config = config_path(&temp);
    let ok_id = "upd-cr23-keep-backup";
    let ok_dir = create_tx(&temp, ok_id, "1.0.0", "0.2.0");
    write_snapshot(&tx::backup_dir(&ok_dir), "1.0.0");
    commit_success(&ok_dir);
    let first = backup::promote_successful_backup(&config, &ok_dir).expect("基线轮换");
    assert!(!first.is_already_promoted());
    let stable = backup_snapshot(&config);

    // 未登记的已提交事务目录被删除后 promote：拒绝且备份/索引不变。
    let pending_dir = create_tx(&temp, "upd-cr23-deleted", "1.0.0", "0.2.0");
    write_snapshot(&tx::backup_dir(&pending_dir), "0.8.0");
    commit_success(&pending_dir);
    fs::remove_dir_all(&pending_dir).expect("删除未登记事务目录");
    let err =
        backup::promote_successful_backup(&config, &pending_dir).expect_err("事务目录删除必须拒绝");
    assert!(err.contains("事务目录不存在"), "err={err}");
    assert_eq!(backup_snapshot(&config), stable, "已删除事务不得替换备份");

    // 已成功登记的事务目录被删除后再次 promote：拒绝，既有备份与索引仍完整可用。
    fs::remove_dir_all(&ok_dir).expect("删除已登记事务目录");
    let err = backup::promote_successful_backup(&config, &ok_dir)
        .expect_err("已登记事务目录删除后再次 promote 必须拒绝");
    assert!(err.contains("事务目录不存在"), "err={err}");
    assert_eq!(backup_snapshot(&config), stable);
    let loaded = backup::load_backup_index(&config)
        .expect("读取索引")
        .expect("索引应存在");
    assert_eq!(loaded.previous.source_transaction_id, ok_id);
    backup::verify_backup_available(&loaded.previous).expect("备份应仍可启动");
    assert_eq!(
        run_backup_entry(&loaded.previous.entrypoint_path()),
        "old-1.0.0"
    );

    // 其它配置根下的事务不能用于本配置的备份轮换。
    let other = TestDir::new("backup-deleted-tx-other");
    let other_dir = create_tx(&other, "upd-cr23-other-root", "1.0.0", "0.2.0");
    write_snapshot(&tx::backup_dir(&other_dir), "0.5.0");
    commit_success(&other_dir);
    let err =
        backup::promote_successful_backup(&config, &other_dir).expect_err("其它配置根事务必须拒绝");
    assert!(err.contains("不属于当前配置的事务根"), "err={err}");
    assert_eq!(backup_snapshot(&config), stable);
}

// ---------------------------------------------------------------------------
// 6. 连续成功只保留最近上一版
// ---------------------------------------------------------------------------

#[test]
fn consecutive_successes_keep_only_most_recent_previous_version() {
    let temp = TestDir::new("backup-consecutive");
    let config = config_path(&temp);

    let ok1 = create_tx(&temp, "upd-cr23-seq1", "1.0.0", "1.1.0");
    let source1 = tx::backup_dir(&ok1);
    write_snapshot(&source1, "1.0.0");
    commit_success(&ok1);
    backup::promote_successful_backup(&config, &ok1).expect("第一次成功轮换");
    let first = backup::load_backup_index(&config)
        .expect("读取")
        .expect("索引");
    assert_eq!(first.previous.version, "1.0.0");
    assert_eq!(first.previous.source_transaction_id, "upd-cr23-seq1");
    assert_eq!(
        first.previous.entrypoint_path(),
        backup::previous_install_root(&config).join(entrypoint_rel(test_platform()))
    );
    assert_eq!(
        run_backup_entry(&first.previous.entrypoint_path()),
        "old-1.0.0"
    );
    assert_eq!(previous_entries(&config), vec!["install-root".to_string()]);

    let ok2 = create_tx(&temp, "upd-cr23-seq2", "1.1.0", "1.2.0");
    let source2 = tx::backup_dir(&ok2);
    write_snapshot(&source2, "1.1.0");
    commit_success(&ok2);
    backup::promote_successful_backup(&config, &ok2).expect("第二次成功轮换");
    let second = backup::load_backup_index(&config)
        .expect("读取")
        .expect("索引");
    assert_eq!(second.previous.version, "1.1.0");
    assert_eq!(second.previous.source_transaction_id, "upd-cr23-seq2");
    assert_eq!(
        run_backup_entry(&second.previous.entrypoint_path()),
        "old-1.1.0"
    );
    assert_eq!(
        tree_snapshot(&backup::previous_install_root(&config)),
        tree_snapshot(&source2)
    );
    assert_ne!(
        tree_snapshot(&backup::previous_install_root(&config)),
        tree_snapshot(&source1),
        "旧备份应已被替换，不应保留两份"
    );
    assert_eq!(previous_entries(&config), vec!["install-root".to_string()]);

    let ok3 = create_tx(&temp, "upd-cr23-seq3", "1.2.0", "2.0.0");
    let source3 = tx::backup_dir(&ok3);
    write_snapshot(&source3, "1.2.0");
    commit_success(&ok3);
    backup::promote_successful_backup(&config, &ok3).expect("第三次成功轮换");
    let third = backup::load_backup_index(&config)
        .expect("读取")
        .expect("索引");
    assert_eq!(third.previous.version, "1.2.0");
    assert_eq!(third.previous.source_transaction_id, "upd-cr23-seq3");
    assert_eq!(
        third.previous.backup_root,
        backup::previous_install_root(&config)
            .to_string_lossy()
            .into_owned()
    );
    assert_eq!(
        run_backup_entry(&third.previous.entrypoint_path()),
        "old-1.2.0"
    );
    assert_eq!(
        tree_snapshot(&backup::previous_install_root(&config)),
        tree_snapshot(&source3)
    );
    assert_eq!(
        previous_entries(&config),
        vec!["install-root".to_string()],
        "连续成功只保留最近上一版，无额外或隐藏备份"
    );
}

// ---------------------------------------------------------------------------
// 7. 成功与失败交错：仍保留完整可用的上一版
// ---------------------------------------------------------------------------

#[test]
fn interleaved_success_and_failure_keep_complete_previous_version() {
    let temp = TestDir::new("backup-interleaved");
    let config = config_path(&temp);

    let ok1 = create_tx(&temp, "upd-cr23-inter-ok1", "1.0.0", "1.1.0");
    let source1 = tx::backup_dir(&ok1);
    write_snapshot(&source1, "1.0.0");
    commit_success(&ok1);
    backup::promote_successful_backup(&config, &ok1).expect("ok1 轮换");
    let after_ok1 = backup_snapshot(&config);

    let fail1 = create_tx(&temp, "upd-cr23-inter-fail1", "1.1.0", "1.2.0");
    write_snapshot(&tx::backup_dir(&fail1), "1.1.0");
    finish_rolled_back_health_failed(&fail1);
    let err = backup::promote_successful_backup(&config, &fail1).expect_err("健康失败回滚必须拒绝");
    assert!(err.contains("拒绝轮换备份"), "err={err}");
    assert_eq!(
        backup_snapshot(&config),
        after_ok1,
        "失败交错不得替换成功备份"
    );
    let idx = backup::load_backup_index(&config)
        .expect("读取")
        .expect("索引");
    assert_eq!(idx.previous.source_transaction_id, "upd-cr23-inter-ok1");
    assert_eq!(idx.previous.version, "1.0.0");
    backup::verify_backup_available(&idx.previous).expect("旧版备份完整可启动");
    assert_eq!(
        run_backup_entry(&idx.previous.entrypoint_path()),
        "old-1.0.0"
    );
    assert_eq!(
        tree_snapshot(&backup::previous_install_root(&config)),
        tree_snapshot(&source1)
    );

    let ok2 = create_tx(&temp, "upd-cr23-inter-ok2", "1.1.0", "1.2.0");
    let source2 = tx::backup_dir(&ok2);
    write_snapshot(&source2, "1.1.0");
    commit_success(&ok2);
    backup::promote_successful_backup(&config, &ok2).expect("ok2 轮换");
    let after_ok2 = backup_snapshot(&config);
    let idx2 = backup::load_backup_index(&config)
        .expect("读取")
        .expect("索引");
    assert_eq!(idx2.previous.source_transaction_id, "upd-cr23-inter-ok2");
    assert_eq!(idx2.previous.version, "1.1.0");
    assert_eq!(
        run_backup_entry(&idx2.previous.entrypoint_path()),
        "old-1.1.0"
    );
    assert_eq!(
        tree_snapshot(&backup::previous_install_root(&config)),
        tree_snapshot(&source2)
    );
    assert_eq!(previous_entries(&config), vec!["install-root".to_string()]);

    let fail2 = create_tx(&temp, "upd-cr23-inter-fail2", "1.2.0", "1.3.0");
    write_snapshot(&tx::backup_dir(&fail2), "1.2.0");
    finish_aborted(&fail2);
    let err = backup::promote_successful_backup(&config, &fail2).expect_err("中止事务必须拒绝");
    assert!(err.contains("拒绝轮换备份"), "err={err}");
    assert_eq!(
        backup_snapshot(&config),
        after_ok2,
        "后续失败不得替换成功备份"
    );
    let idx_after = backup::load_backup_index(&config)
        .expect("读取")
        .expect("索引");
    assert_eq!(
        idx_after.previous.source_transaction_id,
        "upd-cr23-inter-ok2"
    );
    assert_eq!(
        run_backup_entry(&idx_after.previous.entrypoint_path()),
        "old-1.1.0"
    );
}

// ---------------------------------------------------------------------------
// 8. 备份完整且可独立启动（清理源事务后仍可运行旧版）
// ---------------------------------------------------------------------------

#[test]
fn backup_is_complete_and_launchable_after_source_transaction_cleanup() {
    let temp = TestDir::new("backup-launchable");
    let config = config_path(&temp);
    let id = "upd-cr23-launchable";
    let dir = create_tx(&temp, id, "1.0.0", "1.1.0");
    let source = tx::backup_dir(&dir);
    write_snapshot(&source, "1.0.0");
    fs::write(source.join("Contents/Resources/extra.txt"), "extra-payload").expect("扩展文件");
    commit_success(&dir);
    backup::promote_successful_backup(&config, &dir).expect("promote");

    let loaded = backup::load_backup_index(&config)
        .expect("读取")
        .expect("索引应存在");
    let record = loaded.previous;
    let entry = record.entrypoint_path();
    assert_eq!(
        entry,
        backup::previous_install_root(&config).join(entrypoint_rel(test_platform()))
    );
    let meta = fs::metadata(&entry).expect("入口元数据");
    assert!(meta.is_file());
    assert!(
        meta.permissions().mode() & 0o111 != 0,
        "备份入口应保留执行位"
    );
    backup::verify_backup_available(&record).expect("备份入口可启动");
    assert_eq!(
        tree_snapshot(&backup::previous_install_root(&config)),
        tree_snapshot(&source),
        "备份必须完整复制全部受管文件与权限"
    );
    assert_eq!(
        fs::read_to_string(
            backup::previous_install_root(&config).join("Contents/Resources/extra.txt")
        )
        .expect("读取扩展文件"),
        "extra-payload"
    );

    // 清理源事务目录后，备份仍可独立启动旧版。
    let cleanup = backup::cleanup_stale_transactions(&config, &[]).expect("清理事务");
    assert_eq!(cleanup.removed_transaction_ids, vec![id.to_string()]);
    assert!(!dir.exists());
    assert!(
        !backup::load_backup_index(&config)
            .expect("读取")
            .expect("索引")
            .previous
            .source_transaction_id
            .is_empty()
    );
    backup::verify_backup_available(&record).expect("清理事务后备份仍可启动");
    assert_eq!(run_backup_entry(&entry), "old-1.0.0");

    // 入口失去执行位 → 判定不可启动。
    fs::set_permissions(&entry, fs::Permissions::from_mode(0o644)).expect("去掉执行位");
    let err = backup::verify_backup_available(&record).expect_err("无执行位必须判定不可启动");
    assert!(err.contains("可执行权限"), "err={err}");

    // 入口缺失 → 判定不可启动。
    fs::remove_file(&entry).expect("删除入口");
    let err = backup::verify_backup_available(&record).expect_err("入口缺失必须判定不可启动");
    assert!(err.contains("缺少可启动入口"), "err={err}");
}

// ---------------------------------------------------------------------------
// 9. 索引 schema/未知字段/损坏 → 保守拒绝并保留旧字节与备份
// ---------------------------------------------------------------------------

#[test]
fn index_rejects_unknown_fields_bad_schema_and_corruption_conservatively() {
    let temp = TestDir::new("backup-index-schema");
    let config = config_path(&temp);
    let index_path = backup::backup_index_path(&config);
    fs::create_dir_all(temp.path().join("updater")).expect("创建 updater 目录");

    // 空索引与截断 JSON 必须被拒绝（不静默丢弃）。
    fs::write(&index_path, "   \n").expect("写空索引");
    let err = backup::load_backup_index(&config).expect_err("空索引必须拒绝");
    assert!(err.contains("为空"), "err={err}");
    fs::write(&index_path, "{\"schemaVersion\":1").expect("写截断 JSON");
    assert!(backup::load_backup_index(&config).is_err());
    fs::remove_file(&index_path).expect("删除坏索引");

    // 正常建立基线备份。
    let ok_dir = create_tx(&temp, "upd-cr23-schema-ok", "1.0.0", "1.1.0");
    write_snapshot(&tx::backup_dir(&ok_dir), "1.0.0");
    commit_success(&ok_dir);
    backup::promote_successful_backup(&config, &ok_dir).expect("基线 promote");
    let original_bytes = fs::read(&index_path).expect("读取原始索引");
    let original_value: Value = serde_json::from_slice(&original_bytes).expect("原始索引 JSON");
    let baseline_backup = backup_snapshot(&config);

    // 另一个健康提交成功的事务用于验证“损坏索引时绝不覆盖/轮换”。
    let next_dir = create_tx(&temp, "upd-cr23-schema-next", "1.1.0", "1.2.0");
    write_snapshot(&tx::backup_dir(&next_dir), "1.1.0");
    commit_success(&next_dir);

    let mut variants: Vec<(&str, Vec<u8>)> = Vec::new();
    {
        let mut value = original_value.clone();
        value
            .as_object_mut()
            .expect("索引对象")
            .insert("extra".to_string(), Value::Bool(true));
        variants.push((
            "未知顶层字段",
            serde_json::to_vec_pretty(&value).expect("序列化"),
        ));
    }
    {
        let mut value = original_value.clone();
        value["previous"]
            .as_object_mut()
            .expect("previous 对象")
            .insert("extra".to_string(), Value::Bool(true));
        variants.push((
            "未知 previous 字段",
            serde_json::to_vec_pretty(&value).expect("序列化"),
        ));
    }
    {
        let mut value = original_value.clone();
        value["schemaVersion"] = json!(2);
        variants.push((
            "schemaVersion=2",
            serde_json::to_vec_pretty(&value).expect("序列化"),
        ));
    }
    {
        let mut value = original_value.clone();
        value["previous"]["entrypoint"] = json!("bin/not-canonical");
        variants.push((
            "entrypoint 不匹配",
            serde_json::to_vec_pretty(&value).expect("序列化"),
        ));
    }
    {
        let mut value = original_value.clone();
        value["previous"]["platform"] = json!("linux-x64");
        variants.push((
            "不支持的 platform",
            serde_json::to_vec_pretty(&value).expect("序列化"),
        ));
    }
    {
        let mut value = original_value.clone();
        value["previous"]["installRoot"] = json!("relative/install-root");
        variants.push((
            "相对 installRoot",
            serde_json::to_vec_pretty(&value).expect("序列化"),
        ));
    }
    variants.push(("截断 JSON", b"{\"schemaVersion\":1,\"previous\":{".to_vec()));
    variants.push(("空白文件", b"  \n".to_vec()));

    for (label, bytes) in &variants {
        let label = *label;
        fs::write(&index_path, bytes).expect("写索引变体");
        assert!(
            backup::load_backup_index(&config).is_err(),
            "索引变体 {label} 必须被拒绝"
        );
        let err = backup::promote_successful_backup(&config, &next_dir)
            .expect_err(&format!("索引变体 {label} 下 promote 必须保守拒绝"));
        assert!(err.contains("备份索引损坏"), "label={label} err={err}");
        assert_eq!(
            fs::read(&index_path).expect("读索引").as_slice(),
            bytes.as_slice(),
            "label={label} 损坏索引不得被覆盖"
        );
        assert_eq!(
            tree_snapshot(&backup::previous_install_root(&config)),
            baseline_backup.backup_tree.clone(),
            "label={label} 既有备份不得被替换"
        );
        assert_eq!(
            previous_entries(&config),
            vec!["install-root".to_string()],
            "label={label} 备份目录不得新增/清理"
        );
    }

    // 恢复原索引后，新的健康提交事务可正常重试轮换。
    fs::write(&index_path, &original_bytes).expect("恢复原索引");
    let outcome = backup::promote_successful_backup(&config, &next_dir).expect("恢复索引后重试");
    match outcome {
        PromoteOutcome::Promoted { record, warning } => {
            assert!(warning.is_none());
            assert_eq!(record.source_transaction_id, "upd-cr23-schema-next");
            assert_eq!(record.version, "1.1.0");
        }
        other => panic!("应返回 Promoted，实际：{other:?}"),
    }
    assert_eq!(
        run_backup_entry(
            &backup::previous_install_root(&config).join(entrypoint_rel(test_platform()))
        ),
        "old-1.1.0"
    );
}

// ---------------------------------------------------------------------------
// 10. 备份区布局：唯一嵌套子目录可接受；缺失/歧义/无执行位拒绝
// ---------------------------------------------------------------------------

#[test]
fn promote_snapshot_layout_accepts_unique_nested_and_rejects_invalid() {
    let temp = TestDir::new("backup-layout");
    let config = config_path(&temp);

    let ok_dir = create_tx(&temp, "upd-cr23-layout-ok", "1.0.0", "1.1.0");
    write_snapshot(&tx::backup_dir(&ok_dir), "1.0.0");
    commit_success(&ok_dir);
    backup::promote_successful_backup(&config, &ok_dir).expect("基线 promote");
    let stable = backup_snapshot(&config);

    // 备份区为空（无入口）→ 拒绝。
    let missing_dir = create_tx(&temp, "upd-cr23-layout-missing", "1.1.0", "1.2.0");
    commit_success(&missing_dir);
    let err =
        backup::promote_successful_backup(&config, &missing_dir).expect_err("缺少旧版快照必须拒绝");
    assert!(err.contains("未找到可启动入口"), "err={err}");
    assert!(err.contains("拒绝轮换备份"), "err={err}");
    assert_eq!(backup_snapshot(&config), stable);

    // 两个子目录都含可启动入口 → 歧义拒绝。
    let ambiguous_dir = create_tx(&temp, "upd-cr23-layout-ambiguous", "1.1.0", "1.2.0");
    let ambiguous_backup = tx::backup_dir(&ambiguous_dir);
    write_snapshot(&ambiguous_backup.join("first"), "1.0.0");
    write_snapshot(&ambiguous_backup.join("second"), "1.0.0");
    commit_success(&ambiguous_dir);
    let err = backup::promote_successful_backup(&config, &ambiguous_dir)
        .expect_err("多个候选快照必须拒绝");
    assert!(err.contains("无法确定完整旧版快照"), "err={err}");
    assert!(err.contains("拒绝轮换备份"), "err={err}");
    assert_eq!(backup_snapshot(&config), stable);

    // 入口无执行位（unix）→ 视为没有可启动入口，拒绝。
    let noexec_dir = create_tx(&temp, "upd-cr23-layout-noexec", "1.0.0", "1.2.0");
    let noexec_backup = tx::backup_dir(&noexec_dir);
    write_snapshot(&noexec_backup, "0.9.0");
    fs::set_permissions(
        noexec_backup.join(entrypoint_rel(test_platform())),
        fs::Permissions::from_mode(0o644),
    )
    .expect("去掉快照执行位");
    commit_success(&noexec_dir);
    let err =
        backup::promote_successful_backup(&config, &noexec_dir).expect_err("无执行位快照必须拒绝");
    assert!(err.contains("拒绝轮换备份"), "err={err}");
    assert_eq!(backup_snapshot(&config), stable);

    // backup/ 下唯一一个含入口的子目录 → 接受并完整复制该子目录内容。
    let nested_dir = create_tx(&temp, "upd-cr23-layout-nested", "1.1.0", "1.2.0");
    let nested_backup = tx::backup_dir(&nested_dir).join("old-install");
    write_snapshot(&nested_backup, "1.1.0");
    commit_success(&nested_dir);
    let outcome =
        backup::promote_successful_backup(&config, &nested_dir).expect("唯一嵌套快照应成功轮换");
    match outcome {
        PromoteOutcome::Promoted { record, warning } => {
            assert!(warning.is_none());
            assert_eq!(record.source_transaction_id, "upd-cr23-layout-nested");
            assert_eq!(record.version, "1.1.0");
        }
        other => panic!("应返回 Promoted，实际：{other:?}"),
    }
    let loaded = backup::load_backup_index(&config)
        .expect("读取")
        .expect("索引应存在");
    assert_eq!(
        tree_snapshot(&backup::previous_install_root(&config)),
        tree_snapshot(&nested_backup)
    );
    assert_eq!(
        run_backup_entry(&loaded.previous.entrypoint_path()),
        "old-1.1.0"
    );
    assert_eq!(previous_entries(&config), vec!["install-root".to_string()]);
}

// ---------------------------------------------------------------------------
// 11. 注入 BackupIndexWriter 写失败：保留旧索引/旧备份并可重试
// ---------------------------------------------------------------------------

#[test]
fn injected_index_write_failure_on_first_promote_rolls_back_and_allows_retry() {
    let temp = TestDir::new("backup-writer-fail-first");
    let config = config_path(&temp);
    let id = "upd-cr23-first-fail";
    let dir = create_tx(&temp, id, "1.0.0", "1.1.0");
    let source = tx::backup_dir(&dir);
    write_snapshot(&source, "1.0.0");
    commit_success(&dir);
    let before = backup_snapshot(&config);

    let failing = FailingWriter::default();
    let err = backup::promote_successful_backup_with_writer(&config, &dir, &failing)
        .expect_err("首次写入索引失败必须返回错误");
    assert!(err.contains("写入备份索引失败"), "err={err}");
    assert!(err.contains("注入"), "err={err}");
    let calls = failing.calls();
    assert_eq!(calls.len(), 1);
    let (destination, attempted) = &calls[0];
    assert_eq!(destination, &backup::backup_index_path(&config));
    assert_eq!(attempted.schema_version, 1);
    assert_eq!(attempted.previous.source_transaction_id, id);
    assert_eq!(attempted.previous.version, "1.0.0");
    drop(calls);

    assert_eq!(
        backup_snapshot(&config),
        before,
        "首次写失败应回到无备份状态"
    );
    assert!(!backup::backup_index_path(&config).exists());
    assert!(!backup::previous_install_root(&config).exists());
    assert!(previous_entries(&config).is_empty());

    // 重试（默认原子写入器）成功。
    let outcome = backup::promote_successful_backup(&config, &dir).expect("重试应成功");
    match &outcome {
        PromoteOutcome::Promoted { record, warning } => {
            assert!(warning.is_none());
            assert_eq!(record.source_transaction_id, id);
        }
        other => panic!("应返回 Promoted，实际：{other:?}"),
    }
    let loaded = backup::load_backup_index(&config)
        .expect("读取")
        .expect("索引应存在");
    assert_eq!(loaded.previous.source_transaction_id, id);
    assert_eq!(
        tree_snapshot(&backup::previous_install_root(&config)),
        tree_snapshot(&source)
    );
    assert_eq!(
        run_backup_entry(&loaded.previous.entrypoint_path()),
        "old-1.0.0"
    );
}

#[test]
fn injected_index_write_failure_on_existing_backup_preserves_index_and_allows_retry() {
    let temp = TestDir::new("backup-writer-fail-existing");
    let config = config_path(&temp);
    let ok1 = create_tx(&temp, "upd-cr23-existing-ok1", "1.0.0", "1.1.0");
    write_snapshot(&tx::backup_dir(&ok1), "1.0.0");
    commit_success(&ok1);
    backup::promote_successful_backup(&config, &ok1).expect("ok1 promote");
    let stable = backup_snapshot(&config);
    let original_index = fs::read(backup::backup_index_path(&config)).expect("读取原索引");

    let ok2 = create_tx(&temp, "upd-cr23-existing-ok2", "1.1.0", "1.2.0");
    let source2 = tx::backup_dir(&ok2);
    write_snapshot(&source2, "1.1.0");
    commit_success(&ok2);

    let failing = FailingWriter::default();
    let err = backup::promote_successful_backup_with_writer(&config, &ok2, &failing)
        .expect_err("已有备份时写索引失败必须返回错误");
    assert!(err.contains("写入备份索引失败"), "err={err}");
    assert!(err.contains("保留原备份索引"), "err={err}");
    let calls = failing.calls();
    assert_eq!(calls.len(), 1);
    let (destination, attempted) = &calls[0];
    assert_eq!(destination, &backup::backup_index_path(&config));
    assert_eq!(
        attempted.previous.source_transaction_id,
        "upd-cr23-existing-ok2"
    );
    assert_eq!(attempted.previous.version, "1.1.0");
    drop(calls);

    // 写失败后索引字节、备份内容与目录结构必须与失败前完全一致。
    assert_eq!(
        fs::read(backup::backup_index_path(&config)).expect("读取索引"),
        original_index
    );
    assert_eq!(
        backup_snapshot(&config),
        stable,
        "写失败后必须保留原索引与原备份"
    );
    assert_eq!(previous_entries(&config), vec!["install-root".to_string()]);
    let loaded = backup::load_backup_index(&config)
        .expect("读取")
        .expect("原索引应仍有效");
    assert_eq!(
        loaded.previous.source_transaction_id,
        "upd-cr23-existing-ok1"
    );
    backup::verify_backup_available(&loaded.previous).expect("原备份仍可启动");
    assert_eq!(
        run_backup_entry(&loaded.previous.entrypoint_path()),
        "old-1.0.0"
    );

    // 重试成功轮换到 ok2。
    let retry = backup::promote_successful_backup(&config, &ok2).expect("重试应成功");
    match retry {
        PromoteOutcome::Promoted { record, warning } => {
            assert!(warning.is_none());
            assert_eq!(record.source_transaction_id, "upd-cr23-existing-ok2");
            assert_eq!(record.version, "1.1.0");
        }
        other => panic!("应返回 Promoted，实际：{other:?}"),
    }
    let loaded2 = backup::load_backup_index(&config)
        .expect("读取")
        .expect("索引应存在");
    assert_eq!(
        loaded2.previous.source_transaction_id,
        "upd-cr23-existing-ok2"
    );
    assert_eq!(
        tree_snapshot(&backup::previous_install_root(&config)),
        tree_snapshot(&source2)
    );
    assert_eq!(
        run_backup_entry(
            &backup::previous_install_root(&config).join(entrypoint_rel(test_platform()))
        ),
        "old-1.1.0"
    );
    assert_eq!(previous_entries(&config), vec!["install-root".to_string()]);
}

#[test]
fn warning_writer_records_warning_and_still_updates_backup() {
    let temp = TestDir::new("backup-writer-warning");
    let config = config_path(&temp);
    let dir = create_tx(&temp, "upd-cr23-warning", "1.0.0", "1.1.0");
    write_snapshot(&tx::backup_dir(&dir), "1.0.0");
    commit_success(&dir);
    let writer = WarningWriter::default();
    let outcome = backup::promote_successful_backup_with_writer(&config, &dir, &writer)
        .expect("带持久性告警的索引写入仍成功");
    let record = match outcome {
        PromoteOutcome::Promoted { record, warning } => {
            let warning = warning.expect("应返回告警");
            assert!(
                warning.contains("注入：父目录同步告警"),
                "warning={warning}"
            );
            assert_eq!(record.source_transaction_id, "upd-cr23-warning");
            record
        }
        other => panic!("应返回 Promoted，实际：{other:?}"),
    };
    let loaded = backup::load_backup_index(&config)
        .expect("读取")
        .expect("索引应存在");
    assert_eq!(loaded.previous, record);
    backup::verify_backup_available(&loaded.previous).expect("备份可启动");
    assert_eq!(
        run_backup_entry(&loaded.previous.entrypoint_path()),
        "old-1.0.0"
    );
}

// ---------------------------------------------------------------------------
// 12. 幂等重复 promote 同一事务
// ---------------------------------------------------------------------------

#[test]
fn repeat_promote_same_transaction_is_idempotent_without_writes() {
    let temp = TestDir::new("backup-idempotent");
    let config = config_path(&temp);
    let id = "upd-cr23-idempotent";
    let dir = create_tx(&temp, id, "1.0.0", "1.1.0");
    let source = tx::backup_dir(&dir);
    write_snapshot(&source, "1.0.0");
    commit_success(&dir);
    let first = backup::promote_successful_backup(&config, &dir).expect("首次 promote");
    let first_record = match &first {
        PromoteOutcome::Promoted { record, warning } => {
            assert!(warning.is_none());
            record.clone()
        }
        other => panic!("应返回 Promoted，实际：{other:?}"),
    };
    assert!(!first.is_already_promoted());
    let stable = backup_snapshot(&config);

    // 用会失败的写入器重复调用：若走幂等路径，不得尝试写索引。
    let failing = FailingWriter::default();
    let second = backup::promote_successful_backup_with_writer(&config, &dir, &failing)
        .expect("同一事务重复 promote 应幂等成功");
    assert!(second.is_already_promoted());
    assert_eq!(second.record(), &first_record);
    assert!(failing.calls().is_empty(), "幂等 promote 不得写索引");
    assert_eq!(
        backup_snapshot(&config),
        stable,
        "幂等 promote 不得改动磁盘"
    );

    // 按事务编号重复调用同样幂等。
    let third = backup::promote_successful_backup_for_transaction(&config, id)
        .expect("按事务编号重复 promote");
    assert!(third.is_already_promoted());
    assert_eq!(third.record(), &first_record);
    assert_eq!(backup_snapshot(&config), stable);

    // 只产生一份备份且完整可启动。
    assert_eq!(previous_entries(&config), vec!["install-root".to_string()]);
    assert_eq!(
        tree_snapshot(&backup::previous_install_root(&config)),
        tree_snapshot(&source)
    );
    backup::verify_backup_available(&first_record).expect("幂等重复后备份仍可启动");
    assert_eq!(
        run_backup_entry(&first_record.entrypoint_path()),
        "old-1.0.0"
    );

    // 非法事务编号在访问文件系统前被拒绝，且不改动任何状态。
    for bad_id in ["../evil", "not/exist/../x", "", "has space"] {
        let err = backup::promote_successful_backup_for_transaction(&config, bad_id)
            .expect_err("非法事务编号必须拒绝");
        assert!(err.contains("transactionId"), "bad_id={bad_id:?} err={err}");
        assert_eq!(backup_snapshot(&config), stable, "bad_id={bad_id:?}");
    }
}

// ---------------------------------------------------------------------------
// 13. cleanup_stale_transactions 不触碰 previous-version 与索引
// ---------------------------------------------------------------------------

#[test]
fn cleanup_stale_transactions_never_touches_backup_or_index() {
    let temp = TestDir::new("backup-cleanup");
    let config = config_path(&temp);

    let ok_id = "upd-cr23-clean-ok";
    let ok_dir = create_tx(&temp, ok_id, "1.0.0", "1.1.0");
    let ok_source = tx::backup_dir(&ok_dir);
    write_snapshot(&ok_source, "1.0.0");
    commit_success(&ok_dir);
    let first = backup::promote_successful_backup(&config, &ok_dir).expect("基线轮换");
    let first_record = first.record().clone();
    let stable = backup_snapshot(&config);
    let source_tree = tree_snapshot(&ok_source);

    // 终态且健康、未在保留列表 → 将删除。
    let fail_id = "upd-cr23-clean-fail";
    let fail_dir = create_tx(&temp, fail_id, "1.0.0", "1.1.0");
    write_snapshot(&tx::backup_dir(&fail_dir), "0.9.0");
    finish_aborted(&fail_dir);

    // 终态健康但在保留列表 → 保留。
    let keep_id = "upd-cr23-clean-keep";
    let keep_dir = create_tx(&temp, keep_id, "1.0.0", "1.1.0");
    finish_aborted(&keep_dir);

    // 非终态 → 跳过（保留诊断现场）。
    let run_id = "upd-cr23-clean-run";
    let run_dir = create_tx(&temp, run_id, "1.0.0", "1.1.0");
    drive_to_health_checking(&run_dir);

    // 损坏状态（state.json 损坏但 changes.log 有完整终态）→ 跳过。
    let corrupt_id = "upd-cr23-clean-corrupt";
    let corrupt_dir = create_tx(&temp, corrupt_id, "1.0.0", "1.1.0");
    commit_success(&corrupt_dir);
    fs::write(tx::state_path(&corrupt_dir), "{ bad").expect("破坏 state.json");
    assert_eq!(backup_snapshot(&config), stable, "构造事务不得触碰备份");

    let outcome = backup::cleanup_stale_transactions(&config, &[keep_id]).expect("清理过时事务");
    assert_eq!(
        outcome.removed_transaction_ids,
        vec![fail_id.to_string(), ok_id.to_string()]
    );
    assert_eq!(outcome.kept_transaction_ids, vec![keep_id.to_string()]);
    assert_eq!(
        outcome.skipped_transaction_ids,
        vec![corrupt_id.to_string(), run_id.to_string()]
    );
    assert!(!ok_dir.exists(), "未保留的终态事务（含备份来源）应被清理");
    assert!(!fail_dir.exists(), "未保留的终态失败事务应被清理");
    assert!(keep_dir.exists(), "保留列表中的事务不得删除");
    assert!(run_dir.exists(), "非终态事务不得删除");
    assert!(corrupt_dir.exists(), "损坏事务不得删除");

    // 清理过时事务后，备份与索引字节/内容/目录结构完全不变且仍可启动旧版。
    assert_eq!(
        backup_snapshot(&config),
        stable,
        "清理事务不得触碰备份与索引"
    );
    let loaded = backup::load_backup_index(&config)
        .expect("读取")
        .expect("索引应存在");
    assert_eq!(loaded.previous, first_record);
    backup::verify_backup_available(&loaded.previous).expect("清理后备份仍可用");
    assert_eq!(
        run_backup_entry(&loaded.previous.entrypoint_path()),
        "old-1.0.0"
    );
    assert_eq!(
        tree_snapshot(&backup::previous_install_root(&config)),
        source_tree
    );
    assert_eq!(previous_entries(&config), vec!["install-root".to_string()]);
}
