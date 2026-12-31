//! CR-29 启动器更新退出守卫集成测试。
//!
//! 只经公开 API 驱动：真实 fake-dsh 进程用于 keepDshOnExit=true/false 的收尾差异；
//! 安装端口用可控 fake 证明取消会先等待清理确认再落结果/再普通收尾。

#![allow(dead_code)]
#[path = "support/mod.rs"]
mod support;

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use dsh_web_launcher::config::Config;
use dsh_web_launcher::lifecycle::{
    CloseAction, CloseOutcome, ExitAdmission, ExitResponseOutcome, ExitSource, LifecyclePhase,
    MainCloseAction, MainCloseOutcome,
};
use dsh_web_launcher::process::{ExitCompletion, ExitReport, Inner, RunState};
use dsh_web_launcher::update::guard::EXIT_CANCEL_REASON;
use dsh_web_launcher::update::model::{CandidateSnapshot, UpdateManifest, UpdatePackage};
use dsh_web_launcher::update::release::host_platform;
use dsh_web_launcher::update::service::{
    InstallCancelFuture, InstallCompletion, InstallFuture, InstallOutcome, InstallRequest,
    UpdateInstall,
};
use dsh_web_launcher::update::store;
use dsh_web_launcher::update::transaction::{
    self as tx, LaunchContext, TransactionPhase, TransactionSpec,
};
use support::*;
use tokio::sync::{Semaphore, oneshot, watch};

static ENV_LOCK: LazyLock<tokio::sync::Mutex<()>> = LazyLock::new(|| tokio::sync::Mutex::new(()));
const TEST_VERSION: &str = "99.0.0";

struct EnvRestore {
    saved: Vec<(&'static str, Option<std::ffi::OsString>)>,
}

impl EnvRestore {
    fn set(&mut self, key: &'static str, value: impl AsRef<OsStr>) {
        let old = std::env::var_os(key);
        self.saved.push((key, old));
        // SAFETY: ENV_LOCK 串行化本测试二进制的全部环境写入。
        unsafe { std::env::set_var(key, value) };
    }
}

impl Drop for EnvRestore {
    fn drop(&mut self) {
        for (key, old) in self.saved.drain(..).rev() {
            // SAFETY: 仅在本测试仍持有 ENV_LOCK 时恢复原值。
            unsafe {
                match old {
                    Some(value) => std::env::set_var(key, value),
                    None => std::env::remove_var(key),
                }
            }
        }
    }
}

fn baseline_env(env: &mut EnvRestore, dir: &TestDir) -> PathBuf {
    let events = dir.join("fake-events.jsonl");
    env.set("FAKE_DSH_LOG", &events);
    env.set("FAKE_DSH_PID_FILE", dir.join("fake.pid"));
    env.set("FAKE_DSH_CHILD", "0");
    env.set("FAKE_DSH_CHILD_PID_FILE", "");
    env.set("FAKE_DSH_CHILD_PORT", "0");
    env.set("FAKE_DSH_CHILD_LOG", "");
    env.set("FAKE_DSH_CHILD_HEARTBEAT_MS", "0");
    env.set("FAKE_DSH_HEARTBEAT_MS", "0");
    env.set("FAKE_DSH_APPEND_LOG", "");
    env.set("FAKE_DSH_AFTER_EXIT_MS", "0");
    env.set("FAKE_DSH_READY_DELAY_MS", "20");
    env.set("FAKE_DSH_NO_URL", "0");
    env.set("FAKE_DSH_FAIL_START", "0");
    env.set("FAKE_DSH_FAIL_CODE", "7");
    env.set("FAKE_DSH_EXIT_AFTER_MS", "0");
    env.set("FAKE_DSH_IGNORE_SIGNALS", "0");
    events
}

fn config_for(keep_dsh_on_exit: bool) -> Config {
    Config {
        auto_start: false,
        open_window_on_launch: false,
        log_buffer_size: 200,
        port: Some(free_port() as i64),
        dsh_path: Some(fake_dsh_entry().to_string_lossy().into_owned()),
        keep_dsh_on_exit,
        ..Default::default()
    }
}

struct GroupCleanup {
    pids: Vec<u32>,
}

impl GroupCleanup {
    fn new(pid: u32) -> Self {
        Self { pids: vec![pid] }
    }
    fn also(&mut self, pid: u32) {
        if pid != 0 && !self.pids.contains(&pid) {
            self.pids.push(pid);
        }
    }
    fn disarm(&mut self) {
        self.pids.clear();
    }
}

fn force_kill_pid(pid: u32) {
    if pid == 0 {
        return;
    }
    #[cfg(unix)]
    unsafe {
        let _ = kill(pid as i32, 9);
    }
    #[cfg(windows)]
    // SAFETY: 只终止本测试记录的 fake-dsh 精确 PID，并等待内核句柄确认退出。
    unsafe {
        use windows_sys::Win32::Foundation::CloseHandle;
        use windows_sys::Win32::System::Threading::{
            OpenProcess, PROCESS_SYNCHRONIZE, PROCESS_TERMINATE, TerminateProcess,
            WaitForSingleObject,
        };
        let handle = OpenProcess(PROCESS_SYNCHRONIZE | PROCESS_TERMINATE, 0, pid);
        if !handle.is_null() {
            let _ = TerminateProcess(handle, 1);
            let _ = WaitForSingleObject(handle, 2_000);
            CloseHandle(handle);
        }
    }
}

impl Drop for GroupCleanup {
    fn drop(&mut self) {
        for pid in self.pids.drain(..) {
            force_kill_pid(pid);
        }
    }
}

#[cfg(unix)]
unsafe extern "C" {
    fn kill(pid: i32, sig: i32) -> i32;
}

fn write_candidate(config_path: &std::path::Path) {
    let platform = host_platform().expect("host platform").to_string();
    let tag = format!("v{TEST_VERSION}");
    let mut packages = BTreeMap::new();
    packages.insert(
        platform.clone(),
        UpdatePackage {
            file: format!("dsh-web-launcher-{TEST_VERSION}-{platform}.zip"),
            size: 4096,
            sha256: "a".repeat(64),
        },
    );
    let manifest = UpdateManifest {
        schema_version: 1,
        version: TEST_VERSION.to_string(),
        tag: tag.clone(),
        packages,
    };
    let candidate = CandidateSnapshot {
        version: TEST_VERSION.to_string(),
        tag,
        published_at: "2026-12-25T09:00:00Z".to_string(),
        notes: "CR-29 可取消更新守卫测试候选".to_string(),
        manifest,
        release_id: Some(42),
    };
    store::save_candidate(config_path, &candidate).expect("保存测试更新候选");
}

#[derive(Default)]
struct PortState {
    requests: Vec<InstallRequest>,
    cancel_calls: Vec<(String, String)>,
    worker_alive: bool,
    artifact_present: bool,
    side_effects: u64,
    cleaned: bool,
    stop: Option<oneshot::Sender<()>>,
    worker_done: Option<watch::Receiver<bool>>,
}

#[derive(Clone, Debug)]
struct PortSnapshot {
    requests: usize,
    cancel_calls: Vec<(String, String)>,
    worker_alive: bool,
    artifact_present: bool,
    side_effects: u64,
    cleaned: bool,
}

/// 假安装端口：start 启动一个持续产生副作用并持有临时候选的 worker；cancel 必须等
/// 测试放行清理门，随后真正停止并等待 worker 结束、清理临时候选，才返回 Ok。
struct FakeInstall {
    state: Arc<Mutex<PortState>>,
    cleanup_gate: Arc<Semaphore>,
    fail_cancel: AtomicBool,
}

impl FakeInstall {
    fn new(cleanup_permits: usize, fail_cancel: bool) -> Arc<Self> {
        Arc::new(Self {
            state: Arc::new(Mutex::new(PortState::default())),
            cleanup_gate: Arc::new(Semaphore::new(cleanup_permits)),
            fail_cancel: AtomicBool::new(fail_cancel),
        })
    }

    fn allow_cleanup(&self) {
        self.cleanup_gate.add_permits(1);
    }

    fn snapshot(&self) -> PortSnapshot {
        let st = self.state.lock().unwrap();
        PortSnapshot {
            requests: st.requests.len(),
            cancel_calls: st.cancel_calls.clone(),
            worker_alive: st.worker_alive,
            artifact_present: st.artifact_present,
            side_effects: st.side_effects,
            cleaned: st.cleaned,
        }
    }
}

impl UpdateInstall for FakeInstall {
    fn availability(&self) -> Result<(), String> {
        Ok(())
    }

    fn start(&self, request: InstallRequest) -> InstallFuture {
        let (stop_tx, mut stop_rx) = oneshot::channel::<()>();
        let (done_tx, done_rx) = watch::channel(false);
        let shared = Arc::clone(&self.state);
        {
            let mut st = shared.lock().unwrap();
            assert!(!st.worker_alive, "测试端口只允许一个在途安装任务");
            st.requests.push(request);
            st.worker_alive = true;
            st.artifact_present = true;
            st.cleaned = false;
            st.stop = Some(stop_tx);
            st.worker_done = Some(done_rx);
        }
        let worker_state = Arc::clone(&self.state);
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = &mut stop_rx => break,
                    _ = tokio::time::sleep(Duration::from_millis(5)) => {
                        let mut st = worker_state.lock().unwrap();
                        if st.worker_alive {
                            st.side_effects += 1;
                        }
                    }
                }
            }
            worker_state.lock().unwrap().worker_alive = false;
            let _ = done_tx.send(true);
        });
        // 正常安装路径始终等待测试端口完成；取消路径只能经 cancel 清理。
        Box::pin(std::future::pending::<InstallCompletion>())
    }

    fn cancel(&self, transaction_id: &str, reason: &str) -> InstallCancelFuture {
        let transaction_id = transaction_id.to_string();
        let reason = reason.to_string();
        let shared = Arc::clone(&self.state);
        let gate = Arc::clone(&self.cleanup_gate);
        let fail = self.fail_cancel.load(Ordering::SeqCst);
        Box::pin(async move {
            shared
                .lock()
                .unwrap()
                .cancel_calls
                .push((transaction_id, reason));
            let permit = gate
                .acquire()
                .await
                .map_err(|error| format!("清理门已关闭：{error}"))?;
            drop(permit);
            if fail {
                return Err("模拟安装端口清理失败：监督者尚未确认退出".to_string());
            }
            let (stop, done) = {
                let mut st = shared.lock().unwrap();
                (st.stop.take(), st.worker_done.take())
            };
            if let Some(stop) = stop {
                let _ = stop.send(());
            }
            if let Some(mut rx) = done {
                loop {
                    if *rx.borrow() {
                        break;
                    }
                    if rx.changed().await.is_err() {
                        break;
                    }
                }
            }
            let mut st = shared.lock().unwrap();
            if st.worker_alive {
                return Err("安装任务未在清理确认前结束".to_string());
            }
            st.artifact_present = false;
            st.cleaned = true;
            Ok(())
        })
    }
}

fn make_inner(
    dir: &TestDir,
    keep_dsh_on_exit: bool,
    install: Arc<FakeInstall>,
) -> (Arc<Inner>, Arc<AtomicBool>) {
    let config_path = dir.join("config.json");
    write_candidate(&config_path);
    let inner = Inner::new(config_path, config_for(keep_dsh_on_exit), free_port(), None);
    inner.update_service().configure_update_install(install);
    let called = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&called);
    inner.set_exit_host_cleanup(move || {
        flag.store(true, Ordering::SeqCst);
        Ok(())
    });
    (inner, called)
}

fn start_update(inner: &Arc<Inner>, install: &Arc<FakeInstall>) -> String {
    let snapshot = inner
        .start_launcher_update(TEST_VERSION, None)
        .expect("应能登记并启动启动器更新");
    let transaction_id = snapshot
        .progress
        .expect("更新开始后应有进度")
        .transaction_id;
    inner
        .update_service()
        .update_install_progress(
            &transaction_id,
            "downloading",
            "正在下载临时候选包",
            Some(10),
            Some(100),
            true,
        )
        .expect("下载进度可更新");
    // start_launcher_update 会把安装端口的 start 放进后台任务；必须等它真正进入端口，
    // 否则在慢调度平台上后续对 worker 的断言会在任务被轮询前执行。
    assert!(
        wait_until(DEFAULT_WAIT, || {
            let port = install.snapshot();
            port.worker_alive && port.artifact_present && !port.cleaned
        }),
        "后台安装任务应在等待时间内进入安装端口并启动 worker（请求数 {}，取消调用 {}）",
        install.snapshot().requests,
        install.snapshot().cancel_calls.len()
    );
    transaction_id
}

fn start_fake_dsh(inner: &Arc<Inner>, dir: &TestDir) -> (u32, u32, GroupCleanup) {
    let status = inner.start_process().expect("启动 fake-dsh");
    let pid = status.pid.expect("fake-dsh pid");
    let cleanup = GroupCleanup::new(pid);
    assert!(
        wait_until(DEFAULT_WAIT, || {
            let status = inner.status();
            status.state == RunState::Running && status.pid == Some(pid) && status.url.is_some()
        }),
        "fake-dsh 未达到 Running: {:?}",
        inner.status()
    );
    // Windows 的入口是 cmd 包装器，其子 node 才是 fake-dsh 本体；PID 文件由 fake-dsh
    // 自身在 ready 前写入。两者都记录，防止测试断言失败时只杀包装器而遗留 node。
    let script_pid: u32 = fs::read_to_string(dir.join("fake.pid"))
        .expect("fake-dsh 应写入自身 PID 文件")
        .trim()
        .parse()
        .expect("fake-dsh PID 应为整数");
    assert!(
        pid_alive(script_pid),
        "fake-dsh 脚本进程应存活，pid={script_pid}"
    );
    let mut cleanup = cleanup;
    cleanup.also(script_pid);
    (pid, script_pid, cleanup)
}

fn expect_guard(inner: &Arc<Inner>, label: &str) -> String {
    let admission = inner.try_admit_exit(ExitSource::Tray);
    match admission {
        ExitAdmission::GuardPending { guard_id, created } => {
            assert!(created, "{label}: 首次退出应创建守卫");
            assert_eq!(inner.lifecycle.phase(), LifecyclePhase::GuardPending);
            guard_id
        }
        other => panic!("{label}: 活动更新应进入 GuardPending，实际 {other:?}"),
    }
}

fn assert_update_guard_view(inner: &Arc<Inner>, guard_id: &str, phase: &str) {
    let snapshot = inner.lifecycle.snapshot();
    let guard = snapshot.exit_guard.expect("守卫视图应存在");
    assert_eq!(guard.id, guard_id);
    assert_eq!(guard.operations.len(), 1, "守卫只登记一条启动器更新操作");
    assert_eq!(
        guard.operations[0].kind,
        dsh_web_launcher::operations::OperationKind::LauncherUpdate
    );
    assert_eq!(
        guard.update_will_abort,
        Some(true),
        "可取消更新应真实承诺中止"
    );
    let reason = guard.reason.expect("更新守卫必须有真实原因");
    assert!(
        reason.contains("退出将中止正在进行的启动器更新"),
        "守卫原因未说明更新将中止：{reason}"
    );
    assert!(
        reason.contains(phase),
        "守卫原因缺少当前阶段 {phase}：{reason}"
    );
    assert!(
        !reason.contains("保留"),
        "更新守卫不得冒用保 dsh 承诺：{reason}"
    );
    assert!(
        !reason.contains("保持运行"),
        "更新守卫不得承诺更新或 dsh 保持运行：{reason}"
    );
}

async fn wait_report(inner: &Arc<Inner>) -> ExitReport {
    tokio::time::timeout(Duration::from_secs(12), inner.wait_exit_finalization())
        .await
        .expect("退出收尾不得无限等待")
        .expect("收尾应发布结果")
}

async fn wait_cancel_entered(install: &Arc<FakeInstall>) {
    assert!(
        wait_until(DEFAULT_WAIT, || !install.snapshot().cancel_calls.is_empty()),
        "收尾任务应进入安装端口取消协议"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn all_exit_entries_guard_only_cancellable_update_and_cancel_guard_resumes_it() {
    let _lock = ENV_LOCK.lock().await;
    let dir = TestDir::new("update-guard-entries");
    let mut env = EnvRestore { saved: Vec::new() };
    baseline_env(&mut env, &dir);
    let install = FakeInstall::new(0, false);
    let (inner, _cleanup_called) = make_inner(&dir, false, Arc::clone(&install));
    let transaction_id = start_update(&inner, &install);

    for source in [
        ExitSource::Tray,
        ExitSource::Menu,
        ExitSource::Shortcut,
        ExitSource::Signal,
        ExitSource::PolicyQuit,
    ] {
        let admission = inner.try_admit_exit(source);
        let guard_id = match admission {
            ExitAdmission::GuardPending { guard_id, created } => {
                assert!(created, "{source:?}: 首次退出应创建守卫");
                guard_id
            }
            other => panic!("{source:?}: 活动更新应进入 GuardPending，实际 {other:?}"),
        };
        assert_update_guard_view(&inner, &guard_id, "downloading");
        // 重复同一入口和其他入口都只合并到同一个守卫，不确认/不取消更新。
        for repeated in [source, ExitSource::Menu, ExitSource::Signal] {
            match inner.try_admit_exit(repeated) {
                ExitAdmission::GuardPending {
                    guard_id: same,
                    created: false,
                } => {
                    assert_eq!(same, guard_id);
                }
                other => {
                    panic!("{source:?}/{repeated:?}: 重复退出应合并到同一守卫，实际 {other:?}")
                }
            }
        }
        assert_eq!(
            inner.exit_response(&guard_id, false).expect("取消守卫"),
            ExitResponseOutcome::Cancelled
        );
        assert_eq!(inner.lifecycle.phase(), LifecyclePhase::Normal);
        assert_eq!(inner.lifecycle.registry().len(), 1, "取消守卫不得取消更新");
        let snap = inner.launcher_update_snapshot();
        assert_eq!(
            snap.progress.as_ref().map(|p| p.transaction_id.as_str()),
            Some(transaction_id.as_str())
        );
        assert_eq!(
            snap.progress.as_ref().map(|p| p.phase.as_str()),
            Some("downloading")
        );
        assert!(snap.result.is_none(), "取消守卫不能写更新结果");
        let port = install.snapshot();
        assert!(port.cancel_calls.is_empty(), "取消守卫不得调用更新取消");
        assert!(port.worker_alive && port.artifact_present && !port.cleaned);
    }

    // 主窗普通关闭（当时有效 closeWindowAction=quit）走同一守卫。
    match inner.request_main_close(MainCloseAction::Quit) {
        MainCloseOutcome::Exit(ExitAdmission::GuardPending { guard_id, created }) => {
            assert!(created);
            assert_update_guard_view(&inner, &guard_id, "downloading");
            inner.cancel_guard(&guard_id).expect("取消策略退出守卫");
        }
        other => panic!("主窗 quit 关闭应进入更新守卫，实际 {other:?}"),
    }

    // 关闭提示弹框选择退出：同一个更新守卫，而不是无操作直接退出。
    let prompt_id = match inner.request_main_close(MainCloseAction::Ask) {
        MainCloseOutcome::Prompt { prompt_id, created } => {
            assert!(created);
            prompt_id
        }
        other => panic!("ask 应先打开关闭弹框，实际 {other:?}"),
    };
    let guard_id = match inner
        .close_response(&prompt_id, CloseAction::Quit, false)
        .expect("关闭弹框选择退出")
    {
        CloseOutcome::GuardPending { guard_id } => guard_id,
        other => panic!("有活动更新时关闭弹框退出应进守卫，实际 {other:?}"),
    };
    assert_update_guard_view(&inner, &guard_id, "downloading");
    inner.cancel_guard(&guard_id).expect("取消关闭弹框守卫");

    // 取消守卫后更新仍是同一个活动事务，可继续写进度，最终仍按真实结果收口。
    inner
        .update_service()
        .update_install_progress(
            &transaction_id,
            "verifying",
            "正在校验临时候选包",
            Some(60),
            Some(100),
            true,
        )
        .expect("取消守卫后更新继续");
    let snap = inner.launcher_update_snapshot();
    assert_eq!(
        snap.progress.as_ref().map(|p| p.phase.as_str()),
        Some("verifying")
    );
    assert!(snap.result.is_none());
    assert_eq!(install.snapshot().cancel_calls.len(), 0);

    // 无 UI 的 blockedNoUi：重复信号只合并同一守卫，不自动确认；UI 恢复也不自动确认。
    inner.lifecycle.set_ui_available(false);
    let blocked_guard = match inner.try_admit_exit(ExitSource::Signal) {
        ExitAdmission::GuardPending { guard_id, created } => {
            assert!(created);
            guard_id
        }
        other => panic!("无 UI 仍应进入 GuardPending，实际 {other:?}"),
    };
    let snapshot = inner.lifecycle.snapshot();
    let guard = snapshot.exit_guard.expect("blocked guard view");
    assert!(guard.blocked_reason.is_some(), "无 UI 必须保留 blockedNoUi");
    assert_eq!(guard.update_will_abort, Some(true));
    for repeated in [ExitSource::Signal, ExitSource::Signal, ExitSource::Tray] {
        match inner.try_admit_exit(repeated) {
            ExitAdmission::GuardPending {
                guard_id,
                created: false,
            } => assert_eq!(guard_id, blocked_guard),
            other => panic!("blockedNoUi 重复入口不得确认，实际 {other:?}"),
        }
    }
    assert_eq!(inner.lifecycle.phase(), LifecyclePhase::GuardPending);
    assert!(install.snapshot().cancel_calls.is_empty());
    assert!(inner.launcher_update_snapshot().result.is_none());
    assert!(inner.lifecycle.set_ui_available(true));
    let guard = inner
        .lifecycle
        .snapshot()
        .exit_guard
        .expect("guard stays pending");
    assert_eq!(guard.id, blocked_guard);
    assert!(guard.blocked_reason.is_none());
    assert_eq!(inner.lifecycle.phase(), LifecyclePhase::GuardPending);
    assert!(install.snapshot().cancel_calls.is_empty());
    inner.cancel_guard(&blocked_guard).expect("取消无 UI 守卫");
    assert_eq!(inner.lifecycle.phase(), LifecyclePhase::Normal);
    assert_eq!(inner.lifecycle.registry().len(), 1);
    assert!(inner.launcher_update_snapshot().progress.is_some());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn confirmed_exit_waits_update_cleanup_then_keep_false_stops_and_records_abort() {
    let _lock = ENV_LOCK.lock().await;
    let dir = TestDir::new("update-guard-keep-false");
    let mut env = EnvRestore { saved: Vec::new() };
    baseline_env(&mut env, &dir);
    let install = FakeInstall::new(0, false);
    let (inner, cleanup_called) = make_inner(&dir, false, Arc::clone(&install));
    let (dsh_pid, script_pid, mut dsh_cleanup) = start_fake_dsh(&inner, &dir);
    let transaction_id = start_update(&inner, &install);
    let guard_id = expect_guard(&inner, "keep-false");
    assert_update_guard_view(&inner, &guard_id, "downloading");

    inner.confirm_guard(&guard_id).expect("确认退出守卫");
    assert_eq!(inner.lifecycle.phase(), LifecyclePhase::Finalizing);
    assert!(
        inner.confirm_guard(&guard_id).is_err(),
        "确认必须一次性消费守卫"
    );
    assert_eq!(
        inner.try_admit_exit(ExitSource::Tray),
        ExitAdmission::Finalizing
    );
    assert!(inner.exit_response(&guard_id, true).is_err());

    let _rx = inner.start_exit_finalization().expect("启动唯一收尾任务");
    wait_cancel_entered(&install).await;
    assert!(pid_alive(dsh_pid), "端口清理确认前不得停止 dsh");
    assert_eq!(inner.status().state, RunState::Running);
    assert!(
        !cleanup_called.load(Ordering::SeqCst),
        "清理确认前不得执行宿主清理"
    );
    assert!(inner.exit_report().is_none(), "清理确认前不得发布退出报告");
    let snap = inner.launcher_update_snapshot();
    assert_eq!(
        snap.progress.as_ref().map(|p| p.transaction_id.as_str()),
        Some(transaction_id.as_str())
    );
    assert!(snap.result.is_none(), "清理确认前不得先写取消结果");
    let mid = install.snapshot();
    assert!(mid.worker_alive && mid.artifact_present && !mid.cleaned);
    let start = std::time::Instant::now();
    assert!(inner.try_admit_exit(ExitSource::Signal) == ExitAdmission::Finalizing);
    assert_eq!(inner.lifecycle.phase(), LifecyclePhase::Finalizing);
    assert!(start.elapsed() < Duration::from_secs(1));

    install.allow_cleanup();
    let report = wait_report(&inner).await;
    match &report.outcome {
        Ok(ExitCompletion::Stopped { pid, state }) => {
            assert_eq!(*pid, Some(dsh_pid));
            assert_eq!(*state, RunState::Stopped);
        }
        other => panic!("keepDshOnExit=false 应停止 dsh，report={report:?}, other={other:?}"),
    }
    assert_eq!(inner.lifecycle.phase(), LifecyclePhase::Exited);
    assert!(
        cleanup_called.load(Ordering::SeqCst),
        "普通收尾完成后才调用宿主清理"
    );
    assert!(
        wait_until(Duration::from_secs(5), || !pid_alive(dsh_pid)),
        "确认退出并完成更新清理后应停止 fake-dsh {dsh_pid}"
    );
    assert!(
        wait_until(Duration::from_secs(5), || !pid_alive(script_pid)),
        "确认退出后 fake-dsh 的脚本进程也应停止 {script_pid}"
    );
    dsh_cleanup.disarm();
    let port = install.snapshot();
    assert_eq!(port.requests, 1);
    assert_eq!(port.cancel_calls.len(), 1, "一次确认只能取消一次");
    assert_eq!(port.cancel_calls[0].0, transaction_id);
    assert!(port.cancel_calls[0].1.contains(EXIT_CANCEL_REASON));
    assert!(port.cancel_calls[0].1.contains("downloading"));
    assert!(port.cleaned && !port.artifact_present && !port.worker_alive);
    let effects = port.side_effects;
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert_eq!(
        install.snapshot().side_effects,
        effects,
        "取消确认后不得再产生副作用"
    );
    let snap = inner.launcher_update_snapshot();
    assert!(snap.progress.is_none(), "取消完成后必须释放活动更新登记");
    let result = snap.result.expect("取消结果应保留");
    assert_eq!(result.transaction_id, transaction_id);
    assert_eq!(result.version, TEST_VERSION);
    assert_eq!(result.outcome, InstallOutcome::Cancelled);
    assert!(!result.phase.is_empty());
    assert!(
        result.message.contains(EXIT_CANCEL_REASON),
        "结果缺少退出中止原因：{}",
        result.message
    );
    assert!(
        result.message.contains("downloading"),
        "结果缺少取消时阶段：{}",
        result.message
    );
    assert_eq!(
        inner.lifecycle.registry().len(),
        0,
        "完成取消后更新操作必须解除登记"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn confirmed_exit_with_keep_true_retains_live_dsh_after_update_cleanup() {
    let _lock = ENV_LOCK.lock().await;
    let dir = TestDir::new("update-guard-keep-true");
    let mut env = EnvRestore { saved: Vec::new() };
    baseline_env(&mut env, &dir);
    let install = FakeInstall::new(0, false);
    let (inner, cleanup_called) = make_inner(&dir, true, Arc::clone(&install));
    let (dsh_pid, script_pid, dsh_cleanup) = start_fake_dsh(&inner, &dir);
    let transaction_id = start_update(&inner, &install);
    let guard_id = expect_guard(&inner, "keep-true");
    inner.confirm_guard(&guard_id).expect("确认退出守卫");
    let _rx = inner.start_exit_finalization().expect("启动唯一收尾任务");
    wait_cancel_entered(&install).await;
    assert!(pid_alive(dsh_pid));
    assert!(inner.exit_report().is_none());
    assert!(!cleanup_called.load(Ordering::SeqCst));

    install.allow_cleanup();
    let report = wait_report(&inner).await;
    match &report.outcome {
        Ok(ExitCompletion::Retained { record, .. }) => {
            assert_eq!(
                record.pid, dsh_pid,
                "有效配置 true 且 dsh Running 时必须走原 retain_live_dsh"
            );
        }
        other => panic!("keepDshOnExit=true 应保留 dsh，report={report:?}, other={other:?}"),
    }
    assert_eq!(inner.lifecycle.phase(), LifecyclePhase::Exited);
    assert!(cleanup_called.load(Ordering::SeqCst));
    assert!(
        wait_until(Duration::from_secs(3), || pid_alive(dsh_pid)),
        "保留分支不得错误地杀掉或停止 dsh {dsh_pid}"
    );
    assert!(
        pid_alive(script_pid),
        "保留分支不得杀掉 fake-dsh 脚本进程 {script_pid}"
    );
    let port = install.snapshot();
    assert_eq!(port.cancel_calls.len(), 1);
    assert_eq!(port.cancel_calls[0].0, transaction_id);
    assert!(port.cleaned && !port.artifact_present && !port.worker_alive);
    let snap = inner.launcher_update_snapshot();
    assert!(snap.progress.is_none());
    let result = snap.result.expect("取消结果应保留");
    assert_eq!(result.outcome, InstallOutcome::Cancelled);
    assert!(result.message.contains(EXIT_CANCEL_REASON));
    assert!(result.message.contains("downloading"));
    // dsh_cleanup 在 Drop 中仅终止本测试创建的 fake-dsh。
    drop(dsh_cleanup);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unconfirmed_port_cancel_aborts_exit_and_keeps_update_task_and_dsh_alive() {
    let _lock = ENV_LOCK.lock().await;
    let dir = TestDir::new("update-guard-cancel-failed");
    let mut env = EnvRestore { saved: Vec::new() };
    baseline_env(&mut env, &dir);
    let install = FakeInstall::new(1, true);
    let (inner, cleanup_called) = make_inner(&dir, false, Arc::clone(&install));
    let (dsh_pid, script_pid, dsh_cleanup) = start_fake_dsh(&inner, &dir);
    let transaction_id = start_update(&inner, &install);
    let guard_id = expect_guard(&inner, "cancel-failed");
    inner.confirm_guard(&guard_id).expect("确认退出守卫");
    let _rx = inner.start_exit_finalization().expect("启动唯一收尾任务");
    let report = wait_report(&inner).await;
    let error = report.outcome.expect_err("端口未确认清理时退出必须失败");
    assert!(
        error.contains("取消启动器更新失败，退出已中止"),
        "error={error}"
    );
    assert!(error.contains("模拟安装端口清理失败"), "error={error}");
    assert_eq!(
        inner.lifecycle.phase(),
        LifecyclePhase::Normal,
        "失败后恢复 Normal 可重试退出"
    );
    assert!(
        !cleanup_called.load(Ordering::SeqCst),
        "中止退出不得执行宿主清理"
    );
    assert!(pid_alive(dsh_pid), "中止退出不得停止或误杀 dsh");
    assert!(
        pid_alive(script_pid),
        "中止退出不得停止或误杀 fake-dsh 脚本进程"
    );
    assert_eq!(inner.status().state, RunState::Running);
    assert!(
        inner.lifecycle.snapshot().exit_guard.is_none(),
        "旧守卫 id 已被消费，不得复活"
    );
    assert!(inner.confirm_guard(&guard_id).is_err());
    let snap = inner.launcher_update_snapshot();
    let progress = snap.progress.expect("端口失败后活动更新必须保留");
    assert_eq!(progress.transaction_id, transaction_id);
    assert_eq!(progress.phase, "downloading");
    assert!(progress.cancellable);
    assert!(snap.result.is_none(), "端口未确认清理不得写取消结果");
    assert_eq!(
        inner.lifecycle.registry().len(),
        1,
        "更新操作登记不得错误释放"
    );
    let port = install.snapshot();
    assert_eq!(port.cancel_calls.len(), 1);
    assert!(port.worker_alive && port.artifact_present && !port.cleaned);
    let before = port.side_effects;
    tokio::time::sleep(Duration::from_millis(60)).await;
    assert!(
        install.snapshot().side_effects > before,
        "端口未确认清理前服务不得 abort 仍在工作的安装任务"
    );
    // 重试退出得到全新的守卫，仍需用户再次明确确认。
    match inner.try_admit_exit(ExitSource::Tray) {
        ExitAdmission::GuardPending {
            guard_id: retry,
            created: true,
        } => {
            assert_ne!(retry, guard_id);
            assert_update_guard_view(&inner, &retry, "downloading");
            inner.cancel_guard(&retry).expect("取消重试守卫");
        }
        other => panic!("失败后重试退出应新建守卫，实际 {other:?}"),
    }
    assert_eq!(
        install.snapshot().cancel_calls.len(),
        1,
        "取消新守卫不得再次调用端口取消"
    );
    drop(dsh_cleanup);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn non_cancellable_commit_phase_refuses_cancel_and_guard_view_flips_truthfully() {
    let _lock = ENV_LOCK.lock().await;
    let dir = TestDir::new("update-guard-non-cancellable");
    let mut env = EnvRestore { saved: Vec::new() };
    baseline_env(&mut env, &dir);
    let install = FakeInstall::new(0, false);
    let (inner, cleanup_called) = make_inner(&dir, false, Arc::clone(&install));
    let (dsh_pid, script_pid, dsh_cleanup) = start_fake_dsh(&inner, &dir);
    let transaction_id = start_update(&inner, &install);
    let guard_id = expect_guard(&inner, "non-cancellable");
    assert_update_guard_view(&inner, &guard_id, "downloading");

    // 守卫待确认期间更新推进到不可取消的提交阶段：视图必须实时改为不承诺中止。
    inner
        .update_service()
        .update_install_progress(
            &transaction_id,
            "committing",
            "正在提交安装切换",
            None,
            None,
            false,
        )
        .expect("推进到提交阶段");
    let guard = inner
        .lifecycle
        .snapshot()
        .exit_guard
        .expect("同一守卫保持待确认");
    assert_eq!(guard.id, guard_id);
    assert_eq!(
        guard.update_will_abort,
        Some(false),
        "提交阶段不得再承诺中止更新"
    );
    let reason = guard.reason.expect("不可取消更新原因");
    assert!(
        !reason.contains("退出将中止"),
        "不可取消阶段不得说更新将中止：{reason}"
    );
    assert!(reason.contains("不会中止"), "应明确说明不会中止：{reason}");
    assert!(reason.contains("提交") || reason.contains("不可取消"));
    assert!(install.snapshot().cancel_calls.is_empty());
    // 同一个守卫保留待确认：确认路径必须实时拒绝取消提交中的更新。
    inner.confirm_guard(&guard_id).expect("确认退出守卫");
    let _rx = inner.start_exit_finalization().expect("启动唯一收尾任务");
    let report = wait_report(&inner).await;
    let error = report.outcome.expect_err("不可取消更新不能按普通退出清理");
    assert!(
        error.contains("取消启动器更新失败，退出已中止"),
        "error={error}"
    );
    assert!(error.contains("不可取消"), "error={error}");
    assert_eq!(inner.lifecycle.phase(), LifecyclePhase::Normal);
    assert!(!cleanup_called.load(Ordering::SeqCst));
    assert!(pid_alive(dsh_pid));
    assert!(pid_alive(script_pid));
    assert_eq!(inner.status().state, RunState::Running);
    let port = install.snapshot();
    assert!(
        port.cancel_calls.is_empty(),
        "不可取消阶段绝不能调用端口取消或 abort"
    );
    assert!(port.worker_alive && port.artifact_present && !port.cleaned);
    let snap = inner.launcher_update_snapshot();
    let progress = snap.progress.expect("不可取消的活动更新必须保留");
    assert_eq!(progress.transaction_id, transaction_id);
    assert_eq!(progress.phase, "committing");
    assert!(!progress.cancellable);
    assert!(snap.result.is_none(), "不得写入 Cancelled 结果");
    assert_eq!(
        inner.lifecycle.registry().len(),
        1,
        "不可取消的操作登记必须保留"
    );
    drop(dsh_cleanup);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cleanup_confirmed_but_unpersistable_abort_blocks_exit_and_update_retry() {
    let _lock = ENV_LOCK.lock().await;
    let dir = TestDir::new("update-guard-persist-failed");
    let mut env = EnvRestore { saved: Vec::new() };
    baseline_env(&mut env, &dir);
    let install = FakeInstall::new(1, false);
    let (inner, cleanup_called) = make_inner(&dir, false, Arc::clone(&install));
    let (dsh_pid, script_pid, dsh_cleanup) = start_fake_dsh(&inner, &dir);
    let transaction_id = start_update(&inner, &install);
    // 让持久层无法确认提交前中止：已有事务目录但 state.json 损坏。
    let txdir = tx::transaction_dir(&dir.join("config.json"), &transaction_id).expect("txdir");
    fs::create_dir_all(&txdir).expect("create corrupt txdir");
    fs::write(txdir.join(tx::STATE_FILE), b"{not-valid-json").expect("write corrupt state");

    let guard_id = expect_guard(&inner, "persist-failed");
    inner.confirm_guard(&guard_id).expect("确认退出守卫");
    let _rx = inner.start_exit_finalization().expect("启动唯一收尾任务");
    let report = wait_report(&inner).await;
    let error = report
        .outcome
        .expect_err("无法确认提交前中止时退出必须失败");
    assert!(
        error.contains("取消启动器更新失败，退出已中止"),
        "error={error}"
    );
    assert!(error.contains("取消清理已由安装端口确认"), "error={error}");
    assert!(error.contains("无法确认取消发生在提交前"), "error={error}");
    assert_eq!(inner.lifecycle.phase(), LifecyclePhase::Normal);
    assert!(!cleanup_called.load(Ordering::SeqCst));
    assert!(
        pid_alive(dsh_pid),
        "结果未能落盘时不得继续普通退出或停止 dsh"
    );
    assert!(
        pid_alive(script_pid),
        "结果未能落盘时不得停止 fake-dsh 脚本进程"
    );
    assert_eq!(inner.status().state, RunState::Running);
    let port = install.snapshot();
    assert_eq!(port.cancel_calls.len(), 1);
    assert!(
        port.cleaned && !port.artifact_present && !port.worker_alive,
        "端口清理已实际完成"
    );
    let snap = inner.launcher_update_snapshot();
    let progress = snap.progress.expect("未确认中止的活动更新不得被释放");
    assert_eq!(progress.transaction_id, transaction_id);
    assert_eq!(progress.phase, "cancel-unconfirmed");
    assert!(
        !progress.cancellable,
        "未确认中止的更新不得继续声称可取消或可更新"
    );
    assert!(
        progress.detail.contains("无法确认取消发生在提交前"),
        "detail={}",
        progress.detail
    );
    assert!(snap.result.is_none(), "不得写入虚假的 Cancelled 结果");
    assert_eq!(
        inner.lifecycle.registry().len(),
        1,
        "未确认中止时操作登记必须保留"
    );

    // 再次退出不调用端口取消：实时守卫视图显示不可取消，确认后仍安全中止退出。
    match inner.try_admit_exit(ExitSource::Tray) {
        ExitAdmission::GuardPending {
            guard_id,
            created: true,
        } => {
            let guard = inner.lifecycle.snapshot().exit_guard.expect("retry guard");
            assert_eq!(guard.id, guard_id);
            assert_eq!(guard.update_will_abort, Some(false));
            assert!(!guard.reason.unwrap().contains("退出将中止"));
            inner.confirm_guard(&guard_id).expect("确认重试守卫");
        }
        other => panic!("应重新进入守卫，实际 {other:?}"),
    }
    let _rx = inner.start_exit_finalization().expect("重试收尾");
    let report = wait_report(&inner).await;
    let error = report
        .outcome
        .expect_err("cancel-unconfirmed 更新仍阻断普通退出");
    assert!(
        error.contains("取消启动器更新失败，退出已中止"),
        "error={error}"
    );
    assert!(error.contains("不可取消"), "error={error}");
    assert_eq!(inner.lifecycle.phase(), LifecyclePhase::Normal);
    assert!(!cleanup_called.load(Ordering::SeqCst));
    assert!(pid_alive(dsh_pid));
    assert_eq!(
        install.snapshot().cancel_calls.len(),
        1,
        "重试不得再次调用端口取消"
    );
    let snap = inner.launcher_update_snapshot();
    assert_eq!(
        snap.progress.as_ref().map(|p| p.phase.as_str()),
        Some("cancel-unconfirmed")
    );
    assert!(snap.result.is_none());
    assert_eq!(inner.lifecycle.registry().len(), 1);
    drop(dsh_cleanup);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn persisted_precommit_abort_is_reported_with_exit_reason_and_phase() {
    let _lock = ENV_LOCK.lock().await;
    let dir = TestDir::new("update-guard-persisted");
    let mut env = EnvRestore { saved: Vec::new() };
    baseline_env(&mut env, &dir);
    let install = FakeInstall::new(0, false);
    let (inner, cleanup_called) = make_inner(&dir, false, Arc::clone(&install));
    let transaction_id = start_update(&inner, &install);
    let config_path = dir.join("config.json");
    let launch_context =
        LaunchContext::for_current_process(&config_path, env!("CARGO_PKG_VERSION"), &[])
            .expect("launch context");
    let spec = TransactionSpec {
        transaction_id: Some(transaction_id.clone()),
        version: TEST_VERSION.to_string(),
        install_root: dir.join("install-root").to_string_lossy().into_owned(),
        managed_paths: Vec::new(),
        launch_context,
    };
    tx::begin_transaction(&config_path, &spec).expect("begin precommit transaction");
    let txdir = tx::transaction_dir(&config_path, &transaction_id).expect("txdir");
    tx::advance_transaction_phase(&txdir, TransactionPhase::Downloading, None, None, None)
        .expect("advance to downloading");

    let guard_id = expect_guard(&inner, "persisted");
    inner.confirm_guard(&guard_id).expect("确认退出守卫");
    let _rx = inner.start_exit_finalization().expect("启动唯一收尾任务");
    wait_cancel_entered(&install).await;
    assert!(!cleanup_called.load(Ordering::SeqCst));
    install.allow_cleanup();
    let report = wait_report(&inner).await;
    assert!(
        report.outcome.is_ok(),
        "无 dsh 时取消并持久中止后应完成普通收尾：{:?}",
        report
    );
    assert_eq!(inner.lifecycle.phase(), LifecyclePhase::Exited);
    assert!(cleanup_called.load(Ordering::SeqCst));
    let snap = inner.launcher_update_snapshot();
    assert!(snap.progress.is_none());
    let result = snap.result.expect("应从持久事务回读中止结果");
    assert_eq!(result.transaction_id, transaction_id);
    assert_eq!(result.outcome, InstallOutcome::Cancelled);
    assert_eq!(result.phase, "aborted");
    assert!(
        result.message.contains(EXIT_CANCEL_REASON),
        "message={}",
        result.message
    );
    assert!(
        result.message.contains("downloading"),
        "message={}",
        result.message
    );
    assert_eq!(install.snapshot().cancel_calls.len(), 1);
    let persisted: serde_json::Value = serde_json::from_str(
        &fs::read_to_string(txdir.join(tx::STATE_FILE)).expect("read persisted state"),
    )
    .expect("parse persisted state");
    assert_eq!(persisted["phase"], "aborted");
    assert_eq!(persisted["result"]["outcome"], "aborted");
    let message = persisted["result"]["message"]
        .as_str()
        .expect("persisted message");
    assert!(
        message.contains(EXIT_CANCEL_REASON),
        "persisted message={message}"
    );
    assert!(
        message.contains("downloading"),
        "persisted message={message}"
    );
    assert_eq!(inner.lifecycle.registry().len(), 0);
}
