use dsh_web_launcher::retention::{
    self, ProcessIdentity, RecordPurpose, RetainedRecord, SystemObserver,
};
use dsh_web_launcher::update::handoff::CommittedUpdateHandoff;
use dsh_web_launcher::update::install_port::{cleanup_preclaim, snapshot_retained};
use dsh_web_launcher::update::transaction::{
    self, LaunchContext, TransactionLockRole, TransactionPhase, TransactionSpec,
    TransactionStartOutcome,
};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static SEQ: AtomicU64 = AtomicU64::new(0);

struct TempTree(PathBuf);
impl TempTree {
    fn new(label: &str) -> Self {
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "dsh-port-cleanup-{}-{}-{}",
            std::process::id(),
            label,
            seq
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }
}
impl Drop for TempTree {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn owned_handoff(config: &Path, txid: &str) -> CommittedUpdateHandoff {
    let record = RetainedRecord {
        version: 1,
        state: "running".to_string(),
        run_id: "test-run".to_string(),
        pid: std::process::id(),
        identity: ProcessIdentity {
            platform: retention::current_platform().to_string(),
            start_token: "test-start-token".to_string(),
            executable: "test-executable".to_string(),
        },
        url: "http://127.0.0.1:1/".to_string(),
        started_at: "2026-01-01T00:00:00Z".to_string(),
        retained_at: "2026-01-01T00:00:01Z".to_string(),
        log_path: config
            .parent()
            .unwrap()
            .join("live-dsh.log")
            .to_string_lossy()
            .into_owned(),
        purpose: RecordPurpose::Update,
        transaction_id: Some(txid.to_string()),
        target_version: Some("0.2.0".to_string()),
    };
    let record_path = retention::record_path(config);
    fs::create_dir_all(record_path.parent().unwrap()).unwrap();
    fs::write(&record_path, serde_json::to_vec_pretty(&record).unwrap()).unwrap();
    CommittedUpdateHandoff {
        record,
        record_path,
    }
}

struct Started {
    root: TempTree,
    config: PathBuf,
    txdir: PathBuf,
    lock: transaction::TransactionLock,
}

fn started(label: &str) -> Started {
    let root = TempTree::new(label);
    let config = root.0.join("config.json");
    fs::create_dir_all(&config).unwrap(); // config_dir 按父目录计算；这里保留真实路径语义。
    let txid = "tx-port-cleanup";
    let context =
        LaunchContext::for_current_process(&config, env!("CARGO_PKG_VERSION"), &[]).unwrap();
    let spec = TransactionSpec {
        transaction_id: Some(txid.to_string()),
        version: "0.2.0".to_string(),
        install_root: root.0.join("install").to_string_lossy().into_owned(),
        managed_paths: Vec::new(),
        launch_context: context,
    };
    let lock = match transaction::start_transaction(
        &config,
        &spec,
        TransactionLockRole::Launcher,
        &SystemObserver,
    )
    .unwrap()
    {
        TransactionStartOutcome::Started { state, lock } => {
            assert_eq!(state.phase, TransactionPhase::Created);
            lock
        }
        TransactionStartOutcome::Existing { .. } => {
            panic!("fresh isolated transaction unexpectedly existed")
        }
    };
    let txdir = transaction::transaction_dir(&config, txid).unwrap();
    Started {
        root,
        config,
        txdir,
        lock,
    }
}

fn put_staging(s: &Started) {
    let pkg = transaction::package_dir(&s.txdir);
    let unpacked = transaction::unpacked_dir(&s.txdir);
    fs::create_dir_all(&pkg).unwrap();
    fs::create_dir_all(&unpacked).unwrap();
    fs::write(pkg.join("download.tmp"), b"temporary candidate").unwrap();
    fs::write(unpacked.join("partial"), b"partial extraction").unwrap();
    let backup = transaction::backup_dir(&s.txdir);
    fs::create_dir_all(&backup).unwrap();
    fs::write(backup.join("not-ours"), b"do not touch backup").unwrap();
}

#[test]
fn cleanup_removes_only_owned_staging_and_matching_handoff_then_persists_abort() {
    let s = started("owned");
    put_staging(&s);
    let live_log = s.config.parent().unwrap().join("live-dsh.log");
    fs::write(&live_log, b"live dsh log must survive").unwrap();
    let unrelated = s.root.0.join("unrelated.txt");
    fs::write(&unrelated, b"unrelated").unwrap();
    let previous = snapshot_retained(&s.config).unwrap();
    let handoff = owned_handoff(&s.config, "tx-port-cleanup");
    let original_record = fs::read(&handoff.record_path).unwrap();
    cleanup_preclaim(&s.config, &s.txdir, Some(&handoff), Some(&previous)).unwrap();
    assert!(
        !transaction::package_dir(&s.txdir).exists(),
        "本次下载暂存应清理"
    );
    assert!(
        !transaction::unpacked_dir(&s.txdir).exists(),
        "本次部分解包应清理"
    );
    assert_eq!(
        fs::read(&handoff.record_path).unwrap_err().kind(),
        std::io::ErrorKind::NotFound,
        "匹配的错误交接记录应清理"
    );
    assert!(
        transaction::backup_dir(&s.txdir).join("not-ours").exists(),
        "提交前不得删除备份区"
    );
    assert!(
        live_log.exists() && fs::read(&live_log).unwrap() == b"live dsh log must survive",
        "不得删除活 dsh 日志"
    );
    assert!(unrelated.exists(), "不得删除事务外文件");
    assert_ne!(fs::read(&handoff.record_path).ok(), Some(original_record));
    let state = transaction::load_transaction(&s.txdir)
        .unwrap()
        .state
        .unwrap();
    assert_eq!(
        state.phase,
        TransactionPhase::Aborted,
        "清理后必须留下真实提交前中止状态"
    );
    s.lock.release().unwrap();
}

#[test]
fn cleanup_refuses_replaced_handoff_but_still_cleans_own_staging() {
    let s = started("foreign");
    put_staging(&s);
    let previous = snapshot_retained(&s.config).unwrap();
    let handoff = owned_handoff(&s.config, "tx-port-cleanup");
    // 模拟另一记录已替换同一 retained 路径：清理不得以路径相同就删除它。
    let foreign = handoff.record_path.with_extension("json");
    let mut other = handoff.record.clone();
    other.run_id = "someone-else".to_string();
    let bytes = serde_json::to_vec_pretty(&other).unwrap();
    fs::write(&foreign, &bytes).unwrap();
    // Windows rename 可替换；Unix rename 也原子替换。外部记录在当前对象写入后换到同一路径。
    let rename_result = fs::rename(&foreign, &handoff.record_path);
    if rename_result.is_err() {
        // 某些文件系统不允许覆盖；删除测试自己的旧记录后换入也是同一“当前内容不匹配”状态。
        fs::remove_file(&handoff.record_path).unwrap();
        fs::rename(&foreign, &handoff.record_path).unwrap();
    }
    let error = cleanup_preclaim(&s.config, &s.txdir, Some(&handoff), Some(&previous))
        .expect_err("别人的交接记录必须拒绝删除");
    assert!(
        error.contains("已被其他记录替换"),
        "拒绝原因必须明确指向归属不符：{error}"
    );
    assert_eq!(
        fs::read(&handoff.record_path).unwrap(),
        bytes,
        "非本次交接记录必须逐字节保留"
    );
    assert!(!transaction::package_dir(&s.txdir).exists());
    assert!(!transaction::unpacked_dir(&s.txdir).exists());
    let state = transaction::load_transaction(&s.txdir)
        .unwrap()
        .state
        .unwrap();
    assert_eq!(state.phase, TransactionPhase::Aborted);
    s.lock.release().unwrap();
}

#[test]
fn absent_handoff_is_not_an_error_and_does_not_touch_live_log() {
    let s = started("absent");
    put_staging(&s);
    let live_log = s.config.parent().unwrap().join("live-dsh.log");
    fs::write(&live_log, b"still alive").unwrap();
    let previous = snapshot_retained(&s.config).unwrap();
    let handoff = owned_handoff(&s.config, "tx-port-cleanup");
    fs::remove_file(&handoff.record_path).unwrap();
    cleanup_preclaim(&s.config, &s.txdir, Some(&handoff), Some(&previous)).unwrap();
    assert_eq!(fs::read(&live_log).unwrap(), b"still alive");
    assert_eq!(
        transaction::load_transaction(&s.txdir)
            .unwrap()
            .state
            .unwrap()
            .phase,
        TransactionPhase::Aborted
    );
    s.lock.release().unwrap();
}

#[test]
fn cleanup_is_idempotent_on_already_aborted_transaction() {
    let s = started("terminal");
    put_staging(&s);
    let receipt = dsh_web_launcher::update::recovery::abort_before_commit(
        &s.config,
        &s.txdir,
        "already aborted",
    )
    .unwrap();
    assert_eq!(
        receipt.status,
        dsh_web_launcher::update::recovery::RecoveryStatus::Aborted
    );
    cleanup_preclaim(&s.config, &s.txdir, None, None).unwrap();
    assert_eq!(
        transaction::load_transaction(&s.txdir)
            .unwrap()
            .state
            .unwrap()
            .phase,
        TransactionPhase::Aborted
    );
    s.lock.release().unwrap();
}
