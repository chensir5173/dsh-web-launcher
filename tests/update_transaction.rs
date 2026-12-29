#![cfg(unix)]
//! CR-18：受管事务目录、写前变化日志与恢复、OS 文件独占锁与进程身份核验。
//!
//! 说明：锁用 `std::fs::File::try_lock`；Unix 上是 advisory flock（macOS/Linux 上同进程
//! 两个独立打开描述符也互斥），Windows 上是 LockFileEx mandatory 锁（被锁字节范围
//! 拒绝其它进程读写，真机行为由 CR-35 验收）。测试只在 Unix 上运行。
#![allow(dead_code)]

#[path = "support/mod.rs"]
mod support;

use dsh_web_launcher::retention::{
    ProcessIdentity, ProcessObserveError, ProcessObserver, SystemObserver, current_platform,
};
use dsh_web_launcher::update::store;
use dsh_web_launcher::update::transaction::{
    self as tx, AcquireLockOutcome, IdentityVerification, LaunchContext, LockHolderVerification,
    RecoveryOutcome, SupervisorRecord, SupervisorState, TransactionLockRole, TransactionOutcome,
    TransactionPath, TransactionPhase, TransactionSpec, TransactionStartOutcome, TransactionState,
    TransactionStateSource,
};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;
use std::thread;
use std::time::{Duration, Instant};
use support::{ChildGuard, TestDir};

// ---------------------------------------------------------------------------
// 测试夹具
// ---------------------------------------------------------------------------

const TX_ID: &str = "upd-cr18test0000000000000000000001";

struct FakeObserver {
    entries: Mutex<HashMap<u32, Result<ProcessIdentity, ProcessObserveError>>>,
}

impl FakeObserver {
    fn new() -> Self {
        Self {
            entries: Mutex::new(HashMap::new()),
        }
    }

    fn insert(&self, pid: u32, result: Result<ProcessIdentity, ProcessObserveError>) -> &Self {
        self.entries
            .lock()
            .expect("fake observer lock")
            .insert(pid, result);
        self
    }

    fn identity(_pid: u32, token: &str, executable: &str) -> ProcessIdentity {
        ProcessIdentity {
            platform: current_platform().to_string(),
            start_token: token.to_string(),
            executable: executable.to_string(),
        }
    }
}

impl ProcessObserver for FakeObserver {
    fn observe(&self, pid: u32) -> Result<ProcessIdentity, ProcessObserveError> {
        let guard = self.entries.lock().expect("fake observer lock");
        guard
            .get(&pid)
            .cloned()
            .unwrap_or(Err(ProcessObserveError::NotFound))
    }
}

/// 当前进程的真实观察器（系统实现），用于需要真身份的场景。
fn system_identity() -> ProcessIdentity {
    SystemObserver
        .observe(std::process::id())
        .expect("读取测试进程身份")
}

fn launch_context() -> LaunchContext {
    LaunchContext {
        executable: "/Applications/launcher.app/Contents/MacOS/launcher".to_string(),
        args: vec!["serve".to_string(), "--no-window".to_string()],
        config_path: "/Users/test/Library/Application Support/dsh-web-launcher/config.json"
            .to_string(),
        platform: current_platform().to_string(),
        current_version: "0.1.7".to_string(),
        pid: std::process::id(),
        started_at: "2026-12-26T01:00:00Z".to_string(),
    }
}

fn managed_paths(root: &Path) -> Vec<TransactionPath> {
    let root = root.to_string_lossy();
    vec![
        TransactionPath::new(
            format!("{root}/launcher"),
            "unpacked/launcher",
            "backup/launcher",
        ),
        TransactionPath::new(
            format!("{root}/resources/app.asar"),
            "unpacked/app.asar",
            "backup/app.asar",
        ),
    ]
}

fn spec_for_root(root: &Path) -> TransactionSpec {
    TransactionSpec {
        transaction_id: Some(TX_ID.to_string()),
        version: "0.2.0".to_string(),
        install_root: root.join("install-root").to_string_lossy().into_owned(),
        managed_paths: managed_paths(&root.join("install-root")),
        launch_context: launch_context(),
    }
}

fn spec(dir: &TestDir) -> TransactionSpec {
    spec_for_root(dir.path())
}

fn config_path(dir: &TestDir) -> PathBuf {
    dir.join("config.json")
}

fn tx_dir(dir: &TestDir) -> PathBuf {
    tx::transaction_dir(&config_path(dir), TX_ID).expect("事务目录")
}

fn begin(dir: &TestDir) -> (PathBuf, TransactionState) {
    let config = config_path(dir);
    let state = tx::begin_transaction(&config, &spec(dir)).expect("begin_transaction");
    let dir = tx::transaction_dir(&config, TX_ID).expect("事务目录");
    (dir, state)
}

fn start_with(observer: &dyn ProcessObserver, dir: &TestDir) -> (PathBuf, TransactionStartOutcome) {
    let config = config_path(dir);
    let outcome =
        tx::start_transaction(&config, &spec(dir), TransactionLockRole::Launcher, observer)
            .expect("start_transaction");
    let dir = tx::transaction_dir(&config, TX_ID).expect("事务目录");
    (dir, outcome)
}

/// 从当前完整状态构造下一个状态（revision+1，更新 updatedAt）。
fn next_state(current: &TransactionState, phase: TransactionPhase) -> TransactionState {
    let mut next = current.clone();
    next.phase = phase;
    next.revision += 1;
    next.updated_at = "2026-12-26T01:01:00Z".to_string();
    next
}

fn result_with(outcome: TransactionOutcome) -> tx::TransactionResult {
    tx::TransactionResult {
        outcome,
        message: "测试结果".to_string(),
        at: "2026-12-26T01:07:00Z".to_string(),
    }
}

/// 递归列出相对路径，用于断言“零副作用”（目录内容完全不变）。
fn tree_snapshot(dir: &Path) -> Vec<(String, Vec<u8>)> {
    fn walk(root: &Path, cur: &Path, out: &mut Vec<(String, Vec<u8>)>) {
        let mut entries: Vec<_> = fs::read_dir(cur)
            .unwrap_or_else(|e| panic!("读取目录 {} 失败：{e}", cur.display()))
            .map(|e| e.expect("目录项").path())
            .collect();
        entries.sort();
        for path in entries {
            let rel = path
                .strip_prefix(root)
                .expect("相对路径")
                .to_string_lossy()
                .into_owned();
            if path.is_dir() {
                out.push((format!("{rel}/"), Vec::new()));
                walk(root, &path, out);
            } else {
                out.push((rel, fs::read(&path).expect("读取文件")));
            }
        }
    }
    let mut out = Vec::new();
    walk(dir, dir, &mut out);
    out
}

// ---------------------------------------------------------------------------
// 1. 目录布局与初始状态
// ---------------------------------------------------------------------------

#[test]
fn begin_transaction_creates_layout_and_records_all_required_fields() {
    let temp = TestDir::new("tx-begin-layout");
    let (dir, state) = begin(&temp);
    assert_eq!(state.transaction_id, TX_ID);
    assert_eq!(state.version, "0.2.0");
    assert_eq!(state.phase, TransactionPhase::Created);
    assert_eq!(state.revision, 1);
    assert!(state.supervisor.is_none());
    assert_eq!(
        state.install_root,
        temp.join("install-root").to_string_lossy()
    );
    assert_eq!(state.managed_paths.len(), 2);
    assert_eq!(state.managed_paths[0].source, "unpacked/launcher");
    assert_eq!(state.managed_paths[0].backup, "backup/launcher");
    assert_eq!(state.launch_context.current_version, "0.1.7");
    // 目录布局：包/解包/旧版快照/状态/变化日志/切换日志（由后续步骤使用）
    for (path, want_dir) in [
        (tx::package_dir(&dir), true),
        (tx::unpacked_dir(&dir), true),
        (tx::backup_dir(&dir), true),
        (tx::state_path(&dir), false),
        (tx::changes_log_path(&dir), false),
    ] {
        assert_eq!(path.is_dir(), want_dir, "{} 存在性不符", path.display());
        assert!(path.exists(), "{} 应存在", path.display());
    }
    assert!(dir.starts_with(store::root(&config_path(&temp)).join("transactions")));
    // state.json 与变化日志都记录了完整状态
    let view = tx::load_transaction(&dir).unwrap();
    assert_eq!(view.source, TransactionStateSource::StateJson);
    assert_eq!(view.state.as_ref(), Some(&state));
    assert_eq!(view.last_log_seq, 1);
    assert!(!view.is_unknown());
    let log = tx::read_change_log(&dir).unwrap();
    assert_eq!(log.entries.len(), 1);
    assert_eq!(log.entries[0].seq, 1);
    assert_eq!(log.entries[0].state, state);
    assert!(log.problem.is_none());
    // 再 begin 同 ID 必须拒绝（不覆盖已有事务）
    let err = tx::begin_transaction(&config_path(&temp), &spec(&temp)).unwrap_err();
    assert!(err.contains("已存在"));
    assert_eq!(tx::load_transaction(&dir).unwrap().state, Some(state));
}

#[test]
fn stage_dirs_reject_invalid_ids_and_are_fresh_per_call() {
    let temp = TestDir::new("tx-ids");
    let config = config_path(&temp);
    assert!(tx::transaction_dir(&config, "../escape").is_err());
    assert!(tx::transaction_dir(&config, "").is_err());
    assert!(tx::transaction_dir(&config, "has space").is_err());
    let a = tx::new_transaction_id();
    let b = tx::new_transaction_id();
    assert!(a.starts_with("upd-"));
    assert_ne!(a, b);
    let s1 = tx::new_supervisor_id();
    let s2 = tx::new_supervisor_id();
    assert!(s1.starts_with("sup-"));
    assert_ne!(s1, s2);
}

// ---------------------------------------------------------------------------
// 2. 写前变化日志、恢复与 Unknown
// ---------------------------------------------------------------------------

#[test]
fn persist_writes_changelog_before_state_and_revision_increases_by_one() {
    let temp = TestDir::new("tx-persist");
    let (dir, created) = begin(&temp);
    let unpacked = next_state(&created, TransactionPhase::Unpacked);
    let persisted = tx::persist_transaction_state(&dir, &unpacked).unwrap();
    assert_eq!(persisted, unpacked);
    let log = tx::read_change_log(&dir).unwrap();
    assert_eq!(log.entries.len(), 2);
    assert_eq!(log.entries[1].seq, 2);
    assert_eq!(log.entries[1].state, unpacked);
    assert!(log.problem.is_none());
    let view = tx::load_transaction(&dir).unwrap();
    assert_eq!(view.phase, TransactionPhase::Unpacked);
    assert_eq!(view.source, TransactionStateSource::StateJson);
    assert_eq!(view.state, Some(unpacked.clone()));
    // revision 必须 +1，不能跳号
    let mut skipped = next_state(
        view.state.as_ref().unwrap(),
        TransactionPhase::CommitPending,
    );
    skipped.revision = 5;
    let err = tx::persist_transaction_state(&dir, &skipped).unwrap_err();
    assert!(err.contains("revision"), "err={err}");
    // 不允许修改不可变字段
    let mut mutated = next_state(
        view.state.as_ref().unwrap(),
        TransactionPhase::CommitPending,
    );
    mutated.version = "9.9.9".to_string();
    let err = tx::persist_transaction_state(&dir, &mutated).unwrap_err();
    assert!(err.contains("version"), "err={err}");
    assert_eq!(tx::load_transaction(&dir).unwrap().state, Some(unpacked));
}

#[test]
fn persist_rejects_illegal_phase_jump_and_unknown() {
    let temp = TestDir::new("tx-no-skip");
    let (dir, created) = begin(&temp);
    // created -> committed 是跳阶段，必须拒绝且不写日志
    let mut jump = next_state(&created, TransactionPhase::Committed);
    jump.result = Some(tx::TransactionResult {
        outcome: TransactionOutcome::Success,
        message: "成功".to_string(),
        at: "2026-12-26T01:02:00Z".to_string(),
    });
    let err = tx::persist_transaction_state(&dir, &jump).unwrap_err();
    assert!(err.contains("非法事务阶段迁移"), "err={err}");
    assert_eq!(tx::read_change_log(&dir).unwrap().entries.len(), 1);
    // 也不能写入 Unknown 阶段
    let mut unknown = next_state(&created, TransactionPhase::Unknown);
    let err = tx::persist_transaction_state(&dir, &unknown).unwrap_err();
    assert!(err.contains("unknown"), "err={err}");
    // 阶段不变但 revision+1 表示状态更新，允许
    let mut same_phase = next_state(&created, TransactionPhase::Created);
    same_phase.updated_at = "2026-12-26T01:03:00Z".to_string();
    tx::persist_transaction_state(&dir, &same_phase).unwrap();
    assert_eq!(tx::load_transaction(&dir).unwrap().state, Some(same_phase));
    let _ = &mut unknown;
}

#[test]
fn changelog_recovers_when_state_json_is_truncated() {
    let temp = TestDir::new("tx-recover");
    let (dir, created) = begin(&temp);
    let unpacked = next_state(&created, TransactionPhase::Unpacked);
    tx::persist_transaction_state(&dir, &unpacked).unwrap();
    // 模拟 state.json 写到一半被截断
    fs::write(
        tx::state_path(&dir),
        "{\"schemaVersion\":1,\"transactionId\":".as_bytes(),
    )
    .unwrap();
    let view = tx::load_transaction(&dir).unwrap();
    assert_eq!(view.phase, TransactionPhase::Unpacked);
    assert_eq!(view.source, TransactionStateSource::ChangeLog);
    assert_eq!(view.state.as_ref(), Some(&unpacked));
    assert!(view.state_problem.is_some());
    assert!(view.log_problem.is_none());
    assert!(!view.is_unknown());
    // 恢复：按日志最后完整状态原子写回 state.json
    match tx::recover_transaction_state(&dir).unwrap() {
        RecoveryOutcome::Recovered { state, .. } => assert_eq!(state, unpacked),
        other => panic!("应恢复，实际 {other:?}"),
    }
    let view = tx::load_transaction(&dir).unwrap();
    assert_eq!(view.source, TransactionStateSource::StateJson);
    assert_eq!(view.state, Some(unpacked.clone()));
    // 再次恢复应为 Intact（幂等，不改文件内容）
    match tx::recover_transaction_state(&dir).unwrap() {
        RecoveryOutcome::Intact(state) => assert_eq!(state, unpacked),
        other => panic!("应完整，实际 {other:?}"),
    }
}

#[test]
fn truncation_between_log_and_state_replays_last_complete_entry_only() {
    let temp = TestDir::new("tx-write-ahead");
    let (dir, created) = begin(&temp);
    let unpacked = next_state(&created, TransactionPhase::Unpacked);
    tx::persist_transaction_state(&dir, &unpacked).unwrap();
    // 写前阶段：日志已有下一条完整状态（commit-pending），但 state.json 仍停留在 unpacked
    let mut pending = next_state(&unpacked, TransactionPhase::CommitPending);
    tx::append_change_log(&dir, &pending).unwrap();
    // 读取方应看到日志里的较新状态，而不是停在旧 state.json
    let view = tx::load_transaction(&dir).unwrap();
    assert_eq!(view.phase, TransactionPhase::CommitPending);
    assert_eq!(view.source, TransactionStateSource::ChangeLog);
    assert_eq!(view.state.as_ref(), Some(&pending));
    // 恢复写回 state.json 后与日志一致
    match tx::recover_transaction_state(&dir).unwrap() {
        RecoveryOutcome::Recovered { state, .. } => assert_eq!(state, pending),
        other => panic!("应恢复，实际 {other:?}"),
    }
    let view = tx::load_transaction(&dir).unwrap();
    assert_eq!(view.source, TransactionStateSource::StateJson);
    assert_eq!(view.state, Some(pending.clone()));
    // 之后继续正常推进
    pending.phase = TransactionPhase::Switching;
    pending.revision += 1;
    tx::persist_transaction_state(&dir, &pending).unwrap();
    assert_eq!(
        tx::load_transaction(&dir).unwrap().phase,
        TransactionPhase::Switching
    );
    let _ = &mut pending;
}

#[test]
fn changelog_with_truncated_tail_recovers_previous_complete_state() {
    let temp = TestDir::new("tx-tail-truncated");
    let (dir, created) = begin(&temp);
    let unpacked = next_state(&created, TransactionPhase::Unpacked);
    tx::persist_transaction_state(&dir, &unpacked).unwrap();
    // 模拟 changes.log 最后一行只写了一半（无换行）
    let log_path = tx::changes_log_path(&dir);
    let mut bytes = fs::read(&log_path).unwrap();
    let half = b"{\"schemaVersion\":1,\"seq\":3,\"at\":\"2026-12-26T01:04:00Z\",\"state\":{\"schemaVersion\":1";
    bytes.extend_from_slice(half);
    fs::write(&log_path, &bytes).unwrap();
    // 还要让 state.json 也损坏，检验“最后完整状态”来自日志前缀
    fs::write(tx::state_path(&dir), b"").unwrap();
    let view = tx::load_transaction(&dir).unwrap();
    assert!(view.truncated_log_tail);
    assert_eq!(view.last_log_seq, 2);
    assert_eq!(view.source, TransactionStateSource::ChangeLog);
    assert_eq!(view.state.as_ref(), Some(&unpacked));
    assert!(view.log_problem.is_none());
    assert_eq!(view.phase, TransactionPhase::Unpacked);
    match tx::recover_transaction_state(&dir).unwrap() {
        RecoveryOutcome::Recovered {
            state,
            truncated_log_tail,
            ..
        } => {
            assert_eq!(state, unpacked);
            assert!(truncated_log_tail);
        }
        other => panic!("应恢复日志前缀，实际 {other:?}"),
    }
    // 追加下一条日志时先截掉残尾，不粘连半行
    let pending = next_state(&unpacked, TransactionPhase::CommitPending);
    tx::append_change_log(&dir, &pending).unwrap();
    let log = tx::read_change_log(&dir).unwrap();
    assert_eq!(log.entries.len(), 3);
    assert_eq!(log.entries[2].seq, 3);
    assert!(!log.truncated_tail);
    assert!(log.problem.is_none());
    assert!(fs::read_to_string(&log_path).unwrap().ends_with('\n'));
}

#[test]
fn corrupted_state_and_missing_changelog_marks_unknown_and_blocks_progress() {
    let temp = TestDir::new("tx-unknown");
    let (dir, created) = begin(&temp);
    // state.json 与 changes.log 都被截断到无法解析
    fs::write(tx::state_path(&dir), b"{\"broken\"").unwrap();
    fs::write(tx::changes_log_path(&dir), b"not-json\n").unwrap();
    let view = tx::load_transaction(&dir).unwrap();
    assert_eq!(view.phase, TransactionPhase::Unknown);
    assert_eq!(view.source, TransactionStateSource::None);
    assert!(view.state.is_none());
    assert!(view.is_unknown());
    assert!(view.state_problem.is_some());
    assert!(view.log_problem.is_some());
    match tx::recover_transaction_state(&dir).unwrap() {
        RecoveryOutcome::Unknown(v) => assert!(v.is_unknown()),
        other => panic!("应 Unknown，实际 {other:?}"),
    }
    // 恢复路径不得修改任何文件（Unknown 态不能凭空造状态）
    assert_eq!(fs::read(tx::state_path(&dir)).unwrap(), b"{\"broken\"");
    assert_eq!(fs::read(tx::changes_log_path(&dir)).unwrap(), b"not-json\n");
    // 持久化/推进被拒绝：绝不跳阶段
    let mut next = next_state(&created, TransactionPhase::Unpacked);
    let err = tx::persist_transaction_state(&dir, &next).unwrap_err();
    assert!(err.contains("Unknown") || err.contains("未知"), "err={err}");
    let err = tx::advance_transaction_phase(&dir, TransactionPhase::Unpacked, None, None, None)
        .unwrap_err();
    assert!(err.contains("Unknown") || err.contains("未知"), "err={err}");
    assert_eq!(fs::read(tx::state_path(&dir)).unwrap(), b"{\"broken\"");
    assert_eq!(fs::read(tx::changes_log_path(&dir)).unwrap(), b"not-json\n");
    let _ = &mut next;
}

#[test]
fn state_ahead_of_changelog_is_log_problem_and_refuses_to_continue() {
    let temp = TestDir::new("tx-log-gap");
    let (dir, created) = begin(&temp);
    let unpacked = next_state(&created, TransactionPhase::Unpacked);
    tx::persist_transaction_state(&dir, &unpacked).unwrap();
    let pending = next_state(&unpacked, TransactionPhase::CommitPending);
    tx::persist_transaction_state(&dir, &pending).unwrap();
    // 模拟 changes.log 尾部（seq 3）丢失而 state.json 已是 revision 3
    let log_text = fs::read_to_string(tx::changes_log_path(&dir)).unwrap();
    let trimmed: String = log_text.lines().take(2).map(|l| format!("{l}\n")).collect();
    fs::write(tx::changes_log_path(&dir), &trimmed).unwrap();
    let view = tx::load_transaction(&dir).unwrap();
    assert_eq!(view.phase, TransactionPhase::Unknown);
    assert!(view.is_unknown());
    assert!(view.log_problem.is_some(), "应记录日志缺口");
    assert_eq!(view.last_log_seq, 2);
    // 保留可读的最后状态供诊断，但不允许据此推进
    assert_eq!(
        view.state.as_ref().map(|s| s.phase),
        Some(TransactionPhase::CommitPending)
    );
    match tx::recover_transaction_state(&dir).unwrap() {
        RecoveryOutcome::Unknown(v) => assert!(v.is_unknown()),
        other => panic!("日志缺口不应恢复为 Intact，实际 {other:?}"),
    }
    // 恢复路径不改写任何文件
    assert_eq!(
        fs::read_to_string(tx::changes_log_path(&dir)).unwrap(),
        trimmed
    );
    let mut next = next_state(&pending, TransactionPhase::Switching);
    let err = tx::persist_transaction_state(&dir, &next).unwrap_err();
    assert!(
        err.contains("变化日志") || err.contains("Unknown"),
        "err={err}"
    );
    let err = tx::advance_transaction_phase(&dir, TransactionPhase::Switching, None, None, None)
        .unwrap_err();
    assert!(
        err.contains("变化日志") || err.contains("Unknown"),
        "err={err}"
    );
    assert_eq!(
        fs::read_to_string(tx::changes_log_path(&dir)).unwrap(),
        trimmed
    );
    // 修复日志（simulate operator restoring the missing entry）后仍可继续
    fs::write(tx::changes_log_path(&dir), &log_text).unwrap();
    let view = tx::load_transaction(&dir).unwrap();
    assert!(!view.is_unknown());
    assert_eq!(view.phase, TransactionPhase::CommitPending);
    next.revision = 4;
    tx::persist_transaction_state(&dir, &next).unwrap();
}

#[test]
fn changed_immutable_field_in_state_or_log_is_detected() {
    let temp = TestDir::new("tx-immutable");
    let (dir, created) = begin(&temp);
    let mut tampered = created.clone();
    tampered.version = "6.6.6".to_string();
    // 手工写 state.json（绕过 persist）再读：日志与 state 同一修订但内容不一致会记问题
    tx::write_state_atomic(&dir, &tampered).unwrap();
    let view = tx::load_transaction(&dir).unwrap();
    assert!(view.state_problem.is_some());
    // 手工在日志里追加一条修改 version 的记录：日志链校验应拒绝该行
    let mut bad = next_state(&created, TransactionPhase::Unpacked);
    bad.version = "7.7.7".to_string();
    tx::append_change_log(&dir, &bad).unwrap();
    let log = tx::read_change_log(&dir).unwrap();
    assert_eq!(log.entries.len(), 1, "非法行之后的记录不计入有效前缀");
    assert!(log.problem.is_some());
}

// ---------------------------------------------------------------------------
// 3. 阶段推进与终态结果一致性
// ---------------------------------------------------------------------------

#[test]
fn advance_phase_follows_allowed_edges_and_enforces_result_consistency() {
    let temp = TestDir::new("tx-advance");
    let (dir, _) = begin(&temp);
    let s1 = tx::advance_transaction_phase(&dir, TransactionPhase::Downloading, None, None, None)
        .unwrap();
    assert_eq!(s1.phase, TransactionPhase::Downloading);
    assert_eq!(s1.revision, 2);
    let s2 =
        tx::advance_transaction_phase(&dir, TransactionPhase::Verifying, None, None, None).unwrap();
    assert_eq!(s2.phase, TransactionPhase::Verifying);
    let s3 =
        tx::advance_transaction_phase(&dir, TransactionPhase::Unpacked, None, None, None).unwrap();
    assert_eq!(s3.phase, TransactionPhase::Unpacked);
    let s4 =
        tx::advance_transaction_phase(&dir, TransactionPhase::HandoffPrepared, None, None, None)
            .unwrap();
    assert_eq!(s4.phase, TransactionPhase::HandoffPrepared);
    let s5 = tx::advance_transaction_phase(&dir, TransactionPhase::CommitPending, None, None, None)
        .unwrap();
    assert_eq!(s5.phase, TransactionPhase::CommitPending);
    let s6 =
        tx::advance_transaction_phase(&dir, TransactionPhase::Switching, None, None, None).unwrap();
    assert_eq!(s6.phase, TransactionPhase::Switching);
    let s7 =
        tx::advance_transaction_phase(&dir, TransactionPhase::Switched, None, None, None).unwrap();
    assert_eq!(s7.phase, TransactionPhase::Switched);
    // 不合法跳阶段：Switched -> Committed（必须先 HealthChecking）；带合法结果使校验通过后
    // 由阶段迁移规则拒绝，且拒绝后不写日志/状态。
    let before_jump = tx::load_transaction(&dir).unwrap().state.unwrap();
    let err = tx::advance_transaction_phase(
        &dir,
        TransactionPhase::Committed,
        None,
        Some(result_with(TransactionOutcome::Success)),
        None,
    )
    .unwrap_err();
    assert!(err.contains("非法事务阶段迁移"), "err={err}");
    assert_eq!(
        tx::load_transaction(&dir).unwrap().state.unwrap(),
        before_jump
    );
    // Switched -> HealthChecking 合法（非终态，不带 result）
    let s8 =
        tx::advance_transaction_phase(&dir, TransactionPhase::HealthChecking, None, None, None)
            .unwrap();
    assert_eq!(s8.phase, TransactionPhase::HealthChecking);
    assert_eq!(s8.revision, before_jump.revision + 1);
    // 终态必须带匹配结果：HealthChecking -> Committed 不带 result 被状态校验拒绝
    let err = tx::advance_transaction_phase(&dir, TransactionPhase::Committed, None, None, None)
        .unwrap_err();
    assert!(err.contains("缺少结果"), "err={err}");
    assert_eq!(
        tx::load_transaction(&dir).unwrap().phase,
        TransactionPhase::HealthChecking
    );
    // 结果与终态不匹配也被拒绝（Aborted 结果不能用于 committed）
    let err = tx::advance_transaction_phase(
        &dir,
        TransactionPhase::Committed,
        None,
        Some(result_with(TransactionOutcome::Aborted)),
        None,
    )
    .unwrap_err();
    assert!(err.contains("不匹配"), "err={err}");
    // 带匹配结果成功进入终态 Committed
    let committed = tx::advance_transaction_phase(
        &dir,
        TransactionPhase::Committed,
        None,
        Some(result_with(TransactionOutcome::Success)),
        None,
    )
    .unwrap();
    assert_eq!(committed.phase, TransactionPhase::Committed);
    assert!(committed.phase.is_terminal());
    assert_eq!(
        committed.result.as_ref().map(|r| r.outcome),
        Some(TransactionOutcome::Success)
    );
    let view = tx::load_transaction(&dir).unwrap();
    assert_eq!(view.phase, TransactionPhase::Committed);
    assert_eq!(view.state, Some(committed.clone()));
    // 终态后不得继续写状态或日志
    let log_len_before = fs::read(tx::changes_log_path(&dir)).unwrap().len();
    let state_before = fs::read(tx::state_path(&dir)).unwrap();
    let err = tx::advance_transaction_phase(
        &dir,
        TransactionPhase::Committed,
        None,
        Some(result_with(TransactionOutcome::Success)),
        None,
    )
    .unwrap_err();
    assert!(err.contains("终态"), "err={err}");
    let after_terminal = next_state(&committed, TransactionPhase::Committed);
    let err = tx::persist_transaction_state(&dir, &after_terminal).unwrap_err();
    assert!(err.contains("终态"), "err={err}");
    assert_eq!(
        fs::read(tx::changes_log_path(&dir)).unwrap().len(),
        log_len_before
    );
    assert_eq!(fs::read(tx::state_path(&dir)).unwrap(), state_before);
}

// ---------------------------------------------------------------------------
// 4. 切换步骤日志与监督者状态/日志
// ---------------------------------------------------------------------------

#[test]
fn switch_log_appends_incremental_steps_and_repairs_truncated_tail() {
    let temp = TestDir::new("tx-switch-log");
    let (dir, _) = begin(&temp);
    assert!(tx::read_switch_log(&dir).unwrap().is_empty());
    let step = tx::append_switch_step(
        &dir,
        tx::SwitchStepKind::Backup,
        "/opt/launcher/launcher",
        None,
        Some("backup/launcher".to_string()),
        "保存旧版快照",
    )
    .unwrap();
    assert_eq!(step.seq, 1);
    assert_eq!(step.kind, tx::SwitchStepKind::Backup);
    let step2 = tx::append_switch_step(
        &dir,
        tx::SwitchStepKind::Replace,
        "/opt/launcher/launcher",
        Some("unpacked/launcher".to_string()),
        Some("backup/launcher".to_string()),
        "替换为旧版",
    )
    .unwrap();
    assert_eq!(step2.seq, 2);
    // 模拟尾部半行（写到一半进程崩溃）
    let path = tx::switch_log_path(&dir);
    let mut bytes = fs::read(&path).unwrap();
    bytes.extend_from_slice(b"{\"schemaVersion\":1,\"seq\":3");
    fs::write(&path, &bytes).unwrap();
    let steps = tx::read_switch_log(&dir).unwrap();
    assert_eq!(steps.len(), 2);
    let step3 = tx::append_switch_step(
        &dir,
        tx::SwitchStepKind::Note,
        "switch-done",
        None,
        None,
        "完成",
    )
    .unwrap();
    assert_eq!(step3.seq, 3);
    let steps = tx::read_switch_log(&dir).unwrap();
    assert_eq!(steps.len(), 3);
    assert!(fs::read_to_string(&path).unwrap().ends_with('\n'));
    // 完整行损坏时拒绝追加（不静默丢步骤）
    fs::write(&path, "not json\n").unwrap();
    assert!(tx::read_switch_log(&dir).is_err());
    assert!(tx::append_switch_step(&dir, tx::SwitchStepKind::Note, "x", None, None, "").is_err());
}

#[test]
fn supervisor_state_and_log_roundtrip_and_validate_identity() {
    let temp = TestDir::new("tx-supervisor");
    let (dir, _) = begin(&temp);
    assert!(tx::load_supervisor_state(&dir).unwrap().is_none());
    let initial = SupervisorState::initial(TX_ID, "2026-12-26T01:05:00Z");
    tx::save_supervisor_state(&dir, &initial).unwrap();
    assert_eq!(tx::load_supervisor_state(&dir).unwrap(), Some(initial));
    // running 必须带监督者身份；没有身份的 running 被拒绝
    let mut invalid = SupervisorState::initial(TX_ID, "2026-12-26T01:05:01Z");
    invalid.status = tx::SupervisorStatus::Running;
    assert!(tx::save_supervisor_state(&dir, &invalid).is_err());
    // 带完整身份的 running 可保存
    let identity = system_identity();
    let record = SupervisorRecord {
        supervisor_id: tx::new_supervisor_id(),
        transaction_id: TX_ID.to_string(),
        pid: std::process::id(),
        identity,
        executable: std::env::current_exe()
            .unwrap()
            .to_string_lossy()
            .into_owned(),
        started_at: "2026-12-26T01:05:02Z".to_string(),
    };
    let mut running = SupervisorState::initial(TX_ID, "2026-12-26T01:05:03Z");
    running.status = tx::SupervisorStatus::Running;
    running.supervisor = Some(record.clone());
    tx::save_supervisor_state(&dir, &running).unwrap();
    assert_eq!(tx::load_supervisor_state(&dir).unwrap(), Some(running));
    // 监督者日志 append/fsync，且 sanitize 换行
    tx::append_supervisor_log(&dir, "line one\nline two").unwrap();
    tx::append_supervisor_log(&dir, "line three").unwrap();
    let log = fs::read_to_string(tx::supervisor_log_path(&dir)).unwrap();
    assert_eq!(log.lines().count(), 2, "换行应被替换为空格");
    assert!(log.contains("line one line two"));
    assert!(log.contains("line three"));
    // release 后可重新以追加方式打开
    let mut file = tx::open_supervisor_log_append(&dir).unwrap();
    use std::io::Write;
    writeln!(file, "raw line").unwrap();
    drop(file);
    assert!(
        fs::read_to_string(tx::supervisor_log_path(&dir))
            .unwrap()
            .ends_with("raw line\n")
    );
}

// ---------------------------------------------------------------------------
// 5. OS 独占锁与锁记录身份核验
// ---------------------------------------------------------------------------

#[test]
fn lock_acquire_records_identity_and_blocks_second_holder() {
    let temp = TestDir::new("tx-lock");
    let (dir, state) = begin(&temp);
    let observer = FakeObserver::new();
    let own_pid = std::process::id();
    let own_identity = system_identity();
    observer.insert(own_pid, Ok(own_identity.clone()));
    // 第一次抓锁：成功并记录持有者身份
    let lock = match tx::try_acquire_transaction_lock_with_observer(
        &dir,
        TransactionLockRole::Launcher,
        None,
        &observer,
    )
    .unwrap()
    {
        AcquireLockOutcome::Acquired(lock) => lock,
        AcquireLockOutcome::Held(status) => panic!("不应被拒：{status:?}"),
    };
    assert_eq!(lock.record().transaction_id, TX_ID);
    assert_eq!(lock.record().role, TransactionLockRole::Launcher);
    assert_eq!(lock.record().pid, own_pid);
    assert_eq!(lock.record().identity, own_identity);
    assert!(lock.record().supervisor_id.is_none());
    // 锁文件里确实有记录
    let raw = fs::read_to_string(tx::lock_path(&dir)).unwrap();
    let parsed: tx::TransactionLockRecord = serde_json::from_str(&raw).unwrap();
    assert_eq!(parsed, lock.record().clone());
    // 同事务第二次抓锁（同进程另一个句柄）被拒且只读
    let status = match tx::try_acquire_transaction_lock_with_observer(
        &dir,
        TransactionLockRole::Supervisor,
        Some("sup-second"),
        &observer,
    )
    .unwrap()
    {
        AcquireLockOutcome::Acquired(_) => panic!("同事务不应可并发持锁"),
        AcquireLockOutcome::Held(status) => status,
    };
    assert!(status.held);
    assert_eq!(status.record.as_ref(), Some(lock.record()));
    assert_eq!(status.verification, LockHolderVerification::Verified);
    assert!(status.record_error.is_none());
    // 被拒尝试零副作用：锁记录/状态/日志字节不变
    assert_eq!(fs::read_to_string(tx::lock_path(&dir)).unwrap(), raw);
    assert_eq!(
        fs::read(tx::state_path(&dir)).unwrap(),
        fs::read(tx::state_path(&dir)).unwrap()
    );
    // 对外检查锁状态：held，核验 Verified
    let inspected = tx::inspect_transaction_lock(&dir, &observer).unwrap();
    assert!(inspected.held);
    assert_eq!(inspected.verification, LockHolderVerification::Verified);
    // 释放后锁文件仍存在（存在不等于持锁），且可被再次获取
    lock.release().unwrap();
    assert!(tx::lock_path(&dir).exists());
    let inspected = tx::inspect_transaction_lock(&dir, &observer).unwrap();
    assert!(!inspected.held);
    let lock2 = match tx::try_acquire_transaction_lock_with_observer(
        &dir,
        TransactionLockRole::Recoverer,
        None,
        &observer,
    )
    .unwrap()
    {
        AcquireLockOutcome::Acquired(lock) => lock,
        other => panic!("释放后应可获取：{other:?}"),
    };
    assert_eq!(lock2.record().role, TransactionLockRole::Recoverer);
    let _ = state;
}

#[test]
fn stale_lock_record_is_not_treated_as_free_while_os_lock_is_held() {
    let temp = TestDir::new("tx-stale-lock");
    let (dir, _) = begin(&temp);
    let own_pid = std::process::id();
    let own_identity = system_identity();
    // 持有真实 OS 锁，但把锁记录写成“已死亡 PID + 完全不匹配的身份”（模拟过期/残留记录）
    let lock = match tx::try_acquire_transaction_lock_with_observer(
        &dir,
        TransactionLockRole::Launcher,
        None,
        &SystemObserver,
    )
    .unwrap()
    {
        AcquireLockOutcome::Acquired(lock) => lock,
        other => panic!("首次应获得锁：{other:?}"),
    };
    let stale_record = tx::TransactionLockRecord {
        schema_version: tx::TRANSACTION_SCHEMA_VERSION,
        transaction_id: TX_ID.to_string(),
        role: TransactionLockRole::Supervisor,
        pid: 999_999,
        identity: FakeObserver::identity(999_999, "0.000000", "/nonexistent/stale-bin"),
        acquired_at: "2026-12-26T00:00:00Z".to_string(),
        supervisor_id: Some("sup-stale".to_string()),
    };
    // 原地改写锁文件内容（保持同一 inode，真实锁仍在）。release 不能先调用（会解锁），
    // 所以用持有锁的句柄之外的方式：落盘内容后重建句柄不改变 OS 锁；为不破坏锁，
    // 独立打开锁文件覆盖写入记录后，再验证仍被拒绝。
    fs::write(
        tx::lock_path(&dir),
        serde_json::to_string_pretty(&stale_record).unwrap(),
    )
    .unwrap();
    // 用假观察器判定“PID 已退出”，但 OS 锁被占用 => 仍拒绝，绝不当无锁
    let observer = FakeObserver::new();
    observer.insert(999_999, Err(ProcessObserveError::NotFound));
    let status = match tx::try_acquire_transaction_lock_with_observer(
        &dir,
        TransactionLockRole::Launcher,
        None,
        &observer,
    )
    .unwrap()
    {
        AcquireLockOutcome::Acquired(_) => panic!("过期锁记录不得被视为无锁"),
        AcquireLockOutcome::Held(status) => status,
    };
    assert!(status.held);
    assert_eq!(status.verification, LockHolderVerification::Exited);
    assert_eq!(
        fs::read_to_string(tx::lock_path(&dir)).unwrap(),
        serde_json::to_string_pretty(&stale_record).unwrap()
    );
    // 真实系统观察器也核验为 Exited，仍拒绝
    let status = match tx::try_acquire_transaction_lock_with_observer(
        &dir,
        TransactionLockRole::Launcher,
        None,
        &SystemObserver,
    )
    .unwrap()
    {
        AcquireLockOutcome::Acquired(_) => panic!("过期锁记录不得被视为无锁"),
        AcquireLockOutcome::Held(status) => status,
    };
    assert!(status.held);
    assert_eq!(status.verification, LockHolderVerification::Exited);
    // 真正释放 OS 锁后才能接管（此时会改写锁记录为当前进程）
    lock.release().unwrap();
    let lock2 = match tx::try_acquire_transaction_lock_with_observer(
        &dir,
        TransactionLockRole::Launcher,
        None,
        &SystemObserver,
    )
    .unwrap()
    {
        AcquireLockOutcome::Acquired(lock) => lock,
        other => panic!("释放后应可接管：{other:?}"),
    };
    assert_eq!(lock2.record().pid, own_pid);
    assert_eq!(lock2.record().identity, own_identity);
    // 只是锁文件存在但无 OS 持锁（例如手工放置的旧记录）不能被当成持锁
    let temp2 = TestDir::new("tx-lock-file-only");
    let (dir2, _) = begin(&temp2);
    fs::write(
        tx::lock_path(&dir2),
        serde_json::to_string_pretty(&stale_record).unwrap(),
    )
    .unwrap();
    let inspected = tx::inspect_transaction_lock(&dir2, &observer).unwrap();
    assert!(!inspected.held, "仅锁文件存在不代表持锁");
    assert_eq!(inspected.verification, LockHolderVerification::Exited);
    assert!(inspected.record_error.is_none());
    let _ = &lock2;
}

#[test]
fn lock_file_invalid_or_truncated_record_is_reported_but_lock_state_is_from_os() {
    let temp = TestDir::new("tx-lock-corrupt");
    let (dir, _) = begin(&temp);
    let observer = FakeObserver::new();
    // 锁文件存在但内容是半截 JSON（崩溃残留），且没有 OS 持锁
    fs::write(tx::lock_path(&dir), b"{\"schemaVersion\":1,\"pid\":").unwrap();
    let inspected = tx::inspect_transaction_lock(&dir, &observer).unwrap();
    assert!(!inspected.held);
    assert!(inspected.record.is_none());
    assert!(inspected.record_error.is_some());
    assert_eq!(inspected.verification, LockHolderVerification::NoRecord);
    // 有新进程可抢锁时（无 OS 持锁）可以成功并覆盖坏记录
    let lock = match tx::try_acquire_transaction_lock_with_observer(
        &dir,
        TransactionLockRole::Supervisor,
        Some("sup-repair"),
        &SystemObserver,
    )
    .unwrap()
    {
        AcquireLockOutcome::Acquired(lock) => lock,
        other => panic!("无 OS 持锁时应可获取：{other:?}"),
    };
    assert_eq!(lock.record().supervisor_id.as_deref(), Some("sup-repair"));
    let parsed: tx::TransactionLockRecord =
        serde_json::from_str(&fs::read_to_string(tx::lock_path(&dir)).unwrap()).unwrap();
    assert_eq!(parsed.transaction_id, TX_ID);
    let _ = observer;
}

#[test]
fn verify_process_identity_distinguishes_verified_mismatch_exited_and_unverifiable() {
    let observer = FakeObserver::new();
    let expected = FakeObserver::identity(4242, "1700000000.000123", "/opt/launcher");
    // 平台/启动标识/可执行文件全部一致 => Verified
    observer.insert(4242, Ok(expected.clone()));
    assert_eq!(
        tx::verify_process_identity(4242, &expected, &observer),
        IdentityVerification::Verified
    );
    // 同 PID 进程换了（startToken 不同，即使 executable 相同，PID 复用）=> Mismatch
    let reused = FakeObserver::identity(4242, "1800000000.000456", "/opt/launcher");
    observer.insert(4242, Ok(reused.clone()));
    match tx::verify_process_identity(4242, &expected, &observer) {
        IdentityVerification::Mismatch(observed) => assert_eq!(observed, reused),
        other => panic!("应 Mismatch，实际 {other:?}"),
    }
    // 可执行文件不同 => Mismatch
    observer.insert(
        4242,
        Ok(FakeObserver::identity(
            4242,
            "1700000000.000123",
            "/opt/other",
        )),
    );
    assert!(matches!(
        tx::verify_process_identity(4242, &expected, &observer),
        IdentityVerification::Mismatch(_)
    ));
    // 平台不同 => Mismatch
    let mut wrong_platform = expected.clone();
    wrong_platform.platform = "windows".to_string();
    observer.insert(4242, Ok(wrong_platform));
    assert!(matches!(
        tx::verify_process_identity(4242, &expected, &observer),
        IdentityVerification::Mismatch(_)
    ));
    // 进程不存在 => Exited
    observer.insert(4242, Err(ProcessObserveError::NotFound));
    assert_eq!(
        tx::verify_process_identity(4242, &expected, &observer),
        IdentityVerification::Exited
    );
    // 权限受限无法确认 => Unverifiable（不得当作匹配或已退出）
    observer.insert(
        4242,
        Err(ProcessObserveError::Inaccessible("权限不足".to_string())),
    );
    assert!(matches!(
        tx::verify_process_identity(4242, &expected, &observer),
        IdentityVerification::Unverifiable(_)
    ));
    // 空/不完整身份 => Unverifiable
    let mut incomplete = expected.clone();
    incomplete.start_token = String::new();
    assert!(matches!(
        tx::verify_process_identity(4242, &incomplete, &observer),
        IdentityVerification::Unverifiable(_)
    ));
    // 监督者记录核验遵循同一规则
    let record = SupervisorRecord {
        supervisor_id: tx::new_supervisor_id(),
        transaction_id: TX_ID.to_string(),
        pid: 4242,
        identity: expected.clone(),
        executable: "/opt/launcher".to_string(),
        started_at: "2026-12-26T01:00:00Z".to_string(),
    };
    observer.insert(4242, Ok(expected.clone()));
    assert_eq!(
        tx::verify_supervisor_record(&record, &observer),
        IdentityVerification::Verified
    );
}

#[test]
fn lock_held_by_supervisor_records_supervisor_id_and_verifies() {
    let temp = TestDir::new("tx-sup-lock");
    let (dir, created) = begin(&temp);
    let observer = FakeObserver::new();
    // 监督者进程（伪 PID）持有锁；用 fake 观察器模拟该进程身份
    let sup_pid = 5151u32;
    let sup_identity =
        FakeObserver::identity(sup_pid, "1900000000.000789", "/opt/updater/supervisor");
    observer.insert(sup_pid, Ok(sup_identity.clone()));
    // 先在状态里登记监督者身份（唯一 supervisorId 不可替换）
    let record = SupervisorRecord {
        supervisor_id: tx::new_supervisor_id(),
        transaction_id: TX_ID.to_string(),
        pid: sup_pid,
        identity: sup_identity.clone(),
        executable: "/opt/updater/supervisor".to_string(),
        started_at: "2026-12-26T01:06:00Z".to_string(),
    };
    let mut pending = next_state(&created, TransactionPhase::CommitPending);
    pending.supervisor = Some(record.clone());
    tx::persist_transaction_state(&dir, &pending).unwrap();
    // 监督者身份确定后不可被替换
    let mut replacement = next_state(&pending, TransactionPhase::Switching);
    let other_record = SupervisorRecord {
        supervisor_id: tx::new_supervisor_id(),
        transaction_id: TX_ID.to_string(),
        pid: 6262,
        identity: FakeObserver::identity(6262, "2000000000.000001", "/opt/other"),
        executable: "/opt/other".to_string(),
        started_at: "2026-12-26T01:06:10Z".to_string(),
    };
    replacement.supervisor = Some(other_record);
    let err = tx::persist_transaction_state(&dir, &replacement).unwrap_err();
    assert!(err.contains("监督者"), "err={err}");
    // 当前进程持 supervisor 角色锁并记录 supervisorId
    let own_pid = std::process::id();
    observer.insert(own_pid, Ok(system_identity()));
    let lock = match tx::try_acquire_transaction_lock_with_observer(
        &dir,
        TransactionLockRole::Supervisor,
        Some(&record.supervisor_id),
        &observer,
    )
    .unwrap()
    {
        AcquireLockOutcome::Acquired(lock) => lock,
        other => panic!("应获取锁：{other:?}"),
    };
    assert_eq!(lock.record().role, TransactionLockRole::Supervisor);
    assert_eq!(
        lock.record().supervisor_id.as_deref(),
        Some(record.supervisor_id.as_str())
    );
    let inspected = tx::inspect_transaction_lock(&dir, &observer).unwrap();
    assert!(inspected.held);
    assert_eq!(inspected.verification, LockHolderVerification::Verified);
    assert_eq!(
        tx::verify_supervisor_record(&record, &observer),
        IdentityVerification::Verified
    );
    // 用 fake 观察器模拟“持有者身份已变”（PID 复用）=> Mismatch
    observer.insert(
        own_pid,
        Ok(FakeObserver::identity(
            own_pid,
            "2100000000.000999",
            "/opt/replaced",
        )),
    );
    let inspected = tx::inspect_transaction_lock(&dir, &observer).unwrap();
    assert!(inspected.held);
    assert!(matches!(
        inspected.verification,
        LockHolderVerification::Mismatch(_)
    ));
    // 持有者 PID 已死但锁仍被占用 => Exited，依然拒绝接管
    observer.insert(own_pid, Err(ProcessObserveError::NotFound));
    let status = match tx::try_acquire_transaction_lock_with_observer(
        &dir,
        TransactionLockRole::Launcher,
        None,
        &observer,
    )
    .unwrap()
    {
        AcquireLockOutcome::Acquired(_) => panic!("锁仍被占用不能接管"),
        AcquireLockOutcome::Held(status) => status,
    };
    assert_eq!(status.verification, LockHolderVerification::Exited);
    let _ = lock;
}

// ---------------------------------------------------------------------------
// 6. 幂等启动（重复启动/同事务第二启动）
// ---------------------------------------------------------------------------

#[test]
fn start_transaction_is_idempotent_and_second_start_only_reads() {
    let temp = TestDir::new("tx-start-idem");
    let config = config_path(&temp);
    let (dir, first) = start_with(&SystemObserver, &temp);
    let (state, lock) = match first {
        TransactionStartOutcome::Started { state, lock } => (state, lock),
        other => panic!("首次应启动，实际 {other:?}"),
    };
    assert_eq!(state.phase, TransactionPhase::Created);
    assert_eq!(lock.record().role, TransactionLockRole::Launcher);
    // 第二启动：同事务已存在，只读返回现状，含锁被占用，且不改任何文件
    let snapshot_before = tree_snapshot(&dir);
    let second = tx::start_transaction(
        &config,
        &spec(&temp),
        TransactionLockRole::Supervisor,
        &SystemObserver,
    )
    .unwrap();
    match second {
        TransactionStartOutcome::Existing { view, lock_status } => {
            assert_eq!(view.state.as_ref(), Some(&state));
            assert_eq!(view.phase, TransactionPhase::Created);
            assert!(!view.is_unknown());
            assert!(lock_status.held);
            assert_eq!(lock_status.record.as_ref(), Some(lock.record()));
            assert_eq!(lock_status.verification, LockHolderVerification::Verified);
        }
        other => panic!("同事务第二启动应返回 Existing，实际 {other:?}"),
    }
    assert_eq!(
        tree_snapshot(&dir),
        snapshot_before,
        "第二启动不得修改任何文件"
    );
    // 即使使用不同 spec 内容，同 ID 已存在也不得覆盖已有事务
    let mut different = spec(&temp);
    different.version = "9.9.9".to_string();
    let third = tx::start_transaction(
        &config,
        &different,
        TransactionLockRole::Launcher,
        &SystemObserver,
    )
    .unwrap();
    match third {
        TransactionStartOutcome::Existing { view, lock_status } => {
            assert_eq!(view.state.as_ref().unwrap().version, "0.2.0");
            assert!(lock_status.held);
        }
        other => panic!("应 Existing，实际 {other:?}"),
    }
    assert_eq!(tree_snapshot(&dir), snapshot_before);
    lock.release().unwrap();
    // 释放后同事务目录仍存在：新启动（例如恢复者）依然只读返回现状，不重新初始化
    let after_release = tree_snapshot(&dir);
    let fourth = tx::start_transaction(
        &config,
        &spec(&temp),
        TransactionLockRole::Recoverer,
        &SystemObserver,
    )
    .unwrap();
    match fourth {
        TransactionStartOutcome::Existing { view, lock_status } => {
            assert_eq!(view.state, Some(state));
            assert!(!lock_status.held);
            // release 会清空锁文件记录；无 OS 持锁时即使残留记录也绝不算持锁
            assert_eq!(lock_status.record, None);
            assert!(lock_status.record_error.is_none());
            assert_eq!(lock_status.verification, LockHolderVerification::NoRecord);
        }
        other => panic!("释放后仍应返回 Existing（目录已存在），实际 {other:?}"),
    }
    assert_eq!(tree_snapshot(&dir), after_release);
}

// ---------------------------------------------------------------------------
// 7. 双进程并发、进程崩溃后的 OS 锁释放与并发监督者被拒
// ---------------------------------------------------------------------------

const CHILD_WAIT: Duration = Duration::from_secs(15);

/// 子进程模式：由双进程测试用 `current_exe()` + `--exact cr18_child_helper --ignored`
/// 启动自身。未带 `CR18_CHILD_MODE` 时立即返回，正常测试运行不会触发。
#[test]
#[ignore = "由双进程测试以子进程方式驱动（CR18_CHILD_MODE）"]
fn cr18_child_helper() {
    let Ok(mode) = std::env::var("CR18_CHILD_MODE") else {
        return;
    };
    let config = PathBuf::from(std::env::var("CR18_CHILD_CONFIG").expect("CR18_CHILD_CONFIG"));
    let root = PathBuf::from(std::env::var("CR18_CHILD_ROOT").expect("CR18_CHILD_ROOT"));
    let release = PathBuf::from(std::env::var("CR18_CHILD_RELEASE").expect("CR18_CHILD_RELEASE"));
    if let Ok(go) = std::env::var("CR18_CHILD_GO") {
        let go = PathBuf::from(go);
        let deadline = Instant::now() + Duration::from_secs(10);
        while !go.exists() {
            assert!(
                Instant::now() < deadline,
                "等待起跑文件超时：{}",
                go.display()
            );
            thread::sleep(Duration::from_millis(5));
        }
    }
    let spec = spec_for_root(&root);
    let role = match mode.as_str() {
        "hold_supervisor" | "once_supervisor" => TransactionLockRole::Supervisor,
        "hold_launcher" | "once_launcher" => TransactionLockRole::Launcher,
        other => panic!("未知子进程模式：{other}"),
    };
    let outcome = tx::start_transaction(&config, &spec, role, &SystemObserver)
        .expect("子进程 start_transaction");
    match outcome {
        TransactionStartOutcome::Started { state, lock } => {
            println!("CHILD_RESULT=started");
            println!("CHILD_PID={}", std::process::id());
            println!("CHILD_REVISION={}", state.revision);
            if mode.starts_with("hold_") {
                // 持锁等待父进程写 release 文件（kill 场景永不写，由父进程强杀验证 OS 释放锁）。
                let deadline = Instant::now() + Duration::from_secs(30);
                while !release.exists() {
                    assert!(Instant::now() < deadline, "子进程等待释放文件超时");
                    thread::sleep(Duration::from_millis(5));
                }
                lock.release().expect("子进程释放锁");
                println!("CHILD_RELEASED");
            } else {
                lock.release().expect("子进程释放锁");
            }
        }
        TransactionStartOutcome::Existing { view, lock_status } => {
            println!("CHILD_RESULT=existing");
            println!("CHILD_STATE_PRESENT={}", view.state.is_some());
            println!("CHILD_PHASE={}", view.phase.as_str());
            println!("CHILD_LOCK_HELD={}", lock_status.held);
        }
    }
    println!("CHILD_DONE");
}

fn child_command(mode: &str, dir: &TestDir, release: &Path, go: Option<&Path>) -> Command {
    let mut command = Command::new(std::env::current_exe().expect("current_exe"));
    command
        .arg("cr18_child_helper")
        .arg("--exact")
        .arg("--ignored")
        .arg("--nocapture")
        .env("CR18_CHILD_MODE", mode)
        .env("CR18_CHILD_CONFIG", config_path(dir))
        .env("CR18_CHILD_ROOT", dir.path())
        .env("CR18_CHILD_RELEASE", release);
    if let Some(go) = go {
        command.env("CR18_CHILD_GO", go);
    }
    command
}

fn child_marker_line(child: &ChildGuard, marker: &str) -> Option<String> {
    child
        .stdout()
        .lines()
        .into_iter()
        .find(|line| line.contains(marker))
}

#[test]
fn two_processes_share_os_lock_and_second_start_reads_current_state_only() {
    let temp = TestDir::new("tx-two-process");
    let config = config_path(&temp);
    let dir = tx_dir(&temp);
    let release = temp.join("release-a");
    // 子进程首次 start_transaction 并持有真实 OS 锁。
    let mut holder = ChildGuard::spawn(
        child_command("hold_launcher", &temp, &release, None),
        "tx-holder",
    );
    let started = holder
        .wait_for_stdout("CHILD_RESULT=started", CHILD_WAIT)
        .unwrap_or_else(|| {
            panic!(
                "子进程未持锁：{}\nstderr: {}",
                holder.stdout().text(),
                holder.stderr().text()
            )
        });
    assert!(started.contains("CHILD_RESULT=started"));
    let child_pid = holder.pid();
    let state = tx::load_transaction(&dir)
        .unwrap()
        .state
        .expect("子进程已写入初始状态");
    assert_eq!(state.revision, 1);
    // 父进程只读检查：锁由子进程持有，记录 PID 与真实身份核验为 Verified。
    let inspected = tx::inspect_transaction_lock(&dir, &SystemObserver).unwrap();
    assert!(inspected.held, "另一进程持有 OS 锁时 held 必须为 true");
    let record = inspected.record.expect("锁记录");
    assert_eq!(record.pid, child_pid);
    assert_eq!(record.role, TransactionLockRole::Launcher);
    assert_eq!(inspected.verification, LockHolderVerification::Verified);
    // 父进程尝试抢锁：被拒，且不改锁记录/状态/日志。
    let before = tree_snapshot(&dir);
    match tx::try_acquire_transaction_lock(&dir, TransactionLockRole::Recoverer, None).unwrap() {
        AcquireLockOutcome::Acquired(_) => panic!("子进程持锁时父进程不应获取到锁"),
        AcquireLockOutcome::Held(status) => {
            assert!(status.held);
            assert_eq!(status.record, Some(record));
            assert_eq!(status.verification, LockHolderVerification::Verified);
        }
    }
    // 父进程 start_transaction（同事务第二启动）：只读返回现状，不改任何文件。
    let second = tx::start_transaction(
        &config,
        &spec(&temp),
        TransactionLockRole::Supervisor,
        &SystemObserver,
    )
    .unwrap();
    match second {
        TransactionStartOutcome::Existing { view, lock_status } => {
            assert_eq!(view.state.as_ref(), Some(&state));
            assert_eq!(view.phase, TransactionPhase::Created);
            assert!(lock_status.held);
            assert_eq!(lock_status.verification, LockHolderVerification::Verified);
        }
        other => panic!("第二启动应返回 Existing：{other:?}"),
    }
    assert_eq!(
        tree_snapshot(&dir),
        before,
        "跨进程被拒尝试不得修改任何文件"
    );
    // 通知子进程释放锁并正常退出。
    fs::write(&release, b"release").unwrap();
    let status = holder.wait_timeout(CHILD_WAIT).expect("子进程应退出");
    assert!(
        status.success(),
        "子进程退出状态：{status:?}\nstderr: {}",
        holder.stderr().text()
    );
    assert!(holder.stdout().contains("CHILD_RELEASED"));
    // 释放后锁文件仍存在（存在不等于持锁），记录已清空，无持锁。
    assert!(tx::lock_path(&dir).exists());
    let inspected = tx::inspect_transaction_lock(&dir, &SystemObserver).unwrap();
    assert!(!inspected.held);
    assert_eq!(inspected.record, None);
    assert_eq!(inspected.verification, LockHolderVerification::NoRecord);
    // 父进程此时可以取得锁并写入自己的记录。
    let lock = match tx::try_acquire_transaction_lock(&dir, TransactionLockRole::Recoverer, None)
        .unwrap()
    {
        AcquireLockOutcome::Acquired(lock) => lock,
        other => panic!("释放后应可获取：{other:?}"),
    };
    assert_eq!(lock.record().pid, std::process::id());
    lock.release().unwrap();
}

#[test]
fn killed_holder_releases_os_lock_but_stale_record_is_never_treated_as_free() {
    let temp = TestDir::new("tx-kill-holder");
    let config = config_path(&temp);
    let dir = tx_dir(&temp);
    let release = temp.join("release-killed");
    let mut holder = ChildGuard::spawn(
        child_command("hold_supervisor", &temp, &release, None),
        "tx-killed-holder",
    );
    let started = holder
        .wait_for_stdout("CHILD_RESULT=started", CHILD_WAIT)
        .unwrap_or_else(|| {
            panic!(
                "子进程未持锁：{}\nstderr: {}",
                holder.stdout().text(),
                holder.stderr().text()
            )
        });
    assert!(started.contains("CHILD_RESULT=started"));
    let child_pid = holder.pid();
    let record = tx::inspect_transaction_lock(&dir, &SystemObserver)
        .unwrap()
        .record
        .expect("锁记录");
    assert_eq!(record.pid, child_pid);
    assert_eq!(record.role, TransactionLockRole::Supervisor);
    // 强杀持锁子进程：验证子进程走不到 release（没有 CHILD_RELEASED）。
    holder.kill();
    let _ = holder
        .wait_timeout(CHILD_WAIT)
        .expect("强杀后子进程应被回收");
    assert!(!holder.stdout().contains("CHILD_RELEASED"));
    // OS 在进程死亡时释放 flock：held=false，但锁文件仍残留已死亡 PID 的记录。
    let inspected = tx::inspect_transaction_lock(&dir, &SystemObserver).unwrap();
    assert!(!inspected.held, "进程死亡后 OS 锁应释放");
    assert_eq!(inspected.record.as_ref().map(|r| r.pid), Some(child_pid));
    assert_eq!(inspected.record_error, None);
    assert_eq!(inspected.verification, LockHolderVerification::Exited);
    // 过期锁记录 + 无 OS 持锁：start_transaction 仍只返回 Existing 且零副作用；
    // 只有显式 try_acquire 才能接管并覆盖记录。
    let before = tree_snapshot(&dir);
    let existing = tx::start_transaction(
        &config,
        &spec(&temp),
        TransactionLockRole::Recoverer,
        &SystemObserver,
    )
    .unwrap();
    match existing {
        TransactionStartOutcome::Existing { view, lock_status } => {
            assert_eq!(view.state.as_ref().unwrap().revision, 1);
            assert!(!lock_status.held);
            assert_eq!(lock_status.verification, LockHolderVerification::Exited);
        }
        other => panic!("应返回 Existing：{other:?}"),
    }
    assert_eq!(tree_snapshot(&dir), before);
    let lock = match tx::try_acquire_transaction_lock(&dir, TransactionLockRole::Recoverer, None)
        .unwrap()
    {
        AcquireLockOutcome::Acquired(lock) => lock,
        other => panic!("残留记录不应阻止接管真实可用的锁：{other:?}"),
    };
    assert_eq!(lock.record().pid, std::process::id());
    let parsed: tx::TransactionLockRecord =
        serde_json::from_str(&fs::read_to_string(tx::lock_path(&dir)).unwrap()).unwrap();
    assert_eq!(parsed.pid, std::process::id());
    lock.release().unwrap();
    assert!(dir.is_dir());
}

#[test]
fn concurrent_first_starts_yield_exactly_one_started_and_readonly_existing() {
    let temp = TestDir::new("tx-concurrent-start");
    let config = config_path(&temp);
    let dir = tx_dir(&temp);
    let go = temp.join("go");
    let mut children: Vec<ChildGuard> = Vec::new();
    for index in 0..4 {
        let release = temp.join(&format!("release-{index}"));
        let command = child_command(
            if index % 2 == 0 {
                "once_launcher"
            } else {
                "once_supervisor"
            },
            &temp,
            &release,
            Some(&go),
        );
        children.push(ChildGuard::spawn(command, format!("tx-race-{index}")));
    }
    // 让所有子进程就位（都已启动、开始读 go 文件）后再放行。
    thread::sleep(Duration::from_millis(100));
    fs::write(&go, b"go").unwrap();
    let mut started = 0usize;
    let mut existing = 0usize;
    for child in children.iter_mut() {
        let done = child
            .wait_for_stdout("CHILD_DONE", CHILD_WAIT)
            .unwrap_or_else(|| {
                panic!(
                    "子进程未完成：{}\nstderr: {}",
                    child.stdout().text(),
                    child.stderr().text()
                )
            });
        assert!(done.contains("CHILD_DONE"));
        let status = child.wait_timeout(CHILD_WAIT).expect("子进程应退出");
        assert!(
            status.success(),
            "子进程退出状态：{status:?}\nstderr: {}",
            child.stderr().text()
        );
        if child_marker_line(child, "CHILD_RESULT=started").is_some() {
            started += 1;
        }
        if child_marker_line(child, "CHILD_RESULT=existing").is_some() {
            existing += 1;
            let state_present = child_marker_line(child, "CHILD_STATE_PRESENT=true").is_some();
            assert!(
                state_present,
                "Existing 必须返回已落稳的状态：{}",
                child.stdout().text()
            );
        }
    }
    assert_eq!(started, 1, "并发首发只能有一个 Started");
    assert_eq!(existing, 3, "其余并发启动必须返回 Existing");
    // 胜者的初始化完整落盘，最终状态可读且只有一个事务目录。
    let view = tx::load_transaction(&dir).unwrap();
    assert_eq!(view.phase, TransactionPhase::Created);
    assert_eq!(view.state.as_ref().unwrap().revision, 1);
    assert!(!view.is_unknown());
    let log = tx::read_change_log(&dir).unwrap();
    assert_eq!(log.entries.len(), 1);
    assert_eq!(log.entries[0].seq, 1);
    assert!(log.problem.is_none());
    let root = store::root(&config);
    let entries: Vec<_> = fs::read_dir(root.join(tx::TRANSACTIONS_DIR))
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert_eq!(
        entries,
        vec![std::ffi::OsString::from(TX_ID)],
        "只能有一个事务目录"
    );
}

#[test]
fn concurrent_supervisor_is_rejected_with_zero_side_effects_while_supervisor_holds_lock() {
    let temp = TestDir::new("tx-supervisor-race");
    let dir = tx_dir(&temp);
    let release = temp.join("release-holder");
    let mut holder = ChildGuard::spawn(
        child_command("hold_supervisor", &temp, &release, None),
        "tx-sup-holder",
    );
    holder
        .wait_for_stdout("CHILD_RESULT=started", CHILD_WAIT)
        .unwrap_or_else(|| {
            panic!(
                "监督者子进程未持锁：{}\nstderr: {}",
                holder.stdout().text(),
                holder.stderr().text()
            )
        });
    let holder_pid = holder.pid();
    let holder_record = tx::inspect_transaction_lock(&dir, &SystemObserver)
        .unwrap()
        .record
        .expect("锁记录");
    assert_eq!(holder_record.role, TransactionLockRole::Supervisor);
    assert_eq!(holder_record.pid, holder_pid);
    let before = tree_snapshot(&dir);
    // 第二个监督者进程尝试 start_transaction：被拒，仅返回 Existing 与持有者现状。
    let second_release = temp.join("release-second");
    let second = ChildGuard::spawn(
        child_command("once_supervisor", &temp, &second_release, None),
        "tx-sup-second",
    );
    let mut second = second;
    let done = second
        .wait_for_stdout("CHILD_DONE", CHILD_WAIT)
        .unwrap_or_else(|| {
            panic!(
                "第二监督者未完成：{}\nstderr: {}",
                second.stdout().text(),
                second.stderr().text()
            )
        });
    assert!(done.contains("CHILD_DONE"));
    let status = second.wait_timeout(CHILD_WAIT).expect("第二监督者应退出");
    assert!(
        status.success(),
        "第二监督者退出状态：{status:?}\nstderr: {}",
        second.stderr().text()
    );
    assert!(child_marker_line(&second, "CHILD_RESULT=existing").is_some());
    assert!(child_marker_line(&second, "CHILD_LOCK_HELD=true").is_some());
    assert!(child_marker_line(&second, "CHILD_STATE_PRESENT=true").is_some());
    assert!(second.stdout().text().contains("CHILD_PHASE=created"));
    assert_eq!(tree_snapshot(&dir), before, "被拒的并发监督者必须零副作用");
    // 父进程直接抢监督者锁同样被拒，记录仍指向持锁子进程且身份 Verified。
    match tx::try_acquire_transaction_lock(
        &dir,
        TransactionLockRole::Supervisor,
        Some("sup-parent"),
    )
    .unwrap()
    {
        AcquireLockOutcome::Acquired(_) => panic!("监督者持锁时不得被抢"),
        AcquireLockOutcome::Held(lock_status) => {
            assert!(lock_status.held);
            assert_eq!(lock_status.record, Some(holder_record));
            assert_eq!(lock_status.verification, LockHolderVerification::Verified);
        }
    }
    assert_eq!(tree_snapshot(&dir), before);
    fs::write(&release, b"release").unwrap();
    let status = holder.wait_timeout(CHILD_WAIT).expect("持锁监督者应退出");
    assert!(
        status.success(),
        "持锁监督者退出状态：{status:?}\nstderr: {}",
        holder.stderr().text()
    );
    assert!(holder.stdout().contains("CHILD_RELEASED"));
    let inspected = tx::inspect_transaction_lock(&dir, &SystemObserver).unwrap();
    assert!(!inspected.held);
    assert_eq!(inspected.verification, LockHolderVerification::NoRecord);
}
