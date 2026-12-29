#![cfg(unix)]
#![allow(dead_code)]
//! CR-20：受管安装的全有或全无文件切换（tests/update_switch.rs）。
//!
//! 覆盖：
//! - 独立包装根（macOS .app）：先完整旧版镜像到事务 backup/ 并写日志；同父目录暂存新版、
//!   隔离旧根、换入新根；成功只推进到 switched，不写成功结果，不轮换 CR-23 备份。
//! - 共享根（Windows 布局，Unix 上用相同路径语义测试）：先备份白名单受管文件，再逐项同目录
//!   临时文件 + 原子重命名；保留 config、日志、dsh 数据与无关用户文件。
//! - 可注入文件系统在复制、建目录、重命名、同步、删除等每一步失败：断言回滚完成
//!   （rolled-back-switch-failed）或回滚失败如实记录（rollback-failed），无混合安装、
//!   旧版仍完整可启动且受管；已存在且一致的备份不被覆盖。
//! - 校验拒绝：非受管旧安装、非法阶段、备份区非空、受管目标越界/白名单外、缺少必需文件、
//!   来源/备份路径不匹配、已有备份内容不一致，均零副作用。

#[path = "support/mod.rs"]
mod support;

use dsh_web_launcher::retention::config_dir;
use dsh_web_launcher::update::switch::{
    self, StdSwitchFs, SwitchEntryKind, SwitchFailureStage, SwitchFs, SwitchLayout,
};
use dsh_web_launcher::update::transaction as tx;
use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use support::TestDir;

type TreeSnapshot = BTreeMap<String, (char, u32, Vec<u8>)>;

fn snapshot_tree(root: &Path) -> TreeSnapshot {
    let mut out = BTreeMap::new();
    if !root.exists() {
        return out;
    }
    fn walk(root: &Path, current: &Path, out: &mut TreeSnapshot) {
        let meta = fs::symlink_metadata(current).expect("symlink_metadata");
        let rel = current
            .strip_prefix(root)
            .expect("strip_prefix")
            .to_string_lossy()
            .into_owned();
        if meta.file_type().is_symlink() {
            let target = fs::read_link(current).expect("read_link");
            out.insert(rel, ('l', 0, target.to_string_lossy().as_bytes().to_vec()));
        } else if meta.is_dir() {
            out.insert(
                rel.clone(),
                ('d', meta.permissions().mode() & 0o777, Vec::new()),
            );
            let mut names: Vec<String> = fs::read_dir(current)
                .expect("read_dir")
                .map(|entry| {
                    entry
                        .expect("entry")
                        .file_name()
                        .into_string()
                        .expect("utf8")
                })
                .collect();
            names.sort();
            for name in names {
                walk(root, &current.join(name), out);
            }
        } else if meta.is_file() {
            let bytes = fs::read(current).expect("read file");
            out.insert(rel, ('f', meta.permissions().mode() & 0o777, bytes));
        } else {
            out.insert(rel, ('?', 0, Vec::new()));
        }
    }
    walk(root, root, &mut out);
    out
}

fn write_script(path: &Path, body: &str) {
    fs::create_dir_all(path.parent().expect("parent")).expect("create parent");
    fs::write(path, body).expect("write script");
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).expect("chmod 755");
}

fn marker_json(version: &str, platform: &str, managed: bool) -> String {
    let (arch, entrypoint) = match platform {
        "macos-x64" => ("x64", "Contents/MacOS/dsh-web-launcher"),
        "macos-arm64" => ("arm64", "Contents/MacOS/dsh-web-launcher"),
        "windows-x64" => ("x64", "dsh-web-launcher.exe"),
        other => panic!("unexpected platform {other}"),
    };
    format!(
        "{{\"schemaVersion\":1,\"version\":\"{version}\",\"platform\":\"{platform}\",\"arch\":\"{arch}\",\"entrypoint\":\"{entrypoint}\",\"managed\":{managed}}}"
    )
}

fn write_macos_app(app_root: &Path, version: &str, platform: &str, managed: bool) {
    let entry = app_root.join("Contents/MacOS/dsh-web-launcher");
    write_script(
        &entry,
        &format!("#!/bin/sh\nprintf '%s\\n' 'launcher-{version}'\n"),
    );
    fs::create_dir_all(app_root.join("Contents/Resources")).expect("Resources");
    fs::write(
        app_root.join("Contents/Resources/launcher-install.json"),
        marker_json(version, platform, managed),
    )
    .expect("marker");
    fs::write(
        app_root.join("Contents/Info.plist"),
        format!("<plist><dict><key>CFBundleShortVersionString</key><string>{version}</string></dict></plist>"),
    )
    .expect("Info.plist");
    fs::write(app_root.join("Contents/PkgInfo"), "APPL????").expect("PkgInfo");
    fs::write(
        app_root.join("Contents/Resources/AppIcon.icns"),
        "icns-dummy",
    )
    .expect("AppIcon");
    fs::write(app_root.join("README.md"), format!("README {version}")).expect("README");
}

fn write_windows_install(root: &Path, version: &str, platform: &str, managed: bool) {
    fs::create_dir_all(root).expect("windows root");
    write_script(
        &root.join("dsh-web-launcher.exe"),
        &format!("#!/bin/sh\nprintf '%s\\n' 'launcher-{version}'\n"),
    );
    fs::write(
        &root.join("launcher-install.json"),
        marker_json(version, platform, managed),
    )
    .expect("marker");
    fs::write(
        &root.join("README.md"),
        format!("# dsh-web-launcher {version}\n"),
    )
    .expect("README");
}

fn managed_rows(install_root: &Path, rels: &[&str]) -> Vec<tx::TransactionPath> {
    rels.iter()
        .map(|rel| {
            tx::TransactionPath::new(
                install_root.join(rel).to_string_lossy().into_owned(),
                format!("unpacked/{rel}"),
                format!("backup/{rel}"),
            )
        })
        .collect()
}

const WINDOWS_RELS: &[&str] = &["dsh-web-launcher.exe", "launcher-install.json", "README.md"];

fn config_for(temp: &TestDir) -> PathBuf {
    temp.join("config.json")
}

fn begin_macos_tx(temp: &TestDir, tx_id: &str, old: &str, new: &str) -> (PathBuf, PathBuf) {
    let config = config_for(temp);
    let install_root = temp.join("DSH Web Launcher.app");
    let executable = install_root.join("Contents/MacOS/dsh-web-launcher");
    let spec = tx::TransactionSpec {
        transaction_id: Some(tx_id.to_string()),
        version: new.to_string(),
        install_root: install_root.to_string_lossy().into_owned(),
        managed_paths: vec![tx::TransactionPath::new(
            executable.to_string_lossy().into_owned(),
            "unpacked/DSH Web Launcher.app/Contents/MacOS/dsh-web-launcher".to_string(),
            "backup/DSH Web Launcher.app/Contents/MacOS/dsh-web-launcher".to_string(),
        )],
        launch_context: tx::LaunchContext {
            executable: executable.to_string_lossy().into_owned(),
            args: vec!["serve".to_string()],
            config_path: config.to_string_lossy().into_owned(),
            platform: "macos-arm64".to_string(),
            current_version: old.to_string(),
            pid: std::process::id(),
            started_at: "2026-12-26T04:00:00Z".to_string(),
        },
    };
    tx::begin_transaction(&config, &spec).expect("begin_transaction");
    let tx_dir = tx::transaction_dir(&config, tx_id).expect("tx dir");
    (tx_dir, install_root)
}

fn begin_windows_tx(
    temp: &TestDir,
    tx_id: &str,
    old: &str,
    new: &str,
    rels: &[&str],
) -> (PathBuf, PathBuf) {
    let config = config_for(temp);
    let install_root = temp.join("install-root");
    let executable = install_root.join("dsh-web-launcher.exe");
    let spec = tx::TransactionSpec {
        transaction_id: Some(tx_id.to_string()),
        version: new.to_string(),
        install_root: install_root.to_string_lossy().into_owned(),
        managed_paths: managed_rows(&install_root, rels),
        launch_context: tx::LaunchContext {
            executable: executable.to_string_lossy().into_owned(),
            args: vec!["serve".to_string()],
            config_path: config.to_string_lossy().into_owned(),
            platform: "windows-x64".to_string(),
            current_version: old.to_string(),
            pid: std::process::id(),
            started_at: "2026-12-26T04:00:00Z".to_string(),
        },
    };
    tx::begin_transaction(&config, &spec).expect("begin_transaction");
    let tx_dir = tx::transaction_dir(&config, tx_id).expect("tx dir");
    (tx_dir, install_root)
}

fn tx_state(dir: &Path) -> tx::TransactionState {
    tx::load_transaction(dir)
        .expect("load_transaction")
        .state
        .expect("transaction state")
}

fn advance_plain(dir: &Path, phase: tx::TransactionPhase) {
    tx::advance_transaction_phase(dir, phase, None, None, None)
        .unwrap_or_else(|err| panic!("推进 {} 失败：{err}", phase.as_str()));
}

fn drive_to_phase(dir: &Path, target: tx::TransactionPhase) {
    for phase in [
        tx::TransactionPhase::Downloading,
        tx::TransactionPhase::Verifying,
        tx::TransactionPhase::Unpacked,
        tx::TransactionPhase::HandoffPrepared,
        tx::TransactionPhase::CommitPending,
        tx::TransactionPhase::Switching,
    ] {
        if tx_state(dir).phase == target {
            return;
        }
        advance_plain(dir, phase);
    }
    assert_eq!(tx_state(dir).phase, target, "未能推进到目标阶段");
}

fn setup_macos(
    temp: &TestDir,
    tx_id: &str,
    phase: tx::TransactionPhase,
) -> (PathBuf, PathBuf, PathBuf) {
    let (tx_dir, install_root) = begin_macos_tx(temp, tx_id, "1.2.3", "1.2.4");
    write_macos_app(&install_root, "1.2.3", "macos-arm64", true);
    write_macos_app(
        &tx_dir.join("unpacked/DSH Web Launcher.app"),
        "1.2.4",
        "macos-arm64",
        true,
    );
    drive_to_phase(&tx_dir, phase);
    (config_for(temp), tx_dir, install_root)
}

fn hidden_leftovers(parent: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(parent)
        .map(|iter| {
            iter.filter_map(|entry| entry.ok())
                .map(|entry| entry.file_name().into_string().unwrap_or_default())
                .filter(|name| name.starts_with(".dsh-web-launcher-"))
                .collect()
        })
        .unwrap_or_default();
    names.sort();
    names
}

fn check_switched_state(
    tx_dir: &Path,
    expected_layout: SwitchLayout,
    install_root: &Path,
    new_version: &str,
) {
    let state = tx_state(tx_dir);
    assert_eq!(state.phase, tx::TransactionPhase::Switched);
    assert!(
        state.result.is_none(),
        "切换成功不得写成功结果（由 CR-21 负责）"
    );
    assert!(state.rollback_reason.is_none());
    let _ = expected_layout;
    match expected_layout {
        SwitchLayout::BundleRoot => {
            let marker =
                fs::read_to_string(install_root.join("Contents/Resources/launcher-install.json"))
                    .unwrap();
            assert!(
                marker.contains(&format!("\"{new_version}\"")),
                "新 marker：{marker}"
            );
            let entry =
                fs::read_to_string(install_root.join("Contents/MacOS/dsh-web-launcher")).unwrap();
            assert!(
                entry.contains(&format!("launcher-{new_version}")),
                "新入口：{entry}"
            );
        }
        SwitchLayout::SharedRoot => {
            let marker = fs::read_to_string(install_root.join("launcher-install.json")).unwrap();
            assert!(
                marker.contains(&format!("\"{new_version}\"")),
                "新 marker：{marker}"
            );
            let entry = fs::read_to_string(install_root.join("dsh-web-launcher.exe")).unwrap();
            assert!(
                entry.contains(&format!("launcher-{new_version}")),
                "新入口：{entry}"
            );
            let readme = fs::read_to_string(install_root.join("README.md")).unwrap();
            assert!(readme.contains(new_version), "新 README：{readme}");
        }
    }
}

// ---------------------------------------------------------------------------
// 1. macOS 独立包装根：成功路径
// ---------------------------------------------------------------------------

#[test]
fn macos_bundle_root_success_from_commit_pending_switches_complete_app_and_keeps_snapshot() {
    let mut temp = TestDir::new("cr20-macos-success");
    let (config, tx_dir, install_root) =
        setup_macos(&temp, "tx-macos-1", tx::TransactionPhase::CommitPending);
    let old_tree = snapshot_tree(&install_root);
    let outcome = switch::switch_managed_install(&config, &tx_dir).expect("切换应成功");
    assert_eq!(outcome.layout, SwitchLayout::BundleRoot);
    assert_eq!(outcome.phase, tx::TransactionPhase::Switched);
    assert_eq!(
        outcome.replaced_targets,
        vec![install_root.to_string_lossy().into_owned()]
    );
    assert!(
        outcome.warnings.is_empty(),
        "warnings: {:?}",
        outcome.warnings
    );
    check_switched_state(&tx_dir, SwitchLayout::BundleRoot, &install_root, "1.2.4");

    // 事务备份区为完整旧版镜像（满足 CR-23 locate_snapshot_root 入口要求）。
    let backup_app = tx_dir.join("backup/DSH Web Launcher.app");
    assert_eq!(snapshot_tree(&backup_app), old_tree);
    let backup_entry = backup_app.join("Contents/MacOS/dsh-web-launcher");
    assert_ne!(
        fs::metadata(&backup_entry).unwrap().permissions().mode() & 0o111,
        0
    );
    assert!(
        fs::read_to_string(&backup_entry)
            .unwrap()
            .contains("launcher-1.2.3")
    );
    assert_eq!(fs::read_dir(&tx_dir.join("backup")).unwrap().count(), 1);

    // 同父目录不残留隐藏暂存/隔离目录。
    assert_eq!(
        hidden_leftovers(install_root.parent().unwrap()),
        Vec::<String>::new()
    );

    // 日志步骤 seq 连续，含 Backup/Note/Replace。
    let steps = tx::read_switch_log(&tx_dir).expect("read switch log");
    assert!(steps.len() >= 4);
    for (index, step) in steps.iter().enumerate() {
        assert_eq!(step.seq as usize, index + 1);
    }
    let kinds: Vec<tx::SwitchStepKind> = steps.iter().map(|s| s.kind.clone()).collect();
    assert!(kinds.contains(&tx::SwitchStepKind::Backup));
    assert!(kinds.contains(&tx::SwitchStepKind::Replace));
    assert!(kinds.contains(&tx::SwitchStepKind::Note));
    assert_eq!(outcome.steps, steps);

    // 不得轮换 CR-23 previous-version 备份索引。
    assert!(
        !config_dir(&config)
            .join("updater/backup-index.json")
            .exists()
    );
    assert!(
        !config_dir(&config)
            .join("updater/previous-version")
            .exists()
    );
    temp.keep();
}

// ---------------------------------------------------------------------------
// 2. macOS 独立包装根：每步注入失败与回滚
// ---------------------------------------------------------------------------

#[derive(Default)]
struct Faults {
    fail_at: Vec<String>,
    counts: BTreeMap<String, usize>,
}

impl Faults {
    fn should_fail(&mut self, op: &str) -> io::Result<()> {
        let count = self.counts.entry(op.to_string()).or_insert(0);
        *count += 1;
        let label = format!("{op}#{count}");
        if self.fail_at.iter().any(|item| item == &label || item == op) {
            Err(io::Error::other(format!("injected failure at {label}")))
        } else {
            Ok(())
        }
    }
}

struct FaultyFs {
    inner: StdSwitchFs,
    faults: Arc<Mutex<Faults>>,
}

impl FaultyFs {
    fn new(faults: Arc<Mutex<Faults>>) -> Self {
        Self {
            inner: StdSwitchFs,
            faults,
        }
    }
    fn check(&self, op: &str) -> io::Result<()> {
        self.faults.lock().unwrap().should_fail(op)
    }
}

impl SwitchFs for FaultyFs {
    fn kind(&self, path: &Path) -> io::Result<SwitchEntryKind> {
        self.inner.kind(path)
    }
    fn read_dir_names(&self, path: &Path) -> io::Result<Vec<String>> {
        self.inner.read_dir_names(path)
    }
    fn read_file(&self, path: &Path) -> io::Result<Vec<u8>> {
        self.inner.read_file(path)
    }
    fn read_link(&self, path: &Path) -> io::Result<PathBuf> {
        self.inner.read_link(path)
    }
    fn create_dir(&self, path: &Path) -> io::Result<()> {
        self.check("create_dir")?;
        self.inner.create_dir(path)
    }
    fn copy_file(&self, src: &Path, dst: &Path) -> io::Result<()> {
        self.check("copy_file")?;
        self.inner.copy_file(src, dst)
    }
    fn copy_symlink(&self, target: &Path, link: &Path) -> io::Result<()> {
        self.check("copy_symlink")?;
        self.inner.copy_symlink(target, link)
    }
    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        self.check("rename")?;
        self.inner.rename(from, to)
    }
    fn remove_file(&self, path: &Path) -> io::Result<()> {
        self.check("remove_file")?;
        self.inner.remove_file(path)
    }
    fn remove_dir_all(&self, path: &Path) -> io::Result<()> {
        self.check("remove_dir_all")?;
        self.inner.remove_dir_all(path)
    }
    fn sync_dir(&self, dir: &Path) -> io::Result<()> {
        self.check("sync_dir")?;
        self.inner.sync_dir(dir)
    }
}

const INJECTABLE_OPS: &[&str] = &[
    "create_dir",
    "copy_file",
    "copy_symlink",
    "rename",
    "remove_file",
    "remove_dir_all",
    "sync_dir",
];

#[test]
fn macos_every_injected_failure_rolls_back_to_complete_old_app() {
    // 扫描正常路径中每个操作被调用的次数。
    let mut scan_temp = TestDir::new("cr20-macos-fault-scan");
    let (config, tx_dir, _install_root) =
        setup_macos(&scan_temp, "tx-macos-scan", tx::TransactionPhase::Switching);
    let scan_faults = Arc::new(Mutex::new(Faults::default()));
    let scan_fs = FaultyFs::new(scan_faults.clone());
    switch::switch_managed_install_with(&config, &tx_dir, &scan_fs).expect("正常路径应成功");
    let counts = scan_faults.lock().unwrap().counts.clone();
    scan_temp.keep();

    let mut labels: Vec<String> = Vec::new();
    for (op, count) in &counts {
        if INJECTABLE_OPS.contains(&op.as_str()) {
            for index in 1..=*count {
                labels.push(format!("{op}#{index}"));
            }
        }
    }
    assert!(labels.len() >= 5, "应枚举多个 macOS 注入点：{labels:?}");
    let mut rolled_back_count = 0usize;
    let mut success_with_fault_count = 0usize;
    let mut rollback_failed_count = 0usize;

    for label in &labels {
        let mut temp = TestDir::new(&format!("cr20-macos-fault-{}", label.replace('#', "-")));
        let (config, tx_dir, install_root) =
            setup_macos(&temp, "tx-macos-fault", tx::TransactionPhase::Switching);
        let old_tree = snapshot_tree(&install_root);
        let faults = Arc::new(Mutex::new(Faults {
            fail_at: vec![label.clone()],
            counts: BTreeMap::new(),
        }));
        let fs = FaultyFs::new(faults);
        let outcome = switch::switch_managed_install_with(&config, &tx_dir, &fs);
        let state = tx_state(&tx_dir);
        match outcome {
            Ok(success) => {
                // 例如成功换入后清理隔离旧目录时的 remove_dir_all/sync_dir 失败：只告警，仍为 switched。
                success_with_fault_count += 1;
                assert_eq!(
                    state.phase,
                    tx::TransactionPhase::Switched,
                    "{label}: {success:?}"
                );
                assert!(state.result.is_none(), "{label}");
                assert!(
                    !success.warnings.is_empty(),
                    "{label}: 注入点发生在成功收尾，应产生 warning"
                );
                check_switched_state(&tx_dir, SwitchLayout::BundleRoot, &install_root, "1.2.4");
                assert_eq!(
                    snapshot_tree(&tx_dir.join("backup/DSH Web Launcher.app")),
                    old_tree,
                    "{label}"
                );
            }
            Err(error) => {
                assert!(
                    matches!(
                        error.stage,
                        SwitchFailureStage::Backup | SwitchFailureStage::Replace
                    ),
                    "{label}: 失败阶段应为备份或替换：{:?}",
                    error.stage
                );
                assert!(
                    matches!(
                        state.phase,
                        tx::TransactionPhase::RolledBackSwitchFailed
                            | tx::TransactionPhase::RollbackFailed
                    ),
                    "{label}: 失败后应为终态，实际 {}：{error}",
                    state.phase.as_str()
                );
                assert_eq!(error.phase, Some(state.phase), "{label}: {error}");
                if state.phase == tx::TransactionPhase::RolledBackSwitchFailed {
                    rolled_back_count += 1;
                    assert!(error.rolled_back(), "{label}: {error}");
                    assert!(!error.rollback_failed);
                    let result = state.result.as_ref().expect("终态结果");
                    assert_eq!(
                        result.outcome,
                        tx::TransactionOutcome::ReplacementFailedRolledBack,
                        "{label}"
                    );
                    assert_eq!(
                        state.rollback_reason,
                        Some(tx::RollbackReason::SwitchFailed),
                        "{label}"
                    );
                    // 完整旧版回到安装位置，字节与旧树一致（无混合安装）。
                    assert_eq!(
                        snapshot_tree(&install_root),
                        old_tree,
                        "{label}: 回滚后应为完整旧版"
                    );
                    // 备份在替换开始前已完整写入；若失败发生在备份复制中途，则允许部分备份
                    // （此时尚未开始替换，安装位置未被改动），已有备份内容必须与旧版一致。
                    let backup_tree = snapshot_tree(&tx_dir.join("backup/DSH Web Launcher.app"));
                    let backup_complete = backup_tree == old_tree;
                    if error.stage == SwitchFailureStage::Replace {
                        assert!(backup_complete, "{label}: 开始替换前备份必须完整");
                    } else {
                        for (rel, entry) in &backup_tree {
                            let old_entry = old_tree.get(rel).unwrap_or_else(|| {
                                panic!("{label}: 备份中出现旧版没有的条目 {rel}")
                            });
                            assert_eq!(entry, old_entry, "{label}: 备份条目应等于旧版 {rel}");
                        }
                    }
                    if backup_complete {
                        assert_eq!(
                            snapshot_tree(&tx_dir.join("backup/DSH Web Launcher.app")),
                            old_tree,
                            "{label}: 备份应保留"
                        );
                    }
                    // 回滚后同父目录不残留隐藏暂存/隔离/失败目录。
                    assert_eq!(
                        hidden_leftovers(install_root.parent().unwrap()),
                        Vec::<String>::new(),
                        "{label}"
                    );
                } else {
                    rollback_failed_count += 1;
                    assert!(
                        error.rollback_failed,
                        "{label}: rollback-failed 必须标记 rollback_failed：{error}"
                    );
                    assert!(!error.rolled_back(), "{label}");
                    assert_eq!(
                        state.result.as_ref().map(|r| r.outcome.clone()),
                        Some(tx::TransactionOutcome::RollbackFailed),
                        "{label}"
                    );
                    assert_eq!(
                        state.rollback_reason,
                        Some(tx::RollbackReason::SwitchFailed),
                        "{label}"
                    );
                    assert!(!error.diagnostics.is_empty(), "{label}: 回滚失败应有诊断");
                }
            }
        }
        temp.keep();
    }
    assert!(
        rolled_back_count >= 1,
        "至少应有一个注入点在回滚后成功收敛：labels={labels:?}"
    );
    let _ = (success_with_fault_count, rollback_failed_count);
}

// ---------------------------------------------------------------------------
// 3. macOS 校验阶段拒绝（零副作用）
// ---------------------------------------------------------------------------

fn expect_validation_reject(temp: &TestDir, config: &Path, tx_dir: &Path, needle: &str) {
    let state = tx_state(tx_dir);
    let install_root = PathBuf::from(&state.install_root);
    let before_install = snapshot_tree(&install_root);
    let before_phase = state.phase;
    let before_revision = state.revision;
    let before_log = tx::read_switch_log(tx_dir).ok();
    let error = switch::switch_managed_install(config, tx_dir).expect_err("应拒绝切换");
    assert_eq!(error.stage, SwitchFailureStage::Validation, "{error}");
    assert!(!error.rolled_back(), "{error}");
    assert!(
        error.message.contains(needle),
        "错误信息应含 {needle}：{error}"
    );
    assert_eq!(
        snapshot_tree(&install_root),
        before_install,
        "校验失败不得改动安装位置"
    );
    let after = tx_state(tx_dir);
    assert_eq!(after.phase, before_phase, "校验失败不得推进事务阶段");
    assert_eq!(after.revision, before_revision, "校验失败不得改写事务状态");
    if let Some(log) = before_log {
        assert_eq!(
            tx::read_switch_log(tx_dir).unwrap(),
            log,
            "校验失败不得写切换日志"
        );
    }
    let _ = temp;
}

#[test]
fn validation_rejects_non_managed_old_install_missing_unpacked_and_backup_conflicts() {
    // 非受管旧安装（marker managed=false）：拒绝，零副作用。
    let mut temp = TestDir::new("cr20-reject-nonmanaged");
    let (config, tx_dir, install_root) = setup_macos(
        &temp,
        "tx-reject-nonmanaged",
        tx::TransactionPhase::Switching,
    );
    write_macos_app(&install_root, "1.2.3", "macos-arm64", false);
    expect_validation_reject(&temp, &config, &tx_dir, "受管");
    temp.keep();

    // 解包区缺失新版应用包。
    let mut temp = TestDir::new("cr20-reject-no-unpacked");
    let (config, tx_dir, _install_root) =
        setup_macos(&temp, "tx-reject-unpacked", tx::TransactionPhase::Switching);
    fs::remove_dir_all(tx_dir.join("unpacked/DSH Web Launcher.app/Contents")).unwrap();
    expect_validation_reject(&temp, &config, &tx_dir, "新版应用包");
    temp.keep();

    // backup/ 非空：拒绝覆盖已有备份。
    let mut temp = TestDir::new("cr20-reject-backup-nonempty");
    let (config, tx_dir, _install_root) =
        setup_macos(&temp, "tx-reject-backup", tx::TransactionPhase::Switching);
    fs::write(tx_dir.join("backup/existing.bin"), "keep").unwrap();
    expect_validation_reject(&temp, &config, &tx_dir, "非空");
    assert_eq!(
        fs::read(tx_dir.join("backup/existing.bin")).unwrap(),
        b"keep"
    );
    temp.keep();

    // 非法阶段（早于 commit-pending）：拒绝。
    let mut temp = TestDir::new("cr20-reject-phase");
    let (config, tx_dir, _install_root) =
        setup_macos(&temp, "tx-reject-phase", tx::TransactionPhase::Unpacked);
    expect_validation_reject(&temp, &config, &tx_dir, "只有 commit-pending 或 switching");
    temp.keep();

    // 未知目录名 / 越出事务根：拒绝。
    let mut temp = TestDir::new("cr20-reject-paths");
    let config = config_for(&temp);
    let bad_name = config_dir(&config).join("updater/transactions/../bogus");
    fs::create_dir_all(&bad_name).unwrap();
    let error = switch::switch_managed_install(&config, &bad_name).expect_err("越界目录应拒绝");
    assert_eq!(error.stage, SwitchFailureStage::Validation);
    let valid_dir = config_dir(&config).join("updater/transactions/tx-empty");
    fs::create_dir_all(&valid_dir).unwrap();
    let error = switch::switch_managed_install(&config, &valid_dir).expect_err("空事务应拒绝");
    assert_eq!(error.stage, SwitchFailureStage::Validation);
    temp.keep();
}

// ---------------------------------------------------------------------------
// 4. Windows 共享根：成功路径
// ---------------------------------------------------------------------------

fn setup_windows(
    temp: &TestDir,
    tx_id: &str,
    phase: tx::TransactionPhase,
) -> (PathBuf, PathBuf, PathBuf) {
    let (tx_dir, install_root) = begin_windows_tx(temp, tx_id, "1.2.3", "1.2.4", WINDOWS_RELS);
    write_windows_install(&install_root, "1.2.3", "windows-x64", true);
    fs::write(install_root.join("user-notes.txt"), "keep my notes").unwrap();
    fs::create_dir_all(install_root.join("dsh-data")).unwrap();
    fs::write(
        install_root.join("dsh-data/session.json"),
        "{\"keep\":true}",
    )
    .unwrap();
    fs::write(install_root.join("debug.log"), "old log line").unwrap();
    write_windows_install(&tx_dir.join("unpacked"), "1.2.4", "windows-x64", true);
    drive_to_phase(&tx_dir, phase);
    (config_for(temp), tx_dir, install_root)
}

#[test]
fn windows_shared_root_replaces_only_managed_files_and_preserves_user_data() {
    let mut temp = TestDir::new("cr20-win-success");
    let (config, tx_dir, install_root) =
        setup_windows(&temp, "tx-win-1", tx::TransactionPhase::CommitPending);
    let unrelated_before = (
        fs::read(install_root.join("user-notes.txt")).unwrap(),
        fs::read(install_root.join("dsh-data/session.json")).unwrap(),
        fs::read(install_root.join("debug.log")).unwrap(),
    );
    let old_exe = fs::read(install_root.join("dsh-web-launcher.exe")).unwrap();
    let old_marker = fs::read(install_root.join("launcher-install.json")).unwrap();
    let old_readme = fs::read(install_root.join("README.md")).unwrap();
    let old_tree = snapshot_tree(&install_root);

    let outcome = switch::switch_managed_install(&config, &tx_dir).expect("切换应成功");
    assert_eq!(outcome.layout, SwitchLayout::SharedRoot);
    assert_eq!(outcome.phase, tx::TransactionPhase::Switched);
    assert_eq!(outcome.replaced_targets.len(), 3);
    assert!(
        outcome.warnings.is_empty(),
        "warnings: {:?}",
        outcome.warnings
    );
    check_switched_state(&tx_dir, SwitchLayout::SharedRoot, &install_root, "1.2.4");

    // 无关用户数据、dsh 数据与日志字节未变；目录集合不变（无隐藏临时文件残留）。
    assert_eq!(
        (
            fs::read(install_root.join("user-notes.txt")).unwrap(),
            fs::read(install_root.join("dsh-data/session.json")).unwrap(),
            fs::read(install_root.join("debug.log")).unwrap(),
        ),
        unrelated_before
    );
    assert_eq!(hidden_leftovers(&install_root), Vec::<String>::new());
    let new_tree = snapshot_tree(&install_root);
    for key in new_tree.keys() {
        assert!(old_tree.contains_key(key), "不应新增未声明文件：{key}");
    }
    for key in old_tree.keys() {
        assert!(new_tree.contains_key(key), "不应删除已有文件：{key}");
    }

    // 事务备份区保存旧版三个受管文件（可启动入口）。
    assert_eq!(
        fs::read(tx_dir.join("backup/dsh-web-launcher.exe")).unwrap(),
        old_exe
    );
    assert_eq!(
        fs::read(tx_dir.join("backup/launcher-install.json")).unwrap(),
        old_marker
    );
    assert_eq!(
        fs::read(tx_dir.join("backup/README.md")).unwrap(),
        old_readme
    );
    assert_ne!(
        fs::metadata(tx_dir.join("backup/dsh-web-launcher.exe"))
            .unwrap()
            .permissions()
            .mode()
            & 0o111,
        0
    );

    // 切换日志：3 个 Backup + 3 个 Replace；seq 连续。
    let steps = tx::read_switch_log(&tx_dir).unwrap();
    for (index, step) in steps.iter().enumerate() {
        assert_eq!(step.seq as usize, index + 1);
    }
    assert_eq!(
        steps
            .iter()
            .filter(|s| s.kind == tx::SwitchStepKind::Backup)
            .count(),
        3
    );
    assert_eq!(
        steps
            .iter()
            .filter(|s| s.kind == tx::SwitchStepKind::Replace)
            .count(),
        3
    );
    let state = tx_state(&tx_dir);
    assert_eq!(state.phase, tx::TransactionPhase::Switched);
    assert!(state.result.is_none());
    temp.keep();
}

#[test]
fn windows_does_not_touch_existing_previous_version_backup_or_index_and_succeeds() {
    let mut temp = TestDir::new("cr20-win-no-rotate");
    let (config, tx_dir, _install_root) =
        setup_windows(&temp, "tx-win-norotate", tx::TransactionPhase::Switching);
    let updater = config_dir(&config).join("updater");
    fs::create_dir_all(updater.join("previous-version/install-root")).unwrap();
    let index_path = updater.join("backup-index.json");
    fs::write(&index_path, "{\"schemaVersion\":1}").unwrap();
    let before = fs::read(&index_path).unwrap();
    let outcome = switch::switch_managed_install(&config, &tx_dir).expect("切换应成功");
    assert_eq!(outcome.phase, tx::TransactionPhase::Switched);
    assert_eq!(
        fs::read(&index_path).unwrap(),
        before,
        "CR-20 不得改写 CR-23 备份索引"
    );
    temp.keep();
}

// ---------------------------------------------------------------------------
// 5. Windows 共享根：每步注入失败与回滚
// ---------------------------------------------------------------------------

#[test]
fn windows_every_injected_failure_leaves_no_mixed_install_and_restores_old() {
    let mut scan_temp = TestDir::new("cr20-win-fault-scan");
    let (config, tx_dir, _install_root) =
        setup_windows(&scan_temp, "tx-win-scan", tx::TransactionPhase::Switching);
    let scan_faults = Arc::new(Mutex::new(Faults::default()));
    let scan_fs = FaultyFs::new(scan_faults.clone());
    switch::switch_managed_install_with(&config, &tx_dir, &scan_fs).expect("正常路径应成功");
    let counts = scan_faults.lock().unwrap().counts.clone();
    scan_temp.keep();

    let mut labels: Vec<String> = Vec::new();
    for (op, count) in &counts {
        if INJECTABLE_OPS.contains(&op.as_str()) {
            for index in 1..=*count {
                labels.push(format!("{op}#{index}"));
            }
        }
    }
    assert!(labels.len() >= 6, "应枚举多个 Windows 注入点：{labels:?}");
    let mut rolled_back_count = 0usize;
    let mut saw_failure = 0usize;

    for label in &labels {
        let mut temp = TestDir::new(&format!("cr20-win-fault-{}", label.replace('#', "-")));
        let (config, tx_dir, install_root) =
            setup_windows(&temp, "tx-win-fault", tx::TransactionPhase::Switching);
        let old_exe = fs::read(install_root.join("dsh-web-launcher.exe")).unwrap();
        let old_marker = fs::read(install_root.join("launcher-install.json")).unwrap();
        let old_readme = fs::read(install_root.join("README.md")).unwrap();
        let old_notes = fs::read(install_root.join("user-notes.txt")).unwrap();
        let old_tree = snapshot_tree(&install_root);
        let faults = Arc::new(Mutex::new(Faults {
            fail_at: vec![label.clone()],
            counts: BTreeMap::new(),
        }));
        let fs = FaultyFs::new(faults);
        let outcome = switch::switch_managed_install_with(&config, &tx_dir, &fs);
        let state = tx_state(&tx_dir);
        match outcome {
            Ok(success) => {
                assert_eq!(
                    state.phase,
                    tx::TransactionPhase::Switched,
                    "{label}: {success:?}"
                );
                assert_eq!(
                    hidden_leftovers(&install_root),
                    Vec::<String>::new(),
                    "{label}"
                );
                check_switched_state(&tx_dir, SwitchLayout::SharedRoot, &install_root, "1.2.4");
            }
            Err(error) => {
                saw_failure += 1;
                assert!(
                    matches!(
                        state.phase,
                        tx::TransactionPhase::RolledBackSwitchFailed
                            | tx::TransactionPhase::RollbackFailed
                    ),
                    "{label}: 失败后应为终态，实际 {}：{error}",
                    state.phase.as_str()
                );
                assert_eq!(error.phase, Some(state.phase), "{label}: {error}");
                assert_eq!(
                    fs::read(install_root.join("user-notes.txt")).unwrap(),
                    old_notes,
                    "{label}"
                );
                if state.phase == tx::TransactionPhase::RolledBackSwitchFailed {
                    rolled_back_count += 1;
                    assert!(error.rolled_back(), "{label}: {error}");
                    // 三个受管文件全部回到旧版字节，绝无混合安装。
                    assert_eq!(
                        fs::read(install_root.join("dsh-web-launcher.exe")).unwrap(),
                        old_exe,
                        "{label}"
                    );
                    assert_eq!(
                        fs::read(install_root.join("launcher-install.json")).unwrap(),
                        old_marker,
                        "{label}"
                    );
                    assert_eq!(
                        fs::read(install_root.join("README.md")).unwrap(),
                        old_readme,
                        "{label}"
                    );
                    assert_eq!(
                        snapshot_tree(&install_root),
                        old_tree,
                        "{label}: 回滚后安装树应与旧版一致"
                    );
                    let result = state.result.as_ref().expect("result");
                    assert_eq!(
                        result.outcome,
                        tx::TransactionOutcome::ReplacementFailedRolledBack,
                        "{label}"
                    );
                    assert_eq!(
                        state.rollback_reason,
                        Some(tx::RollbackReason::SwitchFailed),
                        "{label}"
                    );
                    assert_eq!(
                        hidden_leftovers(&install_root),
                        Vec::<String>::new(),
                        "{label}: 不得残留临时文件"
                    );
                    // 进入替换阶段前必须已保存全部三份旧版备份；若失败发生在备份复制中途，
                    // 允许部分备份存在，但已写入的备份字节必须与旧版一致（不被覆盖）。
                    match error.stage {
                        SwitchFailureStage::Replace => {
                            assert_eq!(
                                fs::read(tx_dir.join("backup/dsh-web-launcher.exe")).unwrap(),
                                old_exe,
                                "{label}"
                            );
                            assert_eq!(
                                fs::read(tx_dir.join("backup/launcher-install.json")).unwrap(),
                                old_marker,
                                "{label}"
                            );
                            assert_eq!(
                                fs::read(tx_dir.join("backup/README.md")).unwrap(),
                                old_readme,
                                "{label}"
                            );
                        }
                        _ => {
                            for (name, expected) in [
                                ("dsh-web-launcher.exe", &old_exe),
                                ("launcher-install.json", &old_marker),
                                ("README.md", &old_readme),
                            ] {
                                let path = tx_dir.join("backup").join(name);
                                if path.exists() {
                                    assert_eq!(
                                        &fs::read(&path).unwrap(),
                                        expected,
                                        "{label}: 部分备份 {name} 应与旧版一致"
                                    );
                                }
                            }
                        }
                    }
                } else {
                    assert!(
                        error.rollback_failed,
                        "{label}: rollback-failed 必须标记 rollback_failed：{error}"
                    );
                    assert!(!error.rolled_back(), "{label}");
                    assert_eq!(
                        state.result.as_ref().map(|r| r.outcome.clone()),
                        Some(tx::TransactionOutcome::RollbackFailed),
                        "{label}"
                    );
                    assert_eq!(
                        state.rollback_reason,
                        Some(tx::RollbackReason::SwitchFailed),
                        "{label}"
                    );
                    assert!(!error.diagnostics.is_empty(), "{label}: 回滚失败应有诊断");
                }
            }
        }
        temp.keep();
    }
    assert!(
        rolled_back_count >= 1,
        "至少应有一个注入点在回滚后成功收敛：labels={labels:?}"
    );
    assert!(
        saw_failure >= 1,
        "至少应有注入点导致失败：labels={labels:?}"
    );
}

// ---------------------------------------------------------------------------
// 6. 备份复用、冲突拒绝、白名单与必需覆盖校验
// ---------------------------------------------------------------------------

#[test]
fn windows_existing_identical_backup_is_reused_and_conflicting_backup_is_rejected() {
    // 一致备份：复用且成功后不覆盖备份。
    let mut temp = TestDir::new("cr20-win-backup-reuse");
    let (config, tx_dir, install_root) =
        setup_windows(&temp, "tx-win-reuse", tx::TransactionPhase::Switching);
    let old_exe = fs::read(install_root.join("dsh-web-launcher.exe")).unwrap();
    let old_marker = fs::read(install_root.join("launcher-install.json")).unwrap();
    fs::write(tx_dir.join("backup/dsh-web-launcher.exe"), &old_exe).unwrap();
    fs::write(tx_dir.join("backup/launcher-install.json"), &old_marker).unwrap();
    let outcome = switch::switch_managed_install(&config, &tx_dir).expect("一致备份应复用并成功");
    assert_eq!(outcome.phase, tx::TransactionPhase::Switched);
    assert_eq!(
        fs::read(tx_dir.join("backup/dsh-web-launcher.exe")).unwrap(),
        old_exe
    );
    assert_eq!(
        fs::read(tx_dir.join("backup/launcher-install.json")).unwrap(),
        old_marker
    );
    check_switched_state(&tx_dir, SwitchLayout::SharedRoot, &install_root, "1.2.4");
    let steps = tx::read_switch_log(&tx_dir).unwrap();
    // 复用两个已有备份，只为 README.md 新记一条 Backup 日志。
    assert_eq!(
        steps
            .iter()
            .filter(|s| s.kind == tx::SwitchStepKind::Backup)
            .count(),
        1
    );
    temp.keep();

    // 冲突备份：拒绝且零副作用。
    let mut temp2 = TestDir::new("cr20-win-backup-conflict");
    let (config2, tx_dir2, install_root2) =
        setup_windows(&temp2, "tx-win-conflict", tx::TransactionPhase::Switching);
    fs::write(
        tx_dir2.join("backup/dsh-web-launcher.exe"),
        b"some other content",
    )
    .unwrap();
    let before_exe = fs::read(install_root2.join("dsh-web-launcher.exe")).unwrap();
    let error = switch::switch_managed_install(&config2, &tx_dir2).expect_err("冲突备份应拒绝");
    assert_eq!(error.stage, SwitchFailureStage::Validation, "{error}");
    assert_eq!(tx_state(&tx_dir2).phase, tx::TransactionPhase::Switching);
    assert_eq!(
        fs::read(install_root2.join("dsh-web-launcher.exe")).unwrap(),
        before_exe
    );
    assert_eq!(
        fs::read(tx_dir2.join("backup/dsh-web-launcher.exe")).unwrap(),
        b"some other content"
    );
    temp2.keep();
}

#[test]
fn windows_whitelist_required_coverage_source_and_bounds_are_enforced() {
    // 缺少必需白名单文件 README.md。
    let mut temp = TestDir::new("cr20-win-missing-required");
    let (tx_dir, install_root) = begin_windows_tx(
        &temp,
        "tx-win-missing",
        "1.2.3",
        "1.2.4",
        &["dsh-web-launcher.exe", "launcher-install.json"],
    );
    write_windows_install(&install_root, "1.2.3", "windows-x64", true);
    write_windows_install(&tx_dir.join("unpacked"), "1.2.4", "windows-x64", true);
    drive_to_phase(&tx_dir, tx::TransactionPhase::Switching);
    expect_validation_reject(&temp, &config_for(&temp), &tx_dir, "README.md");
    temp.keep();

    // 受管目标越出安装根（../outside.txt）。
    let mut temp = TestDir::new("cr20-win-out-of-bounds");
    let (tx_dir, install_root) =
        begin_windows_tx(&temp, "tx-win-oob", "1.2.3", "1.2.4", WINDOWS_RELS);
    write_windows_install(&install_root, "1.2.3", "windows-x64", true);
    write_windows_install(&tx_dir.join("unpacked"), "1.2.4", "windows-x64", true);
    drive_to_phase(&tx_dir, tx::TransactionPhase::Switching);
    // 直接构造越界 target 的事务目录（独立夹具）。
    let config = config_for(&temp);
    let install_root2 = temp.join("install-root-2");
    let spec = tx::TransactionSpec {
        transaction_id: Some("tx-win-oob-2".to_string()),
        version: "1.2.4".to_string(),
        install_root: install_root2.to_string_lossy().into_owned(),
        managed_paths: vec![tx::TransactionPath::new(
            "../outside.txt".to_string(),
            "unpacked/dsh-web-launcher.exe".to_string(),
            "backup/dsh-web-launcher.exe".to_string(),
        )],
        launch_context: tx::LaunchContext {
            executable: install_root2
                .join("dsh-web-launcher.exe")
                .to_string_lossy()
                .into_owned(),
            args: vec!["serve".to_string()],
            config_path: config.to_string_lossy().into_owned(),
            platform: "windows-x64".to_string(),
            current_version: "1.2.3".to_string(),
            pid: std::process::id(),
            started_at: "2026-12-26T04:00:00Z".to_string(),
        },
    };
    tx::begin_transaction(&config, &spec).expect("begin tx oob");
    let tx_dir2 = tx::transaction_dir(&config, "tx-win-oob-2").unwrap();
    write_windows_install(&install_root2, "1.2.3", "windows-x64", true);
    write_windows_install(&tx_dir2.join("unpacked"), "1.2.4", "windows-x64", true);
    drive_to_phase(&tx_dir2, tx::TransactionPhase::Switching);
    expect_validation_reject(&temp, &config, &tx_dir2, "越出安装根");
    temp.keep();

    // 来源路径不是 unpacked/<rel> → 拒绝。
    let mut temp = TestDir::new("cr20-win-source-mismatch");
    let config = config_for(&temp);
    let install_root = temp.join("install-root");
    let spec = tx::TransactionSpec {
        transaction_id: Some("tx-win-src".to_string()),
        version: "1.2.4".to_string(),
        install_root: install_root.to_string_lossy().into_owned(),
        managed_paths: WINDOWS_RELS
            .iter()
            .map(|rel| {
                let source = if *rel == "README.md" {
                    "unpacked/other.md".to_string()
                } else {
                    format!("unpacked/{rel}")
                };
                tx::TransactionPath::new(
                    install_root.join(rel).to_string_lossy().into_owned(),
                    source,
                    format!("backup/{rel}"),
                )
            })
            .collect(),
        launch_context: tx::LaunchContext {
            executable: install_root
                .join("dsh-web-launcher.exe")
                .to_string_lossy()
                .into_owned(),
            args: vec!["serve".to_string()],
            config_path: config.to_string_lossy().into_owned(),
            platform: "windows-x64".to_string(),
            current_version: "1.2.3".to_string(),
            pid: std::process::id(),
            started_at: "2026-12-26T04:00:00Z".to_string(),
        },
    };
    tx::begin_transaction(&config, &spec).expect("begin tx src");
    let dir = tx::transaction_dir(&config, "tx-win-src").unwrap();
    write_windows_install(&install_root, "1.2.3", "windows-x64", true);
    write_windows_install(&dir.join("unpacked"), "1.2.4", "windows-x64", true);
    drive_to_phase(&dir, tx::TransactionPhase::Switching);
    expect_validation_reject(&temp, &config, &dir, "必须指向 unpacked/README.md");
    temp.keep();
}

// ---------------------------------------------------------------------------
// 7. 日志逆序步骤与失败诊断
// ---------------------------------------------------------------------------

#[test]
fn switch_log_records_steps_and_failure_rollback_notes_with_diagnostics() {
    let mut temp = TestDir::new("cr20-log-order");
    let (config, tx_dir, install_root) =
        setup_windows(&temp, "tx-win-log", tx::TransactionPhase::Switching);
    // 扫描得到 rename 的次数，在最后一次 rename（第三个受管文件替换）注入失败。
    let mut scan_temp = TestDir::new("cr20-log-order-scan");
    let (scan_config, scan_tx, _scan_root) = setup_windows(
        &scan_temp,
        "tx-win-log-scan",
        tx::TransactionPhase::Switching,
    );
    let scan_faults = Arc::new(Mutex::new(Faults::default()));
    switch::switch_managed_install_with(
        &scan_config,
        &scan_tx,
        &FaultyFs::new(scan_faults.clone()),
    )
    .expect("scan ok");
    let rename_count = *scan_faults
        .lock()
        .unwrap()
        .counts
        .get("rename")
        .unwrap_or(&0);
    assert_eq!(rename_count, 3, "正常路径共享根应三次 rename");
    scan_temp.keep();

    let faults = Arc::new(Mutex::new(Faults {
        fail_at: vec![format!("rename#{rename_count}")],
        counts: BTreeMap::new(),
    }));
    let outcome = switch::switch_managed_install_with(&config, &tx_dir, &FaultyFs::new(faults));
    let state = tx_state(&tx_dir);
    assert_eq!(
        state.phase,
        tx::TransactionPhase::RolledBackSwitchFailed,
        "outcome={outcome:?}"
    );
    let steps = tx::read_switch_log(&tx_dir).expect("read log");
    for (index, step) in steps.iter().enumerate() {
        assert_eq!(step.seq as usize, index + 1);
    }
    let replace_targets: Vec<String> = steps
        .iter()
        .filter(|s| s.kind == tx::SwitchStepKind::Replace)
        .map(|s| s.target.clone())
        .collect();
    assert_eq!(
        replace_targets.len(),
        2,
        "失败前应已记录两个 Replace 步骤：{replace_targets:?}"
    );
    for step in steps
        .iter()
        .filter(|s| s.kind == tx::SwitchStepKind::Replace)
    {
        assert!(
            step.backup
                .as_deref()
                .map(|b| b.contains("backup/"))
                .unwrap_or(false),
            "{step:?}"
        );
    }
    let notes: Vec<String> = steps
        .iter()
        .filter(|s| s.kind == tx::SwitchStepKind::Note)
        .map(|s| s.detail.clone())
        .collect();
    assert!(
        notes.iter().any(|detail| detail.contains("回滚")),
        "失败日志应记录开始回滚：{notes:?}"
    );
    // 安装位置回到完整旧版。
    assert!(
        fs::read_to_string(install_root.join("dsh-web-launcher.exe"))
            .unwrap()
            .contains("launcher-1.2.3")
    );
    assert!(
        fs::read_to_string(install_root.join("launcher-install.json"))
            .unwrap()
            .contains("\"1.2.3\"")
    );
    assert!(
        fs::read_to_string(install_root.join("README.md"))
            .unwrap()
            .contains("1.2.3")
    );
    assert_eq!(hidden_leftovers(&install_root), Vec::<String>::new());
    temp.keep();
}
