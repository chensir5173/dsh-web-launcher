//! CR-30 提交/退出同锁线性化与专用 UpdateRestart 集成测试。
//!
//! 测试从真实的 Inner/UpdateService/LifecycleCoordinator 入口驱动；安装端口、写前准备、
//! 监督者 ack 可注入，真实监督者用例另行启动二进制核验事务 OS 锁。生产默认安装端口
//! 仍是 UnwiredInstall；这些 fake 端口不冒充真实安装。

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

use dsh_web_launcher::config::Config;
use dsh_web_launcher::lifecycle::{
    CloseAction, CloseOutcome, ExitAdmission, ExitSource, LifecyclePhase, MainCloseAction,
    MainCloseOutcome, UpdateCommitStage,
};
use dsh_web_launcher::process::{Inner, RunState};
#[cfg(any(target_os = "windows", target_os = "macos"))]
use dsh_web_launcher::retention::SystemObserver;
#[cfg(any(target_os = "windows", target_os = "macos"))]
use dsh_web_launcher::update::commit::LauncherSupervisor;
use dsh_web_launcher::update::commit::{
    PreparedCommit, SupervisorAck, UpdateCommitPreparation, UpdateCommitRequest,
    UpdateCommitSupervisor,
};
use dsh_web_launcher::update::model::{CandidateSnapshot, UpdateManifest, UpdatePackage};
#[cfg(any(target_os = "windows", target_os = "macos"))]
use dsh_web_launcher::update::platform;
use dsh_web_launcher::update::recovery;
use dsh_web_launcher::update::release::host_platform;
use dsh_web_launcher::update::restart;
use dsh_web_launcher::update::service::{
    InstallCancelFuture, InstallCompletion, InstallFuture, InstallOutcome, InstallRequest,
    UpdateInstall,
};
use dsh_web_launcher::update::store;
use dsh_web_launcher::update::transaction::{
    self as tx, LaunchContext, TransactionPath, TransactionPhase, TransactionSpec,
};
#[cfg(any(target_os = "windows", target_os = "macos"))]
use dsh_web_launcher::update::transaction::{TransactionLockRole, TransactionOutcome};
use support::*;
use tokio::sync::oneshot;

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
    write_candidate(&config_path);
    let inner = Inner::new(config_path, config_for(keep_dsh_on_exit), free_port(), None);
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

struct ControlledPrep {
    events: Events,
    gate: Option<Arc<Latch>>,
    entered: Option<Arc<Latch>>,
    fail_prepare: bool,
    fail_abort: bool,
    marker: Option<PathBuf>,
    real_tx_dir: Option<PathBuf>,
}
fn prep(events: &Events) -> ControlledPrep {
    ControlledPrep {
        events: Arc::clone(events),
        gate: None,
        entered: None,
        fail_prepare: false,
        fail_abort: false,
        marker: None,
        real_tx_dir: None,
    }
}
impl UpdateCommitPreparation for ControlledPrep {
    fn prepare(&self, request: &UpdateCommitRequest) -> Result<PreparedCommit, String> {
        record(&self.events, "prep:prepare:enter");
        if let Some(latch) = &self.entered {
            latch.open();
        }
        if let Some(gate) = &self.gate {
            gate.wait();
        }
        if let Some(marker) = &self.marker {
            fs::write(marker, b"prepared-marker").map_err(|e| format!("写准备标记失败：{e}"))?;
        }
        if self.fail_prepare {
            record(&self.events, "prep:prepare:fail");
            return Err("注入的写前准备失败".to_string());
        }
        if let Some(dir) = &self.real_tx_dir {
            tx::advance_transaction_phase(dir, TransactionPhase::CommitPending, None, None, None)
                .map_err(|e| format!("推进真实事务至 CommitPending 失败：{e}"))?;
        }
        record(&self.events, "prep:prepare:ok");
        let dir = self.real_tx_dir.clone().unwrap_or_else(|| {
            request
                .config_path
                .with_file_name(format!("{}-fake-tx", request.transaction_id))
        });
        PreparedCommit::new(
            request.transaction_id.clone(),
            request.target_version.clone(),
            dir,
        )
        .map_err(|e| format!("构造准备产物失败：{e}"))
    }
    fn abort(
        &self,
        request: &UpdateCommitRequest,
        prepared: Option<&PreparedCommit>,
        reason: &str,
    ) -> Result<(), String> {
        record(
            &self.events,
            if prepared.is_some() {
                "prep:abort:prepared"
            } else {
                "prep:abort:none"
            },
        );
        if self.fail_abort {
            return Err("注入的写前中止失败，准备标记保留待恢复".to_string());
        }
        if let Some(marker) = &self.marker {
            match fs::remove_file(marker) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(format!("清理准备标记失败：{e}")),
            }
        }
        if let Some(dir) = &self.real_tx_dir {
            recovery::abort_before_commit(&request.config_path, dir, reason).map(|_| ())?;
        }
        Ok(())
    }
}

struct ControlledSupervisor {
    events: Events,
    gate: Option<Arc<Latch>>,
    entered: Option<Arc<Latch>>,
    ack: bool,
}
fn supervisor(events: &Events) -> ControlledSupervisor {
    ControlledSupervisor {
        events: Arc::clone(events),
        gate: None,
        entered: None,
        ack: true,
    }
}
impl UpdateCommitSupervisor for ControlledSupervisor {
    fn launch_and_confirm(&self, _prepared: &PreparedCommit) -> Result<SupervisorAck, String> {
        record(&self.events, "supervisor:launch");
        if let Some(latch) = &self.entered {
            latch.open();
        }
        if let Some(gate) = &self.gate {
            gate.wait();
        }
        if !self.ack {
            record(&self.events, "supervisor:ack_failed");
            return Err("注入的监督者未确认持锁".to_string());
        }
        record(&self.events, "supervisor:ack");
        Ok(SupervisorAck {
            supervisor_id: "sup-test".to_string(),
            pid: 4242,
        })
    }
    fn commit_confirmed(&self, _prepared: &PreparedCommit) {
        record(&self.events, "supervisor:commit_confirmed");
    }
    fn abandon(&self, _prepared: &PreparedCommit) {
        record(&self.events, "supervisor:abandon");
    }
}

fn create_real_tx(dir: &TestDir, transaction_id: &str) -> PathBuf {
    let config_path = dir.join("config.json");
    let root = dir.join("install-root");
    let root_text = root.to_string_lossy().into_owned();
    let exe = root
        .join("dsh-web-launcher.exe")
        .to_string_lossy()
        .into_owned();
    let spec = TransactionSpec {
        transaction_id: Some(transaction_id.to_string()),
        version: TEST_VERSION.to_string(),
        install_root: root_text,
        managed_paths: vec![TransactionPath::new(
            exe.clone(),
            "unpacked/dsh-web-launcher.exe",
            "backup/dsh-web-launcher.exe",
        )],
        launch_context: LaunchContext {
            executable: exe,
            args: vec!["serve".to_string(), "--no-window".to_string()],
            config_path: config_path.to_string_lossy().into_owned(),
            platform: dsh_web_launcher::retention::current_platform().to_string(),
            current_version: "0.1.7".to_string(),
            pid: std::process::id(),
            started_at: "2026-12-28T09:00:00Z".to_string(),
        },
    };
    tx::begin_transaction(&config_path, &spec).expect("begin_transaction");
    let txdir = tx::transaction_dir(&config_path, transaction_id).expect("事务目录");
    for phase in [
        TransactionPhase::Downloading,
        TransactionPhase::Verifying,
        TransactionPhase::Unpacked,
        TransactionPhase::HandoffPrepared,
    ] {
        tx::advance_transaction_phase(&txdir, phase, None, None, None).expect("推进写前事务阶段");
    }
    txdir
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn exit_already_accepted_rejects_before_prepare_and_leaves_no_uncancellable_gate() {
    let _lock = ENV_LOCK.lock().await;
    let dir = TestDir::new("cr30-exit-first");
    let mut env = EnvRestore { saved: Vec::new() };
    baseline_env(&mut env, &dir);
    let (install, _completion) = ControlledInstall::new();
    let (inner, _cleanup) = make_inner(&dir, false, install);
    let transaction_id = start_handoff_update(&inner);
    let events: Events = Default::default();
    let preparation: Arc<dyn UpdateCommitPreparation> = Arc::new(prep(&events));
    let supervisor_port: Arc<dyn UpdateCommitSupervisor> = Arc::new(supervisor(&events));
    let guard_id = match inner.try_admit_exit(ExitSource::Tray) {
        ExitAdmission::GuardPending {
            guard_id,
            created: true,
        } => guard_id,
        other => panic!("应进入 GuardPending: {other:?}"),
    };
    let guard_view = inner.lifecycle.snapshot().exit_guard.expect("守卫视图");
    assert_eq!(
        guard_view.update_will_abort,
        Some(true),
        "准备开始前退出仍承诺中止更新"
    );
    assert!(guard_view.reason.expect("原因").contains("退出将中止"));
    for expected in [
        LifecyclePhase::GuardPending,
        LifecyclePhase::Finalizing,
        LifecyclePhase::Exited,
    ] {
        if expected == LifecyclePhase::Finalizing {
            inner.confirm_guard(&guard_id).expect("确认守卫");
        }
        if expected == LifecyclePhase::Exited {
            assert!(inner.mark_exited());
        }
        assert_eq!(inner.lifecycle.phase(), expected);
        let error = match inner
            .commit_prepared_update_with_ports(
                &transaction_id,
                TEST_VERSION,
                Arc::clone(&preparation),
                Arc::clone(&supervisor_port),
            )
            .await
        {
            Ok(_) => panic!("{expected:?}: 已先确认退出时不得提交"),
            Err(error) => error,
        };
        assert_eq!(
            error.code, "update_commit_exit_first",
            "{expected:?}: {error:?}"
        );
        assert!(
            inner.lifecycle.update_commit_view().is_none(),
            "拒绝时不应留下预备/不可取消标记"
        );
        assert_eq!(
            inner.lifecycle.phase(),
            expected,
            "拒绝提交不得改写退出阶段"
        );
        let update = inner.launcher_update_snapshot();
        assert!(update.result.is_none());
        assert!(
            update
                .progress
                .as_ref()
                .is_some_and(|p| p.cancellable && p.phase == "handoff-prepared")
        );
    }
    assert!(
        log(&events).is_empty(),
        "拒绝必须在 prepare/监督者启动前返回: {:?}",
        log(&events)
    );
    let persisted =
        tx::load_transaction(&dir.join("config.json").with_file_name("never-created")).err();
    assert!(
        persisted.is_some(),
        "测试不应有真实事务目录，fake 端口没有写持久提交意图"
    );
    assert!(
        inner.start_exit_finalization().is_none(),
        "Exited 不应再启动第二 finalization"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn exit_during_prepare_rolls_back_gate_and_keeps_normal_exit_semantics() {
    let _lock = ENV_LOCK.lock().await;
    let dir = TestDir::new("cr30-exit-prepare");
    let mut env = EnvRestore { saved: Vec::new() };
    baseline_env(&mut env, &dir);
    let (install, _completion) = ControlledInstall::new();
    let (inner, _cleanup) = make_inner(&dir, false, install);
    let transaction_id = start_handoff_update(&inner);
    let events: Events = Default::default();
    let entered = Latch::new();
    let gate = Latch::new();
    let mut behavior = prep(&events);
    behavior.entered = Some(Arc::clone(&entered));
    behavior.gate = Some(Arc::clone(&gate));
    let preparation: Arc<dyn UpdateCommitPreparation> = Arc::new(behavior);
    let supervisor_port: Arc<dyn UpdateCommitSupervisor> = Arc::new(supervisor(&events));
    let task_inner = Arc::clone(&inner);
    let task_tx = transaction_id.clone();
    let task = tokio::spawn(async move {
        task_inner
            .commit_prepared_update_with_ports(&task_tx, TEST_VERSION, preparation, supervisor_port)
            .await
    });
    wait_latch(&entered, "prepare entered").await;
    let awaiting = inner
        .lifecycle
        .update_commit_view()
        .expect("准备期间应有 AwaitingAck 登记");
    assert_eq!(awaiting.stage, UpdateCommitStage::AwaitingAck);
    assert!(!awaiting.is_committed(), "prepare 未完成不得宣称不可取消");
    assert!(
        inner
            .launcher_update_snapshot()
            .progress
            .is_some_and(|p| p.cancellable),
        "准备期退出仍可中止更新"
    );
    let guard_id = match inner.try_admit_exit(ExitSource::Menu) {
        ExitAdmission::GuardPending {
            guard_id,
            created: true,
        } => guard_id,
        other => panic!("应进入 GuardPending: {other:?}"),
    };
    assert_eq!(
        inner
            .lifecycle
            .snapshot()
            .exit_guard
            .expect("guard")
            .update_will_abort,
        Some(true)
    );
    gate.open();
    let error = task
        .await
        .expect("commit task join")
        .expect_err("退出先行，prepare 后必须拒绝发布");
    assert_eq!(error.code, "update_commit_exit_first", "{error:?}");
    let logs = log(&events);
    assert_eq!(
        logs.iter()
            .filter(|e| e.as_str() == "prep:prepare:ok")
            .count(),
        1,
        "{logs:?}"
    );
    assert!(
        logs.iter().any(|e| e == "prep:abort:prepared"),
        "prepare 已成功后必须回滚持久意图: {logs:?}"
    );
    assert!(
        !logs.iter().any(|e| e.starts_with("supervisor:launch")),
        "退出后不得再启动监督者: {logs:?}"
    );
    assert!(
        !logs.iter().any(|e| e.contains("commit_confirmed")),
        "{logs:?}"
    );
    assert!(
        inner.lifecycle.update_commit_view().is_none(),
        "失败不得留下永久不可取消标记"
    );
    assert_eq!(inner.lifecycle.phase(), LifecyclePhase::GuardPending);
    let update = inner.launcher_update_snapshot();
    assert!(update.result.is_none());
    assert!(
        update
            .progress
            .as_ref()
            .is_some_and(|p| p.cancellable && p.phase == "handoff-prepared"),
        "fake preparation abort 后服务内存仍可进入正常取消协议"
    );
    // 回滚预备态之后，同一退出请求仍按普通守卫处理，而不是 UpdateRestart。
    inner.cancel_guard(&guard_id).expect("取消原守卫");
    assert_eq!(inner.lifecycle.phase(), LifecyclePhase::Normal);
    assert!(matches!(
        inner.try_admit_exit(ExitSource::Signal),
        ExitAdmission::GuardPending { created: true, .. }
    ));
    assert_eq!(
        inner
            .lifecycle
            .snapshot()
            .exit_guard
            .expect("guard")
            .update_will_abort,
        Some(true)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn prepare_and_ack_failures_clear_gate_allow_normal_exit_and_retry() {
    let _lock = ENV_LOCK.lock().await;
    let dir = TestDir::new("cr30-prepare-ack-fail");
    let mut env = EnvRestore { saved: Vec::new() };
    baseline_env(&mut env, &dir);
    let (install, _completion) = ControlledInstall::new();
    let (inner, _cleanup) = make_inner(&dir, false, install);
    let transaction_id = start_handoff_update(&inner);
    let events: Events = Default::default();
    let marker = dir.join("prepared-marker");
    let mut failing_prepare = prep(&events);
    failing_prepare.fail_prepare = true;
    failing_prepare.marker = Some(marker.clone());
    let error = inner
        .commit_prepared_update_with_ports(
            &transaction_id,
            TEST_VERSION,
            Arc::new(failing_prepare),
            Arc::new(supervisor(&events)),
        )
        .await
        .expect_err("prepare 失败必须返回 Err");
    assert_eq!(error.code, "update_prepare_failed", "{error:?}");
    assert!(!marker.exists(), "abort 应清理失败的准备标记");
    assert!(
        inner.lifecycle.update_commit_view().is_none(),
        "prepare 失败必须清除预备态"
    );
    assert_eq!(inner.lifecycle.phase(), LifecyclePhase::Normal);
    assert!(
        inner
            .launcher_update_snapshot()
            .progress
            .as_ref()
            .is_some_and(|p| p.cancellable && p.phase == "handoff-prepared")
    );
    let guard = match inner.try_admit_exit(ExitSource::Tray) {
        ExitAdmission::GuardPending {
            guard_id,
            created: true,
        } => guard_id,
        other => panic!("退出应先正常守卫: {other:?}"),
    };
    inner.cancel_guard(&guard).expect("取消守卫");
    let mut denied = supervisor(&events);
    denied.ack = false;
    let error = inner
        .commit_prepared_update_with_ports(
            &transaction_id,
            TEST_VERSION,
            Arc::new(prep(&events)),
            Arc::new(denied),
        )
        .await
        .expect_err("监督者未确认必须返回 Err");
    assert_eq!(error.code, "update_supervisor_unacknowledged", "{error:?}");
    let logs = log(&events);
    let launched = position(&logs, "supervisor:launch");
    let failed = position(&logs, "supervisor:ack_failed");
    let abandoned = position(&logs, "supervisor:abandon");
    let aborted = position(&logs, "prep:abort:prepared");
    assert!(
        launched < failed && failed < abandoned && abandoned < aborted,
        "失败必须先放弃监督者，再清预备态/中止 prepare: {logs:?}"
    );
    assert!(
        inner.lifecycle.update_commit_view().is_none(),
        "未确认失败不得留永久不可取消标记"
    );
    assert_eq!(inner.lifecycle.phase(), LifecyclePhase::Normal);
    assert!(
        inner
            .launcher_update_snapshot()
            .progress
            .as_ref()
            .is_some_and(|p| p.cancellable && p.phase == "handoff-prepared")
    );
    let guard = match inner.try_admit_exit(ExitSource::Shortcut) {
        ExitAdmission::GuardPending {
            guard_id,
            created: true,
        } => guard_id,
        other => panic!("未确认失败后退出仍应正常守卫: {other:?}"),
    };
    inner.cancel_guard(&guard).expect("取消守卫");
    // 同一服务入口可重试成功，证明失败未留下永久闸门。
    let lease = inner
        .commit_prepared_update_with_ports(
            &transaction_id,
            TEST_VERSION,
            Arc::new(prep(&events)),
            Arc::new(supervisor(&events)),
        )
        .await
        .expect("失败清理后应允许同事务重试并成功发布");
    assert_eq!(lease.transaction_id(), transaction_id);
    assert_eq!(
        inner
            .lifecycle
            .update_commit_view()
            .expect("提交视图")
            .stage,
        UpdateCommitStage::Committed
    );
    assert!(
        inner
            .launcher_update_snapshot()
            .progress
            .is_some_and(|p| p.phase == "committing" && !p.cancellable)
    );
    let logs = log(&events);
    assert_eq!(
        logs.iter()
            .filter(|e| e.as_str() == "supervisor:commit_confirmed")
            .count(),
        1,
        "只有成功发布才移交驻留监督者: {logs:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rollback_failure_is_reported_not_disguised_and_gate_is_cleared() {
    let _lock = ENV_LOCK.lock().await;
    let dir = TestDir::new("cr30-rollback-fail");
    let mut env = EnvRestore { saved: Vec::new() };
    baseline_env(&mut env, &dir);
    let (install, _completion) = ControlledInstall::new();
    let (inner, _cleanup) = make_inner(&dir, false, install);
    let transaction_id = start_handoff_update(&inner);
    let events: Events = Default::default();
    let marker = dir.join("stuck-marker");
    let mut broken = prep(&events);
    broken.fail_prepare = true;
    broken.fail_abort = true;
    broken.marker = Some(marker.clone());
    let error = inner
        .commit_prepared_update_with_ports(
            &transaction_id,
            TEST_VERSION,
            Arc::new(broken),
            Arc::new(supervisor(&events)),
        )
        .await
        .expect_err("回滚失败时必须返回 Err，不能伪成功");
    assert_eq!(error.status, 500);
    assert_eq!(error.code, "update_rollback_failed", "{error:?}");
    assert!(
        error.message.contains("写前准备失败") && error.message.contains("写前中止失败"),
        "原始失败与回滚失败都应报告: {error:?}"
    );
    assert!(
        marker.exists(),
        "中止失败时持久准备标记保留，交由事务/recovery 处理"
    );
    assert!(
        inner.lifecycle.update_commit_view().is_none(),
        "内存预备态仍须清除，不留下永久不可取消闸门"
    );
    assert_eq!(inner.lifecycle.phase(), LifecyclePhase::Normal);
    let update = inner.launcher_update_snapshot();
    assert!(update.result.is_none(), "不得伪报成功或终态");
    assert!(
        update
            .progress
            .as_ref()
            .is_some_and(|p| p.cancellable && p.phase == "handoff-prepared")
    );
    assert!(matches!(
        inner.try_admit_exit(ExitSource::Tray),
        ExitAdmission::GuardPending { created: true, .. }
    ));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn committed_update_coalesces_all_exit_entries_runs_single_dedicated_restart_and_ignores_late_failure()
 {
    let _lock = ENV_LOCK.lock().await;
    let dir = TestDir::new("cr30-committed-restart");
    let mut env = EnvRestore { saved: Vec::new() };
    baseline_env(&mut env, &dir);
    let (install, completion) = ControlledInstall::new();
    let install_port: Arc<dyn UpdateInstall> = Arc::clone(&install) as Arc<dyn UpdateInstall>;
    let (inner, cleanup_count) = make_inner(&dir, false, install_port);
    let (dsh_pid, script_pid, _dsh_cleanup) = start_fake_dsh(&inner, &dir);
    let transaction_id = start_handoff_update(&inner);
    let prompt_id = match inner.request_main_close(MainCloseAction::Ask) {
        MainCloseOutcome::Prompt {
            prompt_id,
            created: true,
        } => prompt_id,
        other => panic!("应建立关闭弹框: {other:?}"),
    };
    assert_eq!(inner.lifecycle.phase(), LifecyclePhase::ClosePrompt);
    let events: Events = Default::default();
    let config_path = dir.join("config.json");
    let config_before = fs::read(&config_path).ok();
    let lease = inner
        .commit_prepared_update_with_ports(
            &transaction_id,
            TEST_VERSION,
            Arc::new(prep(&events)),
            Arc::new(supervisor(&events)),
        )
        .await
        .expect("正常提交应成功");
    assert_eq!(lease.transaction_id(), transaction_id);
    assert_eq!(
        inner
            .lifecycle
            .update_commit_view()
            .expect("提交视图")
            .stage,
        UpdateCommitStage::Committed
    );
    assert_eq!(
        inner.lifecycle.phase(),
        LifecyclePhase::Normal,
        "关闭弹框随提交发布失效，提交态与普通 Finalizing 正交"
    );
    let committing = inner.launcher_update_snapshot();
    assert!(committing.result.is_none());
    assert!(
        committing
            .progress
            .as_ref()
            .is_some_and(|p| p.phase == "committing" && !p.cancellable)
    );
    let after_commit_logs = log(&events);
    assert_eq!(
        after_commit_logs
            .iter()
            .filter(|e| e.as_str() == "supervisor:launch")
            .count(),
        1
    );
    assert_eq!(
        after_commit_logs
            .iter()
            .filter(|e| e.as_str() == "supervisor:commit_confirmed")
            .count(),
        1
    );
    assert!(!after_commit_logs.iter().any(|e| e == "supervisor:abandon"));
    // 已提交但尚无退出入口：不自起旧退出/重启。
    assert!(
        inner.start_update_restart().is_none(),
        "提交本身不能启动旧退出 UpdateRestart"
    );
    assert_eq!(cleanup_count.load(Ordering::SeqCst), 0);
    assert_eq!(inner.update_restart_report(), None);
    assert!(
        pid_alive(dsh_pid) && pid_alive(script_pid),
        "提交后未退出前 dsh 应仍存活"
    );
    // 迟到进度不能把已提交改回可取消；退出取消入口不得停更新或调用安装端口。
    let late_progress = inner
        .update_service()
        .update_install_progress(
            &transaction_id,
            "failed",
            "迟到的可取消进度",
            None,
            None,
            true,
        )
        .expect("已提交后的迟到进度只返回权威快照");
    assert!(
        late_progress
            .progress
            .as_ref()
            .is_some_and(|p| p.phase == "committing" && !p.cancellable)
    );
    let cancel_error = inner
        .update_service()
        .cancel_for_exit("不应发生")
        .await
        .expect_err("已提交不可取消");
    assert_eq!(
        cancel_error.code, "update_not_cancellable",
        "{cancel_error:?}"
    );
    let cancel_error = inner
        .update_service()
        .cancel_install_and_wait(&transaction_id, "不应发生")
        .await
        .expect_err("已提交不可取消");
    assert_eq!(
        cancel_error.code, "update_not_cancellable",
        "{cancel_error:?}"
    );
    assert_eq!(install.cancel_calls.load(Ordering::SeqCst), 0);
    // 安装端口迟到失败：finish_install 在 commit_gate 内发现已发布，必须不改提交态、不写终止结果。
    completion
        .send(InstallCompletion {
            outcome: InstallOutcome::Failed,
            phase: "failed".to_string(),
            message: "迟到的安装失败".to_string(),
        })
        .expect("发送迟到失败");
    wait_until(DEFAULT_WAIT, || {
        install.finished.load(Ordering::SeqCst) == 1
    });
    for _ in 0..20 {
        tokio::time::sleep(Duration::from_millis(10)).await;
        let snap = inner.launcher_update_snapshot();
        assert!(
            snap.result.is_none(),
            "迟到失败不得覆盖为已终止结果: {snap:?}"
        );
        assert!(
            snap.progress
                .as_ref()
                .is_some_and(|p| p.phase == "committing" && !p.cancellable),
            "迟到失败不得撤销提交态: {snap:?}"
        );
    }
    assert_eq!(
        inner
            .lifecycle
            .update_commit_view()
            .expect("提交视图")
            .stage,
        UpdateCommitStage::Committed
    );
    // 所有退出入口只合并到 UpdateRestart；不写退出配置、不取消更新、不停止/保留 dsh。
    let first = inner.try_admit_exit(ExitSource::Tray);
    assert_eq!(
        first,
        ExitAdmission::UpdateRestart { coalesced: false },
        "第一次旧退出只设置一次 restartCoalesced"
    );
    assert!(first.created());
    for source in [
        ExitSource::Tray,
        ExitSource::Menu,
        ExitSource::Shortcut,
        ExitSource::Signal,
        ExitSource::PolicyQuit,
        ExitSource::CloseDialog,
    ] {
        assert_eq!(
            inner.try_admit_exit(source),
            ExitAdmission::UpdateRestart { coalesced: true },
            "{source:?}"
        );
    }
    for action in [
        MainCloseAction::Quit,
        MainCloseAction::Minimize,
        MainCloseAction::Ask,
    ] {
        assert_eq!(
            inner.request_main_close(action),
            MainCloseOutcome::Exit(ExitAdmission::UpdateRestart { coalesced: true }),
            "{action:?}"
        );
    }
    assert_eq!(
        inner
            .close_response(&prompt_id, CloseAction::Quit, true)
            .expect("已提交时旧弹框响应也合并"),
        CloseOutcome::UpdateRestart { coalesced: true }
    );
    assert_eq!(
        inner
            .close_response("stale-prompt", CloseAction::Minimize, true)
            .expect("过期弹框 id 不能写入配置"),
        CloseOutcome::UpdateRestart { coalesced: true }
    );
    assert_eq!(
        fs::read(&config_path).ok(),
        config_before,
        "退出合并不得写用户 closeWindowAction/keepDshOnExit"
    );
    assert_eq!(
        inner.lifecycle.phase(),
        LifecyclePhase::Normal,
        "合并退出不得进入 GuardPending/Finalizing/Exited"
    );
    assert!(inner.lifecycle.snapshot().exit_guard.is_none());
    assert!(
        inner.start_exit_finalization().is_none(),
        "不得启动普通退出收尾/第二 finalization"
    );
    assert!(
        inner.update_restart_report().is_none(),
        "仅合并请求还不算完成重启"
    );
    assert!(
        pid_alive(dsh_pid) && pid_alive(script_pid),
        "旧退出合并不得停/杀或保留 dsh"
    );
    let after_exits = log(&events);
    assert_eq!(
        after_exits, after_commit_logs,
        "退出合并不应再启动监督者或取消更新: {after_exits:?}"
    );
    let committing_after_exits = inner.launcher_update_snapshot();
    assert!(
        committing_after_exits
            .progress
            .as_ref()
            .is_some_and(|p| p.phase == "committing" && !p.cancellable)
    );
    assert!(committing_after_exits.result.is_none());
    // 唯一专用驱动：多次/重入/完成后重复调用只消费一次宿主清理、只产生一轮结果。
    let mut receivers = Vec::new();
    for _ in 0..8 {
        receivers.push(
            inner
                .start_update_restart()
                .expect("已请求 UpdateRestart 应返回本轮结果通道"),
        );
    }
    let report = tokio::time::timeout(Duration::from_secs(8), inner.wait_update_restart())
        .await
        .expect("等待专用重启超时")
        .expect("应有专用重启结果");
    assert!(report.is_success(), "{report:?}");
    assert_eq!(report.transaction_id, transaction_id);
    assert_eq!(
        cleanup_count.load(Ordering::SeqCst),
        1,
        "宿主清理必须恰好一次"
    );
    assert_eq!(
        inner.lifecycle.update_commit_view().expect("视图").stage,
        UpdateCommitStage::RestartExited
    );
    assert_eq!(inner.lifecycle.phase(), LifecyclePhase::Normal);
    assert!(
        pid_alive(dsh_pid) && pid_alive(script_pid),
        "专用 UpdateRestart 不停止/不保留 dsh"
    );
    let same = inner
        .wait_update_restart()
        .await
        .expect("同一轮结果应可重复读取");
    assert_eq!(same, report);
    assert!(inner.start_update_restart().is_some());
    assert_eq!(
        inner
            .wait_update_restart()
            .await
            .expect("终态重入返回同轮结果"),
        report
    );
    assert_eq!(inner.update_restart_report(), Some(report.clone()));
    assert_eq!(
        cleanup_count.load(Ordering::SeqCst),
        1,
        "完成后的重复启动不得再次清理或重启"
    );
    let extra_cleanup = Arc::new(AtomicUsize::new(0));
    let extra = Arc::clone(&extra_cleanup);
    let refused = restart::perform_update_restart(&inner.lifecycle, &transaction_id, move || {
        extra.fetch_add(1, Ordering::SeqCst);
        Ok(())
    });
    assert!(!refused.is_success());
    assert_eq!(
        extra_cleanup.load(Ordering::SeqCst),
        0,
        "已结束的专用重启拒绝再次清理"
    );
    assert!(
        inner.start_exit_finalization().is_none(),
        "专用重启完成后也不得补跑普通退出收尾"
    );
    assert_eq!(
        inner.lifecycle.update_commit_view().expect("视图").stage,
        UpdateCommitStage::RestartExited
    );
    assert_eq!(
        log(&events),
        after_commit_logs,
        "一轮提交/重启只有一个监督者握手，未被重复退出再次启动: {:?}",
        log(&events)
    );
    let final_update = inner.launcher_update_snapshot();
    assert!(
        final_update
            .progress
            .as_ref()
            .is_some_and(|p| p.phase == "committing" && !p.cancellable),
        "提交态/结果不因旧退出被改写: {final_update:?}"
    );
    assert!(
        final_update.result.is_none(),
        "fake 监督者没有写持久成功终态，不得伪报安装完成"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dedicated_restart_host_cleanup_panic_returns_error_once_without_ordinary_finalize_or_fake_success()
 {
    let _lock = ENV_LOCK.lock().await;
    let dir = TestDir::new("cr30-restart-panic");
    let mut env = EnvRestore { saved: Vec::new() };
    baseline_env(&mut env, &dir);
    let (install, _completion) = ControlledInstall::new();
    let (inner, _cleanup) = make_inner(&dir, false, install);
    let transaction_id = start_handoff_update(&inner);
    let events: Events = Default::default();
    inner
        .commit_prepared_update_with_ports(
            &transaction_id,
            TEST_VERSION,
            Arc::new(prep(&events)),
            Arc::new(supervisor(&events)),
        )
        .await
        .expect("提交成功");
    let cleanup_attempts = Arc::new(AtomicUsize::new(0));
    let attempts = Arc::clone(&cleanup_attempts);
    inner.set_exit_host_cleanup(move || {
        attempts.fetch_add(1, Ordering::SeqCst);
        panic!("注入宿主清理异常");
    });
    assert_eq!(
        inner.try_admit_exit(ExitSource::Tray),
        ExitAdmission::UpdateRestart { coalesced: false }
    );
    assert!(inner.start_update_restart().is_some());
    let report = tokio::time::timeout(Duration::from_secs(5), inner.wait_update_restart())
        .await
        .expect("等待专用重启超时")
        .expect("应有失败结果");
    assert_eq!(report.transaction_id, transaction_id);
    let message = report.outcome.as_ref().expect_err("panic 必须如实报告失败");
    assert!(
        message.contains("宿主清理异常中止") && message.contains("未标记退出完成"),
        "{message}"
    );
    assert_eq!(cleanup_attempts.load(Ordering::SeqCst), 1);
    assert_eq!(
        inner.lifecycle.phase(),
        LifecyclePhase::Normal,
        "不得冒用普通 Exited/Finalizing"
    );
    let view = inner.lifecycle.update_commit_view().expect("提交视图");
    assert_eq!(
        view.stage,
        UpdateCommitStage::RestartRunning,
        "宿主清理未完成不得标记专用退出完成"
    );
    assert!(!inner.mark_exited());
    assert!(inner.start_exit_finalization().is_none());
    assert!(inner.start_update_restart().is_some());
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(5), inner.wait_update_restart())
            .await
            .expect("重读结果超时")
            .expect("应有结果"),
        report,
        "失败结果保留且不被伪成功覆盖"
    );
    assert_eq!(
        cleanup_attempts.load(Ordering::SeqCst),
        1,
        "清理发生 panic 后不得自动重跑"
    );
    let update = inner.launcher_update_snapshot();
    assert!(update.result.is_none(), "重启失败不得伪报更新完成");
    assert!(
        update
            .progress
            .as_ref()
            .is_some_and(|p| p.phase == "committing" && !p.cancellable)
    );
}

#[cfg(any(target_os = "windows", target_os = "macos"))]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn real_supervisor_os_lock_ack_publishes_commit_without_switching() {
    let _lock = ENV_LOCK.lock().await;
    let dir = TestDir::new("cr30-real-ack-success");
    let mut env = EnvRestore { saved: Vec::new() };
    baseline_env(&mut env, &dir);
    let (install, _completion) = ControlledInstall::new();
    let (inner, cleanup_count) = make_inner(&dir, false, install);
    let transaction_id = start_handoff_update(&inner);
    let txdir = create_real_tx(&dir, &transaction_id);
    let config_path = dir.join("config.json");
    let events: Events = Default::default();
    let mut preparation = prep(&events);
    preparation.real_tx_dir = Some(txdir.clone());
    let supervisor_port = Arc::new(
        LauncherSupervisor::new(
            env!("CARGO_BIN_EXE_dsh-web-launcher"),
            Duration::from_secs(20),
        )
        .expect("构造真实监督者端口"),
    );
    let lease = tokio::time::timeout(
        Duration::from_secs(30),
        inner.commit_prepared_update_with_ports(
            &transaction_id,
            TEST_VERSION,
            Arc::new(preparation),
            supervisor_port,
        ),
    )
    .await
    .expect("真实监督者 ack 超时")
    .expect("真实监督者持锁确认后应发布提交");
    assert_eq!(lease.transaction_id(), transaction_id);
    let view = inner.lifecycle.update_commit_view().expect("提交视图");
    assert_eq!(view.stage, UpdateCommitStage::Committed);
    assert_eq!(inner.lifecycle.phase(), LifecyclePhase::Normal);
    assert!(
        inner
            .launcher_update_snapshot()
            .progress
            .is_some_and(|p| p.phase == "committing" && !p.cancellable)
    );
    let real_state = tx::load_supervisor_state(&txdir)
        .expect("读取 supervisor.json")
        .expect("监督者状态存在");
    assert_eq!(real_state.status, tx::SupervisorStatus::Running);
    let real_record = real_state.supervisor.expect("监督者记录");
    assert_ne!(real_record.pid, std::process::id());
    let mut supervisor_cleanup = GroupCleanup::new(real_record.pid);
    // 测试收尾需停掉驻留监督者；否则测试主进程退出后它可能按协议尝试切换 fake 安装。
    let stopped = platform::request_supervisor_exit(real_record.pid);
    assert!(stopped, "应能向真实监督者发送测试清退请求");
    assert!(
        wait_until(Duration::from_secs(12), || {
            tx::inspect_transaction_lock(&txdir, &SystemObserver).is_ok_and(|status| !status.held)
        }),
        "真实监督者应已释放事务 OS 锁"
    );
    supervisor_cleanup.disarm();
    let status = tx::inspect_transaction_lock(&txdir, &SystemObserver).expect("读取事务锁状态");
    assert!(!status.held);
    let committed = tx::load_transaction(&txdir)
        .expect("读取事务")
        .state
        .expect("事务状态");
    assert_eq!(
        committed.phase,
        TransactionPhase::CommitPending,
        "持久提交意图已写入，切换仍由后续监督流程完成"
    );
    assert!(
        committed.result.is_none(),
        "fake 未切盘/健康检查，不得伪报安装成功或失败终态"
    );
    assert_eq!(
        cleanup_count.load(Ordering::SeqCst),
        0,
        "成功提交本身不执行旧退出清理"
    );
    assert!(
        inner.start_update_restart().is_none(),
        "无退出请求不自起重启"
    );
    assert_eq!(inner.launcher_update_snapshot().result, None);
    let receipt = recovery::abort_before_commit(
        &config_path,
        &txdir,
        "测试收尾：已停止真实监督者，中止未切换的 fake 事务",
    )
    .expect("清理 fake 真实事务");
    assert_eq!(receipt.status, recovery::RecoveryStatus::Aborted);
    assert_eq!(
        tx::load_transaction(&txdir)
            .expect("读事务")
            .state
            .expect("状态")
            .phase,
        TransactionPhase::Aborted
    );
}

#[cfg(any(target_os = "windows", target_os = "macos"))]
struct GatedRealSupervisor {
    inner: LauncherSupervisor,
    events: Events,
    entered: Arc<Latch>,
    release: Arc<Latch>,
}
#[cfg(any(target_os = "windows", target_os = "macos"))]
impl UpdateCommitSupervisor for GatedRealSupervisor {
    fn launch_and_confirm(&self, prepared: &PreparedCommit) -> Result<SupervisorAck, String> {
        record(&self.events, "supervisor:launch");
        let result = self.inner.launch_and_confirm(prepared);
        match &result {
            Ok(ack) => {
                record(&self.events, format!("supervisor:ack:{}", ack.pid));
                self.entered.open();
                self.release.wait();
                record(&self.events, "supervisor:release");
            }
            Err(error) => record(&self.events, format!("supervisor:ack_failed:{error}")),
        }
        result
    }
    fn commit_confirmed(&self, prepared: &PreparedCommit) {
        record(&self.events, "supervisor:commit_confirmed");
        self.inner.commit_confirmed(prepared);
    }
    fn abandon(&self, prepared: &PreparedCommit) {
        record(&self.events, "supervisor:abandon:begin");
        self.inner.abandon(prepared);
        record(&self.events, "supervisor:abandon:done");
    }
}
#[cfg(any(target_os = "windows", target_os = "macos"))]
struct RaceCleanup {
    release: Arc<Latch>,
    pid: Option<u32>,
}
#[cfg(any(target_os = "windows", target_os = "macos"))]
impl Drop for RaceCleanup {
    fn drop(&mut self) {
        self.release.open();
        if let Some(pid) = self.pid.take() {
            force_kill_pid(pid);
        }
    }
}

#[cfg(any(target_os = "windows", target_os = "macos"))]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn exit_during_real_supervisor_ack_waits_for_abandon_to_release_gate_then_completes_normal_exit()
 {
    let _lock = ENV_LOCK.lock().await;
    let dir = TestDir::new("cr30-real-ack-exit-race");
    let mut env = EnvRestore { saved: Vec::new() };
    baseline_env(&mut env, &dir);
    let (install, _completion) = ControlledInstall::new();
    let install_port: Arc<dyn UpdateInstall> = Arc::clone(&install) as Arc<dyn UpdateInstall>;
    let (inner, cleanup_count) = make_inner(&dir, false, install_port);
    let (dsh_pid, script_pid, _dsh_cleanup) = start_fake_dsh(&inner, &dir);
    let transaction_id = start_handoff_update(&inner);
    let txdir = create_real_tx(&dir, &transaction_id);
    let events: Events = Default::default();
    let entered = Latch::new();
    let release = Latch::new();
    let mut preparation = prep(&events);
    preparation.real_tx_dir = Some(txdir.clone());
    let preparation: Arc<dyn UpdateCommitPreparation> = Arc::new(preparation);
    let real = LauncherSupervisor::new(
        env!("CARGO_BIN_EXE_dsh-web-launcher"),
        Duration::from_secs(20),
    )
    .expect("真实监督者端口");
    let supervisor_port: Arc<dyn UpdateCommitSupervisor> = Arc::new(GatedRealSupervisor {
        inner: real,
        events: Arc::clone(&events),
        entered: Arc::clone(&entered),
        release: Arc::clone(&release),
    });
    let task_inner = Arc::clone(&inner);
    let task_tx = transaction_id.clone();
    let commit_task = tokio::spawn(async move {
        task_inner
            .commit_prepared_update_with_ports(&task_tx, TEST_VERSION, preparation, supervisor_port)
            .await
    });
    wait_latch(&entered, "真实监督者持锁确认").await;
    let real_state = tx::load_supervisor_state(&txdir)
        .expect("读监督者状态")
        .expect("状态存在");
    let real_pid = real_state.supervisor.as_ref().expect("监督者记录").pid;
    let mut cleanup_guard = RaceCleanup {
        release: Arc::clone(&release),
        pid: Some(real_pid),
    };
    assert_eq!(
        inner
            .lifecycle
            .update_commit_view()
            .expect("预备视图")
            .stage,
        UpdateCommitStage::AwaitingAck
    );
    let locked = tx::inspect_transaction_lock(&txdir, &SystemObserver).expect("读 OS 锁");
    assert!(
        locked.held,
        "ack 已发生：真实监督者必须正持有事务 OS 独占锁"
    );
    assert_eq!(locked.verification, tx::LockHolderVerification::Verified);
    let holder = locked.record.expect("锁记录");
    assert_eq!(holder.role, TransactionLockRole::Supervisor);
    assert_eq!(holder.pid, real_pid);
    assert_eq!(
        holder.supervisor_id.as_deref(),
        real_state
            .supervisor
            .as_ref()
            .map(|r| r.supervisor_id.as_str())
    );
    assert_eq!(
        tx::load_transaction(&txdir)
            .expect("读事务")
            .state
            .expect("状态")
            .phase,
        TransactionPhase::CommitPending
    );
    // ack 已到但提交尚未发布：退出仍可被确认，且更新仍诚实承诺可中止。
    let guard_id = match inner.try_admit_exit(ExitSource::Tray) {
        ExitAdmission::GuardPending {
            guard_id,
            created: true,
        } => guard_id,
        other => panic!("确认前退出应进入 GuardPending: {other:?}"),
    };
    let guard = inner.lifecycle.snapshot().exit_guard.expect("守卫");
    assert_eq!(
        guard.update_will_abort,
        Some(true),
        "未发布不可取消前不得误报不可取消"
    );
    let reason = guard.reason.expect("guard reason");
    assert!(reason.contains("退出将中止"), "{reason}");
    assert!(!reason.contains("保留"));
    inner.confirm_guard(&guard_id).expect("确认退出守卫");
    assert_eq!(inner.lifecycle.phase(), LifecyclePhase::Finalizing);
    let finalization = inner
        .start_exit_finalization()
        .expect("Finalizing 应启动普通收尾");
    // 给 finalizer 充分机会抢跑；它必须守在 AwaitingAck 台账前，不能先取消/停 dsh/宿主清理/退出。
    for _ in 0..15 {
        tokio::time::sleep(Duration::from_millis(10)).await;
        assert_eq!(inner.lifecycle.phase(), LifecyclePhase::Finalizing);
        assert_eq!(
            inner.lifecycle.update_commit_view().expect("view").stage,
            UpdateCommitStage::AwaitingAck
        );
        assert!(
            inner.exit_report().is_none(),
            "回滚完成前 finalizer 不得发退出结果"
        );
        assert_eq!(
            cleanup_count.load(Ordering::SeqCst),
            0,
            "回滚完成前不得消费宿主清理"
        );
        assert!(
            pid_alive(dsh_pid) && pid_alive(script_pid),
            "回滚完成前不得停/保留 dsh"
        );
        assert_eq!(
            install.cancel_calls.load(Ordering::SeqCst),
            0,
            "回滚完成前不得进入更新取消"
        );
        assert_eq!(
            tx::load_transaction(&txdir)
                .expect("读事务")
                .state
                .expect("状态")
                .phase,
            TransactionPhase::CommitPending,
            "finalizer 不得抢先中止真实监督者事务"
        );
        let still = tx::inspect_transaction_lock(&txdir, &SystemObserver).expect("读锁");
        assert!(still.held, "回滚确认前真实监督者必须仍被持有/受控");
    }
    // 释放监督者 ack 返回门：提交回锁看到 Finalizing 必须拒绝；先 abandon 真监督者并释放 OS 锁，再清预备态/中止事务。
    release.open();
    let error = tokio::time::timeout(Duration::from_secs(20), commit_task)
        .await
        .expect("等待提交任务收口超时")
        .expect("join")
        .expect_err("退出先确认后不得发布");
    assert_eq!(error.code, "update_commit_exit_first", "{error:?}");
    let logs = log(&events);
    let abandon_begin = position(&logs, "supervisor:abandon:begin");
    let abandon_done = position(&logs, "supervisor:abandon:done");
    let prep_abort = position(&logs, "prep:abort:prepared");
    let ack_pos = position(&logs, "supervisor:ack:");
    assert!(
        ack_pos < abandon_begin && abandon_begin < abandon_done && abandon_done < prep_abort,
        "必须真实 abandon 完成（杀并 wait 子进程）后才回滚/中止: {logs:?}"
    );
    assert!(
        !logs.iter().any(|e| e == "supervisor:commit_confirmed"),
        "失败不能移交驻留监督者: {logs:?}"
    );
    assert!(
        inner.lifecycle.update_commit_view().is_none(),
        "提交前失败不得留下永久不可取消标记"
    );
    let after_abandon = tx::inspect_transaction_lock(&txdir, &SystemObserver).expect("读锁");
    assert!(
        !after_abandon.held,
        "abandon 返回时真实监督者子进程应已被终止并回收、OS 锁已释放: {after_abandon:?}"
    );
    assert_eq!(
        tx::load_transaction(&txdir)
            .expect("读事务")
            .state
            .expect("状态")
            .phase,
        TransactionPhase::Aborted,
        "准备中止已写入持久事务"
    );
    cleanup_guard.pid = None; // 真实监督者已由 abandon 终止；勿在测试清退时误伤复用 PID。
    // 预备态清除后，同一退出继续普通收尾：取消 fake 更新、停止 dsh、宿主清理一次、Exited。
    let report = tokio::time::timeout(Duration::from_secs(15), async {
        let mut receiver = finalization;
        let value = receiver
            .wait_for(|v| v.is_some())
            .await
            .expect("finalization channel closed");
        value.clone().expect("report")
    })
    .await
    .expect("等待普通退出收尾超时");
    assert!(
        report.outcome.is_ok(),
        "回滚后普通退出应完成: {:?}",
        report.outcome
    );
    assert_eq!(inner.lifecycle.phase(), LifecyclePhase::Exited);
    assert_eq!(cleanup_count.load(Ordering::SeqCst), 1);
    assert_eq!(
        install.cancel_calls.load(Ordering::SeqCst),
        1,
        "普通退出应在回滚后取消可取消的 fake 安装尝试"
    );
    assert!(
        wait_until(Duration::from_secs(6), || !pid_alive(script_pid)
            && !pid_alive(dsh_pid)),
        "普通退出应停止 fake-dsh"
    );
    let persisted = tx::load_transaction(&txdir)
        .expect("读事务")
        .state
        .expect("事务状态");
    assert_eq!(persisted.phase, TransactionPhase::Aborted);
    assert_eq!(
        persisted.result.as_ref().expect("持久结果").outcome,
        TransactionOutcome::Aborted,
        "普通退出续用已有提交前中止结果，不覆盖成别的终态"
    );
    assert!(
        inner.start_update_restart().is_none(),
        "回滚后没有已提交更新，不得启动专用 UpdateRestart"
    );
    assert_eq!(inner.update_restart_report(), None);
    let update = inner.launcher_update_snapshot();
    assert!(
        update.progress.is_none(),
        "普通退出取消完成后不应仍标为 committing: {update:?}"
    );
    assert!(
        update.result.is_some(),
        "退出取消应由真实服务收口并留下结果: {update:?}"
    );
}
