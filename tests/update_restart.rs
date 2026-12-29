//! CR-31 提交后的旧退出/恢复启动入口与结果展示边界集成测试。
//!
//! 从真实 Inner/LifecycleCoordinator/UpdateService/WindowHost 事件与配置字节驱动；
//! fake-dsh 是真实子进程，安装端口、写前准备与监督者 ack 是注入端口。持久结果测试
//! 通过真实事务 API 写入 Committed 终态，只验证快照恢复边界，未执行真实替换、
//! 网络、健康检查或原生窗口销毁；生产默认安装仍是 UnwiredInstall。

#![allow(dead_code)]
#[path = "support/mod.rs"]
mod support;

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, LazyLock, Mutex};
use std::time::Duration;

use dsh_web_launcher::config::{Config, save_config};
use dsh_web_launcher::lifecycle::{
    ExitAdmission, ExitSource, LifecyclePhase, MainCloseAction, MainCloseOutcome, UpdateCommitStage,
};
use dsh_web_launcher::process::{AppEvent, Inner, RunState, WindowState, WindowVisibility};
use dsh_web_launcher::update::commit::{
    PreparedCommit, SupervisorAck, UpdateCommitPreparation, UpdateCommitRequest,
    UpdateCommitSupervisor,
};
use dsh_web_launcher::update::model::{CandidateSnapshot, UpdateManifest, UpdatePackage};
use dsh_web_launcher::update::release::host_platform;
use dsh_web_launcher::update::service::{
    InstallCancelFuture, InstallCompletion, InstallFuture, InstallOutcome, InstallRequest,
    UpdateInstall, UpdateService,
};
use dsh_web_launcher::update::store;
use dsh_web_launcher::update::transaction::{
    self as tx, LaunchContext, TransactionOutcome, TransactionPath, TransactionPhase,
    TransactionResult, TransactionSpec,
};
use support::*;
use tokio::sync::{broadcast, oneshot};

const TEST_VERSION: &str = "99.0.0";
type Events = Arc<Mutex<Vec<String>>>;
static ENV_LOCK: LazyLock<tokio::sync::Mutex<()>> = LazyLock::new(|| tokio::sync::Mutex::new(()));

struct EnvRestore {
    saved: Vec<(&'static str, Option<std::ffi::OsString>)>,
}
impl EnvRestore {
    fn set(&mut self, key: &'static str, value: impl AsRef<OsStr>) {
        let old = std::env::var_os(key);
        self.saved.push((key, old));
        // SAFETY: ENV_LOCK 串行化本二进制内的全部环境写入。
        unsafe { std::env::set_var(key, value) };
    }
}
impl Drop for EnvRestore {
    fn drop(&mut self) {
        for (key, old) in self.saved.drain(..).rev() {
            // SAFETY: 仍持有 ENV_LOCK。
            unsafe {
                match old {
                    Some(v) => std::env::set_var(key, v),
                    None => std::env::remove_var(key),
                }
            }
        }
    }
}

fn baseline_env(env: &mut EnvRestore, dir: &TestDir) {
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

fn write_candidate(config_path: &Path) {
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
        published_at: "2026-12-28T09:00:00Z".to_string(),
        notes: "CR-30 提交与退出竞争测试候选".to_string(),
        manifest,
        release_id: Some(42),
    };
    store::save_candidate(config_path, &candidate).expect("保存测试候选");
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
    #[cfg(windows)] // SAFETY: 只终止本测试记录的精确 PID，并等待内核句柄确认退出。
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

#[derive(Default)]
struct Latch {
    state: Mutex<bool>,
    cv: Condvar,
}
impl Latch {
    fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }
    fn open(&self) {
        *self.state.lock().unwrap() = true;
        self.cv.notify_all();
    }
    fn is_open(&self) -> bool {
        *self.state.lock().unwrap()
    }
    fn wait(&self) {
        let mut opened = self.state.lock().unwrap();
        while !*opened {
            opened = self.cv.wait(opened).unwrap();
        }
    }
}
async fn wait_latch(latch: &Arc<Latch>, label: &str) {
    tokio::time::timeout(Duration::from_secs(25), async {
        while !latch.is_open() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("{label}: 等待同步点超时"));
}
fn record(events: &Events, text: impl Into<String>) {
    events.lock().unwrap().push(text.into());
}
fn log(events: &Events) -> Vec<String> {
    events.lock().unwrap().clone()
}
fn position(logs: &[String], prefix: &str) -> usize {
    logs.iter()
        .position(|e| e.starts_with(prefix))
        .unwrap_or_else(|| panic!("缺少事件 {prefix}，实际：{logs:?}"))
}

/// 可控制完成时机的安装端口：正常结束时真实返回 InstallCompletion，供迟到失败测试。
struct ControlledInstall {
    receiver: Mutex<Option<oneshot::Receiver<InstallCompletion>>>,
    cancel_calls: AtomicUsize,
    finished: Arc<AtomicUsize>,
}
impl ControlledInstall {
    fn new() -> (Arc<Self>, oneshot::Sender<InstallCompletion>) {
        let (sender, receiver) = oneshot::channel();
        (
            Arc::new(Self {
                receiver: Mutex::new(Some(receiver)),
                cancel_calls: AtomicUsize::new(0),
                finished: Arc::new(AtomicUsize::new(0)),
            }),
            sender,
        )
    }
}
impl UpdateInstall for ControlledInstall {
    fn availability(&self) -> Result<(), String> {
        Ok(())
    }
    fn start(&self, _request: InstallRequest) -> InstallFuture {
        let receiver = self.receiver.lock().unwrap().take();
        let finished = Arc::clone(&self.finished);
        Box::pin(async move {
            let completion = match receiver {
                Some(rx) => rx.await.unwrap_or(InstallCompletion {
                    outcome: InstallOutcome::Cancelled,
                    phase: "cancelled".to_string(),
                    message: "测试通道关闭".to_string(),
                }),
                None => InstallCompletion {
                    outcome: InstallOutcome::Failed,
                    phase: "failed".to_string(),
                    message: "重复启动".to_string(),
                },
            };
            finished.fetch_add(1, Ordering::SeqCst);
            completion
        })
    }
    fn cancel(&self, _transaction_id: &str, _reason: &str) -> InstallCancelFuture {
        self.cancel_calls.fetch_add(1, Ordering::SeqCst);
        Box::pin(async { Ok(()) })
    }
}

fn make_inner(
    dir: &TestDir,
    keep_dsh_on_exit: bool,
    install: Arc<dyn UpdateInstall>,
) -> (Arc<Inner>, Arc<AtomicUsize>) {
    let config_path = dir.join("config.json");
    let cfg = config_for(keep_dsh_on_exit);
    save_config(&config_path, &cfg).expect("保存真实非空的测试配置");
    write_candidate(&config_path);
    let inner = Inner::new(config_path, cfg, free_port(), None);
    inner.update_service().configure_update_install(install);
    let cleanup_count = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&cleanup_count);
    inner.set_exit_host_cleanup(move || {
        count.fetch_add(1, Ordering::SeqCst);
        Ok(())
    });
    (inner, cleanup_count)
}

fn start_handoff_update(inner: &Arc<Inner>) -> String {
    let snapshot = inner
        .start_launcher_update(TEST_VERSION, None)
        .expect("应能登记并启动更新");
    let transaction_id = snapshot.progress.expect("应有进度").transaction_id;
    let changed = inner
        .update_service()
        .update_install_progress(
            &transaction_id,
            "handoff-prepared",
            "测试：交接与写前事务已准备",
            Some(90),
            Some(100),
            true,
        )
        .expect("应能进入 handoff-prepared 测试阶段");
    assert!(changed.progress.is_some_and(|p| p.cancellable));
    transaction_id
}

fn start_fake_dsh(inner: &Arc<Inner>, dir: &TestDir) -> (u32, u32, GroupCleanup) {
    let status = inner.start_process().expect("启动 fake-dsh");
    let pid = status.pid.expect("fake-dsh pid");
    let mut cleanup = GroupCleanup::new(pid);
    assert!(
        wait_until(DEFAULT_WAIT, || {
            let status = inner.status();
            status.state == RunState::Running && status.pid == Some(pid) && status.url.is_some()
        }),
        "fake-dsh 未达到 Running: {:?}",
        inner.status()
    );
    let script_pid: u32 = fs::read_to_string(dir.join("fake.pid"))
        .expect("应写 PID 文件")
        .trim()
        .parse()
        .expect("整数 PID");
    assert!(pid_alive(script_pid), "fake-dsh 脚本进程应存活");
    cleanup.also(script_pid);
    (pid, script_pid, cleanup)
}

#[derive(Debug, Default)]
struct ObservedEvents {
    window_states: Vec<WindowState>,
    host_show_requests: usize,
    launcher_updates: usize,
    lagged: usize,
}

fn take_events(rx: &mut broadcast::Receiver<AppEvent>) -> ObservedEvents {
    let mut observed = ObservedEvents::default();
    loop {
        match rx.try_recv() {
            Ok(AppEvent::WindowState(state)) => observed.window_states.push(state),
            Ok(AppEvent::HostShowRequested) => observed.host_show_requests += 1,
            Ok(AppEvent::LauncherUpdate) => observed.launcher_updates += 1,
            Ok(_) => {}
            Err(broadcast::error::TryRecvError::Empty)
            | Err(broadcast::error::TryRecvError::Closed) => break,
            Err(broadcast::error::TryRecvError::Lagged(skipped)) => {
                observed.lagged += skipped as usize
            }
        }
    }
    observed
}

fn assert_dedicated_window_events(observed: &ObservedEvents, stable: &WindowState, label: &str) {
    assert_eq!(observed.lagged, 0, "{label}: WindowHost 事件不得溢出丢失");
    assert_eq!(
        observed.host_show_requests, 0,
        "{label}: 专用入口不得发出显示/第二窗口请求"
    );
    assert_eq!(
        stable.visibility,
        WindowVisibility::Visible,
        "{label}: 提交/专用退出不隐藏主窗"
    );
    for state in &observed.window_states {
        assert_eq!(
            state.close_prompt, None,
            "{label}: 专用入口不得重新制造或保留关闭询问"
        );
        assert_eq!(state.exit_guard, None, "{label}: 不得进入普通退出守卫");
        assert_eq!(
            state.visibility, stable.visibility,
            "{label}: 事件中可见性保持"
        );
        assert_eq!(
            state.effective_config, stable.effective_config,
            "{label}: 事件中有效配置保持"
        );
        assert_eq!(state.dsh, stable.dsh, "{label}: 事件中 dsh 状态保持");
    }
}

struct FakeCommitPreparation;
impl UpdateCommitPreparation for FakeCommitPreparation {
    fn prepare(&self, request: &UpdateCommitRequest) -> Result<PreparedCommit, String> {
        let dir = request
            .config_path
            .with_file_name(format!("{}-fake-tx", request.transaction_id));
        PreparedCommit::new(
            request.transaction_id.clone(),
            request.target_version.clone(),
            dir,
        )
        .map_err(|error| format!("构造准备产物失败：{error}"))
    }
    fn abort(
        &self,
        _request: &UpdateCommitRequest,
        _prepared: Option<&PreparedCommit>,
        _reason: &str,
    ) -> Result<(), String> {
        Ok(())
    }
}

#[derive(Default)]
struct FakeCommitSupervisor {
    launches: AtomicUsize,
    confirmed: AtomicUsize,
    abandoned: AtomicUsize,
}
impl UpdateCommitSupervisor for FakeCommitSupervisor {
    fn launch_and_confirm(&self, _prepared: &PreparedCommit) -> Result<SupervisorAck, String> {
        self.launches.fetch_add(1, Ordering::SeqCst);
        Ok(SupervisorAck {
            supervisor_id: "cr31-fake-supervisor".to_string(),
            pid: 4242,
        })
    }
    fn commit_confirmed(&self, _prepared: &PreparedCommit) {
        self.confirmed.fetch_add(1, Ordering::SeqCst);
    }
    fn abandon(&self, _prepared: &PreparedCommit) {
        self.abandoned.fetch_add(1, Ordering::SeqCst);
    }
}

/// 只走真实协调器提交发布；准备与监督者 ack 是注入端口，不执行切换或健康检查。
async fn commit_fake(inner: &Arc<Inner>, transaction_id: &str) -> Arc<FakeCommitSupervisor> {
    let supervisor = Arc::new(FakeCommitSupervisor::default());
    let preparation: Arc<dyn UpdateCommitPreparation> = Arc::new(FakeCommitPreparation);
    let supervisor_port: Arc<dyn UpdateCommitSupervisor> = supervisor.clone();
    let lease = inner
        .commit_prepared_update_with_ports(
            transaction_id,
            TEST_VERSION,
            preparation,
            supervisor_port,
        )
        .await
        .expect("注入端口确认后应发布提交");
    assert_eq!(lease.transaction_id(), transaction_id);
    assert_eq!(supervisor.launches.load(Ordering::SeqCst), 1);
    assert_eq!(supervisor.confirmed.load(Ordering::SeqCst), 1);
    assert_eq!(supervisor.abandoned.load(Ordering::SeqCst), 0);
    assert_eq!(inner.lifecycle.phase(), LifecyclePhase::Normal);
    assert_eq!(
        inner
            .lifecycle
            .update_commit_view()
            .expect("提交视图")
            .stage,
        UpdateCommitStage::Committed
    );
    supervisor
}

/// 验证提交后所有旧退出入口绕过关闭询问/普通退出，并真实启动 fake-dsh 观察 keep 开关均不停它。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn committed_exit_bypasses_close_prompt_and_preserves_dsh_and_config_for_both_keep_modes() {
    let _lock = ENV_LOCK.lock().await;
    for keep_dsh_on_exit in [false, true] {
        let dir = TestDir::new(if keep_dsh_on_exit {
            "cr31-dedicated-keep-true"
        } else {
            "cr31-dedicated-keep-false"
        });
        let mut env = EnvRestore { saved: Vec::new() };
        baseline_env(&mut env, &dir);
        let (install, _completion) = ControlledInstall::new();
        let (inner, _default_cleanup) = make_inner(&dir, keep_dsh_on_exit, install);
        let (pid, script_pid, _group) = start_fake_dsh(&inner, &dir);
        let transaction_id = start_handoff_update(&inner);
        let config_path = dir.join("config.json");
        let mut rx = inner.events.subscribe();

        let prompt_id = match inner.request_main_close(MainCloseAction::Ask) {
            MainCloseOutcome::Prompt {
                prompt_id,
                created: true,
            } => prompt_id,
            other => panic!("提交前 Ask 应创建关闭询问，实际：{other:?}"),
        };
        let before_commit = inner.window_state();
        assert_eq!(
            before_commit.close_prompt.as_ref().map(|p| p.id.as_str()),
            Some(prompt_id.as_str())
        );
        assert_eq!(inner.lifecycle.phase(), LifecyclePhase::ClosePrompt);
        let opening = take_events(&mut rx);
        assert_eq!(opening.lagged, 0);
        assert_eq!(
            opening.host_show_requests, 0,
            "新建关闭询问只广播状态，不应额外请求显示主窗"
        );
        assert!(
            opening
                .window_states
                .iter()
                .any(|state| state.close_prompt.is_some())
        );

        let config_before = fs::read(&config_path).expect("读取提交前配置字节");
        assert!(!config_before.is_empty(), "配置必须是真实非空文件");
        let supervisor = commit_fake(&inner, &transaction_id).await;
        assert_eq!(supervisor.launches.load(Ordering::SeqCst), 1);
        assert_eq!(
            inner.lifecycle.phase(),
            LifecyclePhase::Normal,
            "提交应清除询问并回到 Normal"
        );
        let stable = inner.window_state();
        assert_eq!(stable.close_prompt, None);
        assert_eq!(stable.exit_guard, None);
        assert_eq!(stable.visibility, WindowVisibility::Visible);
        assert_eq!(inner.lifecycle.snapshot().prompt_id(), None);
        assert_eq!(
            fs::read(&config_path).expect("读取提交后配置字节"),
            config_before,
            "提交不得消费/改写关闭策略或 keepDshOnExit 字节"
        );
        assert_eq!(stable.effective_config.keep_dsh_on_exit, keep_dsh_on_exit);
        assert_eq!(supervisor.confirmed.load(Ordering::SeqCst), 1);
        let commit_events = take_events(&mut rx);
        assert_dedicated_window_events(&commit_events, &stable, "提交清询问后");

        // Ask/Minimize/Quit 以及托盘/菜单/快捷键/信号/旧弹框退出全部并入一次 UpdateRestart。
        match inner.request_main_close(MainCloseAction::Ask) {
            MainCloseOutcome::Exit(ExitAdmission::UpdateRestart { coalesced: false }) => {}
            other => panic!("提交后 Ask 必须进入专用重启，实际：{other:?}"),
        }
        assert_eq!(inner.lifecycle.phase(), LifecyclePhase::Normal);
        assert_eq!(
            inner
                .lifecycle
                .update_commit_view()
                .expect("提交视图")
                .stage,
            UpdateCommitStage::RestartRequested
        );
        for action in [MainCloseAction::Minimize, MainCloseAction::Quit] {
            match inner.request_main_close(action) {
                MainCloseOutcome::Exit(ExitAdmission::UpdateRestart { coalesced: true }) => {}
                other => panic!("{action:?} 提交后必须合并专用重启，实际：{other:?}"),
            }
        }
        for source in [
            ExitSource::CloseDialog,
            ExitSource::Tray,
            ExitSource::Menu,
            ExitSource::Shortcut,
            ExitSource::Signal,
            ExitSource::PolicyQuit,
        ] {
            assert_eq!(
                inner.try_admit_exit(source),
                ExitAdmission::UpdateRestart { coalesced: true },
                "{source:?} 不得再进普通退出"
            );
        }
        assert_eq!(inner.lifecycle.phase(), LifecyclePhase::Normal);
        assert_eq!(
            inner.window_state(),
            stable,
            "关闭入口不改可见性/配置/dsh 状态或重建 prompt/guard"
        );
        assert_eq!(
            fs::read(&config_path).expect("读取退出请求后配置字节"),
            config_before,
            "退出入口不得写 closeWindowAction 配置"
        );
        let exit_events = take_events(&mut rx);
        assert_dedicated_window_events(&exit_events, &stable, "旧退出合流后");
        assert!(
            wait_until(DEFAULT_WAIT, || pid_alive(pid) && pid_alive(script_pid)),
            "仅合流退出请求不得停止 dsh"
        );

        let cleanup_count = Arc::new(AtomicUsize::new(0));
        let counted = cleanup_count.clone();
        inner.set_exit_host_cleanup(move || {
            counted.fetch_add(1, Ordering::SeqCst);
            Ok(())
        });
        let _receiver = inner
            .start_update_restart()
            .expect("已提交且已请求的旧退出应启动专用 UpdateRestart");
        let report = tokio::time::timeout(Duration::from_secs(15), inner.wait_update_restart())
            .await
            .expect("等待专用重启清理超时")
            .expect("应有专用重启报告");
        assert_eq!(report.transaction_id, transaction_id);
        assert!(
            report.is_success(),
            "cleanup 成功应完成专用退出：{report:?}"
        );
        assert_eq!(
            cleanup_count.load(Ordering::SeqCst),
            1,
            "host cleanup 恰一次"
        );
        assert_eq!(inner.update_restart_report(), Some(report.clone()));
        assert_eq!(
            inner
                .lifecycle
                .update_commit_view()
                .expect("提交视图")
                .stage,
            UpdateCommitStage::RestartExited
        );
        assert_eq!(
            inner.lifecycle.phase(),
            LifecyclePhase::Normal,
            "专用退出绝不进入普通 Finalizing/Exited"
        );
        let repeated = tokio::time::timeout(Duration::from_secs(5), inner.wait_update_restart())
            .await
            .expect("重复等待超时");
        assert_eq!(repeated, Some(report), "重复等待返回同一结果，不重跑清理");
        let _again = inner
            .start_update_restart()
            .expect("已退出轮次的重入应返回同一结果通道");
        assert_eq!(
            cleanup_count.load(Ordering::SeqCst),
            1,
            "重入不得第二次消费宿主清理"
        );
        assert!(inner.exit_report().is_none());
        assert!(
            inner.start_exit_finalization().is_none(),
            "专用重启未启动普通退出收尾"
        );
        assert_eq!(inner.lifecycle.phase(), LifecyclePhase::Normal);
        assert_eq!(
            inner.window_state(),
            stable,
            "专用清理不隐藏主窗、不改配置/dsh 快照"
        );
        assert_eq!(
            fs::read(&config_path).expect("读取专用退出后配置字节"),
            config_before,
            "专用退出不得改写配置字节"
        );
        assert_eq!(
            inner.launcher_update_snapshot().result,
            None,
            "fake 提交不伪造持久成功结果"
        );
        assert!(
            pid_alive(pid) && pid_alive(script_pid),
            "keepDshOnExit={keep_dsh_on_exit} 时专用重启必须保留真实 fake-dsh 进程，不按 keep 停交接"
        );
        let restart_events = take_events(&mut rx);
        assert_dedicated_window_events(&restart_events, &stable, "专用清理与完成后");
    }
}

/// host cleanup 返回真实错误时必须保留失败报告与 RestartRunning，不伪报已退出，且永不重试第二次。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dedicated_cleanup_failure_reports_real_error_keeps_dsh_and_is_never_retried() {
    let _lock = ENV_LOCK.lock().await;
    let dir = TestDir::new("cr31-cleanup-error");
    let mut env = EnvRestore { saved: Vec::new() };
    baseline_env(&mut env, &dir);
    let (install, _completion) = ControlledInstall::new();
    let (inner, _default_cleanup) = make_inner(&dir, true, install);
    let (pid, script_pid, _group) = start_fake_dsh(&inner, &dir);
    let transaction_id = start_handoff_update(&inner);
    let config_path = dir.join("config.json");
    let mut rx = inner.events.subscribe();
    match inner.request_main_close(MainCloseAction::Ask) {
        MainCloseOutcome::Prompt { created: true, .. } => {}
        other => panic!("提交前 Ask 应创建询问，实际：{other:?}"),
    }
    let config_before = fs::read(&config_path).expect("读取提交前配置字节");
    let _ = take_events(&mut rx);
    commit_fake(&inner, &transaction_id).await;
    let stable = inner.window_state();
    assert_eq!(stable.close_prompt, None);
    assert_eq!(
        fs::read(&config_path).expect("提交后配置字节"),
        config_before
    );
    let _ = take_events(&mut rx);
    assert_eq!(
        inner.request_main_close(MainCloseAction::Ask),
        MainCloseOutcome::Exit(ExitAdmission::UpdateRestart { coalesced: false })
    );
    assert_eq!(
        inner
            .lifecycle
            .update_commit_view()
            .expect("提交视图")
            .stage,
        UpdateCommitStage::RestartRequested
    );
    let exit_events = take_events(&mut rx);
    assert_dedicated_window_events(&exit_events, &stable, "清理失败测试的退出请求");

    let attempts = Arc::new(AtomicUsize::new(0));
    let counted = attempts.clone();
    inner.set_exit_host_cleanup(move || {
        counted.fetch_add(1, Ordering::SeqCst);
        Err("注入：窗口线程未在时限内销毁".to_string())
    });
    let _receiver = inner
        .start_update_restart()
        .expect("已请求的专用退出应启动一次驱动");
    let report = tokio::time::timeout(Duration::from_secs(15), inner.wait_update_restart())
        .await
        .expect("等待失败报告超时")
        .expect("失败也应有专用重启报告");
    assert_eq!(report.transaction_id, transaction_id);
    assert_eq!(
        report.outcome,
        Err("宿主清理失败，未标记退出完成：注入：窗口线程未在时限内销毁".to_string())
    );
    assert_eq!(attempts.load(Ordering::SeqCst), 1);
    assert_eq!(inner.update_restart_report(), Some(report.clone()));
    assert_eq!(
        inner
            .lifecycle
            .update_commit_view()
            .expect("提交视图")
            .stage,
        UpdateCommitStage::RestartRunning,
        "失败不得伪标 RestartExited"
    );
    assert_eq!(inner.lifecycle.phase(), LifecyclePhase::Normal);
    assert_eq!(
        inner.window_state(),
        stable,
        "清理失败不改写窗口状态/有效配置"
    );
    assert_eq!(
        fs::read(&config_path).expect("清理失败后配置字节"),
        config_before
    );
    assert!(
        pid_alive(pid) && pid_alive(script_pid),
        "清理失败不得停 dsh/进入普通收尾"
    );
    assert!(inner.exit_report().is_none());
    assert!(inner.start_exit_finalization().is_none());
    assert_eq!(inner.launcher_update_snapshot().result, None);

    let again = inner
        .start_update_restart()
        .expect("失败结果应仍可从同一槽重读，不得丢弃后重跑");
    assert_eq!((*again.borrow()).clone(), Some(report.clone()));
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(5), inner.wait_update_restart())
            .await
            .expect("重复等待超时"),
        Some(report)
    );
    assert_eq!(
        attempts.load(Ordering::SeqCst),
        1,
        "失败不得被重复执行或伪装重试成功"
    );
    assert_eq!(
        inner
            .lifecycle
            .update_commit_view()
            .expect("提交视图")
            .stage,
        UpdateCommitStage::RestartRunning
    );
    let failed_events = take_events(&mut rx);
    assert_dedicated_window_events(&failed_events, &stable, "清理失败后");
}

/// 回归：普通退出收尾仍保持既有语义——宿主清理错误要记真实诊断，但不阻断已受理退出。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ordinary_exit_cleanup_failure_is_logged_and_still_finalizes_without_update_restart() {
    let _lock = ENV_LOCK.lock().await;
    let dir = TestDir::new("cr31-ordinary-cleanup-error");
    let mut env = EnvRestore { saved: Vec::new() };
    baseline_env(&mut env, &dir);
    let (install, _completion) = ControlledInstall::new();
    let (inner, _default_cleanup) = make_inner(&dir, false, install);
    let (pid, script_pid, _group) = start_fake_dsh(&inner, &dir);
    let attempts = Arc::new(AtomicUsize::new(0));
    let counted = attempts.clone();
    inner.set_exit_host_cleanup(move || {
        counted.fetch_add(1, Ordering::SeqCst);
        Err("注入：普通退宿主清理失败".to_string())
    });
    assert_eq!(
        inner.try_admit_exit(ExitSource::Signal),
        ExitAdmission::Finalizing
    );
    assert!(
        inner.start_exit_finalization().is_some(),
        "普通 Finalizing 应由普通收尾处理"
    );
    let report = tokio::time::timeout(Duration::from_secs(15), inner.wait_exit_finalization())
        .await
        .expect("等待普通退出报告超时")
        .expect("应有普通退出报告");
    assert!(
        report.outcome.is_ok(),
        "普通退出清理错误不得破坏既有退出了结语义：{:?}",
        report.outcome
    );
    assert_eq!(
        attempts.load(Ordering::SeqCst),
        1,
        "普通收尾仅调用一次宿主清理"
    );
    assert_eq!(inner.lifecycle.phase(), LifecyclePhase::Exited);
    assert!(
        inner
            .exit_report()
            .is_some_and(|saved| saved.outcome.is_ok())
    );
    assert!(
        inner.lifecycle.update_commit_view().is_none(),
        "普通退出不得被当作已提交更新"
    );
    assert!(inner.update_restart_report().is_none());
    assert!(
        inner.start_update_restart().is_none(),
        "普通退出不得启动专用更新重启"
    );
    assert!(inner.launcher_update_snapshot().result.is_none());
    let (lines, _, _) = inner.logs.lock().unwrap().query(None, None);
    assert!(
        lines.iter().any(|line| line.stream == "system"
            && line.text == "宿主清理失败，继续退出：注入：普通退宿主清理失败"),
        "普通退出清理失败必须留真实诊断日志，实际：{:?}",
        lines
            .iter()
            .map(|line| (line.stream.as_str(), line.text.as_str()))
            .collect::<Vec<_>>()
    );
    assert!(
        wait_until(DEFAULT_WAIT, || !pid_alive(pid) && !pid_alive(script_pid)),
        "keepDshOnExit=false 的普通退出仍应停止 fake-dsh"
    );
}

/// 通过真实事务 JSON API 写入 Committed 成功终态；只模拟已持久化的终态，不声称执行了安装/切换/健康检查。
fn write_committed_success(
    config_path: &Path,
    transaction_id: &str,
    message: &str,
    at: &str,
) -> PathBuf {
    let dir = config_path.parent().expect("config 应有父目录");
    let root = dir.join("install-root");
    let exe = root.join(if cfg!(windows) {
        "dsh-web-launcher.exe"
    } else {
        "dsh-web-launcher"
    });
    let spec = TransactionSpec {
        transaction_id: Some(transaction_id.to_string()),
        version: TEST_VERSION.to_string(),
        install_root: root.to_string_lossy().into_owned(),
        managed_paths: vec![TransactionPath::new(
            exe.to_string_lossy().into_owned(),
            "unpacked/dsh-web-launcher",
            "backup/dsh-web-launcher",
        )],
        launch_context: LaunchContext {
            executable: exe.to_string_lossy().into_owned(),
            args: vec!["serve".to_string()],
            config_path: config_path.to_string_lossy().into_owned(),
            platform: dsh_web_launcher::retention::current_platform().to_string(),
            current_version: "0.1.7".to_string(),
            pid: std::process::id(),
            started_at: "2026-12-28T09:00:00Z".to_string(),
        },
    };
    tx::begin_transaction(config_path, &spec).expect("创建真实持久事务");
    let txdir = tx::transaction_dir(config_path, transaction_id).expect("取得事务目录");
    for phase in [
        TransactionPhase::Downloading,
        TransactionPhase::Verifying,
        TransactionPhase::Unpacked,
        TransactionPhase::HandoffPrepared,
        TransactionPhase::CommitPending,
        TransactionPhase::Switching,
        TransactionPhase::Switched,
        TransactionPhase::HealthChecking,
    ] {
        tx::advance_transaction_phase(&txdir, phase, None, None, None)
            .unwrap_or_else(|error| panic!("推进事务到 {} 失败：{error}", phase.as_str()));
    }
    tx::advance_transaction_phase(
        &txdir,
        TransactionPhase::Committed,
        None,
        Some(TransactionResult {
            outcome: TransactionOutcome::Success,
            message: message.to_string(),
            at: at.to_string(),
        }),
        None,
    )
    .expect("写入 Committed 持久结果");
    txdir
}

/// 监督者提交后的受监看新实例只读取并显示同一持久结果：刷新/重连不消费它，不启动重启、不请求第二窗口。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn supervised_new_instance_restores_one_result_after_commit_without_rearming_restart_or_extra_window()
 {
    let _lock = ENV_LOCK.lock().await;
    let dir = TestDir::new("cr31-persisted-result-display-boundary");
    let config_path = dir.join("config.json");
    let cfg = config_for(false);
    save_config(&config_path, &cfg).expect("保存真实配置");
    write_candidate(&config_path);
    let transaction_id = "cr31-persisted-success";
    let message = "监督者已提交更新（CR-31 持久终态测试）";
    let at = "2026-12-28T10:00:00Z";
    let txdir = write_committed_success(&config_path, transaction_id, message, at);
    let state_path = txdir.join("state.json");
    let state_bytes = fs::read(&state_path).expect("读取已提交 state.json 原始字节");

    let fresh = Inner::new_with_instance_id(
        config_path.clone(),
        config_for(false),
        free_port(),
        None,
        Some("cr31-supervised-window".to_string()),
    );
    let initial_window = fresh.window_state();
    assert_eq!(initial_window.visibility, WindowVisibility::Visible);
    assert_eq!(initial_window.close_prompt, None);
    assert_eq!(initial_window.exit_guard, None);
    let mut rx = fresh.events.subscribe();

    let first = fresh.launcher_update_snapshot();
    assert_eq!(first.instance_id, "cr31-supervised-window");
    let result = first
        .result
        .clone()
        .expect("新受监看实例应恢复监督者提交的成功结果");
    assert_eq!(result.transaction_id, transaction_id);
    assert_eq!(result.version, TEST_VERSION);
    assert_eq!(result.outcome, InstallOutcome::Success);
    assert_eq!(result.phase, "committed");
    assert_eq!(result.message, message);
    assert_eq!(result.at, at);
    assert!(first.progress.is_none(), "恢复结果不是重新执行一轮进度");
    assert!(
        first.warning.is_none(),
        "合法终态恢复不应带告警：{:?}",
        first.warning
    );
    assert_eq!(
        fresh.launcher_update_snapshot(),
        first,
        "WindowHost 按快照对账读取同一份结果"
    );
    assert_eq!(fresh.update_service().snapshot(), first);
    assert_eq!(
        fresh.lifecycle.phase(),
        LifecyclePhase::Normal,
        "成功的新实例不冒充仍处于提交/退出态"
    );
    assert!(
        fresh.lifecycle.update_commit_view().is_none(),
        "持久成功结果不得重新武装旧提交重启"
    );
    assert!(
        fresh.start_update_restart().is_none(),
        "仅显示持久结果不得触发专用 UpdateRestart"
    );
    assert!(fresh.update_restart_report().is_none());
    assert!(fresh.exit_report().is_none());
    assert_eq!(
        fresh.window_state(),
        initial_window,
        "显示结果由正常单窗快照承载，不额外改变可见性"
    );

    // 模拟页面刷新/轮询/SSE 重连后的重复 GET：结果对象保持可恢复，不被一次性消费。
    for _ in 0..4 {
        assert_eq!(fresh.launcher_update_snapshot(), first);
    }
    tokio::time::sleep(Duration::from_millis(30)).await;
    let read_events = take_events(&mut rx);
    assert_eq!(read_events.lagged, 0);
    assert!(
        read_events.window_states.is_empty(),
        "重复读快照不得产生额外 WindowState/窗口变化"
    );
    assert_eq!(
        read_events.host_show_requests, 0,
        "重复读快照不得请求显示/第二窗口"
    );
    assert_eq!(
        read_events.launcher_updates, 0,
        "GET 快照是只读的，不是新一轮更新通知"
    );
    assert_eq!(fresh.window_state(), initial_window);
    assert_eq!(fresh.lifecycle.phase(), LifecyclePhase::Normal);
    assert!(fresh.start_update_restart().is_none());
    assert_eq!(fresh.update_restart_report(), None);
    assert_eq!(
        fs::read(&state_path).expect("再次读取 state.json"),
        state_bytes,
        "读取快照不得消费/改写持久结果"
    );
    let saved = tx::load_transaction(&txdir)
        .expect("重读持久事务")
        .state
        .expect("已提交事务应有状态");
    assert_eq!(saved.phase, TransactionPhase::Committed);
    assert_eq!(
        saved
            .result
            .as_ref()
            .map(|r| (r.outcome, r.message.as_str(), r.at.as_str())),
        Some((TransactionOutcome::Success, message, at))
    );

    // 仅重建只读服务快照模拟重连的界面客户端；它不启动第二个窗口、不创建新 launcher 进程。
    let (reconnect_events, _) = broadcast::channel::<AppEvent>(64);
    let mut reconnect_rx = reconnect_events.subscribe();
    let reader = UpdateService::new(config_path.clone(), reconnect_events.clone(), false);
    let reconnect_snapshot = reader.snapshot();
    assert_eq!(
        reconnect_snapshot.result, first.result,
        "重连仍恢复同一真实结果"
    );
    assert!(reconnect_snapshot.progress.is_none());
    assert_ne!(
        reconnect_snapshot.instance_id, first.instance_id,
        "重连使用新的只读实例标识，不改写原结果归属"
    );
    assert_eq!(
        reader.snapshot(),
        reconnect_snapshot,
        "重连后的重复读取仍稳定"
    );
    tokio::time::sleep(Duration::from_millis(30)).await;
    let reconnect_obs = take_events(&mut reconnect_rx);
    assert_eq!(reconnect_obs.lagged, 0);
    assert!(reconnect_obs.window_states.is_empty());
    assert_eq!(reconnect_obs.host_show_requests, 0);
    assert_eq!(reconnect_obs.launcher_updates, 0);
    let fresh_after_reconnect = take_events(&mut rx);
    assert!(fresh_after_reconnect.window_states.is_empty());
    assert_eq!(fresh_after_reconnect.host_show_requests, 0);
    assert_eq!(
        fresh.launcher_update_snapshot(),
        first,
        "独立重连不消费原窗口的快照"
    );
    assert_eq!(fresh.window_state(), initial_window);
    assert!(
        fresh.start_update_restart().is_none(),
        "重连/再次 GET 不重新触发重启或第二实例动作"
    );
    assert_eq!(
        fs::read(&state_path).expect("重连后读取 state.json"),
        state_bytes
    );
}

/// 回归：无任何历史事务的普通冷启动仍走原有关闭询问/重复聚焦，不被更新专用入口劫持。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ordinary_cold_start_keeps_prompt_flow_and_shows_no_stale_update_result() {
    let _lock = ENV_LOCK.lock().await;
    let dir = TestDir::new("cr31-ordinary-cold-start");
    let config_path = dir.join("config.json");
    save_config(&config_path, &config_for(false)).expect("保存普通冷启动配置");
    let inner = Inner::new(config_path, config_for(false), free_port(), None);
    let mut rx = inner.events.subscribe();
    let initial = inner.window_state();
    assert_eq!(initial.visibility, WindowVisibility::Visible);
    assert_eq!(initial.close_prompt, None);
    assert_eq!(initial.exit_guard, None);
    let snapshot = inner.launcher_update_snapshot();
    assert_eq!(snapshot.result, None, "普通冷启动不得显示上轮/伪造更新结果");
    assert!(snapshot.progress.is_none());
    assert!(snapshot.warning.is_none(), "{:?}", snapshot.warning);
    assert!(snapshot.blocked_reason.is_none());
    assert_eq!(inner.launcher_update_snapshot(), snapshot);
    assert_eq!(inner.lifecycle.phase(), LifecyclePhase::Normal);
    assert!(inner.lifecycle.update_commit_view().is_none());
    assert!(inner.start_update_restart().is_none());
    assert!(inner.update_restart_report().is_none());
    let cold_events = take_events(&mut rx);
    assert_eq!(cold_events.lagged, 0);
    assert!(cold_events.window_states.is_empty());
    assert_eq!(cold_events.host_show_requests, 0);
    assert_eq!(cold_events.launcher_updates, 0);

    let prompt_id = match inner.request_main_close(MainCloseAction::Ask) {
        MainCloseOutcome::Prompt {
            prompt_id,
            created: true,
        } => prompt_id,
        other => panic!("普通冷启动 Ask 仍应创建关闭询问，实际：{other:?}"),
    };
    assert_eq!(inner.lifecycle.phase(), LifecyclePhase::ClosePrompt);
    assert_eq!(
        inner
            .window_state()
            .close_prompt
            .as_ref()
            .map(|p| p.id.as_str()),
        Some(prompt_id.as_str())
    );
    let while_prompt = inner.launcher_update_snapshot();
    assert!(while_prompt.result.is_none());
    assert!(while_prompt.progress.is_none());
    // 既有行为：普通关闭询问期间更新入口明确报告 lifecycle 阻塞，而不是被更新重启夺走。
    assert_eq!(
        while_prompt
            .blocked_reason
            .as_ref()
            .map(|b| b.kind.as_str()),
        Some("lifecycle"),
        "{:?}",
        while_prompt.blocked_reason
    );
    let prompt_events = take_events(&mut rx);
    assert_eq!(
        prompt_events.host_show_requests, 0,
        "首次询问沿用原行为，不额外聚焦"
    );
    assert!(prompt_events.window_states.iter().any(|state| {
        state
            .close_prompt
            .as_ref()
            .is_some_and(|p| p.id == prompt_id)
    }));
    match inner.request_main_close(MainCloseAction::Ask) {
        MainCloseOutcome::Prompt {
            prompt_id: repeated,
            created: false,
        } => assert_eq!(repeated, prompt_id),
        other => panic!("重复 Ask 应复用同一关闭询问，实际：{other:?}"),
    }
    let focus_events = take_events(&mut rx);
    assert_eq!(
        focus_events.host_show_requests, 1,
        "重复询问的既有显式聚焦请求保持不变"
    );
    assert!(
        focus_events.window_states.is_empty(),
        "复用询问不改变窗口状态"
    );
    assert_eq!(inner.window_state().visibility, WindowVisibility::Visible);
    assert!(
        inner.start_update_restart().is_none(),
        "普通询问完全没有专用更新重启"
    );
    assert!(inner.lifecycle.update_commit_view().is_none());
    assert_eq!(inner.launcher_update_snapshot().result, None);
    assert_eq!(
        inner.launcher_update_snapshot().blocked_reason,
        while_prompt.blocked_reason
    );
}

/// 多个旧退出入口/调用者并发争抢同一轮：每个都拿到同一未完成 receiver，只有一次 host cleanup 与一次完成迁移。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_restart_callers_share_receiver_without_missing_or_duplicate_cleanup() {
    let _lock = ENV_LOCK.lock().await;
    let dir = TestDir::new("cr31-concurrent-restart-callers");
    let mut env = EnvRestore { saved: Vec::new() };
    baseline_env(&mut env, &dir);
    let (install, _completion) = ControlledInstall::new();
    let (inner, _default_cleanup) = make_inner(&dir, true, install);
    let (pid, script_pid, _group) = start_fake_dsh(&inner, &dir);
    let transaction_id = start_handoff_update(&inner);
    let mut rx = inner.events.subscribe();
    commit_fake(&inner, &transaction_id).await;
    let stable = inner.window_state();
    assert_eq!(
        inner.request_main_close(MainCloseAction::Ask),
        MainCloseOutcome::Exit(ExitAdmission::UpdateRestart { coalesced: false })
    );
    let baseline_events = take_events(&mut rx);
    assert_dedicated_window_events(&baseline_events, &stable, "并发认领前的退出请求");

    let entered = Latch::new();
    let release = Latch::new();
    let cleanup_count = Arc::new(AtomicUsize::new(0));
    let counted = cleanup_count.clone();
    let entered_cleanup = entered.clone();
    let release_cleanup = release.clone();
    inner.set_exit_host_cleanup(move || {
        counted.fetch_add(1, Ordering::SeqCst);
        entered_cleanup.open();
        release_cleanup.wait();
        Ok(())
    });
    let mut handles = Vec::new();
    for _ in 0..24 {
        let caller = inner.clone();
        handles.push(tokio::spawn(async move { caller.start_update_restart() }));
    }
    wait_latch(&entered, "并发用例：首个驱动者的 cleanup 未开始").await;
    let joined = tokio::time::timeout(Duration::from_secs(10), async {
        let mut results = Vec::new();
        for handle in handles {
            results.push(handle.await);
        }
        results
    })
    .await;
    let pending_before_release: Vec<bool> = match &joined {
        Ok(results) => results
            .iter()
            .map(|result| match result {
                Ok(Some(receiver)) => receiver.borrow().is_none(),
                _ => false,
            })
            .collect(),
        Err(_) => Vec::new(),
    };
    let all_some = joined
        .as_ref()
        .is_ok_and(|results| results.iter().all(|r| matches!(r, Ok(Some(_)))));
    // 无论断言是否失败都释放 cleanup 闸门，避免阻塞 worker 影响测试收尾。
    release.open();
    assert!(
        all_some,
        "24 个并发调用者必须全部拿到 receiver，不能有人看到 None/任务 panic：{:?}",
        pending_before_release
    );
    assert_eq!(pending_before_release.len(), 24);
    assert!(
        pending_before_release.iter().all(|pending| *pending),
        "cleanup 释放前共享通道尚无结果，不能有人误判为无重启/已结束"
    );
    assert_eq!(
        cleanup_count.load(Ordering::SeqCst),
        1,
        "并发认领只能执行一次 host cleanup"
    );
    let report = tokio::time::timeout(Duration::from_secs(15), inner.wait_update_restart())
        .await
        .expect("等待并发轮次完成超时")
        .expect("并发轮次应有结果");
    assert_eq!(report.transaction_id, transaction_id);
    assert!(report.is_success());
    assert_eq!(cleanup_count.load(Ordering::SeqCst), 1);
    assert_eq!(
        inner
            .lifecycle
            .update_commit_view()
            .expect("提交视图")
            .stage,
        UpdateCommitStage::RestartExited
    );
    assert_eq!(inner.lifecycle.phase(), LifecyclePhase::Normal);
    assert!(pid_alive(pid) && pid_alive(script_pid));
    assert_eq!(inner.window_state(), stable);
    let after = take_events(&mut rx);
    assert_dedicated_window_events(&after, &stable, "并发轮次完成后");
}
