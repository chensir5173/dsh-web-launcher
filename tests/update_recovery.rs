#![allow(dead_code)]
//! CR-22：提交前失败中止、首次启动健康失败后的备份恢复与持久更新结果（tests/update_recovery.rs）。
//!
//! 约定：全部通过公开事务 API 构造真实事务，并用真实受管 macOS 应用包 / Windows 共享安装根
//! （独立包装根与共享根两种布局）驱动 `switch_managed_install` 与 recovery 导出接口；
//! 故障注入使用实现 `SwitchFs` 的包装器，不复制生产恢复算法。

#[path = "support/mod.rs"]
mod support;

use dsh_web_launcher::process::AppEvent;
use dsh_web_launcher::retention::SystemObserver;
use dsh_web_launcher::update::boot::{self, HandoffCleanup, UpdateBootDecision};
use dsh_web_launcher::update::recovery::{
    self, ABORTED_MESSAGE, PersistedUpdateResult, RecoveryReceipt, RecoveryStatus,
};
use dsh_web_launcher::update::service::{InstallOutcome, UpdateResultView, UpdateService};
use dsh_web_launcher::update::switch::{self, StdSwitchFs, SwitchEntryKind, SwitchFs};
use dsh_web_launcher::update::transaction as tx;
use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;
use support::TestDir;

const OLD_VERSION: &str = "1.2.3";
const NEW_VERSION: &str = "1.2.4";
const MACOS_PLATFORM: &str = "macos-arm64";
const WINDOWS_PLATFORM: &str = "windows-x64";
const MAC_APP: &str = "DSH Web Launcher.app";
const WINDOWS_RELS: &[&str] = &["dsh-web-launcher.exe", "launcher-install.json", "README.md"];

// ---------------------------------------------------------------------------
// 夹具与辅助函数
// ---------------------------------------------------------------------------

/// 目录树快照：相对路径统一用 `/` 连接，值为 (类型, 文件字节)。
type TreeSnapshot = BTreeMap<String, (char, Vec<u8>)>;
/// 恢复启动回调记录：(program, args, config_path)。
type LaunchCalls = Arc<Mutex<Vec<(PathBuf, Vec<String>, PathBuf)>>>;

fn snapshot_tree(root: &Path) -> TreeSnapshot {
    fn walk(root: &Path, current: &Path, out: &mut TreeSnapshot) {
        let meta = fs::symlink_metadata(current)
            .unwrap_or_else(|err| panic!("读取元数据 {} 失败：{err}", current.display()));
        let rel = current
            .strip_prefix(root)
            .expect("strip_prefix")
            .components()
            .map(|part| part.as_os_str().to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join("/");
        let file_type = meta.file_type();
        if file_type.is_symlink() {
            let target = fs::read_link(current).expect("read_link");
            out.insert(rel, ('l', target.to_string_lossy().as_bytes().to_vec()));
        } else if file_type.is_dir() {
            out.insert(rel, ('d', Vec::new()));
            let mut names: Vec<String> = fs::read_dir(current)
                .unwrap_or_else(|err| panic!("读取目录 {} 失败：{err}", current.display()))
                .map(|entry| {
                    entry
                        .expect("目录项")
                        .file_name()
                        .into_string()
                        .expect("UTF-8 文件名")
                })
                .collect();
            names.sort();
            for name in names {
                walk(root, &current.join(name), out);
            }
        } else if file_type.is_file() {
            out.insert(rel, ('f', fs::read(current).expect("读取文件")));
        } else {
            out.insert(rel, ('?', Vec::new()));
        }
    }
    let mut out = BTreeMap::new();
    if fs::symlink_metadata(root).is_ok() {
        walk(root, root, &mut out);
    }
    out
}

/// 去掉事务自身的 state.json 与 changes.log 两个可变文件后的快照。
fn without_state_files(mut tree: TreeSnapshot, transaction_rel: &str) -> TreeSnapshot {
    for name in ["state.json", "changes.log"] {
        tree.remove(&format!("{transaction_rel}/{name}"));
    }
    tree
}

fn modified(path: &Path) -> SystemTime {
    fs::metadata(path)
        .unwrap_or_else(|err| panic!("读取元数据 {} 失败：{err}", path.display()))
        .modified()
        .expect("modified time")
}

fn write_file(path: &Path, body: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .unwrap_or_else(|err| panic!("创建目录 {} 失败：{err}", parent.display()));
    }
    fs::write(path, body).unwrap_or_else(|err| panic!("写入 {} 失败：{err}", path.display()));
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
    write_file(
        &entry,
        &format!("#!/bin/sh\nprintf '%s\\n' 'launcher-{version}'\n"),
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&entry, fs::Permissions::from_mode(0o755)).expect("入口执行位");
    }
    fs::create_dir_all(app_root.join("Contents/Resources")).expect("Resources 目录");
    write_file(
        &app_root.join("Contents/Resources/launcher-install.json"),
        &marker_json(version, platform, managed),
    );
    write_file(
        &app_root.join("Contents/Info.plist"),
        &format!(
            "<plist><dict><key>CFBundleShortVersionString</key><string>{version}</string></dict></plist>"
        ),
    );
    write_file(&app_root.join("Contents/PkgInfo"), "APPL????");
    write_file(
        &app_root.join("Contents/Resources/AppIcon.icns"),
        "icns-dummy",
    );
    write_file(&app_root.join("README.md"), &format!("README {version}"));
}

fn write_windows_install(root: &Path, version: &str, platform: &str, managed: bool) {
    fs::create_dir_all(root).expect("Windows 根目录");
    let entry = root.join("dsh-web-launcher.exe");
    write_file(
        &entry,
        &format!("#!/bin/sh\nprintf '%s\\n' 'launcher-{version}'\n"),
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&entry, fs::Permissions::from_mode(0o755)).expect("入口执行位");
    }
    write_file(
        &root.join("launcher-install.json"),
        &marker_json(version, platform, managed),
    );
    write_file(
        &root.join("README.md"),
        &format!("# dsh-web-launcher {version}\n"),
    );
}

fn assert_macos_version(root: &Path, version: &str) {
    let marker = fs::read_to_string(root.join("Contents/Resources/launcher-install.json"))
        .unwrap_or_else(|err| panic!("读取 macOS marker {} 失败：{err}", root.display()));
    assert!(
        marker.contains(&format!("\"version\":\"{version}\"")),
        "marker version：{marker}"
    );
    let entry =
        fs::read_to_string(root.join("Contents/MacOS/dsh-web-launcher")).expect("读取 macOS 入口");
    assert!(
        entry.contains(&format!("launcher-{version}")),
        "入口内容：{entry}"
    );
}

fn assert_windows_version(root: &Path, version: &str) {
    let marker = fs::read_to_string(root.join("launcher-install.json"))
        .unwrap_or_else(|err| panic!("读取 Windows marker {} 失败：{err}", root.display()));
    assert!(
        marker.contains(&format!("\"version\":\"{version}\"")),
        "marker version：{marker}"
    );
    let entry = fs::read_to_string(root.join("dsh-web-launcher.exe")).expect("读取 Windows 入口");
    assert!(
        entry.contains(&format!("launcher-{version}")),
        "入口内容：{entry}"
    );
    let readme = fs::read_to_string(root.join("README.md")).expect("读取 README");
    assert_eq!(readme, format!("# dsh-web-launcher {version}\n"));
}

fn write_shared_user_data(root: &Path) {
    write_file(
        &root.join("user-notes.txt"),
        "用户自己的笔记，不属于受管文件\n",
    );
    write_file(
        &root.join("dsh-data/session.json"),
        "{\"session\":\"keep-me\"}\n",
    );
    write_file(&root.join("debug.log"), "旧版运行日志，不应被恢复覆盖\n");
}

/// dsh 与启动器自己的无关数据：中止/恢复都不得触碰。
fn write_dsh_user_files(temp: &TestDir) -> PathBuf {
    let dsh = temp.join("dsh-data");
    write_file(&dsh.join("session.json"), "{\"session\":\"keep-me\"}\n");
    write_file(&dsh.join("nested/config.toml"), "port = 12345\n");
    write_file(&temp.join("launcher-config.json"), "{\"port\":12345}\n");
    dsh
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

fn config_for(temp: &TestDir) -> PathBuf {
    temp.join("config.json")
}

fn begin_macos_tx(temp: &TestDir, tx_id: &str, old: &str, new: &str) -> (PathBuf, PathBuf) {
    let config = config_for(temp);
    let install_root = temp.join(MAC_APP);
    let executable = install_root.join("Contents/MacOS/dsh-web-launcher");
    let spec = tx::TransactionSpec {
        transaction_id: Some(tx_id.to_string()),
        version: new.to_string(),
        install_root: install_root.to_string_lossy().into_owned(),
        managed_paths: vec![tx::TransactionPath::new(
            executable.to_string_lossy().into_owned(),
            format!("unpacked/{MAC_APP}/Contents/MacOS/dsh-web-launcher"),
            format!("backup/{MAC_APP}/Contents/MacOS/dsh-web-launcher"),
        )],
        launch_context: tx::LaunchContext {
            executable: executable.to_string_lossy().into_owned(),
            args: vec!["serve".to_string()],
            config_path: config.to_string_lossy().into_owned(),
            platform: MACOS_PLATFORM.to_string(),
            current_version: old.to_string(),
            pid: std::process::id(),
            started_at: "2026-12-26T04:00:00Z".to_string(),
        },
    };
    tx::begin_transaction(&config, &spec).expect("begin_transaction(macOS)");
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
            platform: WINDOWS_PLATFORM.to_string(),
            current_version: old.to_string(),
            pid: std::process::id(),
            started_at: "2026-12-26T04:00:00Z".to_string(),
        },
    };
    tx::begin_transaction(&config, &spec).expect("begin_transaction(Windows)");
    let tx_dir = tx::transaction_dir(&config, tx_id).expect("tx dir");
    (tx_dir, install_root)
}

fn tx_state(dir: &Path) -> tx::TransactionState {
    tx::load_transaction(dir)
        .unwrap_or_else(|err| panic!("加载事务 {} 失败：{err}", dir.display()))
        .state
        .expect("事务状态")
}

fn advance_plain(dir: &Path, phase: tx::TransactionPhase) {
    tx::advance_transaction_phase(dir, phase, None, None, None)
        .unwrap_or_else(|err| panic!("推进 {} 失败：{err}", phase.as_str()));
}

fn advance_with_result(
    dir: &Path,
    phase: tx::TransactionPhase,
    reason: Option<tx::RollbackReason>,
    outcome: tx::TransactionOutcome,
    message: &str,
    at: &str,
) -> tx::TransactionState {
    tx::advance_transaction_phase(
        dir,
        phase,
        reason,
        Some(tx::TransactionResult {
            outcome,
            message: message.to_string(),
            at: at.to_string(),
        }),
        None,
    )
    .unwrap_or_else(|err| panic!("推进 {} 失败：{err}", phase.as_str()))
}

fn drive_to_switching(dir: &Path) {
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
    assert_eq!(tx_state(dir).phase, tx::TransactionPhase::Switching);
}

/// 写入真实旧安装根与新版 unpacked 目录，事务停在 Created；返回 (config, tx_dir, install_root)。
fn prepare_macos(temp: &TestDir, tx_id: &str) -> (PathBuf, PathBuf, PathBuf) {
    let config = config_for(temp);
    write_file(&config, "{\"port\":12345}\n");
    let (tx_dir, install_root) = begin_macos_tx(temp, tx_id, OLD_VERSION, NEW_VERSION);
    write_macos_app(&install_root, OLD_VERSION, MACOS_PLATFORM, true);
    write_macos_app(
        &tx_dir.join("unpacked").join(MAC_APP),
        NEW_VERSION,
        MACOS_PLATFORM,
        true,
    );
    (config, tx_dir, install_root)
}

/// 真实执行 switch_managed_install 到 Switched：新版在安装根，旧版完整镜像在 backup/。
fn switched_macos(temp: &TestDir, tx_id: &str) -> (PathBuf, PathBuf, PathBuf) {
    let (config, tx_dir, install_root) = prepare_macos(temp, tx_id);
    drive_to_switching(&tx_dir);
    let outcome = switch::switch_managed_install(&config, &tx_dir).expect("macOS 切换应成功");
    assert_eq!(outcome.phase, tx::TransactionPhase::Switched);
    assert_eq!(tx_state(&tx_dir).phase, tx::TransactionPhase::Switched);
    assert_macos_version(&install_root, NEW_VERSION);
    (config, tx_dir, install_root)
}

fn switched_windows(temp: &TestDir, tx_id: &str) -> (PathBuf, PathBuf, PathBuf) {
    let config = config_for(temp);
    write_file(&config, "{\"port\":12345}\n");
    let (tx_dir, install_root) =
        begin_windows_tx(temp, tx_id, OLD_VERSION, NEW_VERSION, WINDOWS_RELS);
    write_windows_install(&install_root, OLD_VERSION, WINDOWS_PLATFORM, true);
    write_shared_user_data(&install_root);
    write_windows_install(
        &tx_dir.join("unpacked"),
        NEW_VERSION,
        WINDOWS_PLATFORM,
        true,
    );
    drive_to_switching(&tx_dir);
    let outcome =
        switch::switch_managed_install(&config, &tx_dir).expect("Windows 共享根切换应成功");
    assert_eq!(outcome.phase, tx::TransactionPhase::Switched);
    assert_eq!(tx_state(&tx_dir).phase, tx::TransactionPhase::Switched);
    assert_windows_version(&install_root, NEW_VERSION);
    (config, tx_dir, install_root)
}

fn hidden_leftovers(parent: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(parent)
        .unwrap_or_else(|err| panic!("读取 {} 失败：{err}", parent.display()))
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.file_name().into_string().unwrap_or_default())
        .filter(|name| name.starts_with(".dsh-web-launcher-"))
        .collect();
    names.sort();
    names
}

fn expected_healthy_old_message() -> String {
    format!("首次启动健康检查失败：已恢复旧版 {OLD_VERSION}，未保留新版为当前安装。")
}

fn persisted_from(state: &tx::TransactionState) -> PersistedUpdateResult {
    let result = state.result.as_ref().expect("终态事务应有持久结果");
    PersistedUpdateResult {
        transaction_id: state.transaction_id.clone(),
        version: state.version.clone(),
        outcome: result.outcome,
        phase: state.phase,
        message: result.message.clone(),
        at: result.at.clone(),
    }
}

fn expected_abort_message(reason: &str) -> String {
    format!("{ABORTED_MESSAGE}：{reason}")
}

/// 递归复制测试夹具（仅用于给真实事务目录制造别名副本）。
fn copy_tree(from: &Path, to: &Path) {
    let meta = fs::symlink_metadata(from).expect("读取复制源元数据");
    if meta.is_dir() {
        fs::create_dir_all(to).unwrap();
        let mut names: Vec<_> = fs::read_dir(from)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        names.sort();
        for name in names {
            copy_tree(&from.join(&name), &to.join(&name));
        }
    } else {
        fs::copy(from, to).unwrap();
    }
}

/// 真实 `StdSwitchFs` 的透明故障注入包装：只统计并可按序号注入恢复途中的文件操作。
struct FaultFs {
    inner: StdSwitchFs,
    fail_at: Vec<&'static str>,
    counts: Mutex<BTreeMap<&'static str, usize>>,
    ops: Mutex<Vec<String>>,
    targets: Mutex<BTreeMap<String, (PathBuf, Option<PathBuf>)>>,
}

impl FaultFs {
    fn new(fail_at: &[&'static str]) -> Self {
        Self {
            inner: StdSwitchFs::new(),
            fail_at: fail_at.to_vec(),
            counts: Mutex::new(BTreeMap::new()),
            ops: Mutex::new(Vec::new()),
            targets: Mutex::new(BTreeMap::new()),
        }
    }

    fn check(&self, op: &'static str, first: &Path, second: Option<&Path>) -> io::Result<String> {
        let mut counts = self.counts.lock().unwrap();
        let count = counts.entry(op).or_insert(0);
        *count += 1;
        let label = format!("{op}#{count}");
        self.ops.lock().unwrap().push(label.clone());
        self.targets.lock().unwrap().insert(
            label.clone(),
            (first.to_path_buf(), second.map(Path::to_path_buf)),
        );
        if self
            .fail_at
            .iter()
            .any(|pattern| *pattern == op || *pattern == label.as_str())
        {
            return Err(io::Error::other(format!("injected failure at {label}")));
        }
        Ok(label)
    }

    fn ops(&self) -> Vec<String> {
        self.ops.lock().unwrap().clone()
    }

    /// 取某次已到达（含被注入失败）的操作的第一个路径参数。
    fn target(&self, label: &str) -> PathBuf {
        self.targets
            .lock()
            .unwrap()
            .get(label)
            .unwrap_or_else(|| panic!("操作 {label} 未被执行记录：{:?}", self.ops()))
            .0
            .clone()
    }

    /// 取某次 rename/copy 的第二个路径参数（目标）。
    fn target_to(&self, label: &str) -> PathBuf {
        self.targets
            .lock()
            .unwrap()
            .get(label)
            .unwrap_or_else(|| panic!("操作 {label} 未被执行记录：{:?}", self.ops()))
            .1
            .clone()
            .unwrap_or_else(|| panic!("操作 {label} 没有第二个路径"))
    }
}

impl SwitchFs for FaultFs {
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
        self.check("create_dir", path, None)?;
        self.inner.create_dir(path)
    }
    fn copy_file(&self, src: &Path, dst: &Path) -> io::Result<()> {
        self.check("copy_file", src, Some(dst))?;
        self.inner.copy_file(src, dst)
    }
    fn copy_symlink(&self, target: &Path, link: &Path) -> io::Result<()> {
        self.inner.copy_symlink(target, link)
    }
    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        self.check("rename", from, Some(to))?;
        self.inner.rename(from, to)
    }
    fn remove_file(&self, path: &Path) -> io::Result<()> {
        self.check("remove_file", path, None)?;
        self.inner.remove_file(path)
    }
    fn remove_dir_all(&self, path: &Path) -> io::Result<()> {
        self.check("remove_dir_all", path, None)?;
        self.inner.remove_dir_all(path)
    }
    fn sync_dir(&self, dir: &Path) -> io::Result<()> {
        self.check("sync_dir", dir, None)?;
        self.inner.sync_dir(dir)
    }
}
// ---------------------------------------------------------------------------
// 1. abort_before_commit：每个合法提交前阶段持久中止且不触碰任何安装/用户数据
// ---------------------------------------------------------------------------

#[test]
fn abort_before_commit_persists_aborted_in_every_precommit_phase_without_touching_install() {
    for (index, phase) in [
        tx::TransactionPhase::Created,
        tx::TransactionPhase::Downloading,
        tx::TransactionPhase::Verifying,
        tx::TransactionPhase::Unpacked,
        tx::TransactionPhase::HandoffPrepared,
        tx::TransactionPhase::CommitPending,
    ]
    .into_iter()
    .enumerate()
    {
        let label = phase.as_str();
        let temp = TestDir::new(&format!("cr22-abort-{label}"));
        let (config, tx_dir, install_root) = prepare_macos(&temp, "tx-precommit");
        let dsh_dir = write_dsh_user_files(&temp);
        for step in [
            tx::TransactionPhase::Downloading,
            tx::TransactionPhase::Verifying,
            tx::TransactionPhase::Unpacked,
            tx::TransactionPhase::HandoffPrepared,
            tx::TransactionPhase::CommitPending,
        ]
        .into_iter()
        .take(index)
        {
            advance_plain(&tx_dir, step);
        }
        let before_state = tx_state(&tx_dir);
        assert_eq!(before_state.phase, phase, "阶段准备失败：{label}");
        assert!(before_state.result.is_none());
        let install_before = snapshot_tree(&install_root);
        let backup_before = snapshot_tree(&tx::backup_dir(&tx_dir));
        let unpacked_before = snapshot_tree(&tx::unpacked_dir(&tx_dir));
        let dsh_before = snapshot_tree(&dsh_dir);
        let config_before = fs::read(&config).expect("读取 config");
        let before_tree = snapshot_tree(temp.path());
        let log_before = fs::read(tx::changes_log_path(&tx_dir)).expect("读取 changes.log");
        let tx_rel = "updater/transactions/tx-precommit";
        assert!(before_tree.contains_key(&format!("{tx_rel}/state.json")));

        let reason = format!("  下载中断 phase={label} \t \n 请重试  ");
        let cleaned_reason = format!("下载中断 phase={label} 请重试");
        let expected_message = expected_abort_message(&cleaned_reason);
        let receipt = recovery::abort_before_commit(&config, &tx_dir, &reason)
            .unwrap_or_else(|err| panic!("合法提交前阶段 {label} 应能中止：{err}"));
        assert_eq!(
            receipt,
            RecoveryReceipt {
                transaction_id: "tx-precommit".to_string(),
                status: RecoveryStatus::Aborted,
                phase: Some(tx::TransactionPhase::Aborted),
                message: Some(expected_message.clone()),
                warnings: Vec::new(),
            },
            "阶段 {label} 回执"
        );

        // 安装根、完整备份、解包区、dsh 数据与配置一律保持原样；只有事务 state/log 变化。
        assert_eq!(
            snapshot_tree(&install_root),
            install_before,
            "阶段 {label}：安装根被改动"
        );
        assert_eq!(
            snapshot_tree(&tx::backup_dir(&tx_dir)),
            backup_before,
            "阶段 {label}：备份被改动"
        );
        assert_eq!(
            snapshot_tree(&tx::unpacked_dir(&tx_dir)),
            unpacked_before,
            "阶段 {label}：解包区被改动"
        );
        assert_eq!(
            snapshot_tree(&dsh_dir),
            dsh_before,
            "阶段 {label}：dsh 数据被改动"
        );
        assert_eq!(
            fs::read(&config).expect("读取 config"),
            config_before,
            "阶段 {label}：配置被改动"
        );
        assert!(
            hidden_leftovers(temp.path()).is_empty(),
            "阶段 {label}：不应创建暂存/隔离目录"
        );
        let after_tree = snapshot_tree(temp.path());
        assert_eq!(
            without_state_files(after_tree.clone(), tx_rel),
            without_state_files(before_tree.clone(), tx_rel),
            "阶段 {label}：除 state.json/changes.log 外不应有任何磁盘变化"
        );
        assert!(
            !tx::supervisor_log_path(&tx_dir).exists(),
            "提交前中止不应写 supervisor.log"
        );
        assert!(
            !tx::switch_log_path(&tx_dir).exists(),
            "提交前中止不应写 switch.log"
        );

        let state = tx_state(&tx_dir);
        assert_eq!(state.phase, tx::TransactionPhase::Aborted, "阶段 {label}");
        assert_eq!(
            state.rollback_reason, None,
            "阶段 {label}：提交前中止不属于回滚"
        );
        assert_eq!(
            state.revision,
            before_state.revision + 1,
            "阶段 {label}：只推进一次修订"
        );
        let result = state.result.clone().expect("Aborted 终态必须有持久结果");
        assert_eq!(result.outcome, tx::TransactionOutcome::Aborted);
        assert_eq!(
            result.message, expected_message,
            "阶段 {label}：消息应清理控制字符"
        );
        assert!(!result.at.trim().is_empty(), "result.at 不应为空");
        assert_eq!(state.transaction_id, "tx-precommit");
        assert_eq!(state.version, NEW_VERSION);
        assert_eq!(state.managed_paths, before_state.managed_paths);
        assert_eq!(state.launch_context, before_state.launch_context);
        let log_after = fs::read(tx::changes_log_path(&tx_dir)).expect("读取 changes.log");
        assert!(
            log_after.starts_with(&log_before),
            "阶段 {label}：变化日志只能追加"
        );
        assert_eq!(
            log_after.iter().filter(|byte| **byte == b'\n').count(),
            log_before.iter().filter(|byte| **byte == b'\n').count() + 1,
            "阶段 {label}：变化日志应恰好多一条"
        );
        let view = tx::load_transaction(&tx_dir).expect("加载事务");
        assert!(!view.is_unknown());
        assert_eq!(
            view.state.as_ref().map(|s| s.phase),
            Some(tx::TransactionPhase::Aborted)
        );

        // 重复 abort：不再重写任何文件，保留第一次持久的结果，不把 Aborted 改成其它终态。
        let state_bytes = fs::read(tx::state_path(&tx_dir)).expect("读取 state.json");
        let state_mtime = modified(&tx::state_path(&tx_dir));
        let log_mtime = modified(&tx::changes_log_path(&tx_dir));
        let again =
            recovery::abort_before_commit(&config, &tx_dir, "第二次调用：原因不同也不应改写")
                .unwrap_or_else(|err| panic!("阶段 {label}：重复 abort 应幂等返回：{err}"));
        assert_eq!(
            again,
            RecoveryReceipt {
                transaction_id: "tx-precommit".to_string(),
                status: RecoveryStatus::AlreadyTerminal,
                phase: Some(tx::TransactionPhase::Aborted),
                message: Some(expected_message.clone()),
                warnings: Vec::new(),
            },
            "阶段 {label}：重复 abort 回执"
        );
        assert_eq!(
            snapshot_tree(temp.path()),
            after_tree,
            "阶段 {label}：重复 abort 不得改写磁盘"
        );
        assert_eq!(
            fs::read(tx::state_path(&tx_dir)).expect("读取 state.json"),
            state_bytes
        );
        assert_eq!(
            fs::read(tx::changes_log_path(&tx_dir)).expect("读取 changes.log"),
            log_after
        );
        assert_eq!(
            modified(&tx::state_path(&tx_dir)),
            state_mtime,
            "阶段 {label}：state.json 不应被重写"
        );
        assert_eq!(
            modified(&tx::changes_log_path(&tx_dir)),
            log_mtime,
            "阶段 {label}：changes.log 不应被重写"
        );
        assert_eq!(tx_state(&tx_dir), state, "阶段 {label}：事务状态不变");
    }
}

#[test]
fn abort_before_commit_cleans_reason_text_and_bounds_length() {
    let temp = TestDir::new("cr22-abort-reason");
    let config = config_for(&temp);

    let (tx_blank, _) = begin_macos_tx(&temp, "tx-blank", OLD_VERSION, NEW_VERSION);
    let blank =
        recovery::abort_before_commit(&config, &tx_blank, " \t\r\n ").expect("空白原因应中止");
    assert_eq!(blank.message, Some(expected_abort_message("未提供原因")));
    let state = tx_state(&tx_blank);
    assert_eq!(
        state.result.as_ref().expect("持久结果").message,
        expected_abort_message("未提供原因")
    );

    let (tx_noisy, _) = begin_macos_tx(&temp, "tx-noisy", OLD_VERSION, NEW_VERSION);
    let noisy =
        recovery::abort_before_commit(&config, &tx_noisy, "下载 中断\r\n\t请  \u{0007}重试")
            .expect("含控制字符的原因应中止");
    assert_eq!(
        noisy.message,
        Some(expected_abort_message("下载 中断 请 重试"))
    );
    assert_eq!(noisy.status, RecoveryStatus::Aborted);
    let state = tx_state(&tx_noisy);
    assert_eq!(
        state.result.as_ref().expect("持久结果").message,
        expected_abort_message("下载 中断 请 重试")
    );

    let (tx_long, _) = begin_macos_tx(&temp, "tx-long", OLD_VERSION, NEW_VERSION);
    let long_reason = "原".repeat(1300);
    let bounded = recovery::abort_before_commit(&config, &tx_long, &long_reason)
        .expect("超长原因应截断后中止");
    let expected = expected_abort_message(&"原".repeat(1200));
    assert_eq!(bounded.message, Some(expected.clone()));
    assert_eq!(
        expected.chars().count(),
        ABORTED_MESSAGE.chars().count() + 1 + 1200
    );
    let state = tx_state(&tx_long);
    assert_eq!(state.phase, tx::TransactionPhase::Aborted);
    assert_eq!(state.result.as_ref().expect("持久结果").message, expected);

    // 三笔都已中止：latest_persisted_result 应选 at 最大的有效结果（三笔都是 Aborted）。
    let (latest, warnings) = recovery::latest_persisted_result(&config).expect("读取最新持久结果");
    assert!(warnings.is_empty(), "warnings: {warnings:?}");
    let latest = latest.expect("应有持久结果");
    assert_eq!(latest.outcome, tx::TransactionOutcome::Aborted);
    assert_eq!(latest.phase, tx::TransactionPhase::Aborted);
    assert_eq!(latest.version, NEW_VERSION);
    assert!(
        latest.at.trim().len() >= 20,
        "at 应为有效时间戳：{}",
        latest.at
    );
}

#[test]
fn abort_before_commit_refuses_switched_and_health_checking_without_writes() {
    let temp = TestDir::new("cr22-abort-postcommit");
    let (config, tx_dir, _install_root) = switched_macos(&temp, "tx-post");
    let switched_before = snapshot_tree(temp.path());
    let err = recovery::abort_before_commit(&config, &tx_dir, "不应被接受")
        .expect_err("已切换的新版不得按提交前失败中止");
    assert_eq!(
        err,
        "事务 tx-post 的阶段 switched 可能已经改动安装，拒绝按提交前失败中止"
    );
    assert_eq!(
        snapshot_tree(temp.path()),
        switched_before,
        "拒绝中止时不得改盘"
    );

    advance_plain(&tx_dir, tx::TransactionPhase::HealthChecking);
    let health_before = snapshot_tree(temp.path());
    let err = recovery::abort_before_commit(&config, &tx_dir, "不应被接受")
        .expect_err("健康检查中的新版不得按提交前失败中止");
    assert_eq!(
        err,
        "事务 tx-post 的阶段 health-checking 可能已经改动安装，拒绝按提交前失败中止"
    );
    assert_eq!(
        snapshot_tree(temp.path()),
        health_before,
        "拒绝中止时不得改盘"
    );
    let state = tx_state(&tx_dir);
    assert_eq!(state.phase, tx::TransactionPhase::HealthChecking);
    assert!(state.result.is_none());
    assert_eq!(state.rollback_reason, None);
}

#[test]
fn abort_before_commit_reports_existing_committed_and_rollback_failed_terminals_without_writes() {
    // Committed：返回 AlreadyTerminal，保留成功结果，不降级为 aborted。
    let temp = TestDir::new("cr22-abort-terminal-committed");
    let (config, tx_dir, _install_root) = switched_macos(&temp, "tx-commit");
    advance_plain(&tx_dir, tx::TransactionPhase::HealthChecking);
    advance_with_result(
        &tx_dir,
        tx::TransactionPhase::Committed,
        None,
        tx::TransactionOutcome::Success,
        "新版本已通过首次启动健康检查",
        "2030-01-01T00:00:00Z",
    );
    let committed_before = snapshot_tree(temp.path());
    let receipt = recovery::abort_before_commit(&config, &tx_dir, "提交完成后不应改写")
        .expect("终态应返回既有回执而不是报错");
    assert_eq!(
        receipt,
        RecoveryReceipt {
            transaction_id: "tx-commit".to_string(),
            status: RecoveryStatus::AlreadyTerminal,
            phase: Some(tx::TransactionPhase::Committed),
            message: Some("新版本已通过首次启动健康检查".to_string()),
            warnings: Vec::new(),
        }
    );
    assert_eq!(
        snapshot_tree(temp.path()),
        committed_before,
        "Committed 终态不得被改写"
    );
    let state = tx_state(&tx_dir);
    assert_eq!(state.phase, tx::TransactionPhase::Committed);
    assert_eq!(
        state.result.as_ref().expect("成功结果").outcome,
        tx::TransactionOutcome::Success
    );

    // RollbackFailed：保留失败状态并返回 RollbackFailed，不允许改成 aborted 或成功。
    let temp = TestDir::new("cr22-abort-terminal-failed");
    let (config, tx_dir, install_root) = switched_macos(&temp, "tx-failed");
    fs::remove_dir_all(tx::backup_dir(&tx_dir).join(MAC_APP)).expect("删除备份以制造回滚失败");
    let failed =
        recovery::rollback_after_health_failure(&config, &tx_dir).expect("回滚失败仍以回执返回");
    assert_eq!(failed.status, RecoveryStatus::RollbackFailed);
    let failed_before = snapshot_tree(temp.path());
    let receipt = recovery::abort_before_commit(&config, &tx_dir, "回滚失败后不得改成 aborted")
        .expect("RollbackFailed 终态返回既有回执");
    assert_eq!(receipt.transaction_id, "tx-failed");
    assert_eq!(receipt.status, RecoveryStatus::RollbackFailed);
    assert_eq!(receipt.phase, Some(tx::TransactionPhase::RollbackFailed));
    assert_eq!(receipt.message, failed.message);
    assert!(receipt.warnings.is_empty());
    assert_eq!(
        snapshot_tree(temp.path()),
        failed_before,
        "RollbackFailed 终态不得被改写"
    );
    let state = tx_state(&tx_dir);
    assert_eq!(state.phase, tx::TransactionPhase::RollbackFailed);
    let result = state.result.as_ref().expect("回滚失败结果");
    assert_eq!(result.outcome, tx::TransactionOutcome::RollbackFailed);
    assert_eq!(result.message, failed.message.clone().expect("回执消息"));
    assert_macos_version(&install_root, NEW_VERSION);
}

#[test]
fn abort_and_rollback_refuse_unknown_or_corrupt_transactions_without_writes() {
    // A. 提交前阶段：state.json 与 changes.log 都损坏 → Unknown，拒绝中止/回滚且不修复不改写。
    let temp = TestDir::new("cr22-unknown-both");
    let (config, tx_dir, _install_root) = prepare_macos(&temp, "tx-unknown");
    for step in [
        tx::TransactionPhase::Downloading,
        tx::TransactionPhase::Verifying,
        tx::TransactionPhase::Unpacked,
        tx::TransactionPhase::HandoffPrepared,
        tx::TransactionPhase::CommitPending,
    ] {
        advance_plain(&tx_dir, step);
    }
    fs::write(
        tx::state_path(&tx_dir),
        b"{\"schemaVersion\":1,\"transactionId\":",
    )
    .expect("写损坏 state.json");
    fs::write(
        tx::changes_log_path(&tx_dir),
        "这不是一条变化日志\n".as_bytes(),
    )
    .expect("写损坏 changes.log");
    let before = snapshot_tree(temp.path());
    let err =
        recovery::abort_before_commit(&config, &tx_dir, "中断").expect_err("损坏事务不得持久中止");
    assert!(err.starts_with("事务状态不完整："), "err = {err}");
    assert_eq!(
        snapshot_tree(temp.path()),
        before,
        "Unknown 事务拒绝中止时不得写盘"
    );
    let err =
        recovery::rollback_after_health_failure(&config, &tx_dir).expect_err("损坏事务不得回滚");
    assert!(err.starts_with("事务状态不完整："), "err = {err}");
    assert_eq!(
        snapshot_tree(temp.path()),
        before,
        "Unknown 事务拒绝回滚时不得写盘"
    );
    let view = tx::load_transaction(&tx_dir).expect("仍可读取 Unknown 视图");
    assert!(view.is_unknown());
    assert_eq!(view.phase, tx::TransactionPhase::Unknown);

    // B. 只看 changes.log 损坏的已切换事务：state.json 有效也不得当作可恢复，不做任何修复写回。
    let temp = TestDir::new("cr22-unknown-log");
    let (config, tx_dir, install_root) = switched_macos(&temp, "tx-corrupt-log");
    let mut log = fs::read(tx::changes_log_path(&tx_dir)).expect("读取 changes.log");
    log.extend_from_slice(b"garbage-after-valid-log\n");
    fs::write(tx::changes_log_path(&tx_dir), &log).expect("追加损坏日志行");
    let before = snapshot_tree(temp.path());
    let err = recovery::rollback_after_health_failure(&config, &tx_dir)
        .expect_err("日志损坏不得按 switched 恢复");
    assert!(
        err.starts_with("事务状态不完整：state=None; log=Some("),
        "err = {err}"
    );
    assert!(err.contains("变化日志"), "err = {err}");
    assert_eq!(
        snapshot_tree(temp.path()),
        before,
        "损坏日志拒绝恢复时不得写盘"
    );
    let err = recovery::abort_before_commit(&config, &tx_dir, "中断")
        .expect_err("未知事务不得写 aborted");
    assert!(err.starts_with("事务状态不完整："), "err = {err}");
    assert_eq!(
        snapshot_tree(temp.path()),
        before,
        "损坏日志拒绝中止时不得写盘"
    );
    assert_macos_version(&install_root, NEW_VERSION);
    let view = tx::load_transaction(&tx_dir).expect("读取未知视图");
    assert!(view.is_unknown(), "日志损坏时整体事务必须视为未知");
    assert!(
        view.log_problem
            .as_deref()
            .unwrap_or("")
            .contains("变化日志"),
        "log_problem: {:?}",
        view.log_problem
    );
    assert!(
        view.state_problem.is_none(),
        "state.json 本身仍可解析：{:?}",
        view.state_problem
    );

    // C. 事务目录与 config 不匹配（另一配置目录下同名事务）→ 绑定校验拒绝，两个目录都无写入。
    let temp = TestDir::new("cr22-binding-a");
    let foreign = TestDir::new("cr22-binding-b");
    let (config, _dir_a, _) = prepare_macos(&temp, "tx-same-id");
    let (_foreign_config, foreign_dir, _) = prepare_macos(&foreign, "tx-same-id");
    let before_a = snapshot_tree(temp.path());
    let before_b = snapshot_tree(foreign.path());
    let err = recovery::abort_before_commit(&config, &foreign_dir, "错误绑定")
        .expect_err("错误目录绑定必须拒绝");
    assert!(err.starts_with("事务目录绑定不一致："), "err = {err}");
    assert_eq!(snapshot_tree(temp.path()), before_a, "绑定拒绝不得改本目录");
    assert_eq!(
        snapshot_tree(foreign.path()),
        before_b,
        "绑定拒绝不得改外来事务目录"
    );
    let err = recovery::rollback_after_health_failure(&config, &foreign_dir)
        .expect_err("错误目录绑定必须拒绝回滚");
    assert!(err.starts_with("事务目录绑定不一致："), "err = {err}");
    assert_eq!(snapshot_tree(temp.path()), before_a);
    assert_eq!(snapshot_tree(foreign.path()), before_b);
}

// ---------------------------------------------------------------------------
// 2. macOS 首启健康失败：从完整备份恢复旧版 app，清理隔离的新版，持久 rolled-back-health-failed
// ---------------------------------------------------------------------------

#[test]
fn macos_health_failure_restores_old_bundle_removes_quarantined_new_and_persists_result() {
    let temp = TestDir::new("cr22-macos-health-rollback");
    let (config, tx_dir, install_root) = prepare_macos(&temp, "tx-macos-health");
    let old_tree = snapshot_tree(&install_root);
    let backup_app = tx::backup_dir(&tx_dir).join(MAC_APP);
    let new_unpacked = tx::unpacked_dir(&tx_dir).join(MAC_APP);
    let new_tree = snapshot_tree(&new_unpacked);
    assert_ne!(old_tree, new_tree, "旧版与新版夹具必须可区分");
    drive_to_switching(&tx_dir);
    let outcome = switch::switch_managed_install(&config, &tx_dir).expect("macOS 切换应成功");
    assert_eq!(outcome.phase, tx::TransactionPhase::Switched);
    assert_eq!(
        snapshot_tree(&install_root),
        new_tree,
        "切换后安装根应是新版完整树"
    );
    assert_eq!(
        snapshot_tree(&backup_app),
        old_tree,
        "切换后备份应是旧版完整树"
    );
    advance_plain(&tx_dir, tx::TransactionPhase::HealthChecking);
    let before_recovery = tx_state(&tx_dir);
    assert_eq!(before_recovery.phase, tx::TransactionPhase::HealthChecking);
    assert!(before_recovery.result.is_none());
    let parent = install_root.parent().expect("安装根父目录").to_path_buf();

    let receipt = recovery::rollback_after_health_failure(&config, &tx_dir)
        .expect("macOS 健康失败恢复应成功");
    let expected_message = expected_healthy_old_message();
    assert_eq!(
        receipt,
        RecoveryReceipt {
            transaction_id: "tx-macos-health".to_string(),
            status: RecoveryStatus::RolledBack,
            phase: Some(tx::TransactionPhase::RolledBackHealthFailed),
            message: Some(expected_message.clone()),
            warnings: Vec::new(),
        }
    );

    let state = tx_state(&tx_dir);
    assert_eq!(state.phase, tx::TransactionPhase::RolledBackHealthFailed);
    assert_eq!(
        state.rollback_reason,
        Some(tx::RollbackReason::HealthFailed)
    );
    let result = state.result.clone().expect("回滚后必须有持久结果");
    assert_eq!(
        result.outcome,
        tx::TransactionOutcome::FirstStartFailedRolledBack
    );
    assert_ne!(
        result.outcome,
        tx::TransactionOutcome::Success,
        "回滚成功绝不等同于更新成功"
    );
    assert_eq!(result.message, expected_message);
    assert!(!result.at.trim().is_empty());
    assert_eq!(
        state.revision,
        before_recovery.revision + 2,
        "健康失败恢复先写 rolling-back、再写终态，共推进两次修订"
    );
    assert_eq!(state.transaction_id, "tx-macos-health");
    assert_eq!(state.version, NEW_VERSION);

    assert_eq!(
        snapshot_tree(&install_root),
        old_tree,
        "旧版应用包应完整回到安装根"
    );
    assert_macos_version(&install_root, OLD_VERSION);
    assert_eq!(snapshot_tree(&backup_app), old_tree, "旧版完整备份必须保留");
    assert_eq!(
        snapshot_tree(&new_unpacked),
        new_tree,
        "新版解包证据不应被删除或改写"
    );
    assert_eq!(
        hidden_leftovers(&parent),
        Vec::<String>::new(),
        "恢复暂存/隔离目录不应残留"
    );

    // 回滚后 switch.log 记录恢复说明；supervisor.log 留下开始与完成的诊断。
    let root_text = install_root.to_string_lossy().into_owned();
    let backup_text = backup_app.to_string_lossy().into_owned();
    let steps = tx::read_switch_log(&tx_dir).expect("读取 switch.log");
    // macOS 切换本身已写两条 Note（暂存、移入隔离），这里只挑健康失败恢复新增的那一条。
    let notes: Vec<&tx::SwitchStep> = steps
        .iter()
        .filter(|step| step.detail == "首次启动健康失败，已从完整旧版应用备份恢复安装根")
        .collect();
    assert_eq!(notes.len(), 1, "应有一条恢复 Note：{notes:?}");
    assert_eq!(notes[0].target, root_text);
    assert_eq!(notes[0].backup.as_deref(), Some(backup_text.as_str()));
    assert_eq!(
        notes[0].detail,
        "首次启动健康失败，已从完整旧版应用备份恢复安装根"
    );
    let supervisor_log =
        fs::read_to_string(tx::supervisor_log_path(&tx_dir)).expect("应写 supervisor.log");
    assert!(
        supervisor_log.contains("开始仅恢复事务备份中的旧安装"),
        "{supervisor_log}"
    );
    assert!(supervisor_log.contains("回滚完成"), "{supervisor_log}");

    let (latest, warnings) = recovery::latest_persisted_result(&config).expect("读取最新持久结果");
    assert!(warnings.is_empty(), "warnings: {warnings:?}");
    assert_eq!(
        latest,
        Some(PersistedUpdateResult {
            transaction_id: "tx-macos-health".to_string(),
            version: NEW_VERSION.to_string(),
            outcome: tx::TransactionOutcome::FirstStartFailedRolledBack,
            phase: tx::TransactionPhase::RolledBackHealthFailed,
            message: expected_message.clone(),
            at: result.at.clone(),
        })
    );

    // 回滚仅一轮：再次调用返回 AlreadyTerminal，文件一个字节都不重写。
    let after_first = snapshot_tree(temp.path());
    let state_mtime = modified(&tx::state_path(&tx_dir));
    let log_mtime = modified(&tx::changes_log_path(&tx_dir));
    let switch_mtime = modified(&tx::switch_log_path(&tx_dir));
    let supervisor_mtime = modified(&tx::supervisor_log_path(&tx_dir));
    let again =
        recovery::rollback_after_health_failure(&config, &tx_dir).expect("终态再次调用应幂等");
    assert_eq!(
        again,
        RecoveryReceipt {
            transaction_id: "tx-macos-health".to_string(),
            status: RecoveryStatus::AlreadyTerminal,
            phase: Some(tx::TransactionPhase::RolledBackHealthFailed),
            message: Some(expected_message.clone()),
            warnings: Vec::new(),
        }
    );
    assert_eq!(
        snapshot_tree(temp.path()),
        after_first,
        "重复调用不得改写任何文件"
    );
    assert_eq!(modified(&tx::state_path(&tx_dir)), state_mtime);
    assert_eq!(modified(&tx::changes_log_path(&tx_dir)), log_mtime);
    assert_eq!(modified(&tx::switch_log_path(&tx_dir)), switch_mtime);
    assert_eq!(
        modified(&tx::supervisor_log_path(&tx_dir)),
        supervisor_mtime
    );
    assert_eq!(tx_state(&tx_dir), state);
    assert_eq!(snapshot_tree(&install_root), old_tree);
    assert_eq!(snapshot_tree(&backup_app), old_tree);
}

#[test]
fn macos_health_rollback_accepts_switched_and_persisted_rolling_back() {
    // 从 Switched（尚未进入 HealthChecking）直接恢复也合法。
    let temp = TestDir::new("cr22-macos-from-switched");
    let (config, tx_dir, install_root) = switched_macos(&temp, "tx-from-switched");
    let old_tree = snapshot_tree(&tx::backup_dir(&tx_dir).join(MAC_APP));
    let receipt =
        recovery::rollback_after_health_failure(&config, &tx_dir).expect("Switched 可直接恢复");
    assert_eq!(receipt.status, RecoveryStatus::RolledBack);
    assert_eq!(
        receipt.phase,
        Some(tx::TransactionPhase::RolledBackHealthFailed)
    );
    let state = tx_state(&tx_dir);
    assert_eq!(state.phase, tx::TransactionPhase::RolledBackHealthFailed);
    assert_eq!(
        state.rollback_reason,
        Some(tx::RollbackReason::HealthFailed)
    );
    assert_eq!(snapshot_tree(&install_root), old_tree);
    assert_macos_version(&install_root, OLD_VERSION);

    // 已持久记录了 rolling-back/health-failed（崩溃后重启续做）的事务仍可完成这一轮恢复。
    let temp = TestDir::new("cr22-macos-from-rolling-back");
    let (config, tx_dir, install_root) = switched_macos(&temp, "tx-from-rolling-back");
    let old_tree = snapshot_tree(&tx::backup_dir(&tx_dir).join(MAC_APP));
    advance_plain(&tx_dir, tx::TransactionPhase::HealthChecking);
    tx::advance_transaction_phase(
        &tx_dir,
        tx::TransactionPhase::RollingBack,
        Some(tx::RollbackReason::HealthFailed),
        None,
        None,
    )
    .expect("持久记录 rolling-back/health-failed");
    let mid = tx_state(&tx_dir);
    assert_eq!(mid.phase, tx::TransactionPhase::RollingBack);
    assert!(mid.result.is_none());
    let receipt = recovery::rollback_after_health_failure(&config, &tx_dir)
        .expect("从 rolling-back 续做应成功");
    assert_eq!(receipt.status, RecoveryStatus::RolledBack);
    assert_eq!(
        receipt.phase,
        Some(tx::TransactionPhase::RolledBackHealthFailed)
    );
    let state = tx_state(&tx_dir);
    assert_eq!(state.phase, tx::TransactionPhase::RolledBackHealthFailed);
    assert_eq!(
        state.rollback_reason,
        Some(tx::RollbackReason::HealthFailed)
    );
    assert_eq!(state.revision, mid.revision + 1);
    assert_eq!(snapshot_tree(&install_root), old_tree);
    assert_eq!(
        tx_state(&tx_dir).result.as_ref().expect("结果").outcome,
        tx::TransactionOutcome::FirstStartFailedRolledBack
    );

    // 已提交事务：不是可再次回滚的终态，拒绝进入恢复流程且不改盘。
    let temp = TestDir::new("cr22-macos-rollback-after-committed");
    let (config, tx_dir, install_root) = switched_macos(&temp, "tx-already-committed");
    advance_plain(&tx_dir, tx::TransactionPhase::HealthChecking);
    advance_with_result(
        &tx_dir,
        tx::TransactionPhase::Committed,
        None,
        tx::TransactionOutcome::Success,
        "新版本已通过首次启动健康检查",
        "2030-01-02T00:00:00Z",
    );
    let before = snapshot_tree(temp.path());
    let err = recovery::rollback_after_health_failure(&config, &tx_dir)
        .expect_err("Committed 终态不得按首次启动健康失败回滚");
    assert_eq!(
        err,
        "事务 tx-already-committed 已处于终态 committed，不能按首次启动健康失败再次回滚"
    );
    assert_eq!(
        snapshot_tree(temp.path()),
        before,
        "已提交事务不得被回滚或改写"
    );
    assert_macos_version(&install_root, NEW_VERSION);
    let state = tx_state(&tx_dir);
    assert_eq!(state.phase, tx::TransactionPhase::Committed);
    assert_eq!(
        state.result.as_ref().expect("成功结果").outcome,
        tx::TransactionOutcome::Success
    );

    // 提交前中止终态（Aborted）：同样不属于健康失败恢复可处理的终态，拒绝且零写入。
    let temp = TestDir::new("cr22-macos-rollback-after-aborted");
    let (config, tx_dir, install_root) = prepare_macos(&temp, "tx-already-aborted");
    recovery::abort_before_commit(&config, &tx_dir, "提交前失败").expect("先持久中止");
    let before = snapshot_tree(temp.path());
    let err = recovery::rollback_after_health_failure(&config, &tx_dir)
        .expect_err("Aborted 终态不得按首次启动健康失败回滚");
    assert_eq!(
        err,
        "事务 tx-already-aborted 已处于终态 aborted，不能按首次启动健康失败再次回滚"
    );
    assert_eq!(snapshot_tree(temp.path()), before);
    assert_macos_version(&install_root, OLD_VERSION);
    let state = tx_state(&tx_dir);
    assert_eq!(state.phase, tx::TransactionPhase::Aborted);
    assert_eq!(
        state.result.as_ref().expect("中止结果").outcome,
        tx::TransactionOutcome::Aborted
    );
}

#[test]
fn health_rollback_refuses_precommit_and_switch_failed_reason_without_writes() {
    // Created / CommitPending 等提交前阶段：不适用于健康失败恢复，零写入。
    let temp = TestDir::new("cr22-rollback-early");
    let (config, tx_dir, _install_root) = prepare_macos(&temp, "tx-early");
    let before = snapshot_tree(temp.path());
    let err = recovery::rollback_after_health_failure(&config, &tx_dir)
        .expect_err("created 不允许健康失败恢复");
    assert_eq!(
        err,
        "事务 tx-early 当前阶段 created 不适用于首次启动失败恢复"
    );
    assert_eq!(snapshot_tree(temp.path()), before);
    for step in [
        tx::TransactionPhase::Downloading,
        tx::TransactionPhase::Verifying,
        tx::TransactionPhase::Unpacked,
        tx::TransactionPhase::HandoffPrepared,
        tx::TransactionPhase::CommitPending,
    ] {
        advance_plain(&tx_dir, step);
    }
    let before = snapshot_tree(temp.path());
    let err = recovery::rollback_after_health_failure(&config, &tx_dir)
        .expect_err("commit-pending 不允许健康失败恢复");
    assert_eq!(
        err,
        "事务 tx-early 当前阶段 commit-pending 不适用于首次启动失败恢复"
    );
    assert_eq!(snapshot_tree(temp.path()), before);
    assert_eq!(tx_state(&tx_dir).phase, tx::TransactionPhase::CommitPending);

    // 语义上是替换失败回滚（switch-failed）的 rolling-back 不得借健康失败恢复入口继续。
    let temp = TestDir::new("cr22-rollback-wrong-reason");
    let (config, tx_dir, install_root) = switched_macos(&temp, "tx-wrong-reason");
    advance_plain(&tx_dir, tx::TransactionPhase::HealthChecking);
    tx::advance_transaction_phase(
        &tx_dir,
        tx::TransactionPhase::RollingBack,
        Some(tx::RollbackReason::SwitchFailed),
        None,
        None,
    )
    .expect("持久记录 rolling-back/switch-failed");
    let before = snapshot_tree(temp.path());
    let err = recovery::rollback_after_health_failure(&config, &tx_dir)
        .expect_err("switch-failed 不允许走健康失败恢复");
    assert_eq!(
        err,
        "事务 tx-wrong-reason 当前阶段 rolling-back 不适用于首次启动失败恢复"
    );
    assert_eq!(snapshot_tree(temp.path()), before, "拒绝分支不得写盘");
    assert_macos_version(&install_root, NEW_VERSION);
    let state = tx_state(&tx_dir);
    assert_eq!(state.phase, tx::TransactionPhase::RollingBack);
    assert_eq!(
        state.rollback_reason,
        Some(tx::RollbackReason::SwitchFailed)
    );
    assert!(state.result.is_none());
}

// ---------------------------------------------------------------------------
// 3. Windows 共享根首启健康失败：逆序恢复每个受管文件、清理新增/临时、保留备份与用户数据
// ---------------------------------------------------------------------------

#[test]
fn windows_health_failure_restores_each_managed_file_in_reverse_keeps_backup_and_user_data() {
    let temp = TestDir::new("cr22-windows-health-rollback");
    let (config, tx_dir, install_root) = switched_windows(&temp, "tx-windows-health");
    let backup_dir = tx::backup_dir(&tx_dir);
    let backup_snapshot = snapshot_tree(&backup_dir);
    let unpacked_before = snapshot_tree(&tx::unpacked_dir(&tx_dir));
    let backup_files: Vec<&str> = backup_snapshot
        .iter()
        .filter(|(_, (kind, _))| *kind == 'f')
        .map(|(key, _)| key.as_str())
        .collect();
    assert_eq!(
        backup_files,
        vec!["README.md", "dsh-web-launcher.exe", "launcher-install.json"],
        "共享根备份应只有三份受管文件（另含备份目录自身条目）"
    );
    let mut expected_after = snapshot_tree(&install_root);
    for rel in WINDOWS_RELS {
        let backup_bytes = fs::read(backup_dir.join(rel)).expect("读取旧版备份字节");
        let new_bytes = fs::read(install_root.join(rel)).expect("读取新版字节");
        assert_ne!(
            backup_bytes, new_bytes,
            "切换后 {rel} 应为新版，旧版在备份中"
        );
        assert!(backup_bytes != new_bytes);
        expected_after.insert((*rel).to_string(), ('f', backup_bytes));
    }
    // 非受管用户文件保持新版安装时的内容且不能被恢复触碰。
    for rel in ["user-notes.txt", "dsh-data/session.json", "debug.log"] {
        assert!(expected_after.contains_key(rel), "缺少用户文件 {rel}");
    }
    advance_plain(&tx_dir, tx::TransactionPhase::HealthChecking);
    let before_recovery = tx_state(&tx_dir);
    assert_eq!(before_recovery.phase, tx::TransactionPhase::HealthChecking);

    let receipt = recovery::rollback_after_health_failure(&config, &tx_dir)
        .expect("Windows 共享根健康失败恢复应成功");
    let expected_message = expected_healthy_old_message();
    assert_eq!(
        receipt,
        RecoveryReceipt {
            transaction_id: "tx-windows-health".to_string(),
            status: RecoveryStatus::RolledBack,
            phase: Some(tx::TransactionPhase::RolledBackHealthFailed),
            message: Some(expected_message.clone()),
            warnings: Vec::new(),
        }
    );
    let state = tx_state(&tx_dir);
    assert_eq!(state.phase, tx::TransactionPhase::RolledBackHealthFailed);
    assert_eq!(
        state.rollback_reason,
        Some(tx::RollbackReason::HealthFailed)
    );
    let result = state.result.clone().expect("回滚后必须有持久结果");
    assert_eq!(
        result.outcome,
        tx::TransactionOutcome::FirstStartFailedRolledBack
    );
    assert_eq!(result.message, expected_message);
    assert!(!result.at.trim().is_empty());
    assert_eq!(
        state.revision,
        before_recovery.revision + 2,
        "健康失败恢复先写 rolling-back、再写终态，共推进两次修订"
    );

    // 三个受管文件逐字恢复为旧版；用户文件保持；没有残留临时文件或隐藏目录。
    assert_eq!(
        snapshot_tree(&install_root),
        expected_after,
        "安装根应恰好是新版用户数据 + 旧版受管文件"
    );
    for rel in WINDOWS_RELS {
        assert_eq!(
            fs::read(install_root.join(rel)).expect("读取恢复文件"),
            fs::read(backup_dir.join(rel)).expect("读取备份"),
            "{rel} 应与旧版备份逐字一致"
        );
    }
    assert_windows_version(&install_root, OLD_VERSION);
    assert_eq!(
        fs::read_to_string(install_root.join("user-notes.txt")).expect("用户笔记"),
        "用户自己的笔记，不属于受管文件\n"
    );
    assert_eq!(
        fs::read_to_string(install_root.join("dsh-data/session.json")).expect("dsh 数据"),
        "{\"session\":\"keep-me\"}\n"
    );
    assert_eq!(
        fs::read_to_string(install_root.join("debug.log")).expect("日志"),
        "旧版运行日志，不应被恢复覆盖\n"
    );
    assert_eq!(
        hidden_leftovers(&install_root),
        Vec::<String>::new(),
        "不应残留 .dsh-web-launcher-* 临时文件"
    );
    assert_eq!(
        snapshot_tree(&backup_dir),
        backup_snapshot,
        "完整旧版备份必须保留且不被改写"
    );
    assert_eq!(
        snapshot_tree(&tx::unpacked_dir(&tx_dir)),
        unpacked_before,
        "新版解包证据不应被删除或改写"
    );

    // switch.log 的 Note 顺序即实际恢复顺序：受管清单逆序 README.md → launcher-install.json → dsh-web-launcher.exe。
    let steps = tx::read_switch_log(&tx_dir).expect("读取 switch.log");
    let notes: Vec<&tx::SwitchStep> = steps
        .iter()
        .filter(|step| step.kind == tx::SwitchStepKind::Note)
        .collect();
    let note_targets: Vec<String> = notes.iter().map(|step| step.target.clone()).collect();
    let expected_targets: Vec<String> = WINDOWS_RELS
        .iter()
        .rev()
        .map(|rel| install_root.join(rel).to_string_lossy().into_owned())
        .collect();
    assert_eq!(
        note_targets, expected_targets,
        "必须按受管清单逆序逐个恢复并记录"
    );
    for (step, rel) in notes.iter().zip(WINDOWS_RELS.iter().rev()) {
        let rel = *rel;
        assert_eq!(
            step.backup.as_deref(),
            Some(backup_dir.join(rel).to_string_lossy().as_ref()),
            "{rel} Note 应指向旧版备份"
        );
        assert_eq!(
            step.detail,
            format!("首次启动健康失败，已从完整旧版备份恢复 {rel}")
        );
    }
    let supervisor_log =
        fs::read_to_string(tx::supervisor_log_path(&tx_dir)).expect("应写 supervisor.log");
    assert!(supervisor_log.contains("回滚完成"), "{supervisor_log}");

    let (latest, warnings) = recovery::latest_persisted_result(&config).expect("读取最新持久结果");
    assert!(warnings.is_empty(), "warnings: {warnings:?}");
    assert_eq!(
        latest,
        Some(PersistedUpdateResult {
            transaction_id: "tx-windows-health".to_string(),
            version: NEW_VERSION.to_string(),
            outcome: tx::TransactionOutcome::FirstStartFailedRolledBack,
            phase: tx::TransactionPhase::RolledBackHealthFailed,
            message: expected_message.clone(),
            at: result.at.clone(),
        })
    );

    // 已回滚终态再次调用：幂等，不重写任何文件。
    let after_first = snapshot_tree(temp.path());
    let state_mtime = modified(&tx::state_path(&tx_dir));
    let log_mtime = modified(&tx::changes_log_path(&tx_dir));
    let switch_mtime = modified(&tx::switch_log_path(&tx_dir));
    let supervisor_mtime = modified(&tx::supervisor_log_path(&tx_dir));
    let again =
        recovery::rollback_after_health_failure(&config, &tx_dir).expect("终态再次调用应幂等");
    assert_eq!(
        again,
        RecoveryReceipt {
            transaction_id: "tx-windows-health".to_string(),
            status: RecoveryStatus::AlreadyTerminal,
            phase: Some(tx::TransactionPhase::RolledBackHealthFailed),
            message: Some(expected_message),
            warnings: Vec::new(),
        }
    );
    assert_eq!(
        snapshot_tree(temp.path()),
        after_first,
        "重复调用不得改写任何文件"
    );
    assert_eq!(modified(&tx::state_path(&tx_dir)), state_mtime);
    assert_eq!(modified(&tx::changes_log_path(&tx_dir)), log_mtime);
    assert_eq!(modified(&tx::switch_log_path(&tx_dir)), switch_mtime);
    assert_eq!(
        modified(&tx::supervisor_log_path(&tx_dir)),
        supervisor_mtime
    );
    assert_eq!(tx_state(&tx_dir), state);
}

// ---------------------------------------------------------------------------
// 7. latest_persisted_result：忽略损坏/未知/孤儿条目并给 warning，选择最新有效结果
// ---------------------------------------------------------------------------

#[test]
fn latest_persisted_result_skips_corrupt_unknown_and_orphan_entries_with_warnings_and_picks_newest()
{
    let temp = TestDir::new("cr22-latest-empty");
    let config = config_for(&temp);
    write_file(&config, "{\"port\":12345}\n");
    let (latest, warnings) =
        recovery::latest_persisted_result(&config).expect("空历史应返回空结果");
    assert_eq!(latest, None);
    assert!(warnings.is_empty(), "warnings: {warnings:?}");
    assert!(
        !tx::transactions_root(&config).exists(),
        "只读读取不得创建事务目录"
    );

    // 仅有一个非终态事务：不展示结果也不告警。
    let temp_pending = TestDir::new("cr22-latest-pending");
    let (config_pending, tx_pending, _) = prepare_macos(&temp_pending, "tx-latest-pending");
    let (latest, warnings) =
        recovery::latest_persisted_result(&config_pending).expect("读取非终态事务");
    assert_eq!(latest, None);
    assert!(warnings.is_empty(), "非终态事务不应告警：{warnings:?}");
    assert_eq!(tx_state(&tx_pending).phase, tx::TransactionPhase::Created);

    let temp = TestDir::new("cr22-latest-mixed");
    let (config, old_dir, _) = switched_macos(&temp, "tx-old-success");
    advance_plain(&old_dir, tx::TransactionPhase::HealthChecking);
    advance_with_result(
        &old_dir,
        tx::TransactionPhase::Committed,
        None,
        tx::TransactionOutcome::Success,
        "旧的成功结果",
        "2030-01-01T00:00:00Z",
    );
    let old_state = tx_state(&old_dir);
    let old_expected = PersistedUpdateResult {
        transaction_id: "tx-old-success".to_string(),
        version: NEW_VERSION.to_string(),
        outcome: tx::TransactionOutcome::Success,
        phase: tx::TransactionPhase::Committed,
        message: "旧的成功结果".to_string(),
        at: "2030-01-01T00:00:00Z".to_string(),
    };
    assert_eq!(
        old_state.result.as_ref().expect("旧结果").at,
        old_expected.at
    );

    // 第二个真实提交的新版事务来自独立夹具目录，复制到同一个事务根。
    let temp_new = TestDir::new("cr22-latest-newer");
    let (_, new_dir, _) = switched_macos(&temp_new, "tx-new-success");
    advance_plain(&new_dir, tx::TransactionPhase::HealthChecking);
    advance_with_result(
        &new_dir,
        tx::TransactionPhase::Committed,
        None,
        tx::TransactionOutcome::Success,
        "新的成功结果",
        "2031-01-01T00:00:00Z",
    );
    let newer = tx::transactions_root(&config).join("tx-new-success");
    copy_tree(&new_dir, &newer);

    // 混合垃圾：空孤儿目录、损坏事务、普通文件条目、非法目录名、内部 id 不匹配的别名副本。
    let root = tx::transactions_root(&config);
    fs::create_dir_all(root.join("tx-orphan")).unwrap();
    fs::create_dir_all(root.join("tx-corrupt")).unwrap();
    fs::write(tx::state_path(&root.join("tx-corrupt")), b"not-json").unwrap();
    fs::write(
        tx::changes_log_path(&root.join("tx-corrupt")),
        b"not-json\n",
    )
    .unwrap();
    fs::write(root.join("stray-entry"), b"not a transaction directory").unwrap();
    fs::create_dir_all(root.join("bad name")).unwrap();
    let alias = root.join("tx-alias-old");
    copy_tree(&old_dir, &alias);

    let (latest, mut warnings) =
        recovery::latest_persisted_result(&config).expect("混合历史仍应可读");
    assert_eq!(
        latest,
        Some(PersistedUpdateResult {
            transaction_id: "tx-new-success".to_string(),
            version: NEW_VERSION.to_string(),
            outcome: tx::TransactionOutcome::Success,
            phase: tx::TransactionPhase::Committed,
            message: "新的成功结果".to_string(),
            at: "2031-01-01T00:00:00Z".to_string(),
        }),
        "应选择 at 更新的有效终态结果"
    );
    warnings.sort();
    let mut expected = vec![
        "历史事务 tx-orphan 状态不完整，拒绝展示其更新结果".to_string(),
        "历史事务 tx-corrupt 状态不完整，拒绝展示其更新结果".to_string(),
        "事务条目 stray-entry 不是目录，已跳过".to_string(),
        "历史事务目录 tx-alias-old 与内部事务标识不一致，已跳过".to_string(),
    ];
    expected.sort();
    assert_eq!(warnings, expected);
    assert_eq!(
        tx_state(&newer).phase,
        tx::TransactionPhase::Committed,
        "读取不得改写历史状态"
    );

    // 只回退到较旧的有效结果仍然可选；两个有效结果中以 at 优先而非目录名/写入顺序。
    fs::remove_dir_all(&newer).unwrap();
    let (latest, mut warnings) = recovery::latest_persisted_result(&config).expect("仅旧结果可读");
    assert_eq!(
        latest,
        Some(old_expected),
        "旧结果仍可被选出，且不因 at 与新写入冲突而丢失"
    );
    warnings.sort();
    assert_eq!(warnings, expected);

    // 事务根本身被普通文件占据：读取报错，不覆盖该文件。
    let temp_badroot = TestDir::new("cr22-latest-badroot");
    let config_bad = config_for(&temp_badroot);
    write_file(&config_bad, "{\"port\":12345}\n");
    let root_bad = tx::transactions_root(&config_bad);
    fs::create_dir_all(root_bad.parent().unwrap()).unwrap();
    fs::write(&root_bad, b"not a directory").unwrap();
    let err = recovery::latest_persisted_result(&config_bad).expect_err("事务根是文件应报错");
    assert!(err.starts_with("读取更新事务目录 "), "err: {err}");
    assert!(err.contains(&root_bad.display().to_string()), "err: {err}");
    assert_eq!(fs::read(&root_bad).unwrap(), b"not a directory");
}

#[test]
fn update_service_maps_persisted_results_and_survives_service_restart() {
    fn assert_roundtrip(config: &Path, expected: &UpdateResultView) {
        let (events, _rx) = tokio::sync::broadcast::channel::<AppEvent>(16);
        let first = UpdateService::new_with_instance_id(
            config.to_path_buf(),
            events,
            false,
            "instance-a".to_string(),
        );
        let snap = first.snapshot();
        assert_eq!(snap.instance_id, "instance-a");
        assert!(!snap.auto_check_enabled);
        assert_eq!(snap.current_version, env!("CARGO_PKG_VERSION"));
        assert_eq!(
            snap.result.as_ref(),
            Some(expected),
            "首次构造 snapshot.result"
        );
        assert!(
            snap.warning.is_none(),
            "unexpected warning: {:?}",
            snap.warning
        );
        drop(first);

        let (events, _rx) = tokio::sync::broadcast::channel::<AppEvent>(16);
        let second = UpdateService::new_with_instance_id(
            config.to_path_buf(),
            events,
            false,
            "instance-b".to_string(),
        );
        let snap = second.snapshot();
        assert_eq!(snap.instance_id, "instance-b");
        assert_eq!(
            snap.result.as_ref(),
            Some(expected),
            "重启后的 snapshot.result 必须原样恢复"
        );
        assert!(
            snap.warning.is_none(),
            "unexpected warning: {:?}",
            snap.warning
        );
    }

    // Success => InstallOutcome::Success
    let temp = TestDir::new("cr22-service-success");
    let (config, tx_dir, _) = switched_macos(&temp, "tx-svc-success");
    advance_plain(&tx_dir, tx::TransactionPhase::HealthChecking);
    advance_with_result(
        &tx_dir,
        tx::TransactionPhase::Committed,
        None,
        tx::TransactionOutcome::Success,
        "新版本已通过首次启动健康检查",
        "2030-01-01T00:00:00Z",
    );
    let state = tx_state(&tx_dir);
    let persisted = persisted_from(&state);
    assert_eq!(persisted.outcome, tx::TransactionOutcome::Success);
    let expected = UpdateResultView {
        transaction_id: "tx-svc-success".to_string(),
        version: NEW_VERSION.to_string(),
        outcome: InstallOutcome::Success,
        phase: "committed".to_string(),
        message: "新版本已通过首次启动健康检查".to_string(),
        at: "2030-01-01T00:00:00Z".to_string(),
    };
    assert_eq!(persisted.message, expected.message);
    assert_eq!(persisted.at, expected.at);
    assert_roundtrip(&config, &expected);

    // Aborted => InstallOutcome::Cancelled
    let temp = TestDir::new("cr22-service-aborted");
    let (config, tx_dir, _) = prepare_macos(&temp, "tx-svc-aborted");
    let receipt = recovery::abort_before_commit(&config, &tx_dir, "安装包下载校验失败")
        .expect("提交前中止应持久成功");
    assert_eq!(receipt.status, RecoveryStatus::Aborted);
    let state = tx_state(&tx_dir);
    let persisted = persisted_from(&state);
    assert_eq!(persisted.outcome, tx::TransactionOutcome::Aborted);
    let expected = UpdateResultView {
        transaction_id: "tx-svc-aborted".to_string(),
        version: NEW_VERSION.to_string(),
        outcome: InstallOutcome::Cancelled,
        phase: "aborted".to_string(),
        message: expected_abort_message("安装包下载校验失败"),
        at: persisted.at.clone(),
    };
    assert_eq!(persisted.message, expected.message);
    assert_roundtrip(&config, &expected);

    // FirstStartFailedRolledBack => InstallOutcome::Failed
    let temp = TestDir::new("cr22-service-health-rollback");
    let (config, tx_dir, _) = switched_macos(&temp, "tx-svc-health-rollback");
    advance_plain(&tx_dir, tx::TransactionPhase::HealthChecking);
    let receipt =
        recovery::rollback_after_health_failure(&config, &tx_dir).expect("健康失败回滚应成功");
    assert_eq!(receipt.status, RecoveryStatus::RolledBack);
    let state = tx_state(&tx_dir);
    let persisted = persisted_from(&state);
    assert_eq!(
        persisted.outcome,
        tx::TransactionOutcome::FirstStartFailedRolledBack
    );
    let expected = UpdateResultView {
        transaction_id: "tx-svc-health-rollback".to_string(),
        version: NEW_VERSION.to_string(),
        outcome: InstallOutcome::Failed,
        phase: "rolled-back-health-failed".to_string(),
        message: expected_healthy_old_message(),
        at: persisted.at.clone(),
    };
    assert_eq!(persisted.message, expected.message);
    assert_roundtrip(&config, &expected);

    // ReplacementFailedRolledBack => InstallOutcome::Failed（经公开事务 API 建立真实终态）
    let temp = TestDir::new("cr22-service-switch-rollback");
    let (config, tx_dir, _) = prepare_macos(&temp, "tx-svc-switch-rollback");
    drive_to_switching(&tx_dir);
    tx::advance_transaction_phase(
        &tx_dir,
        tx::TransactionPhase::RollingBack,
        Some(tx::RollbackReason::SwitchFailed),
        None,
        None,
    )
    .expect("切换到 rolling-back 必须带 switch-failed 原因");
    advance_with_result(
        &tx_dir,
        tx::TransactionPhase::RolledBackSwitchFailed,
        Some(tx::RollbackReason::SwitchFailed),
        tx::TransactionOutcome::ReplacementFailedRolledBack,
        "替换失败，旧版仍在原位",
        "2030-02-03T04:05:06Z",
    );
    let state = tx_state(&tx_dir);
    let persisted = persisted_from(&state);
    assert_eq!(
        persisted.outcome,
        tx::TransactionOutcome::ReplacementFailedRolledBack
    );
    let expected = UpdateResultView {
        transaction_id: "tx-svc-switch-rollback".to_string(),
        version: NEW_VERSION.to_string(),
        outcome: InstallOutcome::Failed,
        phase: "rolled-back-switch-failed".to_string(),
        message: "替换失败，旧版仍在原位".to_string(),
        at: "2030-02-03T04:05:06Z".to_string(),
    };
    assert_roundtrip(&config, &expected);

    // RollbackFailed => InstallOutcome::Failed
    let temp = TestDir::new("cr22-service-rollback-failed");
    let (config, tx_dir, _) = switched_macos(&temp, "tx-svc-rollback-failed");
    advance_plain(&tx_dir, tx::TransactionPhase::HealthChecking);
    fs::remove_dir_all(tx::backup_dir(&tx_dir).join(MAC_APP)).unwrap();
    let receipt = recovery::rollback_after_health_failure(&config, &tx_dir)
        .expect("回滚失败也会持久记录回执");
    assert_eq!(receipt.status, RecoveryStatus::RollbackFailed);
    let state = tx_state(&tx_dir);
    let persisted = persisted_from(&state);
    assert_eq!(persisted.outcome, tx::TransactionOutcome::RollbackFailed);
    let expected = UpdateResultView {
        transaction_id: "tx-svc-rollback-failed".to_string(),
        version: NEW_VERSION.to_string(),
        outcome: InstallOutcome::Failed,
        phase: "rollback-failed".to_string(),
        message: persisted.message.clone(),
        at: persisted.at.clone(),
    };
    assert!(
        expected
            .message
            .starts_with("首次启动健康检查失败，且旧安装恢复未完成：")
    );
    assert_roundtrip(&config, &expected);

    // 告警透传：根目录有不属于事务的普通文件 + 一个损坏事务，但有效结果仍展示。
    let temp = TestDir::new("cr22-service-warning");
    let (config, full_tx, _) = switched_macos(&temp, "tx-svc-good");
    advance_plain(&full_tx, tx::TransactionPhase::HealthChecking);
    advance_with_result(
        &full_tx,
        tx::TransactionPhase::Committed,
        None,
        tx::TransactionOutcome::Success,
        "有效提交",
        "2030-05-05T00:00:00Z",
    );
    let root = tx::transactions_root(&config);
    fs::write(root.join("stray-entry"), b"x").unwrap();
    let (events, _rx) = tokio::sync::broadcast::channel::<AppEvent>(16);
    let service = UpdateService::new_with_instance_id(
        config.clone(),
        events,
        true,
        "instance-warning".to_string(),
    );
    let snap = service.snapshot();
    assert_eq!(
        snap.warning.as_deref(),
        Some("读取更新结果告警：事务条目 stray-entry 不是目录，已跳过")
    );
    assert_eq!(
        snap.result,
        Some(UpdateResultView {
            transaction_id: "tx-svc-good".to_string(),
            version: NEW_VERSION.to_string(),
            outcome: InstallOutcome::Success,
            phase: "committed".to_string(),
            message: "有效提交".to_string(),
            at: "2030-05-05T00:00:00Z".to_string(),
        })
    );
    drop(service);

    // 根是普通文件：服务不崩、result=None，warning 含读取失败原因。
    let temp = TestDir::new("cr22-service-badroot");
    let config = config_for(&temp);
    write_file(&config, "{\"port\":12345}\n");
    let root = tx::transactions_root(&config);
    fs::create_dir_all(root.parent().unwrap()).unwrap();
    fs::write(&root, b"not a directory").unwrap();
    let (events, _rx) = tokio::sync::broadcast::channel::<AppEvent>(16);
    let service =
        UpdateService::new_with_instance_id(config, events, false, "instance-bad".to_string());
    let snap = service.snapshot();
    assert_eq!(snap.result, None);
    let warning = snap.warning.expect("应透传读取失败告警");
    assert!(
        warning.starts_with("读取持久更新结果失败：读取更新事务目录 "),
        "warning: {warning}"
    );
    assert_eq!(fs::read(&root).unwrap(), b"not a directory");
}

#[test]
fn persist_precommit_abort_if_present_only_aborts_live_precommit_transactions() {
    // 没有事务目录：返回 None 且不创建目录。
    let temp = TestDir::new("cr22-persist-absent");
    let config = config_for(&temp);
    write_file(&config, "{\"port\":12345}\n");
    let absent = tx::transaction_dir(&config, "tx-persist-absent").unwrap();
    let result =
        recovery::persist_precommit_abort_if_present(&config, "tx-persist-absent", "下载失败")
            .expect("不存在的事务应安静返回");
    assert_eq!(result, None);
    assert!(!absent.exists());

    // Created 阶段：持久 Aborted 并返回持久结果；重复调用幂等不重写。
    let temp = TestDir::new("cr22-persist-created");
    let (config, tx_dir, _install_root) = prepare_macos(&temp, "tx-persist-created");
    let result =
        recovery::persist_precommit_abort_if_present(&config, "tx-persist-created", "下载失败")
            .expect("Created 应允许提交前中止")
            .expect("应返回持久中止结果");
    let state = tx_state(&tx_dir);
    assert_eq!(state.phase, tx::TransactionPhase::Aborted);
    let persisted = persisted_from(&state);
    assert_eq!(result, persisted);
    assert_eq!(result.transaction_id, "tx-persist-created");
    assert_eq!(result.version, NEW_VERSION);
    assert_eq!(result.outcome, tx::TransactionOutcome::Aborted);
    assert_eq!(result.phase, tx::TransactionPhase::Aborted);
    assert_eq!(result.message, expected_abort_message("下载失败"));
    let before = snapshot_tree(temp.path());
    let state_mtime = modified(&tx::state_path(&tx_dir));
    let log_mtime = modified(&tx::changes_log_path(&tx_dir));
    let again =
        recovery::persist_precommit_abort_if_present(&config, "tx-persist-created", "另一原因")
            .expect("重复调用应幂等返回")
            .expect("第二次仍应返回既有持久结果");
    assert_eq!(again, result, "第二次调用不得重写原因或时间");
    assert_eq!(snapshot_tree(temp.path()), before);
    assert_eq!(modified(&tx::state_path(&tx_dir)), state_mtime);
    assert_eq!(modified(&tx::changes_log_path(&tx_dir)), log_mtime);

    // CommitPending 阶段同样可以持久中止。
    let temp = TestDir::new("cr22-persist-commit-pending");
    let (config, tx_dir, _) = prepare_macos(&temp, "tx-persist-commit-pending");
    for phase in [
        tx::TransactionPhase::Downloading,
        tx::TransactionPhase::Verifying,
        tx::TransactionPhase::Unpacked,
        tx::TransactionPhase::HandoffPrepared,
        tx::TransactionPhase::CommitPending,
    ] {
        advance_plain(&tx_dir, phase);
    }
    let result = recovery::persist_precommit_abort_if_present(
        &config,
        "tx-persist-commit-pending",
        "替换前中止",
    )
    .expect("CommitPending 应允许提交前中止")
    .expect("应返回持久中止结果");
    let state = tx_state(&tx_dir);
    assert_eq!(state.phase, tx::TransactionPhase::Aborted);
    assert_eq!(result.outcome, tx::TransactionOutcome::Aborted);
    assert_eq!(result.phase, tx::TransactionPhase::Aborted);
    assert_eq!(result.message, expected_abort_message("替换前中止"));
    assert_eq!(result.at, state.result.as_ref().expect("结果").at);
    assert_eq!(result.version, NEW_VERSION);

    // Switched：可能已经改动安装，拒绝中止且完全不写盘。
    let temp = TestDir::new("cr22-persist-switched");
    let (config, tx_dir, _install_root) = switched_macos(&temp, "tx-persist-switched");
    let before = snapshot_tree(temp.path());
    let err =
        recovery::persist_precommit_abort_if_present(&config, "tx-persist-switched", "延迟失败")
            .expect_err("Switched 必须拒绝提交前中止");
    assert_eq!(
        err,
        "事务 tx-persist-switched 的阶段 switched 可能已经改动安装，拒绝按提交前失败中止"
    );
    assert_eq!(snapshot_tree(temp.path()), before);
    assert_eq!(tx_state(&tx_dir).phase, tx::TransactionPhase::Switched);

    // Committed：AlreadyTerminal 返回已有成功结果，不改写。
    let temp = TestDir::new("cr22-persist-committed");
    let (config, tx_dir, _) = switched_macos(&temp, "tx-persist-committed");
    advance_plain(&tx_dir, tx::TransactionPhase::HealthChecking);
    advance_with_result(
        &tx_dir,
        tx::TransactionPhase::Committed,
        None,
        tx::TransactionOutcome::Success,
        "提交完成",
        "2030-06-06T06:06:06Z",
    );
    let state = tx_state(&tx_dir);
    let before = snapshot_tree(temp.path());
    let result =
        recovery::persist_precommit_abort_if_present(&config, "tx-persist-committed", "迟到的失败")
            .expect("已提交返回既有结果")
            .expect("既有成功结果应返回");
    assert_eq!(result, persisted_from(&state));
    assert_eq!(result.outcome, tx::TransactionOutcome::Success);
    assert_eq!(snapshot_tree(temp.path()), before);

    // RolledBackHealthFailed：返回既有回滚结果，不改写。
    let temp = TestDir::new("cr22-persist-health-rolledback");
    let (config, tx_dir, _) = switched_macos(&temp, "tx-persist-health-rolledback");
    advance_plain(&tx_dir, tx::TransactionPhase::HealthChecking);
    let receipt = recovery::rollback_after_health_failure(&config, &tx_dir).unwrap();
    assert_eq!(receipt.status, RecoveryStatus::RolledBack);
    let state = tx_state(&tx_dir);
    let before = snapshot_tree(temp.path());
    let result = recovery::persist_precommit_abort_if_present(
        &config,
        "tx-persist-health-rolledback",
        "迟到的失败",
    )
    .expect("已回滚返回既有结果")
    .expect("既有回滚结果应返回");
    assert_eq!(result, persisted_from(&state));
    assert_eq!(
        result.outcome,
        tx::TransactionOutcome::FirstStartFailedRolledBack
    );
    assert_eq!(snapshot_tree(temp.path()), before);

    // RollbackFailed：已有失败终态，不降级为 aborted，也不改写。
    let temp = TestDir::new("cr22-persist-rollback-failed");
    let (config, tx_dir, _) = switched_macos(&temp, "tx-persist-rollback-failed");
    advance_plain(&tx_dir, tx::TransactionPhase::HealthChecking);
    fs::remove_dir_all(tx::backup_dir(&tx_dir).join(MAC_APP)).unwrap();
    let receipt = recovery::rollback_after_health_failure(&config, &tx_dir).unwrap();
    assert_eq!(receipt.status, RecoveryStatus::RollbackFailed);
    let before = snapshot_tree(temp.path());
    let result = recovery::persist_precommit_abort_if_present(
        &config,
        "tx-persist-rollback-failed",
        "迟到的失败",
    )
    .expect("RollbackFailed 不报错也不应返回中止结果");
    assert_eq!(result, None);
    assert_eq!(snapshot_tree(temp.path()), before);

    // 非法 txid：拒绝且不写盘。
    let temp = TestDir::new("cr22-persist-invalid-id");
    let config = config_for(&temp);
    write_file(&config, "{\"port\":12345}\n");
    let before = snapshot_tree(temp.path());
    let err = recovery::persist_precommit_abort_if_present(&config, "../escape", "非法")
        .expect_err("非法事务 id 应拒绝");
    assert!(!err.is_empty());
    assert_eq!(snapshot_tree(temp.path()), before);
}

// ---------------------------------------------------------------------------
// 8. decide_update_boot：用公开决策入口间接核验回滚终态与更新重启标记的绑定
// ---------------------------------------------------------------------------

#[test]
fn boot_decision_accepts_matching_rollback_terminals_as_keep_stopped_without_handoff() {
    // 真实执行并完成 health-failed 回滚：状态为 RolledBackHealthFailed + FirstStartFailedRolledBack。
    let temp = TestDir::new("cr22-boot-health-rolledback");
    let (config, tx_dir, install_root) = switched_macos(&temp, "tx-boot-health");
    advance_plain(&tx_dir, tx::TransactionPhase::HealthChecking);
    let receipt =
        recovery::rollback_after_health_failure(&config, &tx_dir).expect("健康失败回滚应成功");
    assert_eq!(receipt.status, RecoveryStatus::RolledBack);
    let state = tx_state(&tx_dir);
    assert_eq!(state.phase, tx::TransactionPhase::RolledBackHealthFailed);
    assert_eq!(
        state.result.as_ref().expect("回滚结果").outcome,
        tx::TransactionOutcome::FirstStartFailedRolledBack
    );
    assert_macos_version(&install_root, OLD_VERSION);

    // 没有 marker：保持普通冷启动，只读不改盘。
    let before = snapshot_tree(temp.path());
    let decision = boot::decide_update_boot(&config, &SystemObserver).expect("无 marker 应冷启动");
    assert_eq!(decision, UpdateBootDecision::ColdStart);
    assert_eq!(snapshot_tree(temp.path()), before);

    let marker = boot::new_update_restart_marker("tx-boot-health", NEW_VERSION).unwrap();
    boot::save_update_restart_marker(&config, &marker).expect("保存同事务 marker");
    let marker_path = boot::restart_marker_path(&config);
    let marker_bytes = fs::read(&marker_path).unwrap();
    let before = snapshot_tree(temp.path());
    let decision = boot::decide_update_boot(&config, &SystemObserver)
        .expect("匹配的 rolled-back-health-failed 终态应放行到交接核验");
    assert_eq!(
        decision,
        UpdateBootDecision::KeepStopped {
            marker: marker.clone(),
            reason: "本次更新没有保留的 dsh 交接记录，保持停止".to_string(),
            cleanup: HandoffCleanup::None,
        }
    );
    assert_eq!(snapshot_tree(temp.path()), before, "启动决策必须只读");
    assert_eq!(fs::read(&marker_path).unwrap(), marker_bytes);
    assert_eq!(
        tx_state(&tx_dir).phase,
        tx::TransactionPhase::RolledBackHealthFailed
    );

    // 第二个匹配的合法回滚终态：rolled-back-switch-failed / replacement-failed-rolled-back。
    let temp = TestDir::new("cr22-boot-switch-rolledback");
    let (config, tx_dir, install_root) = prepare_macos(&temp, "tx-boot-switch");
    drive_to_switching(&tx_dir);
    tx::advance_transaction_phase(
        &tx_dir,
        tx::TransactionPhase::RollingBack,
        Some(tx::RollbackReason::SwitchFailed),
        None,
        None,
    )
    .expect("SwitchFailed 回滚必须带原因");
    advance_with_result(
        &tx_dir,
        tx::TransactionPhase::RolledBackSwitchFailed,
        Some(tx::RollbackReason::SwitchFailed),
        tx::TransactionOutcome::ReplacementFailedRolledBack,
        "替换失败已回滚旧版",
        "2030-02-03T04:05:06Z",
    );
    let state = tx_state(&tx_dir);
    assert_eq!(state.phase, tx::TransactionPhase::RolledBackSwitchFailed);
    assert_eq!(
        state.result.as_ref().expect("回滚结果").outcome,
        tx::TransactionOutcome::ReplacementFailedRolledBack
    );
    assert_macos_version(&install_root, OLD_VERSION);
    let marker = boot::new_update_restart_marker("tx-boot-switch", NEW_VERSION).unwrap();
    boot::save_update_restart_marker(&config, &marker).unwrap();
    let before = snapshot_tree(temp.path());
    let decision = boot::decide_update_boot(&config, &SystemObserver)
        .expect("匹配的 rolled-back-switch-failed 终态应放行到交接核验");
    assert_eq!(
        decision,
        UpdateBootDecision::KeepStopped {
            marker,
            reason: "本次更新没有保留的 dsh 交接记录，保持停止".to_string(),
            cleanup: HandoffCleanup::None,
        }
    );
    assert_eq!(snapshot_tree(temp.path()), before, "启动决策必须只读");
}

#[test]
fn boot_decision_rejects_mismatched_or_missing_result_without_writing() {
    // 目标版本错配：真实健康失败回滚事务 + 另一个目标版本的 marker。
    let temp = TestDir::new("cr22-boot-version-mismatch");
    let (config, tx_dir, _) = switched_macos(&temp, "tx-boot-version");
    advance_plain(&tx_dir, tx::TransactionPhase::HealthChecking);
    recovery::rollback_after_health_failure(&config, &tx_dir).unwrap();
    let marker = boot::new_update_restart_marker("tx-boot-version", "9.9.9").unwrap();
    boot::save_update_restart_marker(&config, &marker).unwrap();
    let before = snapshot_tree(temp.path());
    let err = boot::decide_update_boot(&config, &SystemObserver)
        .expect_err("目标版本不一致的 marker 必须拒绝");
    assert_eq!(err, "事务目标版本 1.2.4 与更新重启标记 9.9.9 不一致");
    assert_eq!(snapshot_tree(temp.path()), before);

    // transactionId 错配：把真实终态事务目录复制到一个内部 id 不同的目录，marker 指向别名目录。
    let temp = TestDir::new("cr22-boot-id-mismatch");
    let (config, tx_dir, _) = switched_macos(&temp, "tx-boot-real");
    advance_plain(&tx_dir, tx::TransactionPhase::HealthChecking);
    recovery::rollback_after_health_failure(&config, &tx_dir).unwrap();
    let alias_id = "tx-boot-alias";
    let alias_dir = tx::transaction_dir(&config, alias_id).unwrap();
    copy_tree(&tx_dir, &alias_dir);
    let marker = boot::new_update_restart_marker(alias_id, NEW_VERSION).unwrap();
    boot::save_update_restart_marker(&config, &marker).unwrap();
    let before = snapshot_tree(temp.path());
    let err = boot::decide_update_boot(&config, &SystemObserver)
        .expect_err("内部 transactionId 不一致必须拒绝");
    assert_eq!(err, "事务状态中的 transactionId 与更新重启标记不一致");
    assert_eq!(snapshot_tree(temp.path()), before);

    // 缺失 result：仅改测试事务的 state.json，删掉 result 字段（changes.log 不改）。
    let temp = TestDir::new("cr22-boot-missing-result");
    let (config, tx_dir, _) = switched_macos(&temp, "tx-boot-missing");
    advance_plain(&tx_dir, tx::TransactionPhase::HealthChecking);
    recovery::rollback_after_health_failure(&config, &tx_dir).unwrap();
    let state_path = tx::state_path(&tx_dir);
    let mut tampered: serde_json::Value =
        serde_json::from_slice(&fs::read(&state_path).unwrap()).unwrap();
    tampered
        .as_object_mut()
        .expect("state.json 是对象")
        .remove("result")
        .expect("回滚终态原本应有 result");
    fs::write(&state_path, serde_json::to_vec_pretty(&tampered).unwrap()).unwrap();
    let marker = boot::new_update_restart_marker("tx-boot-missing", NEW_VERSION).unwrap();
    boot::save_update_restart_marker(&config, &marker).unwrap();
    let before = snapshot_tree(temp.path());
    let err = boot::decide_update_boot(&config, &SystemObserver)
        .expect_err("缺失持久 result 的终态必须拒绝");
    assert!(
        err.starts_with("更新事务 tx-boot-missing 的状态/变化日志无法可靠判定（stateProblem=Some("),
        "err: {err}"
    );
    assert!(err.contains("缺少结果"), "err 应指出缺少结果：{err}");
    assert_eq!(
        snapshot_tree(temp.path()),
        before,
        "拒绝启动决策不得修改 marker 或事务"
    );
}

// ---------------------------------------------------------------------------
// 9. launch_recovered_launcher_with：完整回滚后的唯一一次恢复启动（注入，不实际 spawn）
// ---------------------------------------------------------------------------

#[test]
fn launch_recovered_launcher_with_spawns_once_writes_claim_pid_and_rejects_second_launch() {
    let temp = TestDir::new("cr22-launch-once");
    let (config, tx_dir, install_root) = switched_macos(&temp, "tx-launch-once");
    advance_plain(&tx_dir, tx::TransactionPhase::HealthChecking);
    let receipt =
        recovery::rollback_after_health_failure(&config, &tx_dir).expect("健康失败回滚应成功");
    assert_eq!(receipt.status, RecoveryStatus::RolledBack);
    let state = tx_state(&tx_dir);
    assert_eq!(state.phase, tx::TransactionPhase::RolledBackHealthFailed);
    assert_eq!(state.install_root, install_root.to_string_lossy());
    assert!(
        install_root
            .join("Contents/MacOS/dsh-web-launcher")
            .is_file()
    );

    let calls: LaunchCalls = Arc::new(Mutex::new(Vec::new()));
    let recorded = calls.clone();
    let pid = recovery::launch_recovered_launcher_with(
        &config,
        &tx_dir,
        move |program: &Path, args: &[String], config_path: &Path| -> Result<u32, String> {
            recorded.lock().unwrap().push((
                program.to_path_buf(),
                args.to_vec(),
                config_path.to_path_buf(),
            ));
            Ok(4321)
        },
    )
    .expect("首次恢复启动应成功");
    assert_eq!(pid, 4321);
    {
        let calls = calls.lock().unwrap();
        assert_eq!(calls.len(), 1, "spawn 闭包只能被调用一次");
        assert_eq!(
            calls[0].0,
            install_root.join("Contents/MacOS/dsh-web-launcher"),
            "应启动已回滚的旧版应用入口"
        );
        assert_eq!(calls[0].1, vec!["serve".to_string()]);
        assert_eq!(calls[0].2, config);
    }
    assert_macos_version(&install_root, OLD_VERSION);
    let claim_path = tx_dir.join("recovery-relaunch.claimed");
    assert_eq!(fs::read_to_string(&claim_path).unwrap(), "pid=4321\n");
    let marker = boot::load_update_restart_marker(&config)
        .expect("读取 marker")
        .expect("启动恢复前应写入同事务 marker");
    assert_eq!(marker.transaction_id, "tx-launch-once");
    assert_eq!(marker.target_version, NEW_VERSION);
    let marker_bytes = fs::read(boot::restart_marker_path(&config)).unwrap();
    let supervisor = fs::read_to_string(tx::supervisor_log_path(&tx_dir)).unwrap();
    assert!(
        supervisor.contains("开始唯一一次启动恢复的旧版本 1.2.3"),
        "{supervisor}"
    );
    assert!(supervisor.contains("pid=4321"), "{supervisor}");
    assert!(
        supervisor.contains("已启动恢复的旧版本 1.2.4")
            || !supervisor.contains("启动恢复的旧版本失败"),
        "{supervisor}"
    );

    // 连续第二次调用：闭包不得再被调用，不二启，不重写 claim/marker/日志。
    let before_second = snapshot_tree(temp.path());
    let second_called = Arc::new(Mutex::new(false));
    let second_flag = second_called.clone();
    let err = recovery::launch_recovered_launcher_with(
        &config,
        &tx_dir,
        move |_: &Path, _: &[String], _: &Path| -> Result<u32, String> {
            *second_flag.lock().unwrap() = true;
            Ok(9999)
        },
    )
    .expect_err("第二次恢复启动必须被唯一 claim 拒绝");
    assert_eq!(err, "事务 tx-launch-once 已尝试过恢复启动，本次不重复启动");
    assert!(
        !*second_called.lock().unwrap(),
        "被拒绝的第二次调用不得执行 spawn 闭包"
    );
    assert_eq!(calls.lock().unwrap().len(), 1);
    assert_eq!(
        snapshot_tree(temp.path()),
        before_second,
        "重复调用不得改写任何文件"
    );
    assert_eq!(fs::read_to_string(&claim_path).unwrap(), "pid=4321\n");
    assert_eq!(
        fs::read(boot::restart_marker_path(&config)).unwrap(),
        marker_bytes
    );
}

#[test]
fn launch_recovered_launcher_with_failed_spawn_still_consumes_the_only_claim() {
    let temp = TestDir::new("cr22-launch-spawn-error");
    let (config, tx_dir, install_root) = switched_macos(&temp, "tx-launch-spawn-error");
    advance_plain(&tx_dir, tx::TransactionPhase::HealthChecking);
    let receipt = recovery::rollback_after_health_failure(&config, &tx_dir).unwrap();
    assert_eq!(receipt.status, RecoveryStatus::RolledBack);
    let state = tx_state(&tx_dir);
    assert_eq!(state.phase, tx::TransactionPhase::RolledBackHealthFailed);
    let marker = boot::new_update_restart_marker("tx-launch-spawn-error", NEW_VERSION).unwrap();
    boot::save_update_restart_marker(&config, &marker).unwrap();
    let marker_path = boot::restart_marker_path(&config);
    let marker_bytes = fs::read(&marker_path).unwrap();

    let attempts = Arc::new(Mutex::new(0usize));
    let attempts_first = attempts.clone();
    let err = recovery::launch_recovered_launcher_with(
        &config,
        &tx_dir,
        move |_: &Path, _: &[String], _: &Path| -> Result<u32, String> {
            *attempts_first.lock().unwrap() += 1;
            Err("injected spawn failure".to_string())
        },
    )
    .expect_err("spawn 失败应原样返回错误");
    assert_eq!(err, "injected spawn failure");
    assert_eq!(*attempts.lock().unwrap(), 1);
    let claim_path = tx_dir.join("recovery-relaunch.claimed");
    assert_eq!(
        fs::read_to_string(&claim_path).unwrap(),
        "spawn failed: injected spawn failure\n",
        "失败尝试必须留下诊断并消耗唯一 claim"
    );
    let supervisor = fs::read_to_string(tx::supervisor_log_path(&tx_dir)).unwrap();
    assert!(
        supervisor.contains("启动恢复的旧版本失败（不再自动重试）：injected spawn failure"),
        "{supervisor}"
    );
    assert_eq!(
        fs::read(&marker_path).unwrap(),
        marker_bytes,
        "已有匹配 marker 不因失败被改写"
    );
    assert_macos_version(&install_root, OLD_VERSION);

    let before_second = snapshot_tree(temp.path());
    let attempts_second = attempts.clone();
    let err = recovery::launch_recovered_launcher_with(
        &config,
        &tx_dir,
        move |_: &Path, _: &[String], _: &Path| -> Result<u32, String> {
            *attempts_second.lock().unwrap() += 1;
            Ok(8888)
        },
    )
    .expect_err("失败尝试后的第二次调用也必须被 claim 拒绝");
    assert_eq!(
        err,
        "事务 tx-launch-spawn-error 已尝试过恢复启动，本次不重复启动"
    );
    assert_eq!(
        *attempts.lock().unwrap(),
        1,
        "失败尝试已消耗唯一一次机会，不得循环重试"
    );
    assert_eq!(
        snapshot_tree(temp.path()),
        before_second,
        "第二次调用不得改写任何文件"
    );
    assert_eq!(
        fs::read_to_string(&claim_path).unwrap(),
        "spawn failed: injected spawn failure\n"
    );
}

#[test]
fn launch_recovered_launcher_with_refuses_other_transaction_marker_without_touching_it() {
    let temp = TestDir::new("cr22-launch-foreign-marker");
    let (config, tx_dir, install_root) = switched_macos(&temp, "tx-launch-own");
    advance_plain(&tx_dir, tx::TransactionPhase::HealthChecking);
    let receipt = recovery::rollback_after_health_failure(&config, &tx_dir).unwrap();
    assert_eq!(receipt.status, RecoveryStatus::RolledBack);
    assert_macos_version(&install_root, OLD_VERSION);

    let other = boot::new_update_restart_marker("tx-launch-other", "9.9.9").unwrap();
    boot::save_update_restart_marker(&config, &other).unwrap();
    let marker_path = boot::restart_marker_path(&config);
    let marker_bytes = fs::read(&marker_path).unwrap();
    let before = snapshot_tree(temp.path());
    let called = Arc::new(Mutex::new(false));
    let flag = called.clone();
    let err = recovery::launch_recovered_launcher_with(
        &config,
        &tx_dir,
        move |_: &Path, _: &[String], _: &Path| -> Result<u32, String> {
            *flag.lock().unwrap() = true;
            Ok(123)
        },
    )
    .expect_err("其它事务的更新 marker 必须阻止恢复启动");
    assert_eq!(
        err,
        "已有其它更新的重启标记（事务 tx-launch-other，目标 9.9.9）；不覆盖它来启动恢复的旧版本"
    );
    assert!(
        !*called.lock().unwrap(),
        "被 marker 拒绝时不得调用 spawn 闭包"
    );
    assert_eq!(
        fs::read(&marker_path).unwrap(),
        marker_bytes,
        "异事务 marker 内容必须原样保留"
    );
    assert_eq!(
        snapshot_tree(temp.path()),
        before,
        "拒绝时不得创建 claim 或写 supervisor.log"
    );
    assert!(!tx_dir.join("recovery-relaunch.claimed").exists());
    assert_eq!(
        tx_state(&tx_dir).phase,
        tx::TransactionPhase::RolledBackHealthFailed
    );
}

#[test]
fn launch_recovered_launcher_with_accepts_rolled_back_switch_failed_terminal() {
    let temp = TestDir::new("cr22-launch-switch-rolledback");
    let (config, tx_dir, install_root) = prepare_macos(&temp, "tx-launch-switch");
    drive_to_switching(&tx_dir);
    tx::advance_transaction_phase(
        &tx_dir,
        tx::TransactionPhase::RollingBack,
        Some(tx::RollbackReason::SwitchFailed),
        None,
        None,
    )
    .expect("SwitchFailed 回滚必须带原因");
    advance_with_result(
        &tx_dir,
        tx::TransactionPhase::RolledBackSwitchFailed,
        Some(tx::RollbackReason::SwitchFailed),
        tx::TransactionOutcome::ReplacementFailedRolledBack,
        "替换失败已回滚旧版",
        "2030-02-03T04:05:06Z",
    );
    let state = tx_state(&tx_dir);
    assert_eq!(state.phase, tx::TransactionPhase::RolledBackSwitchFailed);
    assert_macos_version(&install_root, OLD_VERSION);
    let calls = Arc::new(Mutex::new(0usize));
    let calls_in = calls.clone();
    let pid = recovery::launch_recovered_launcher_with(
        &config,
        &tx_dir,
        move |program: &Path, _: &[String], _: &Path| -> Result<u32, String> {
            *calls_in.lock().unwrap() += 1;
            assert!(program.ends_with("Contents/MacOS/dsh-web-launcher"));
            Ok(2468)
        },
    )
    .expect("完整的替换失败回滚终态也应有唯一一次恢复启动");
    assert_eq!(pid, 2468);
    assert_eq!(*calls.lock().unwrap(), 1);
    assert_eq!(
        fs::read_to_string(tx_dir.join("recovery-relaunch.claimed")).unwrap(),
        "pid=2468\n"
    );
    let marker = boot::load_update_restart_marker(&config)
        .unwrap()
        .expect("应写入 marker");
    assert_eq!(marker.transaction_id, "tx-launch-switch");
    assert_eq!(marker.target_version, NEW_VERSION);
    assert_macos_version(&install_root, OLD_VERSION);
}

/// 校验“回滚未完成”的统一持久结果：终态、回执、诊断、最新结果和失败审计必须相互一致。
fn assert_rollback_failed_result(
    config: &Path,
    tx_dir: &Path,
    receipt: &RecoveryReceipt,
    before_revision: u64,
    detail: &str,
) -> tx::TransactionState {
    let state = tx_state(tx_dir);
    let result = state.result.as_ref().expect("RollbackFailed 必须持久结果");
    let expected_message = format!("首次启动健康检查失败，且旧安装恢复未完成：{detail}");
    assert_eq!(receipt.transaction_id, state.transaction_id);
    assert_eq!(receipt.status, RecoveryStatus::RollbackFailed);
    assert_eq!(receipt.phase, Some(tx::TransactionPhase::RollbackFailed));
    assert_eq!(receipt.message.as_deref(), Some(expected_message.as_str()));
    assert_eq!(receipt.warnings, vec![detail.to_string()]);
    assert_eq!(state.phase, tx::TransactionPhase::RollbackFailed);
    assert_eq!(
        state.rollback_reason,
        Some(tx::RollbackReason::HealthFailed)
    );
    assert_eq!(state.revision, before_revision + 2);
    assert_eq!(result.outcome, tx::TransactionOutcome::RollbackFailed);
    assert_eq!(result.message, expected_message);
    assert!(!result.at.is_empty());
    let (latest, warnings) = recovery::latest_persisted_result(config).expect("读取最新持久结果");
    assert!(warnings.is_empty(), "warnings: {warnings:?}");
    assert_eq!(latest, Some(persisted_from(&state)));
    let supervisor = fs::read_to_string(tx::supervisor_log_path(tx_dir)).unwrap();
    assert!(
        supervisor.contains("已持久记录 rollback-failed"),
        "{supervisor}"
    );
    state
}

#[test]
fn macos_health_rollback_rejects_missing_or_non_directory_backup_without_touching_install() {
    for case in ["missing", "file"] {
        let temp = TestDir::new(&format!("cr22-macos-backup-{case}"));
        let txid = format!("tx-macos-backup-{case}");
        let (config, tx_dir, install_root) = switched_macos(&temp, &txid);
        advance_plain(&tx_dir, tx::TransactionPhase::HealthChecking);
        let before = tx_state(&tx_dir);
        assert_eq!(before.phase, tx::TransactionPhase::HealthChecking);
        let backup_app = tx::backup_dir(&tx_dir).join(MAC_APP);
        let backup_before = snapshot_tree(&backup_app);
        assert!(!backup_before.is_empty());
        let unpacked_before = snapshot_tree(&tx::unpacked_dir(&tx_dir));
        let new_root_before = snapshot_tree(&install_root);
        fs::remove_dir_all(&backup_app).expect("删除备份以注入证据缺失");
        let detail = if case == "missing" {
            format!(
                "旧版应用包备份 {} 不满足旧版安装约束：安装根不是目录",
                backup_app.display()
            )
        } else {
            fs::write(&backup_app, b"not a directory backup").expect("以普通文件占据备份路径");
            format!(
                "旧版应用包备份 {} 不满足旧版安装约束：安装根不是目录",
                backup_app.display()
            )
        };
        let fs = FaultFs::new(&[]);
        let receipt = recovery::rollback_after_health_failure_with(&config, &tx_dir, &fs)
            .expect("证据异常也必须持久记录 RollbackFailed 并返回回执");
        assert_rollback_failed_result(&config, &tx_dir, &receipt, before.revision, &detail);
        assert!(
            fs.ops().is_empty(),
            "备份校验失败必须早于任何恢复文件操作：{:?}",
            fs.ops()
        );
        assert_eq!(
            snapshot_tree(&install_root),
            new_root_before,
            "不得把未恢复的新版当旧版"
        );
        assert_macos_version(&install_root, NEW_VERSION);
        assert_eq!(snapshot_tree(&tx::unpacked_dir(&tx_dir)), unpacked_before);
        if case == "missing" {
            assert!(!backup_app.exists(), "缺失证据不得被伪造成成功恢复");
        } else {
            assert_eq!(fs::read(&backup_app).unwrap(), b"not a directory backup");
        }
        let switch_log = fs::read_to_string(tx::switch_log_path(&tx_dir)).unwrap();
        assert!(
            !switch_log.contains("首次启动健康失败，已从完整旧版应用备份恢复安装根"),
            "未恢复成功不得写恢复成功日志：{switch_log}"
        );
        assert!(hidden_leftovers(temp.path()).is_empty());
    }
}

#[test]
fn macos_health_rollback_staging_failures_keep_new_install_and_old_backup_and_clean_stage() {
    for fail_label in [
        "copy_file#2",
        "create_dir#2",
        "create_dir#3",
        "sync_dir#1",
        "rename#1",
    ] {
        let case_name = fail_label.replace('#', "-");
        let temp = TestDir::new(&format!("cr22-macos-stage-{case_name}"));
        let txid = format!("tx-macos-stage-{case_name}");
        let (config, tx_dir, install_root) = switched_macos(&temp, &txid);
        advance_plain(&tx_dir, tx::TransactionPhase::HealthChecking);
        let before = tx_state(&tx_dir);
        let backup_app = tx::backup_dir(&tx_dir).join(MAC_APP);
        let backup_before = snapshot_tree(&backup_app);
        let unpacked_before = snapshot_tree(&tx::unpacked_dir(&tx_dir));
        let new_root_before = snapshot_tree(&install_root);
        let fs = FaultFs::new(&[fail_label]);
        let receipt = recovery::rollback_after_health_failure_with(&config, &tx_dir, &fs)
            .expect("注入文件操作失败后仍应返回持久回执");
        let detail = match fail_label {
            "copy_file#2" => {
                let src = fs.target("copy_file#2");
                let dst = fs.target_to("copy_file#2");
                assert_eq!(src, backup_app.join("Contents/MacOS/dsh-web-launcher"));
                let stage_parent = fs.target("create_dir#1");
                assert!(dst.starts_with(&stage_parent), "dst: {}", dst.display());
                format!(
                    "复制 {} 到 {} 失败：injected failure at copy_file#2",
                    src.display(),
                    dst.display()
                )
            }
            "create_dir#2" => {
                let stage_parent = fs.target("create_dir#1");
                let stage_app = fs.target("create_dir#2");
                assert!(stage_app.starts_with(&stage_parent));
                assert_eq!(stage_app.file_name().unwrap(), MAC_APP);
                format!(
                    "创建旧版暂存应用 {} 失败：injected failure at create_dir#2",
                    stage_app.display()
                )
            }
            "create_dir#3" => {
                let stage_parent = fs.target("create_dir#1");
                let dir = fs.target("create_dir#3");
                assert!(dir.starts_with(&stage_parent));
                assert_eq!(dir.file_name().unwrap(), "Contents");
                format!(
                    "创建目录 {} 失败：injected failure at create_dir#3",
                    dir.display()
                )
            }
            "sync_dir#1" => {
                let dir = fs.target("sync_dir#1");
                assert_eq!(dir, fs.target("create_dir#1"));
                "同步恢复暂存目录失败：injected failure at sync_dir#1".to_string()
            }
            "rename#1" => {
                assert_eq!(fs.target("rename#1"), install_root);
                let failed_new = fs.target_to("rename#1");
                assert!(failed_new.starts_with(temp.path()));
                assert!(
                    failed_new
                        .file_name()
                        .unwrap()
                        .to_string_lossy()
                        .starts_with(".dsh-web-launcher-failed-")
                );
                format!(
                    "隔离未通过首次启动的新版 {} 失败：injected failure at rename#1",
                    install_root.display()
                )
            }
            other => panic!("未预期的注入点：{other}"),
        };
        assert_rollback_failed_result(&config, &tx_dir, &receipt, before.revision, &detail);
        assert_eq!(
            snapshot_tree(&install_root),
            new_root_before,
            "{fail_label}: 暂存/隔离前失败不得改动新版安装根"
        );
        assert_macos_version(&install_root, NEW_VERSION);
        assert_eq!(
            snapshot_tree(&backup_app),
            backup_before,
            "{fail_label}: 旧版备份必须完整保留"
        );
        assert_eq!(snapshot_tree(&tx::unpacked_dir(&tx_dir)), unpacked_before);
        assert_eq!(
            hidden_leftovers(temp.path()),
            Vec::<String>::new(),
            "{fail_label}: 暂存目录必须清理"
        );
        let ops = fs.ops();
        let restore_renames: Vec<&String> =
            ops.iter().filter(|op| op.starts_with("rename#")).collect();
        let expected_renames: Vec<&str> = if fail_label == "rename#1" {
            vec!["rename#1"]
        } else {
            vec![]
        };
        assert_eq!(
            restore_renames, expected_renames,
            "{fail_label}: ops={ops:?}"
        );
        assert_eq!(
            ops.last().map(String::as_str),
            Some("remove_dir_all#1"),
            "{fail_label}: 仅清理暂存根，ops={ops:?}"
        );
        assert_eq!(
            ops.iter()
                .filter(|op| op.starts_with("remove_dir_all#"))
                .count(),
            1,
            "{fail_label}: ops={ops:?}"
        );
        let switch_log = fs::read_to_string(tx::switch_log_path(&tx_dir)).unwrap();
        assert!(
            !switch_log.contains("首次启动健康失败，已从完整旧版应用备份恢复安装根"),
            "{fail_label}: 恢复失败不得写恢复成功 Note：{switch_log}"
        );
    }
}

#[test]
fn macos_health_rollback_swap_failures_restore_new_or_preserve_quarantine_evidence() {
    // 情形 A：放回旧版失败（rename#2），回滚分支把未通过健康检查的新版放回原位（rename#3 成功）。
    let temp = TestDir::new("cr22-macos-swap-fallback");
    let (config, tx_dir, install_root) = switched_macos(&temp, "tx-macos-swap-fallback");
    advance_plain(&tx_dir, tx::TransactionPhase::HealthChecking);
    let before = tx_state(&tx_dir);
    let backup_app = tx::backup_dir(&tx_dir).join(MAC_APP);
    let backup_before = snapshot_tree(&backup_app);
    let new_root_before = snapshot_tree(&install_root);
    let fs = FaultFs::new(&["rename#2"]);
    let receipt = recovery::rollback_after_health_failure_with(&config, &tx_dir, &fs)
        .expect("原子放回失败应持久回滚失败并执行补偿");
    assert_eq!(fs.target("rename#1"), install_root);
    let failed_new = fs.target_to("rename#1");
    assert!(
        failed_new
            .file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with(".dsh-web-launcher-failed-")
    );
    assert_eq!(fs.target("rename#2"), fs.target("create_dir#2"));
    assert_eq!(fs.target_to("rename#2"), install_root);
    assert_eq!(fs.target("rename#3"), failed_new);
    assert_eq!(fs.target_to("rename#3"), install_root);
    let detail = format!(
        "放回旧版应用 {} 失败：injected failure at rename#2；已把未通过健康检查的新版放回原位；旧版完整备份仍保留",
        install_root.display()
    );
    assert_rollback_failed_result(&config, &tx_dir, &receipt, before.revision, &detail);
    assert_eq!(
        snapshot_tree(&install_root),
        new_root_before,
        "补偿成功后新版应回到安装根原位"
    );
    assert_macos_version(&install_root, NEW_VERSION);
    assert_eq!(
        snapshot_tree(&backup_app),
        backup_before,
        "旧版完整备份不得被删除或改写"
    );
    assert_eq!(
        hidden_leftovers(temp.path()),
        Vec::<String>::new(),
        "隔离目录与暂存目录都被清理"
    );
    let ops = fs.ops();
    assert_eq!(
        &ops[ops.len() - 4..],
        &["rename#1", "rename#2", "rename#3", "remove_dir_all#1"],
        "ops={ops:?}"
    );
    assert_eq!(
        ops.iter()
            .filter(|op| op.starts_with("remove_dir_all#"))
            .count(),
        1
    );
    let switch_log = fs::read_to_string(tx::switch_log_path(&tx_dir)).unwrap();
    assert!(!switch_log.contains("首次启动健康失败，已从完整旧版应用备份恢复安装根"));

    // 情形 B：放回旧版失败且补偿也失败：新版隔离保留，旧版备份保留，安装根缺失也不得报成功。
    let temp = TestDir::new("cr22-macos-swap-double-fail");
    let (config, tx_dir, install_root) = switched_macos(&temp, "tx-macos-swap-double-fail");
    advance_plain(&tx_dir, tx::TransactionPhase::HealthChecking);
    let before = tx_state(&tx_dir);
    let backup_app = tx::backup_dir(&tx_dir).join(MAC_APP);
    let backup_before = snapshot_tree(&backup_app);
    let new_root_before = snapshot_tree(&install_root);
    let fs = FaultFs::new(&["rename#2", "rename#3"]);
    let receipt = recovery::rollback_after_health_failure_with(&config, &tx_dir, &fs)
        .expect("双重复位失败仍应持久记录 RollbackFailed");
    let failed_new = fs.target("rename#3");
    assert_eq!(failed_new, fs.target_to("rename#1"));
    assert_eq!(fs.target_to("rename#3"), install_root);
    let detail = format!(
        "放回旧版应用 {} 失败：injected failure at rename#2；放回未通过健康检查的新版也失败：injected failure at rename#3；新版隔离在 {}，旧版完整备份仍在 {}",
        install_root.display(),
        failed_new.display(),
        backup_app.display()
    );
    assert_rollback_failed_result(&config, &tx_dir, &receipt, before.revision, &detail);
    assert!(
        !install_root.exists(),
        "两次放回都失败后安装根必须承认缺失而不是伪造"
    );
    assert_eq!(
        snapshot_tree(&failed_new),
        new_root_before,
        "隔离目录中必须仍是完整新版证据"
    );
    assert_eq!(
        snapshot_tree(&backup_app),
        backup_before,
        "回滚失败必须保留完整旧版备份"
    );
    let expected_leftovers = vec![
        failed_new
            .file_name()
            .unwrap()
            .to_string_lossy()
            .into_owned(),
    ];
    assert_eq!(
        hidden_leftovers(temp.path()),
        expected_leftovers,
        "仅隔离的新版保留；恢复暂存必须清理"
    );
    assert!(!fs.target("create_dir#1").exists(), "恢复暂存根必须已删除");
    let ops = fs.ops();
    assert_eq!(
        ops.last().map(String::as_str),
        Some("remove_dir_all#1"),
        "ops={ops:?}"
    );
    assert_eq!(
        ops.iter()
            .filter(|op| op.starts_with("remove_dir_all#"))
            .count(),
        1
    );
    let supervisor = fs::read_to_string(tx::supervisor_log_path(&tx_dir)).unwrap();
    assert!(
        supervisor.contains(&failed_new.display().to_string()),
        "{supervisor}"
    );
    let switch_log = fs::read_to_string(tx::switch_log_path(&tx_dir)).unwrap();
    assert!(!switch_log.contains("首次启动健康失败，已从完整旧版应用备份恢复安装根"));
}

#[test]
fn macos_health_rollback_cleanup_failures_are_warnings_only_after_old_root_restored() {
    for fail_label in ["sync_dir#2", "remove_dir_all#1", "remove_dir_all#2"] {
        let case_name = fail_label.replace('#', "-");
        let temp = TestDir::new(&format!("cr22-macos-cleanup-{case_name}"));
        let txid = format!("tx-macos-cleanup-{case_name}");
        let (config, tx_dir, install_root) = switched_macos(&temp, &txid);
        advance_plain(&tx_dir, tx::TransactionPhase::HealthChecking);
        let before = tx_state(&tx_dir);
        let backup_app = tx::backup_dir(&tx_dir).join(MAC_APP);
        let backup_before = snapshot_tree(&backup_app);
        let new_root_before = snapshot_tree(&install_root);
        let fs = FaultFs::new(&[fail_label]);
        let receipt = recovery::rollback_after_health_failure_with(&config, &tx_dir, &fs)
            .expect("旧版已恢复后的清理失败只应记告警，不应判 RollbackFailed");
        let warning = match fail_label {
            "sync_dir#2" => {
                assert_eq!(
                    fs.target("sync_dir#2"),
                    temp.path(),
                    "第二次 sync_dir 应同步安装父目录"
                );
                "旧版已放回原位，但同步安装父目录失败：injected failure at sync_dir#2".to_string()
            }
            "remove_dir_all#1" => {
                let failed_new = fs.target("remove_dir_all#1");
                assert_eq!(failed_new, fs.target_to("rename#1"));
                assert!(
                    failed_new
                        .file_name()
                        .unwrap()
                        .to_string_lossy()
                        .starts_with(".dsh-web-launcher-failed-")
                );
                format!(
                    "旧版已恢复，但清理隔离的新版 {} 失败：injected failure at remove_dir_all#1",
                    failed_new.display()
                )
            }
            "remove_dir_all#2" => {
                let stage_parent = fs.target("remove_dir_all#2");
                assert_eq!(stage_parent, fs.target("create_dir#1"));
                assert!(
                    stage_parent
                        .file_name()
                        .unwrap()
                        .to_string_lossy()
                        .starts_with(".dsh-web-launcher-recovery-")
                );
                format!(
                    "清理恢复暂存目录 {} 失败：injected failure at remove_dir_all#2",
                    stage_parent.display()
                )
            }
            other => panic!("未预期的注入点：{other}"),
        };
        let expected_message = format!("{}清理告警：{warning}", expected_healthy_old_message());
        assert_eq!(receipt.transaction_id, txid);
        assert_eq!(
            receipt.status,
            RecoveryStatus::RolledBack,
            "{fail_label}: 清理告警不得判回滚失败"
        );
        assert_eq!(
            receipt.phase,
            Some(tx::TransactionPhase::RolledBackHealthFailed)
        );
        assert_eq!(receipt.warnings, vec![warning.clone()]);
        assert_eq!(receipt.message.as_deref(), Some(expected_message.as_str()));
        let state = tx_state(&tx_dir);
        let result = state.result.as_ref().expect("回滚成功应有结果");
        assert_eq!(state.phase, tx::TransactionPhase::RolledBackHealthFailed);
        assert_eq!(
            state.rollback_reason,
            Some(tx::RollbackReason::HealthFailed)
        );
        assert_eq!(state.revision, before.revision + 2);
        assert_eq!(
            result.outcome,
            tx::TransactionOutcome::FirstStartFailedRolledBack
        );
        assert_eq!(result.message, expected_message);
        let (latest, warnings) = recovery::latest_persisted_result(&config).unwrap();
        assert!(warnings.is_empty());
        assert_eq!(latest, Some(persisted_from(&state)));
        assert_eq!(
            snapshot_tree(&install_root),
            backup_before,
            "旧版根必须已从备份完整恢复"
        );
        assert_eq!(
            snapshot_tree(&backup_app),
            backup_before,
            "成功后也必须保留备份"
        );
        assert_macos_version(&install_root, OLD_VERSION);
        let switch_log = fs::read_to_string(tx::switch_log_path(&tx_dir)).unwrap();
        assert_eq!(
            switch_log
                .matches("首次启动健康失败，已从完整旧版应用备份恢复安装根")
                .count(),
            1,
            "恢复成功日志应恰好一条：{switch_log}"
        );
        let supervisor = fs::read_to_string(tx::supervisor_log_path(&tx_dir)).unwrap();
        assert!(supervisor.contains("已持久化"), "{supervisor}");
        match fail_label {
            "sync_dir#2" => {
                assert_eq!(
                    hidden_leftovers(temp.path()),
                    Vec::<String>::new(),
                    "两个清理操作均应成功"
                );
            }
            "remove_dir_all#1" => {
                let leftover = fs.target("remove_dir_all#1");
                let expected_leftovers =
                    vec![leftover.file_name().unwrap().to_string_lossy().into_owned()];
                assert_eq!(hidden_leftovers(temp.path()), expected_leftovers);
                assert_eq!(
                    snapshot_tree(&leftover),
                    new_root_before,
                    "隔离清理失败只留下完整新版目录证据"
                );
                assert!(
                    !fs.target("create_dir#1").exists(),
                    "恢复暂存根 remove_dir_all#2 应成功删除"
                );
            }
            "remove_dir_all#2" => {
                let leftover = fs.target("remove_dir_all#2");
                let expected_leftovers =
                    vec![leftover.file_name().unwrap().to_string_lossy().into_owned()];
                assert_eq!(hidden_leftovers(temp.path()), expected_leftovers);
                assert!(leftover.is_dir(), "暂存根清理失败时其路径应仍有诊断价值");
                assert_eq!(
                    fs::read_dir(&leftover).unwrap().count(),
                    0,
                    "旧版已换入根，暂存根只剩空目录"
                );
                assert!(
                    !fs.target_to("rename#1").exists(),
                    "隔离的新版 remove_dir_all#1 应成功删除"
                );
            }
            _ => unreachable!(),
        }
    }
}

fn assert_windows_recovery_notes(
    tx_dir: &Path,
    install_root: &Path,
    backup_dir: &Path,
    expected_rels: &[&str],
) {
    let steps = tx::read_switch_log(tx_dir).expect("读取 Windows switch.log");
    let notes: Vec<&tx::SwitchStep> = steps
        .iter()
        .filter(|step| {
            step.kind == tx::SwitchStepKind::Note
                && step
                    .detail
                    .starts_with("首次启动健康失败，已从完整旧版备份恢复 ")
        })
        .collect();
    let expected_targets: Vec<String> = expected_rels
        .iter()
        .map(|rel| install_root.join(rel).to_string_lossy().into_owned())
        .collect();
    assert_eq!(
        notes
            .iter()
            .map(|step| step.target.clone())
            .collect::<Vec<_>>(),
        expected_targets,
        "只允许实际恢复完成的受管文件按逆序写恢复 Note"
    );
    for (step, rel) in notes.iter().zip(expected_rels.iter()) {
        let rel = *rel;
        assert_eq!(
            step.backup.as_deref(),
            Some(backup_dir.join(rel).to_string_lossy().as_ref()),
            "{rel} Note 应指向旧版备份"
        );
        assert_eq!(
            step.detail,
            format!("首次启动健康失败，已从完整旧版备份恢复 {rel}")
        );
    }
}

#[test]
fn windows_health_rollback_rejects_missing_or_non_file_backup_before_touching_install() {
    for case in ["missing", "directory", "multiple"] {
        let temp = TestDir::new(&format!("cr22-windows-backup-{case}"));
        let txid = format!("tx-windows-backup-{case}");
        let (config, tx_dir, install_root) = switched_windows(&temp, &txid);
        advance_plain(&tx_dir, tx::TransactionPhase::HealthChecking);
        let before = tx_state(&tx_dir);
        let backup_dir = tx::backup_dir(&tx_dir);
        let unpacked_before = snapshot_tree(&tx::unpacked_dir(&tx_dir));
        let new_root_before = snapshot_tree(&install_root);
        let switch_log_path = tx::switch_log_path(&tx_dir);
        let switch_log_before = fs::read(&switch_log_path).expect("读取回滚前的 switch.log");
        let old_exe_backup = fs::read(backup_dir.join("dsh-web-launcher.exe")).unwrap();
        let backup_marker = backup_dir.join("launcher-install.json");
        let backup_readme = backup_dir.join("README.md");
        let mut problems = Vec::new();
        if case == "directory" || case == "multiple" {
            fs::remove_file(&backup_marker).expect("移除 marker 备份以改放目录");
            fs::create_dir(&backup_marker).expect("以目录占据 marker 备份路径");
            problems.push(format!(
                "备份 {} 不是普通文件（Directory）",
                backup_marker.display()
            ));
        }
        if case == "missing" || case == "multiple" {
            fs::remove_file(&backup_readme).expect("移除 README 备份以注入证据缺失");
            let missing_error = fs::metadata(&backup_readme)
                .expect_err("缺失备份应产生读取错误")
                .to_string();
            problems.push(format!(
                "读取旧版备份 {} 失败：{missing_error}",
                backup_readme.display()
            ));
        }
        let detail = problems.join("；");
        let tampered_backup_snapshot = snapshot_tree(&backup_dir);
        let fs = FaultFs::new(&[]);
        let receipt = recovery::rollback_after_health_failure_with(&config, &tx_dir, &fs)
            .expect("备份证据异常应持久记录 RollbackFailed 并返回回执");
        assert_rollback_failed_result(&config, &tx_dir, &receipt, before.revision, &detail);
        assert!(
            fs.ops().is_empty(),
            "{case}: 备份预检失败前不得触碰安装/临时文件：{:?}",
            fs.ops()
        );
        assert_eq!(
            snapshot_tree(&install_root),
            new_root_before,
            "{case}: 预检失败不得改动新版根及用户数据"
        );
        assert_windows_version(&install_root, NEW_VERSION);
        assert_eq!(snapshot_tree(&tx::unpacked_dir(&tx_dir)), unpacked_before);
        assert_eq!(
            snapshot_tree(&backup_dir),
            tampered_backup_snapshot,
            "{case}: 回滚失败不得改写已有备份证据"
        );
        assert_eq!(
            fs::read(backup_dir.join("dsh-web-launcher.exe")).unwrap(),
            old_exe_backup
        );
        assert_eq!(
            fs::read(&switch_log_path).unwrap(),
            switch_log_before,
            "{case}: 不得写恢复成功 Note"
        );
        assert_eq!(
            hidden_leftovers(&install_root),
            Vec::<String>::new(),
            "{case}: 不得创建临时文件"
        );
    }
}

#[test]
fn windows_health_rollback_injected_item_failures_continue_remaining_files_and_report_failed_ones()
{
    for fail_label in ["create_dir#1", "copy_file#2", "rename#2", "sync_dir#2"] {
        let case_name = fail_label.replace('#', "-");
        let temp = TestDir::new(&format!("cr22-windows-item-{case_name}"));
        let txid = format!("tx-windows-item-{case_name}");
        let (config, tx_dir, install_root) = switched_windows(&temp, &txid);
        advance_plain(&tx_dir, tx::TransactionPhase::HealthChecking);
        let before = tx_state(&tx_dir);
        let backup_dir = tx::backup_dir(&tx_dir);
        let unpacked_dir = tx::unpacked_dir(&tx_dir);
        let backup_before = snapshot_tree(&backup_dir);
        let unpacked_before = snapshot_tree(&unpacked_dir);
        let new_root_before = snapshot_tree(&install_root);
        let user_before: Vec<(&str, Vec<u8>)> =
            ["user-notes.txt", "dsh-data/session.json", "debug.log"]
                .into_iter()
                .map(|rel| (rel, fs::read(install_root.join(rel)).expect("读取用户文件")))
                .collect();
        let fs = FaultFs::new(&[fail_label]);
        let receipt = recovery::rollback_after_health_failure_with(&config, &tx_dir, &fs)
            .expect("单文件恢复失败后仍应完成其余文件并持久返回 RollbackFailed");
        let (detail, old_rels, recovered_rels): (String, Vec<&str>, Vec<&str>) = match fail_label {
            "create_dir#1" => {
                assert_eq!(fs.target("create_dir#1"), install_root);
                (
                    format!(
                        "准备目标目录 {} 失败：injected failure at create_dir#1",
                        install_root.display()
                    ),
                    vec!["launcher-install.json", "dsh-web-launcher.exe"],
                    vec!["launcher-install.json", "dsh-web-launcher.exe"],
                )
            }
            "copy_file#2" => {
                let src = fs.target("copy_file#2");
                let temp_dst = fs.target_to("copy_file#2");
                assert_eq!(src, backup_dir.join("launcher-install.json"));
                assert_eq!(temp_dst.parent(), Some(install_root.as_path()));
                let temp_name = temp_dst.file_name().unwrap().to_string_lossy().into_owned();
                assert!(
                    temp_name.starts_with(&format!(".dsh-web-launcher-tmp-{txid}-")),
                    "temp: {temp_name}"
                );
                assert!(!temp_dst.exists(), "复制注入失败不得遗留临时文件");
                (
                    format!(
                        "复制旧版备份 {} 到 {} 失败：injected failure at copy_file#2",
                        src.display(),
                        temp_dst.display()
                    ),
                    vec!["README.md", "dsh-web-launcher.exe"],
                    vec!["README.md", "dsh-web-launcher.exe"],
                )
            }
            "rename#2" => {
                let temp_src = fs.target("rename#2");
                let dst = fs.target_to("rename#2");
                assert_eq!(dst, install_root.join("launcher-install.json"));
                assert_eq!(
                    temp_src,
                    fs.target_to("copy_file#2"),
                    "rename 必须用刚复制出的临时文件"
                );
                assert_eq!(
                    fs.target("remove_file#1"),
                    temp_src,
                    "原子替换失败必须尝试清理临时文件"
                );
                assert!(!temp_src.exists(), "临时文件清理成功后不应残留");
                (
                    format!(
                        "原子恢复旧版目标 {} 失败：injected failure at rename#2",
                        dst.display()
                    ),
                    vec!["README.md", "dsh-web-launcher.exe"],
                    vec!["README.md", "dsh-web-launcher.exe"],
                )
            }
            "sync_dir#2" => {
                assert_eq!(fs.target("sync_dir#2"), install_root);
                (
                    format!(
                        "同步恢复目标目录 {} 失败：injected failure at sync_dir#2",
                        install_root.display()
                    ),
                    vec!["README.md", "launcher-install.json", "dsh-web-launcher.exe"],
                    vec!["README.md", "dsh-web-launcher.exe"],
                )
            }
            other => panic!("未预期的注入点：{other}"),
        };
        assert_rollback_failed_result(&config, &tx_dir, &receipt, before.revision, &detail);
        // 单个文件失败不阻止其后的受管文件继续恢复；未恢复成功的文件必须保持新版字节。
        for rel in WINDOWS_RELS {
            let actual = fs::read(install_root.join(rel)).expect("读取回滚后的受管文件");
            if old_rels.contains(rel) {
                assert_eq!(
                    actual,
                    fs::read(backup_dir.join(rel)).unwrap(),
                    "{fail_label}: {rel} 应逐字恢复为旧版备份"
                );
            } else {
                assert_eq!(
                    actual,
                    fs::read(unpacked_dir.join(rel)).unwrap(),
                    "{fail_label}: {rel} 恢复未完成必须保持新版字节，不能假报成功"
                );
            }
        }
        assert_eq!(
            snapshot_tree(&backup_dir),
            backup_before,
            "{fail_label}: 完整备份必须保留"
        );
        assert_eq!(
            snapshot_tree(&unpacked_dir),
            unpacked_before,
            "{fail_label}: 新版解包证据必须保留"
        );
        for (rel, expected_bytes) in &user_before {
            assert_eq!(
                &fs::read(install_root.join(rel)).expect("读取回滚后的用户文件"),
                expected_bytes,
                "{fail_label}: 非受管用户文件 {rel} 不得被触碰"
            );
        }
        assert_eq!(
            hidden_leftovers(&install_root),
            Vec::<String>::new(),
            "{fail_label}: 不应残留临时文件"
        );
        assert_ne!(snapshot_tree(&install_root), new_root_before);
        assert_windows_recovery_notes(&tx_dir, &install_root, &backup_dir, &recovered_rels);
        // 失败的受管文件没有恢复成功 Note；即使 sync 失败前字节已被替换，也必须判失败。
        for omitted in ["README.md", "launcher-install.json", "dsh-web-launcher.exe"]
            .into_iter()
            .filter(|rel| !recovered_rels.contains(rel))
        {
            let steps = tx::read_switch_log(&tx_dir).unwrap();
            assert!(
                !steps.iter().any(|step| step.detail
                    == format!("首次启动健康失败，已从完整旧版备份恢复 {omitted}")),
                "{fail_label}: 失败项 {omitted} 不得写恢复成功 Note"
            );
        }
    }
}

#[test]
fn windows_health_rollback_tampered_backup_fails_post_restore_verification_and_persists_rollback_failed()
 {
    let temp = TestDir::new("cr22-windows-tampered-backup");
    let txid = "tx-windows-tampered-backup";
    let (config, tx_dir, install_root) = switched_windows(&temp, txid);
    advance_plain(&tx_dir, tx::TransactionPhase::HealthChecking);
    let before = tx_state(&tx_dir);
    let backup_dir = tx::backup_dir(&tx_dir);
    let unpacked_dir = tx::unpacked_dir(&tx_dir);
    let unpacked_before = snapshot_tree(&unpacked_dir);
    let new_root_before = snapshot_tree(&install_root);
    let backup_marker = backup_dir.join("launcher-install.json");
    let raw_backup_marker = fs::read_to_string(&backup_marker).expect("读取旧版备份 marker");
    assert_eq!(
        raw_backup_marker.matches("\"version\":\"1.2.3\"").count(),
        1
    );
    let tampered_marker =
        raw_backup_marker.replacen("\"version\":\"1.2.3\"", "\"version\":\"9.9.9\"", 1);
    fs::write(&backup_marker, &tampered_marker).expect("改写备份 marker 版本以注入损坏证据");
    let backup_after_tamper = snapshot_tree(&backup_dir);
    let fs = FaultFs::new(&[]);
    let receipt = recovery::rollback_after_health_failure_with(&config, &tx_dir, &fs)
        .expect("恢复后置校验失败也应持久返回 RollbackFailed 回执");
    // 逐文件恢复阶段本身全部成功，因此问题来自最终对恢复根的受管安装约束校验。
    let detail = format!(
        "已恢复的旧版共享安装 {} 不满足旧版安装约束：launcher-install.json version 9.9.9 与当前安装版本 {OLD_VERSION} 不一致",
        install_root.display()
    );
    assert_rollback_failed_result(&config, &tx_dir, &receipt, before.revision, &detail);
    assert!(!fs.ops().is_empty());
    assert_eq!(
        snapshot_tree(&backup_dir),
        backup_after_tamper,
        "保留被改写的备份作为原始诊断证据"
    );
    assert_eq!(snapshot_tree(&unpacked_dir), unpacked_before);
    // 旧版可执行文件与 README 已从备份逐字恢复；marker 也确为备份中的篡改字节，但整体不满足旧版约束。
    for rel in ["README.md", "dsh-web-launcher.exe"] {
        assert_eq!(
            fs::read(install_root.join(rel)).unwrap(),
            fs::read(backup_dir.join(rel)).unwrap(),
            "{rel} 应从备份恢复"
        );
    }
    assert_eq!(
        fs::read(install_root.join("launcher-install.json")).unwrap(),
        tampered_marker.as_bytes()
    );
    for rel in ["user-notes.txt", "dsh-data/session.json", "debug.log"] {
        assert_eq!(
            snapshot_tree(&install_root).get(rel),
            new_root_before.get(rel),
            "非受管用户文件 {rel} 必须保持原样"
        );
    }
    assert_eq!(hidden_leftovers(&install_root), Vec::<String>::new());
    assert_windows_recovery_notes(
        &tx_dir,
        &install_root,
        &backup_dir,
        &["README.md", "launcher-install.json", "dsh-web-launcher.exe"],
    );
}
