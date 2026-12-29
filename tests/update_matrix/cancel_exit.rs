//! CR-27 取消与普通退出的真实生命周期回归（Windows）。
//!
//! 生产端口/入口：`Inner` 的真实状态机、生命周期准入与收尾、真实 fake-dsh（cmd 包装器 + Node 子进程）、
//! 真实配置序列化与保留记录落盘/加载。
//! 注入边界：`PendingPort` 只是可控的 `UpdateInstall` 内存端口替身（tokio future，不是进程/worker）；
//! 它用于证明取消必须等待端口确认清理后才能动真实 dsh。这里不经过原生窗口、HTTP 或真实安装进程。
//! 普通退出由 `try_admit_exit(ExitSource::Tray)` 驱动，不宣称覆盖 WM_CLOSE/真实 UI 或 Windows 控制台 Ctrl 信号。

use crate::support::{self, TestDir};
use dsh_web_launcher::config::{CloseWindowAction, Config, load_config, save_config_atomic};
use dsh_web_launcher::lifecycle::{ExitAdmission, ExitSource, LifecyclePhase};
use dsh_web_launcher::process::{ExitCompletion, ExitReport, Inner, RunState};
use dsh_web_launcher::retention::{
    self, ProcessObserver, RecordPurpose, RetainedRecord, SystemObserver,
};
use dsh_web_launcher::update::guard::EXIT_CANCEL_REASON;
use dsh_web_launcher::update::model::{CandidateSnapshot, UpdateManifest, UpdatePackage};
use dsh_web_launcher::update::release::host_platform;
use dsh_web_launcher::update::service::{
    InstallCancelFuture, InstallCompletion, InstallFuture, InstallOutcome, InstallRequest,
    UpdateInstall,
};
use dsh_web_launcher::update::store;
use dsh_web_launcher::wintree::ProcessGuard;
use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;
use tokio::sync::Semaphore;

const TEST_VERSION: &str = "99.0.0";
const REPORT_WAIT: Duration = Duration::from_secs(12);
static ENV_LOCK: LazyLock<tokio::sync::Mutex<()>> = LazyLock::new(|| tokio::sync::Mutex::new(()));

struct EnvRestore {
    saved: Vec<(&'static str, Option<std::ffi::OsString>)>,
}

impl EnvRestore {
    fn new() -> Self {
        Self { saved: Vec::new() }
    }
    fn set(&mut self, key: &'static str, value: impl AsRef<OsStr>) {
        let old = std::env::var_os(key);
        self.saved.push((key, old));
        // SAFETY: wrapper 的同步锁让本二进制测试串行；这里持有 ENV_LOCK，Drop 在退出锁前恢复所有值。
        unsafe { std::env::set_var(key, value) };
    }
}

impl Drop for EnvRestore {
    fn drop(&mut self) {
        for (key, old) in self.saved.drain(..).rev() {
            // SAFETY: 同上：仅在仍持有 ENV_LOCK 的回归测试内恢复环境。
            unsafe {
                match old {
                    Some(value) => std::env::set_var(key, value),
                    None => std::env::remove_var(key),
                }
            }
        }
    }
}

fn baseline_env(env: &mut EnvRestore, dir: &TestDir) {
    for (key, value) in [
        ("FAKE_DSH_CHILD", "0"),
        ("FAKE_DSH_CHILD_PID_FILE", ""),
        ("FAKE_DSH_CHILD_PORT", "0"),
        ("FAKE_DSH_CHILD_LOG", ""),
        ("FAKE_DSH_CHILD_HEARTBEAT_MS", "0"),
        ("FAKE_DSH_HEARTBEAT_MS", "0"),
        ("FAKE_DSH_APPEND_LOG", ""),
        ("FAKE_DSH_AFTER_EXIT_MS", "0"),
        ("FAKE_DSH_READY_DELAY_MS", "20"),
        ("FAKE_DSH_NO_URL", "0"),
        ("FAKE_DSH_FAIL_START", "0"),
        ("FAKE_DSH_FAIL_CODE", "7"),
        ("FAKE_DSH_EXIT_AFTER_MS", "0"),
        ("FAKE_DSH_IGNORE_SIGNALS", "0"),
    ] {
        env.set(key, value);
    }
    env.set("FAKE_DSH_LOG", dir.join("fake-events.jsonl"));
    env.set("FAKE_DSH_PID_FILE", dir.join("fake.pid"));
}

/// 只登记本回归亲自打开的 OS 句柄；清理只通过这些句柄终止自己的真实进程树。
#[derive(Default)]
struct OwnedProcesses {
    guards: Vec<(&'static str, ProcessGuard)>,
}

impl OwnedProcesses {
    fn own(&mut self, pid: u32, label: &'static str) {
        let guard = ProcessGuard::open(pid)
            .unwrap_or_else(|e| panic!("无法取得{label} PID {pid} 的归属句柄：{e}"));
        self.guards.push((label, guard));
    }
    fn cleanup_verified(&mut self) -> Vec<String> {
        let mut errors = Vec::new();
        for (label, guard) in self.guards.drain(..).rev() {
            if let Err(e) = guard.terminate_tree(label) {
                errors.push(e);
            }
            if support::pid_alive(guard.pid()) {
                errors.push(format!("{label} PID {} 在终止返回后仍存活", guard.pid()));
            }
        }
        errors
    }
}

impl Drop for OwnedProcesses {
    fn drop(&mut self) {
        // 断言失败时兜底清理；成功路径先清空 guards 并显式验证。
        for (label, guard) in self.guards.drain(..).rev() {
            if let Err(e) = guard.terminate_tree(label) {
                eprintln!("CR27 regression cleanup error: {e}");
            }
        }
    }
}

#[derive(Default)]
struct PortState {
    requests: usize,
    cancel_calls: Vec<(String, String)>,
    cleaned: bool,
}

/// 可控安装端口替身：只用于生命周期取消协议，tokio future 不拥有任何 OS 进程或真实安装 worker。
struct PendingPort {
    state: Arc<Mutex<PortState>>,
    gate: Arc<Semaphore>,
}

impl PendingPort {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            state: Arc::new(Mutex::new(PortState::default())),
            gate: Arc::new(Semaphore::new(0)),
        })
    }
    fn allow_cleanup(&self) {
        self.gate.add_permits(1);
    }
    fn requests(&self) -> usize {
        self.state.lock().unwrap().requests
    }
    fn cancel_calls(&self) -> Vec<(String, String)> {
        self.state.lock().unwrap().cancel_calls.clone()
    }
    fn cleaned(&self) -> bool {
        self.state.lock().unwrap().cleaned
    }
}

impl UpdateInstall for PendingPort {
    fn availability(&self) -> Result<(), String> {
        Ok(())
    }
    fn start(&self, request: InstallRequest) -> InstallFuture {
        let mut st = self.state.lock().unwrap();
        assert_eq!(st.requests, 0, "同一时间只允许一个受控安装请求");
        assert!(
            !request.transaction_id.is_empty(),
            "安装请求必须绑定真实事务 id"
        );
        st.requests = 1;
        // 模拟仍在途且未完成清理的安装；正常完成不应在取消回归中发生。
        Box::pin(std::future::pending::<InstallCompletion>())
    }
    fn cancel(&self, transaction_id: &str, reason: &str) -> InstallCancelFuture {
        let transaction_id = transaction_id.to_string();
        let reason = reason.to_string();
        let state = Arc::clone(&self.state);
        let gate = Arc::clone(&self.gate);
        Box::pin(async move {
            {
                let mut st = state.lock().unwrap();
                st.cancel_calls.push((transaction_id, reason));
            }
            // 门未放行时，端口不能声称已经完成清理；服务因此必须继续等待。
            let permit = gate
                .acquire()
                .await
                .map_err(|e| format!("受控安装端口清理门已关闭：{e}"))?;
            drop(permit);
            state.lock().unwrap().cleaned = true;
            Ok(())
        })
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
        published_at: "2026-12-25T09:00:00Z".to_string(),
        notes: "CR-27 取消与普通退出回归候选".to_string(),
        manifest,
        release_id: Some(42),
    };
    store::save_candidate(config_path, &candidate).expect("保存测试更新候选");
}

struct Fixture {
    inner: Arc<Inner>,
    install: Arc<PendingPort>,
    cleanup_called: Arc<AtomicBool>,
    config_path: PathBuf,
    saved: Config,
    raw: Vec<u8>,
}

fn fixture(dir: &TestDir, keep: bool) -> Fixture {
    let config_path = dir.join("config.json");
    let cfg = Config {
        auto_start: false,
        open_window_on_launch: false,
        log_buffer_size: 200,
        port: Some(support::free_port() as i64),
        dsh_path: Some(support::fake_dsh_entry().to_string_lossy().into_owned()),
        keep_dsh_on_exit: keep,
        // 非默认值专门证明更新/退出的运行路径不会误把用户配置归一到默认值。
        close_window_action: CloseWindowAction::Quit,
        ..Default::default()
    };
    save_config_atomic(&config_path, &cfg).expect("保存隔离的显式配置");
    let saved = load_config(&config_path).expect("重读显式配置");
    assert_eq!(saved, cfg, "真实落盘配置应与输入一致");
    assert_eq!(saved.close_window_action, CloseWindowAction::Quit);
    assert_eq!(saved.keep_dsh_on_exit, keep);
    let raw = fs::read(&config_path).expect("读取显式配置原始字节");
    write_candidate(&config_path);
    assert_eq!(
        fs::read(&config_path).expect("候选保存后读配置"),
        raw,
        "保存更新候选不得改写配置"
    );
    let inner = Inner::new(config_path.clone(), cfg, support::free_port(), None);
    let install = PendingPort::new();
    let dyn_port: Arc<dyn UpdateInstall> = install.clone();
    inner.update_service().configure_update_install(dyn_port);
    let cleanup_called = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&cleanup_called);
    inner.set_exit_host_cleanup(move || {
        flag.store(true, Ordering::SeqCst);
        Ok(())
    });
    Fixture {
        inner,
        install,
        cleanup_called,
        config_path,
        saved,
        raw,
    }
}

fn assert_config_unchanged(f: &Fixture, phase: &str) {
    assert_eq!(
        fs::read(&f.config_path).expect("读取配置"),
        f.raw,
        "{phase}: 配置原始字节不得被改写"
    );
    let now = load_config(&f.config_path).expect("重载配置");
    assert_eq!(now, f.saved, "{phase}: 所有配置字段应保持不变");
    assert_eq!(
        now.close_window_action,
        CloseWindowAction::Quit,
        "{phase}: closeWindowAction 不得漂移"
    );
    assert_eq!(
        now.keep_dsh_on_exit, f.saved.keep_dsh_on_exit,
        "{phase}: keepDshOnExit 不得漂移"
    );
}

fn start_fake_dsh(inner: &Arc<Inner>, dir: &TestDir, owned: &mut OwnedProcesses) -> (u32, u32) {
    let initial = inner.start_process().expect("启动测试自有的 fake-dsh");
    let tracked = initial.pid.expect("status 应报告受管 cmd 包装器 PID");
    owned.own(tracked, "受管 cmd 包装器");
    assert!(
        support::wait_until(support::DEFAULT_WAIT, || {
            let st = inner.status();
            st.state == RunState::Running && st.pid == Some(tracked) && st.url.is_some()
        }),
        "fake-dsh 未进入 Running：{:?}",
        inner.status()
    );
    let actual: u32 = fs::read_to_string(dir.join("fake.pid"))
        .expect("fake-dsh 应自写 PID 文件")
        .trim()
        .parse()
        .expect("fake-dsh PID 应为整数");
    owned.own(actual, "Node dsh 子进程");
    assert_ne!(
        tracked, actual,
        "cmd 包装器 PID 必须与真实 Node dsh PID 区分"
    );
    assert!(
        support::pid_alive(tracked) && support::pid_alive(actual),
        "启动后包装器与 Node 都应存活"
    );
    let starts = support::events_named(&dir.join("fake-events.jsonl"), "start");
    assert_eq!(starts.len(), 1, "一次启动只能有一个真实 dsh start 事件");
    assert_eq!(
        starts[0]["pid"].as_u64(),
        Some(actual as u64),
        "start.pid 是真实 Node dsh 自报 PID"
    );
    assert_eq!(
        starts[0]["ppid"].as_u64(),
        Some(tracked as u64),
        "start.ppid 是 OS 包装器/受管 PID"
    );
    let wrapper = SystemObserver
        .observe(tracked)
        .expect("观察受管包装器 OS 身份")
        .executable;
    let node = SystemObserver
        .observe(actual)
        .expect("观察 Node 子进程 OS 身份")
        .executable;
    assert!(
        wrapper.to_ascii_lowercase().ends_with("\\cmd.exe"),
        "受管身份应为 cmd.exe：{wrapper}"
    );
    assert!(
        node.to_ascii_lowercase().ends_with("\\node.exe"),
        "实际 dsh 身份应为 node.exe：{node}"
    );
    (tracked, actual)
}

fn begin_update(f: &Fixture) -> String {
    let snapshot = f
        .inner
        .start_launcher_update(TEST_VERSION, None)
        .expect("登记并启动受控更新");
    let transaction_id = snapshot
        .progress
        .expect("更新启动后应有进度")
        .transaction_id;
    f.inner
        .update_service()
        .update_install_progress(
            &transaction_id,
            "downloading",
            "等待受控安装端口",
            Some(10),
            Some(100),
            true,
        )
        .expect("更新在 downloading 阶段可取消");
    assert!(
        support::wait_until(support::DEFAULT_WAIT, || f.install.requests() == 1),
        "受控安装端口应恰好进入一次 start"
    );
    transaction_id
}

async fn wait_report(inner: &Arc<Inner>) -> ExitReport {
    tokio::time::timeout(REPORT_WAIT, inner.wait_exit_finalization())
        .await
        .expect("退出收尾不得无限等待")
        .expect("收尾应发布唯一报告")
}

async fn cancel_case(keep: bool) {
    let dir = TestDir::new(if keep {
        "cr27-cancel-keep-true"
    } else {
        "cr27-cancel-keep-false"
    });
    let mut env = EnvRestore::new();
    baseline_env(&mut env, &dir);
    let mut owned = OwnedProcesses::default();
    let f = fixture(&dir, keep);
    let (tracked, actual) = start_fake_dsh(&f.inner, &dir, &mut owned);
    let txid = begin_update(&f);
    assert_config_unchanged(&f, "更新在途");
    let guard_id = match f.inner.try_admit_exit(ExitSource::Tray) {
        ExitAdmission::GuardPending { guard_id, created } => {
            assert!(created, "活动更新首次退出应创建守卫");
            guard_id
        }
        other => panic!("活动更新应进入 GuardPending，实际 {other:?}"),
    };
    assert_eq!(f.inner.lifecycle.phase(), LifecyclePhase::GuardPending);
    f.inner
        .confirm_guard(&guard_id)
        .expect("确认一次性退出守卫");
    assert_eq!(f.inner.lifecycle.phase(), LifecyclePhase::Finalizing);
    let _rx = f
        .inner
        .start_exit_finalization()
        .expect("Finalizing 应启动唯一收尾");
    assert!(
        support::wait_until(support::DEFAULT_WAIT, || f.install.cancel_calls().len()
            == 1),
        "收尾应进入安装端口的提交前取消协议"
    );
    let calls = f.install.cancel_calls();
    assert_eq!(calls[0].0, txid, "取消请求必须携带同一事务 id");
    assert!(
        calls[0].1.contains(EXIT_CANCEL_REASON),
        "取消原因必须记录退出中止语义：{}",
        calls[0].1
    );
    assert!(calls[0].1.contains("downloading"));
    // 端口尚未确认清理：既不能停止/保真 dsh，也不能先写取消结果或报告已退出。
    assert!(!f.install.cleaned(), "清理门未放行前端口不得声称 cleaned");
    assert!(
        f.inner.exit_report().is_none(),
        "清理确认前不得发布退出报告"
    );
    assert!(
        !f.cleanup_called.load(Ordering::SeqCst),
        "清理确认前不得执行宿主清理"
    );
    assert_eq!(f.inner.status().state, RunState::Running);
    assert_eq!(f.inner.status().pid, Some(tracked));
    assert!(
        support::pid_alive(tracked) && support::pid_alive(actual),
        "取消清理确认前真实包装器与 Node dsh 都必须仍存活"
    );
    let mid = f.inner.launcher_update_snapshot();
    assert!(mid.progress.is_some(), "取消确认前不得释放活动更新");
    assert!(mid.result.is_none(), "取消确认前不得先落取消结果");
    assert_config_unchanged(&f, "等待取消清理确认");
    f.install.allow_cleanup();
    let report = wait_report(&f.inner).await;
    assert_eq!(f.inner.lifecycle.phase(), LifecyclePhase::Exited);
    assert!(
        f.cleanup_called.load(Ordering::SeqCst),
        "成功收尾后宿主清理应调用"
    );
    f.install
        .cleaned()
        .then_some(())
        .expect("取消确认后端口应已 cleaned");
    let snap = f.inner.launcher_update_snapshot();
    assert!(snap.progress.is_none(), "取消完成后应释放活动更新");
    let result = snap.result.expect("取消终态应留存");
    assert_eq!(result.transaction_id, txid);
    assert_eq!(result.version, TEST_VERSION);
    assert_eq!(result.outcome, InstallOutcome::Cancelled);
    // UpdateResultView.phase 是持久终态的规范名；被取消的具体阶段保留在 message。
    assert_eq!(
        result.phase, "cancelled",
        "取消终态 phase 应为规范名 cancelled"
    );
    assert!(
        result.message.contains(EXIT_CANCEL_REASON),
        "取消结果缺少退出中止原因：{}",
        result.message
    );
    assert!(
        result.message.contains("downloading"),
        "取消结果缺少阶段：{}",
        result.message
    );
    assert_eq!(
        f.inner.lifecycle.registry().len(),
        0,
        "取消后更新操作登记应解除"
    );
    assert_eq!(f.install.requests(), 1);
    assert_eq!(f.install.cancel_calls().len(), 1, "一次确认仅取消一次");
    if keep {
        let record = match &report.outcome {
            Ok(ExitCompletion::Retained {
                record,
                record_path,
            }) => {
                assert_eq!(
                    record_path,
                    &dir.join("retained-dsh.json"),
                    "真实保留记录路径固定在隔离配置目录"
                );
                record.clone()
            }
            other => panic!("keepDshOnExit=true 确认更新取消后应保留 dsh，实际 outcome={other:?}"),
        };
        assert_eq!(record.pid, tracked, "保留记录 PID 必须指向受管 cmd 包装器");
        assert_eq!(
            record.purpose,
            RecordPurpose::LegacyRetained,
            "普通退出只能写 legacy-retained 不能伪装更新交接"
        );
        assert_eq!(
            record.identity,
            SystemObserver.observe(tracked).expect("观察保活包装器"),
            "保留记录须与存活 OS 身份精确一致"
        );
        let persisted = retention::load_record(&f.config_path)
            .expect("加载保留记录")
            .expect("keep=true 应写入保留记录");
        assert_eq!(persisted, record, "落盘记录与退出报告一致");
        std::thread::sleep(Duration::from_millis(80));
        assert!(
            support::pid_alive(tracked) && support::pid_alive(actual),
            "keep=true 更新取消成功后原真实 dsh 树仍存活"
        );
        assert_eq!(f.inner.status().pid, Some(tracked));
    } else {
        match &report.outcome {
            Ok(ExitCompletion::Stopped { pid, state }) => {
                assert_eq!(*pid, Some(tracked), "Stopped 报告应指向受管包装器");
                assert_eq!(*state, RunState::Stopped);
            }
            other => panic!("keepDshOnExit=false 确认更新取消后应停止 dsh，实际 outcome={other:?}"),
        }
        assert!(
            support::wait_until(Duration::from_secs(5), || !support::pid_alive(tracked)
                && !support::pid_alive(actual)),
            "取消确认后真实包装器与 Node dsh 都应退出"
        );
        assert!(
            retention::load_record(&f.config_path)
                .expect("加载保留记录")
                .is_none(),
            "keep=false 不得留下保留承诺"
        );
    }
    assert_config_unchanged(&f, "取消收尾完成");
    let errors = owned.cleanup_verified();
    assert!(errors.is_empty(), "取消回归清理未确认：{errors:?}");
    eprintln!(
        "CR27 REGRESSION PASS cancel keep={keep} trackedPid={tracked} nodePid={actual} outcome={} cleanup=verified",
        if keep { "retained" } else { "stopped" }
    );
}

async fn ordinary_exit_case(keep: bool) {
    let dir = TestDir::new(if keep {
        "cr27-exit-keep-true"
    } else {
        "cr27-exit-keep-false"
    });
    let mut env = EnvRestore::new();
    baseline_env(&mut env, &dir);
    let mut owned = OwnedProcesses::default();
    let f = fixture(&dir, keep);
    let (tracked, actual) = start_fake_dsh(&f.inner, &dir, &mut owned);
    assert_config_unchanged(&f, "普通退出前");
    let admission = f.inner.try_admit_exit(ExitSource::Tray);
    assert_eq!(
        admission,
        ExitAdmission::Finalizing,
        "无活动更新时普通退出直接进入 Finalizing"
    );
    assert_eq!(f.inner.lifecycle.phase(), LifecyclePhase::Finalizing);
    let _rx = f
        .inner
        .start_exit_finalization()
        .expect("Finalizing 应启动普通退出收尾");
    let report = wait_report(&f.inner).await;
    assert_eq!(f.inner.lifecycle.phase(), LifecyclePhase::Exited);
    assert!(
        f.cleanup_called.load(Ordering::SeqCst),
        "普通退出完成后宿主清理应调用"
    );
    assert_eq!(
        f.inner.lifecycle.registry().len(),
        0,
        "普通退出后不应残留操作登记"
    );
    assert_eq!(f.install.requests(), 0, "无活动更新时普通退出不得发起安装");
    assert!(
        f.install.cancel_calls().is_empty(),
        "无活动更新时普通退出不应调用取消端口"
    );
    assert!(f.install.cleaned().eq(&false));
    let snap = f.inner.launcher_update_snapshot();
    assert!(
        snap.progress.is_none() && snap.result.is_none(),
        "普通退出不得伪造更新进度或结果"
    );
    if keep {
        let record: RetainedRecord = match &report.outcome {
            Ok(ExitCompletion::Retained {
                record,
                record_path,
            }) => {
                assert_eq!(
                    record_path,
                    &dir.join("retained-dsh.json"),
                    "普通退出保留记录应固定在隔离配置目录"
                );
                record.clone()
            }
            other => panic!("keepDshOnExit=true 普通退出应保留 live dsh，实际 outcome={other:?}"),
        };
        assert_eq!(record.pid, tracked, "保留记录 PID 指向受管 cmd 包装器");
        assert_eq!(record.purpose, RecordPurpose::LegacyRetained);
        assert_eq!(
            record.identity,
            SystemObserver.observe(tracked).expect("观察保活包装器"),
            "普通退出保留记录须匹配实际 OS 身份"
        );
        let persisted = retention::load_record(&f.config_path)
            .expect("加载保留记录")
            .expect("keep=true 普通退出应落保留记录");
        assert_eq!(persisted, record);
        std::thread::sleep(Duration::from_millis(80));
        assert!(
            support::pid_alive(tracked) && support::pid_alive(actual),
            "keep=true 普通退出后真实 dsh 树应持续存活"
        );
        assert_eq!(f.inner.status().state, RunState::Running);
        assert_eq!(f.inner.status().pid, Some(tracked));
    } else {
        match &report.outcome {
            Ok(ExitCompletion::Stopped { pid, state }) => {
                assert_eq!(*pid, Some(tracked));
                assert_eq!(*state, RunState::Stopped);
            }
            other => panic!("keepDshOnExit=false 普通退出应停止 dsh，实际 outcome={other:?}"),
        }
        assert!(
            support::wait_until(Duration::from_secs(5), || !support::pid_alive(tracked)
                && !support::pid_alive(actual)),
            "普通退出后真实包装器与 Node dsh 均应退出"
        );
        assert!(
            retention::load_record(&f.config_path)
                .expect("加载保留记录")
                .is_none(),
            "keep=false 普通退出不得写保留承诺"
        );
    }
    assert_config_unchanged(&f, "普通退出完成");
    let errors = owned.cleanup_verified();
    assert!(errors.is_empty(), "普通退出回归清理未确认：{errors:?}");
    eprintln!(
        "CR27 REGRESSION PASS ordinary-exit keep={keep} trackedPid={tracked} nodePid={actual} outcome={} cleanup=verified",
        if keep { "retained" } else { "stopped" }
    );
}

fn panic_text(payload: Box<dyn std::any::Any + Send>) -> String {
    payload
        .downcast_ref::<String>()
        .cloned()
        .or_else(|| payload.downcast_ref::<&str>().map(|s| s.to_string()))
        .unwrap_or_else(|| "non-string panic".to_string())
}

/// wrapper 在已取得同步锁后调用；每个场景独立运行时，catch_unwind 后立即丢弃运行时回收异步任务，再跑下一格。
pub fn run_regressions() {
    let mut failures = Vec::new();
    for keep in [false, true] {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("build regression runtime");
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            rt.block_on(async {
                let _env = ENV_LOCK.lock().await;
                cancel_case(keep).await;
            })
        }));
        drop(rt);
        if let Err(payload) = outcome {
            failures.push(format!("cancel keep={keep}: {}", panic_text(payload)));
        }
    }
    for keep in [false, true] {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("build regression runtime");
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            rt.block_on(async {
                let _env = ENV_LOCK.lock().await;
                ordinary_exit_case(keep).await;
            })
        }));
        drop(rt);
        if let Err(payload) = outcome {
            failures.push(format!(
                "ordinary-exit keep={keep}: {}",
                panic_text(payload)
            ));
        }
    }
    assert!(
        failures.is_empty(),
        "CR-27 取消/普通退出回归失败 {} 场景；未通过清单如下：\n{}",
        failures.len(),
        failures.join("\n")
    );
}
