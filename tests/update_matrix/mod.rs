//! CR-27 Windows 实跑矩阵夹具：真实 launcher、真实 Node dsh、真实 supervisor。
//! 不修改生产实现、不修改共享 support。更新交接记录由测试按生产 schema 落盘，
//! 不是旧实例实际发起更新后写出；成功/失败均由真实监督者启动和校验真实进程。
#![allow(dead_code)]

use crate::support::{self, ChildGuard, TestDir};
use dsh_web_launcher::config::{CloseWindowAction, Config, load_config, save_config_atomic};
use dsh_web_launcher::retention::{self, ProcessObserver, RetainedRecord, SystemObserver};
use dsh_web_launcher::update::{recovery, supervisor, transaction as tx};
use dsh_web_launcher::wintree::ProcessGuard;
use std::collections::BTreeSet;
use std::ffi::c_void;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_GENERIC_READ, FILE_SHARE_READ, OPEN_EXISTING,
};

const RELS: [&str; 3] = ["dsh-web-launcher.exe", "launcher-install.json", "README.md"];
const OLD_VERSION: &str = "0.1.6";
const TARGET_VERSION: &str = env!("CARGO_PKG_VERSION");
const WAIT: Duration = Duration::from_secs(45);

#[derive(Clone, Copy, Debug)]
pub enum DshState {
    Running,
    Stopped,
}
impl DshState {
    pub fn label(self) -> &'static str {
        match self {
            Self::Running => "Running",
            Self::Stopped => "Stopped",
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub enum Fault {
    Prepare,
    Replace,
    Health,
    Success,
}
impl Fault {
    pub fn label(self) -> &'static str {
        match self {
            Self::Prepare => "prepare-fail",
            Self::Replace => "replacement-fail",
            Self::Health => "health-fail",
            Self::Success => "success",
        }
    }
}

fn marker(version: &str) -> String {
    format!(
        "{{\"schemaVersion\":1,\"version\":\"{version}\",\"platform\":\"windows-x64\",\"arch\":\"x64\",\"entrypoint\":\"dsh-web-launcher.exe\",\"managed\":true}}"
    )
}

fn advance(dir: &Path, phase: tx::TransactionPhase) {
    tx::advance_transaction_phase(dir, phase, None, None, None)
        .unwrap_or_else(|e| panic!("advance {}: {e}", phase.as_str()));
}

fn api_status(port: u16) -> Option<serde_json::Value> {
    let reply = support::http_get("127.0.0.1", port, "/api/status").ok()?;
    if reply.status != 200 {
        return None;
    }
    serde_json::from_str(&reply.body).ok()
}

fn api_health(port: u16) -> Option<serde_json::Value> {
    let reply = support::http_get("127.0.0.1", port, "/api/health").ok()?;
    if reply.status != 200 {
        return None;
    }
    serde_json::from_str(&reply.body).ok()
}

fn wait_status(port: u16, expected: &str, timeout: Duration) -> serde_json::Value {
    let deadline = Instant::now() + timeout;
    let mut last = String::from("<no response>");
    loop {
        if let Some(v) = api_status(port) {
            if v["state"] == expected {
                return v;
            }
            last = v["state"].to_string();
        }
        if Instant::now() >= deadline {
            panic!("GET /api/status port={port}: 等待 state={expected} 超时，最后响应={last}");
        }
        std::thread::sleep(Duration::from_millis(30));
    }
}

fn read_jsonl(path: &Path) -> Vec<serde_json::Value> {
    fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect()
}

/// 仅测试事件日志中进程实际报告的 PID；用于统计而非控制。
fn started_dsh_pids(log: &Path) -> BTreeSet<u32> {
    read_jsonl(log)
        .into_iter()
        .filter(|e| e["event"] == "start")
        .filter_map(|e| e["pid"].as_u64().map(|p| p as u32))
        .collect()
}

fn wait_claim(txdir: &Path) -> u32 {
    let path = txdir.join("recovery-relaunch.claimed");
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Ok(text) = fs::read_to_string(&path) {
            if let Some(pid) = text
                .trim()
                .strip_prefix("pid=")
                .and_then(|s| s.parse::<u32>().ok())
            {
                return pid;
            }
            panic!("恢复启动凭据没有 PID（可能启动失败）：{}", text.trim());
        }
        if Instant::now() >= deadline {
            panic!("缺少恢复启动凭据 {}", path.display());
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn new_launcher_pid_from_log(txdir: &Path) -> Option<u32> {
    let log = fs::read_to_string(txdir.join("supervisor.log")).ok()?;
    log.lines().find_map(|line| {
        if !line.contains("首次启动健康检查通过") {
            return None;
        }
        let tail = line.split("pid=").nth(1)?;
        let digits: String = tail.chars().take_while(|c| c.is_ascii_digit()).collect();
        digits.parse().ok()
    })
}

fn wait_supervisor_terminal(txdir: &Path) -> tx::SupervisorState {
    let deadline = Instant::now() + WAIT;
    let mut last = String::from("<unreadable>");
    loop {
        if let Ok(Some(state)) = tx::load_supervisor_state(txdir) {
            if matches!(
                state.status,
                tx::SupervisorStatus::Exited | tx::SupervisorStatus::Failed
            ) {
                return state;
            }
            last = format!("{:?} {}", state.status, state.detail);
        }
        if Instant::now() >= deadline {
            panic!("等待真实监督者终态超时：{last}");
        }
        std::thread::sleep(Duration::from_millis(30));
    }
}

/// 阻止受管目标被 rename/delete 的句柄：允许备份阶段读取，但不允许删除/覆盖。
/// 只在本测试自己安装根的 README 上持有；若不允许读取会错误地把故障注入在 Backup 阶段。
/// （Windows 下 FILE_GENERIC_READ 自身不含 DELETE；共享读但不共享删除足够阻止移动目标。）
struct ExclusiveRead {
    handle: HANDLE,
}
impl ExclusiveRead {
    fn open(path: &Path) -> Self {
        use std::os::windows::ffi::OsStrExt;
        let mut wide: Vec<u16> = path.as_os_str().encode_wide().collect();
        wide.push(0);
        let handle = unsafe {
            CreateFileW(
                wide.as_ptr(),
                FILE_GENERIC_READ,
                FILE_SHARE_READ,
                std::ptr::null(),
                OPEN_EXISTING,
                FILE_ATTRIBUTE_NORMAL,
                std::ptr::null_mut::<c_void>(),
            )
        };
        assert!(
            handle != INVALID_HANDLE_VALUE && !handle.is_null(),
            "无法打开替换失败注入锁 {}（Win32 error {}）",
            path.display(),
            std::io::Error::last_os_error()
        );
        Self { handle }
    }
}
impl Drop for ExclusiveRead {
    fn drop(&mut self) {
        unsafe {
            CloseHandle(self.handle);
        }
    }
}

struct Case {
    temp: TestDir,
    guards: Vec<ProcessGuard>,
    old: Option<ChildGuard>,
    supervisor: Option<supervisor::SupervisorSpawn>,
    lock: Option<ExclusiveRead>,
    cleanup_errors: Vec<String>,
}

impl Case {
    fn new(label: &str) -> Self {
        let temp = TestDir::new(label);
        for dir in ["home", "appdata", "localappdata", "dsh-home"] {
            fs::create_dir_all(temp.join(dir)).expect("create isolated env dir");
        }
        Self {
            temp,
            guards: Vec::new(),
            old: None,
            supervisor: None,
            lock: None,
            cleanup_errors: Vec::new(),
        }
    }
    fn own(&mut self, pid: u32, subject: &str) -> u32 {
        match ProcessGuard::open(pid) {
            Ok(g) => {
                self.guards.push(g);
                pid
            }
            Err(e) => panic!("{subject}（PID {pid}）未被 OS 句柄归属：{e}"),
        }
    }
    fn isolated_command(&self, program: &Path) -> Command {
        let mut cmd = Command::new(program);
        cmd.env("HOME", self.temp.join("home"))
            .env("USERPROFILE", self.temp.join("home"))
            .env("APPDATA", self.temp.join("appdata"))
            .env("LOCALAPPDATA", self.temp.join("localappdata"))
            .env("DSH_HOME", self.temp.join("dsh-home"))
            .env_remove("DSH_LAUNCHER_CONFIG")
            .env_remove("DSH_LAUNCHER_API_PORT")
            .env_remove("DSH_LAUNCHER_INTERNAL_HEALTH_FD")
            .env_remove("DSH_LAUNCHER_INTERNAL_SUPERVISED_TX")
            .env_remove("DSH_LAUNCHER_INTERNAL_SUPERVISOR")
            .env_remove("DSH_LAUNCHER_INTERNAL_SUPERVISOR_ID")
            .env("FAKE_DSH_LOG", self.temp.join("dsh-events.jsonl"))
            .env("FAKE_DSH_PID_FILE", self.temp.join("dsh.pid"))
            .env("FAKE_DSH_APPEND_LOG", self.temp.join("dsh-stdout.log"))
            .env("FAKE_DSH_HEARTBEAT_MS", "0")
            .env("FAKE_DSH_READY_DELAY_MS", "20")
            .env("FAKE_DSH_NO_URL", "0")
            .env("FAKE_DSH_FAIL_START", "0")
            .env("FAKE_DSH_EXIT_AFTER_MS", "0")
            .env("FAKE_DSH_IGNORE_SIGNALS", "0")
            .env("FAKE_DSH_CHILD", "0");
        cmd
    }
    fn cleanup(&mut self) -> Vec<String> {
        if self.lock.take().is_some() { /* 仅释放本测试句柄 */ }
        // 先按已核验句柄停树；即使一个失败也尝试其余所有归属句柄。
        for guard in self.guards.drain(..).rev() {
            if let Err(e) = guard.terminate_tree("CR27 自建进程") {
                self.cleanup_errors.push(e);
            }
        }
        if let Some(old) = self.old.as_mut() {
            old.kill();
            if old.wait_timeout(Duration::from_secs(8)).is_none() {
                self.cleanup_errors
                    .push(format!("旧 launcher PID {} 未能回收", old.pid()));
            }
        }
        self.old = None;
        if let Some(mut s) = self.supervisor.take() {
            let _ = s.child.kill();
            if s.child.wait().is_err() { /* 可能已被进程守卫终止；尝试仅等待其句柄 */
            }
        }
        self.cleanup_errors.clone()
    }
}
impl Drop for Case {
    fn drop(&mut self) {
        let errors = self.cleanup();
        for e in errors {
            eprintln!("CR27 cleanup error: {e}");
        }
    }
}

/// 返回一次用例的可审计实跑事实（不包含任何 stdout 或临时 token）。
#[derive(Debug)]
struct Evidence {
    phase: String,
    outcome: String,
    dsh_pid: Option<u32>,
    dsh_start_events: usize,
    recovered_pid: Option<u32>,
    new_launcher_pid: Option<u32>,
}

pub fn run_case(keep: bool, state: DshState, fault: Fault) {
    let label = format!(
        "cr27-keep{}-{}-{}",
        keep,
        state.label().to_ascii_lowercase(),
        fault.label()
    );
    let mut c = Case::new(&label);
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        execute(&mut c, keep, state, fault)
    }));
    let cleanup = c.cleanup();
    let cleanup_ok = cleanup.is_empty();
    match (outcome, cleanup_ok) {
        (Ok(ev), true) => println!(
            "CR27 PASS keep={keep} dsh={} fault={} phase={} outcome={} dshStarts={} recoveredPid={:?} newPid={:?} dshPid={:?} cleanup=verified",
            state.label(),
            fault.label(),
            ev.phase,
            ev.outcome,
            ev.dsh_start_events,
            ev.recovered_pid,
            ev.new_launcher_pid,
            ev.dsh_pid
        ),
        (Ok(_), false) => panic!(
            "CR27 FAIL keep={keep} dsh={} fault={}: 断言完成但自建进程清理未确认：{}",
            state.label(),
            fault.label(),
            cleanup.join(" ; ")
        ),
        (Err(payload), _) => {
            let msg = payload
                .downcast_ref::<String>()
                .cloned()
                .or_else(|| payload.downcast_ref::<&str>().map(|s| s.to_string()))
                .unwrap_or_else(|| "non-string panic".to_string());
            panic!(
                "CR27 FAIL keep={keep} dsh={} fault={}: {} [cleanup={}]",
                state.label(),
                fault.label(),
                msg,
                if cleanup_ok {
                    "verified".to_string()
                } else {
                    cleanup.join(" ; ")
                }
            );
        }
    }
}

fn execute(c: &mut Case, keep: bool, state: DshState, fault: Fault) -> Evidence {
    let temp = c.temp.path().to_path_buf();
    let config_path = temp.join("config.json");
    let install_root = temp.join("install-root");
    fs::create_dir_all(&install_root).expect("create install root");
    let launcher = PathBuf::from(env!("CARGO_BIN_EXE_dsh-web-launcher"));
    let old_exe = fs::read(&launcher).expect("read compiled launcher");
    assert_eq!(
        TARGET_VERSION, "0.1.8",
        "矩阵标称版本漂移，须核对 Cargo 版本与旧 marker"
    );
    assert_ne!(OLD_VERSION, TARGET_VERSION);
    let mut new_exe = old_exe.clone();
    // 有效 PE 的 overlay 字节：真实可执行且与旧安装件字节可区分，便于验证滚回/提交。
    new_exe.extend_from_slice(b"CR27_MATRIX_NEW_ARTIFACT_ONLY\n");
    let old_readme = b"old managed README\n";
    fs::write(install_root.join(RELS[0]), &old_exe).expect("write old launcher");
    fs::write(install_root.join(RELS[1]), marker(OLD_VERSION)).expect("write old marker");
    fs::write(install_root.join(RELS[2]), old_readme).expect("write old readme");
    fs::write(install_root.join("user-note.txt"), b"not managed\n")
        .expect("write unmanaged sentinel");

    let api_port = support::free_port();
    let dsh_port = support::free_port();
    let dsh_entry = support::fake_dsh_entry();
    let cfg = Config {
        profile: "web".to_string(),
        dsh_path: Some(dsh_entry.to_string_lossy().into_owned()),
        port: Some(dsh_port as i64),
        auto_start: matches!(state, DshState::Running),
        open_window_on_launch: false,
        no_open: true,
        keep_dsh_on_exit: keep,
        close_window_action: CloseWindowAction::Quit,
        auto_check_launcher_updates: false,
        log_buffer_size: 200,
        ..Default::default()
    };
    save_config_atomic(&config_path, &cfg).expect("save isolated config");
    let saved = load_config(&config_path).expect("reload initial config");
    assert_eq!(saved.keep_dsh_on_exit, keep, "keepDshOnExit 生效字段");
    assert_eq!(
        saved.close_window_action,
        CloseWindowAction::Quit,
        "closeWindowAction 必须是显式非默认值"
    );
    let config_bytes = fs::read(&config_path).expect("read baseline config bytes");

    let run_args: Vec<String> = vec![
        "serve".to_string(),
        "--config".to_string(),
        config_path.to_string_lossy().into_owned(),
        "--api-port".to_string(),
        api_port.to_string(),
        "--no-window".to_string(),
    ];
    let old_program = install_root.join(RELS[0]);
    let mut old_cmd = c.isolated_command(&old_program);
    old_cmd.args(&run_args);
    let old = ChildGuard::spawn(old_cmd, "cr27-real-old-launcher");
    let old_pid = c.own(old.pid(), "旧 launcher");
    c.old = Some(old);
    let old_status = wait_status(
        api_port,
        if matches!(state, DshState::Running) {
            "running"
        } else {
            "stopped"
        },
        Duration::from_secs(25),
    );
    // Windows 入口是 fake-dsh.cmd：launcher 跟踪并交接的是 cmd 包装器 PID，真正的 dsh 是它启动的
    // Node 子进程（fake-dsh 自报 PID）。两者都必须由本测试持 OS 句柄，不能用一个 PID 偷换概念。
    let mut tracked_dsh_pid = None;
    let dsh_pid = match state {
        DshState::Running => {
            let file_pid = fs::read_to_string(temp.join("dsh.pid"))
                .expect("fake dsh pid file")
                .trim()
                .parse::<u32>()
                .expect("numeric fake pid");
            let tracked = old_status["pid"]
                .as_u64()
                .expect("running status 有受管进程 pid") as u32;
            c.own(tracked, "旧 launcher 受管的 cmd 包装器");
            let events = read_jsonl(&temp.join("dsh-events.jsonl"));
            let starts: Vec<_> = events.iter().filter(|e| e["event"] == "start").collect();
            assert_eq!(starts.len(), 1, "旧 launcher 只启动一个真实 dsh");
            assert_eq!(
                starts[0]["pid"].as_u64().map(|p| p as u32),
                Some(file_pid),
                "真实 dsh 自报 PID 与 start 事件一致"
            );
            assert_eq!(
                starts[0]["ppid"].as_u64().map(|p| p as u32),
                Some(tracked),
                "受管追踪 PID 是真实 dsh 的 OS 父包装器，而非猜配 PID"
            );
            assert_ne!(
                tracked, file_pid,
                "Windows cmd 包装器 PID 不等同 Node dsh 子进程 PID"
            );
            let wrapper = SystemObserver
                .observe(tracked)
                .expect("观察受管包装器身份")
                .executable;
            let dsh_exe = SystemObserver
                .observe(file_pid)
                .expect("观察真实 dsh 身份")
                .executable;
            assert!(
                wrapper.to_ascii_lowercase().ends_with("\\cmd.exe"),
                "status.pid 指向实际 cmd.exe 包装器：{wrapper}"
            );
            assert!(
                dsh_exe.to_ascii_lowercase().ends_with("\\node.exe"),
                "fake-dsh PID 文件指向实际 node.exe：{dsh_exe}"
            );
            c.own(file_pid, "旧 launcher 通过包装器管理的真实 Node dsh");
            assert!(support::pid_alive(tracked), "Running 初始受管包装器应存活");
            assert!(
                support::pid_alive(file_pid),
                "Running 初始真实 Node dsh 应存活"
            );
            tracked_dsh_pid = Some(tracked);
            Some(file_pid)
        }
        DshState::Stopped => {
            assert!(
                old_status["pid"].is_null(),
                "Stopped 初始无 dsh pid：{}",
                old_status["pid"]
            );
            assert!(
                !temp.join("dsh.pid").exists(),
                "Stopped 不应由 launcher 启动 dsh"
            );
            assert!(
                started_dsh_pids(&temp.join("dsh-events.jsonl")).is_empty(),
                "Stopped 无 dsh start 事件"
            );
            None
        }
    };
    let dsh_events = temp.join("dsh-events.jsonl");
    let assert_config_unchanged = || {
        assert_eq!(
            fs::read(&config_path).expect("read config after update"),
            config_bytes,
            "更新流程不得改写配置原始字节"
        );
        let now = load_config(&config_path).expect("reload config after update");
        assert_eq!(now.keep_dsh_on_exit, keep, "keepDshOnExit 不得漂移");
        assert_eq!(
            now.close_window_action,
            CloseWindowAction::Quit,
            "closeWindowAction 不得漂移"
        );
        for (name, same) in [
            ("profile", now.profile == saved.profile),
            ("dshPath", now.dsh_path == saved.dsh_path),
            ("port", now.port == saved.port),
            ("autoStart", now.auto_start == saved.auto_start),
            (
                "open",
                now.open_window_on_launch == saved.open_window_on_launch,
            ),
            ("windowMode", now.window_mode == saved.window_mode),
            ("noOpen", now.no_open == saved.no_open),
            (
                "autoCheck",
                now.auto_check_launcher_updates == saved.auto_check_launcher_updates,
            ),
        ] {
            assert!(same, "配置字段 {name} 在更新后发生变化");
        }
    };

    let label = format!(
        "cr27-keep{}-{}-{}",
        keep,
        state.label().to_ascii_lowercase(),
        fault.label()
    );
    let transaction_id = format!("upd-{label}-0001");
    let managed_paths = RELS
        .iter()
        .map(|rel| {
            tx::TransactionPath::new(
                install_root.join(rel).to_string_lossy().into_owned(),
                format!("unpacked/{rel}"),
                format!("backup/{rel}"),
            )
        })
        .collect();
    let spec = tx::TransactionSpec {
        transaction_id: Some(transaction_id.clone()),
        version: TARGET_VERSION.to_string(),
        install_root: install_root.to_string_lossy().into_owned(),
        managed_paths,
        launch_context: tx::LaunchContext {
            executable: old_program.to_string_lossy().into_owned(),
            args: run_args.clone(),
            config_path: config_path.to_string_lossy().into_owned(),
            platform: "windows-x64".to_string(),
            current_version: OLD_VERSION.to_string(),
            pid: old_pid,
            started_at: "2026-12-28T05:00:00Z".to_string(),
        },
    };
    tx::begin_transaction(&config_path, &spec)
        .expect("begin real transaction bound to isolated config");
    let txdir = tx::transaction_dir(&config_path, &transaction_id).expect("locate transaction dir");
    for phase in [
        tx::TransactionPhase::Downloading,
        tx::TransactionPhase::Verifying,
    ] {
        advance(&txdir, phase);
    }
    let new_marker = marker(TARGET_VERSION);
    for rel in RELS {
        let p = txdir.join("unpacked").join(rel);
        fs::create_dir_all(p.parent().unwrap()).expect("create unpacked dir");
        let bytes: &[u8] = if rel == RELS[0] {
            if matches!(fault, Fault::Health) {
                b"not-a-valid-win32-executable"
            } else {
                &new_exe
            }
        } else if rel == RELS[1] {
            new_marker.as_bytes()
        } else {
            b"new managed README\n"
        };
        fs::write(&p, bytes).expect("write staged artifact");
    }
    let mut record_written = false;
    if matches!(state, DshState::Running) && !matches!(fault, Fault::Prepare) {
        let pid = tracked_dsh_pid.expect("Running 受管进程 pid");
        let identity = SystemObserver.observe(pid).expect("OS 真实观察 dsh 身份");
        let runs = temp.join("runs");
        let mut logs: Vec<PathBuf> = fs::read_dir(&runs)
            .expect("read runs")
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| p.extension().and_then(|x| x.to_str()) == Some("log"))
            .collect();
        assert_eq!(logs.len(), 1, "真实旧 launcher 应只创建一个本次运行日志");
        let run_id = logs
            .pop()
            .unwrap()
            .file_stem()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let record: RetainedRecord = RetainedRecord::new_update_handoff(
            &config_path,
            &run_id,
            pid,
            identity,
            old_status["url"].as_str().expect("真实 running URL"),
            old_status["startedAt"].as_str().expect("startedAt"),
            &transaction_id,
            TARGET_VERSION,
        )
        .expect("生产 schema 更新交接记录");
        let record_path =
            retention::save_record(&config_path, &record).expect("落盘测试合成的更新交接记录");
        assert_eq!(record_path, temp.join("retained-dsh.json"));
        assert!(
            retention::load_record(&config_path)
                .expect("load record")
                .expect("record present")
                .is_update()
        );
        record_written = true;
    }

    if matches!(fault, Fault::Prepare) {
        assert!(
            retention::load_record(&config_path)
                .expect("load record")
                .is_none()
        );
        let receipt = recovery::abort_before_commit(
            &config_path,
            &txdir,
            "CR27 staged preparation failure before commit",
        )
        .expect("真实 recovery 准备中中止");
        let state_after = tx::load_transaction(&txdir)
            .expect("load aborted tx")
            .state
            .expect("terminal tx");
        assert_eq!(state_after.phase, tx::TransactionPhase::Aborted);
        assert_eq!(receipt.status, recovery::RecoveryStatus::Aborted);
        let result = state_after.result.expect("persisted aborted result");
        assert_eq!(result.outcome, tx::TransactionOutcome::Aborted);
        assert_ne!(result.outcome, tx::TransactionOutcome::Success);
        assert!(
            !result.message.contains("更新成功")
                || result.message.contains("不是更新成功")
                || result.message.contains("未提交"),
            "中止说明不能冒充成功：{}",
            result.message
        );
        assert!(
            retention::load_record(&config_path)
                .expect("load record")
                .is_none(),
            "准备失败不写假交接承诺"
        );
        assert!(
            !txdir.join("recovery-relaunch.claimed").exists(),
            "未提交中止不得恢复启动新实例"
        );
        assert!(
            support::pid_alive(old_pid),
            "准备失败旧 launcher 必须继续存活管理"
        );
        assert_eq!(fs::read(install_root.join(RELS[0])).unwrap(), old_exe);
        assert_eq!(
            fs::read(install_root.join(RELS[1])).unwrap(),
            marker(OLD_VERSION).as_bytes()
        );
        assert_eq!(fs::read(install_root.join(RELS[2])).unwrap(), old_readme);
        let live = wait_status(
            api_port,
            if matches!(state, DshState::Running) {
                "running"
            } else {
                "stopped"
            },
            Duration::from_secs(5),
        );
        assert_eq!(
            live["pid"].as_u64().map(|p| p as u32),
            tracked_dsh_pid,
            "中止后仍由原 launcher 管理同一个受管实例"
        );
        if let Some(pid) = dsh_pid {
            assert!(support::pid_alive(pid));
            assert_eq!(
                started_dsh_pids(&dsh_events),
                BTreeSet::from([pid]),
                "准备中止后仍恰好一个 dsh start"
            );
        } else {
            assert!(started_dsh_pids(&dsh_events).is_empty());
        }
        assert_config_unchanged();
        return Evidence {
            phase: state_after.phase.as_str().to_string(),
            outcome: result.outcome.as_str().to_string(),
            dsh_pid,
            dsh_start_events: started_dsh_pids(&dsh_events).len(),
            recovered_pid: None,
            new_launcher_pid: None,
        };
    }

    // 即将进入真实监督者的切换/首次启动窗口；此前旧实例已停，dsh 的存活须由 OS 身份与事件实证。
    let mut old = c.old.take().unwrap();
    old.kill();
    assert!(
        old.wait_timeout(Duration::from_secs(8)).is_some(),
        "模拟更新交接停止旧 launcher 后应能回收旧进程句柄"
    );
    assert!(!support::pid_alive(old_pid));
    if let Some(pid) = dsh_pid {
        assert!(
            support::pid_alive(pid),
            "旧 launcher 退出后 keep={keep} 仍须保留 dsh，更新切换靠交接而非普通退出开关"
        );
    }
    for phase in [
        tx::TransactionPhase::Unpacked,
        tx::TransactionPhase::HandoffPrepared,
        tx::TransactionPhase::CommitPending,
        tx::TransactionPhase::Switching,
    ] {
        advance(&txdir, phase);
    }
    if matches!(fault, Fault::Replace) {
        c.lock = Some(ExclusiveRead::open(&install_root.join(RELS[2])));
    }
    let mut sup_cmd = Command::new(&launcher);
    sup_cmd.stdout(Stdio::null()).stderr(Stdio::null());
    let launched = supervisor::spawn_supervisor_from(Path::new(&launcher), &txdir)
        .expect("spawn real supervisor process");
    let sup_pid = c.own(launched.pid, "真实 supervisor");
    c.supervisor = Some(launched);
    let terminal = wait_supervisor_terminal(&txdir);
    let deadline = Instant::now() + Duration::from_secs(10);
    while support::pid_alive(sup_pid) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(!support::pid_alive(sup_pid), "真实监督者写出终态后应退出");
    if let Some(mut s) = c.supervisor.take() {
        let status = s.child.wait().expect("reap real supervisor");
        assert_eq!(
            status.code(),
            Some(0),
            "监督者终态处理完成后退出码应为 0：{}",
            terminal.detail
        );
    }
    let persisted = tx::load_transaction(&txdir)
        .expect("reload terminal tx")
        .state
        .expect("terminal tx state");
    let result = persisted
        .result
        .clone()
        .expect("terminal transaction result persisted");
    let sup_log = fs::read_to_string(txdir.join("supervisor.log")).unwrap_or_default();
    let mut recovered_pid = None;
    let mut new_launcher_pid = None;

    match fault {
        Fault::Replace | Fault::Health => {
            assert_eq!(
                terminal.status,
                tx::SupervisorStatus::Exited,
                "失败路径监督者应走出恢复而非谎报提交：{}",
                terminal.detail
            );
            let (expected_phase, expected_outcome) = if matches!(fault, Fault::Replace) {
                (
                    tx::TransactionPhase::RolledBackSwitchFailed,
                    tx::TransactionOutcome::ReplacementFailedRolledBack,
                )
            } else {
                (
                    tx::TransactionPhase::RolledBackHealthFailed,
                    tx::TransactionOutcome::FirstStartFailedRolledBack,
                )
            };
            assert_eq!(
                persisted.phase, expected_phase,
                "失败阶段持久化为真实回滚终态"
            );
            assert_eq!(
                result.outcome, expected_outcome,
                "失败结果必须精确分类，不得伪报 success"
            );
            assert_ne!(result.outcome, tx::TransactionOutcome::Success);
            assert!(
                !result.message.contains("更新已提交") && !result.message.contains("更新成功；"),
                "回滚说明不能冒充提交成功：{}",
                result.message
            );
            assert!(
                terminal.detail.contains("不是更新成功"),
                "监督者终态必须明说不是更新成功：{}",
                terminal.detail
            );
            assert!(
                sup_log.contains("已恢复旧安装并启动旧版本"),
                "真实恢复日志应记录旧版启动"
            );
            assert_eq!(
                sup_log.matches("已恢复旧安装并启动旧版本").count(),
                1,
                "恢复旧版只能领取一次启动权"
            );
            // 释放本测试在 README 上的锁后仍应已恢复；锁只阻止该目标的替换。
            c.lock.take();
            let pid = wait_claim(&txdir);
            recovered_pid = Some(c.own(pid, "恢复启动的真实旧 launcher"));
            assert_ne!(pid, sup_pid, "恢复版不是监督者自身");
            assert_ne!(pid, old_pid, "恢复版必须是新启动的 OS 进程");
            assert_eq!(
                fs::read(install_root.join(RELS[0])).unwrap(),
                old_exe,
                "已切换过的可执行文件必须滚回复旧备份"
            );
            assert_eq!(
                fs::read(install_root.join(RELS[1])).unwrap(),
                marker(OLD_VERSION).as_bytes(),
                "已切换过的 marker 必须回滚"
            );
            assert_eq!(
                fs::read(install_root.join(RELS[2])).unwrap(),
                old_readme,
                "README 与未受管文件守恒"
            );
            assert_eq!(
                fs::read(install_root.join("user-note.txt")).unwrap(),
                b"not managed\n"
            );
            assert_eq!(
                fs::read(txdir.join("backup").join(RELS[0])).unwrap(),
                old_exe,
                "真实备份保留旧可执行件"
            );
            let served = wait_status(
                api_port,
                if matches!(state, DshState::Running) {
                    "running"
                } else {
                    "stopped"
                },
                Duration::from_secs(25),
            );
            assert!(support::pid_alive(pid), "恢复版应持续运行提供 API");
            assert_eq!(
                served["pid"].as_u64().map(|p| p as u32),
                tracked_dsh_pid,
                "恢复后的旧版必须管理原受管进程或保持 Stopped，不得另起实例"
            );
            if let Some(dpid) = dsh_pid {
                assert!(support::pid_alive(dpid), "恢复后保活的旧 dsh 仍活着");
                assert_eq!(
                    started_dsh_pids(&dsh_events),
                    BTreeSet::from([dpid]),
                    "失败回滚全程不多启/替换 dsh"
                );
            } else {
                assert!(served["pid"].is_null());
                assert!(
                    started_dsh_pids(&dsh_events).is_empty(),
                    "Stopped 回滚不得自动启动 dsh"
                );
                assert!(!temp.join("dsh.pid").exists());
            }
            assert_config_unchanged();
            assert!(record_written == matches!(state, DshState::Running));
            Evidence {
                phase: persisted.phase.as_str().to_string(),
                outcome: result.outcome.as_str().to_string(),
                dsh_pid,
                dsh_start_events: started_dsh_pids(&dsh_events).len(),
                recovered_pid,
                new_launcher_pid,
            }
        }
        Fault::Success => {
            assert_eq!(
                terminal.status,
                tx::SupervisorStatus::Exited,
                "健康提交后监督者应正常退出：{}",
                terminal.detail
            );
            assert_eq!(
                persisted.phase,
                tx::TransactionPhase::Committed,
                "成功必须真实持久化为 Committed"
            );
            assert_eq!(
                result.outcome,
                tx::TransactionOutcome::Success,
                "成功终态 outcome 精确为 Success"
            );
            assert!(
                sup_log.contains("首次启动健康检查通过"),
                "真实新实例必须通过首次启动健康报告和健康检查"
            );
            let pid = new_launcher_pid_from_log(&txdir)
                .expect("成功监督者日志应记录健康通过的真实新 launcher PID");
            assert_ne!(pid, sup_pid);
            assert_ne!(pid, old_pid);
            new_launcher_pid = Some(c.own(pid, "成功提交的真实新 launcher"));
            assert!(
                !txdir.join("recovery-relaunch.claimed").exists(),
                "成功路径不得回滚/启动恢复旧版"
            );
            assert!(
                !sup_log.contains("已恢复旧安装并启动旧版本"),
                "成功路径不能发生恢复旧版"
            );
            assert_eq!(
                fs::read(install_root.join(RELS[0])).unwrap(),
                new_exe,
                "签交后安装根必须保留可区分的新版字节（含合法 PE overlay）"
            );
            assert_ne!(fs::read(install_root.join(RELS[0])).unwrap(), old_exe);
            assert_eq!(
                fs::read(install_root.join(RELS[1])).unwrap(),
                marker(TARGET_VERSION).as_bytes()
            );
            assert_eq!(
                fs::read(install_root.join(RELS[2])).unwrap(),
                b"new managed README\n"
            );
            assert_eq!(
                fs::read(install_root.join("user-note.txt")).unwrap(),
                b"not managed\n"
            );
            assert_eq!(
                fs::read(txdir.join("backup").join(RELS[0])).unwrap(),
                old_exe,
                "提交后保留可校验旧备份"
            );
            let served = wait_status(
                api_port,
                if matches!(state, DshState::Running) {
                    "running"
                } else {
                    "stopped"
                },
                Duration::from_secs(25),
            );
            assert!(
                support::pid_alive(pid),
                "成功的新 launcher 应持续驻留提供 API"
            );
            let health = api_health(api_port).expect("新 launcher /api/health 应可读");
            assert_eq!(health["ok"], true, "新 launcher 健康接口必须自报 ok");
            assert_eq!(
                health["version"], TARGET_VERSION,
                "/api/health 自报 launcher 目标版本（/api/status.version 是受管 dsh 版本）"
            );
            assert_eq!(
                health["configPath"],
                config_path.to_string_lossy().as_ref(),
                "新 launcher 实际绑定同一个隔离配置"
            );
            assert_eq!(
                served["pid"].as_u64().map(|p| p as u32),
                tracked_dsh_pid,
                "成功接管原受管进程或保持 Stopped，PID 不漂移"
            );
            if let Some(dpid) = dsh_pid {
                assert!(
                    support::pid_alive(dpid),
                    "keep={keep} 成功切换后原 dsh 仍存活"
                );
                assert_eq!(
                    started_dsh_pids(&dsh_events),
                    BTreeSet::from([dpid]),
                    "成功接管不重启、不多启 dsh"
                );
            } else {
                assert!(served["pid"].is_null());
                assert!(
                    started_dsh_pids(&dsh_events).is_empty(),
                    "Stopped 成功安装不得启动 dsh"
                );
                assert!(!temp.join("dsh.pid").exists());
            }
            assert_config_unchanged();
            assert!(record_written == matches!(state, DshState::Running));
            Evidence {
                phase: persisted.phase.as_str().to_string(),
                outcome: result.outcome.as_str().to_string(),
                dsh_pid,
                dsh_start_events: started_dsh_pids(&dsh_events).len(),
                recovered_pid,
                new_launcher_pid,
            }
        }
        Fault::Prepare => unreachable!("准备失败在前面已闭合"),
    }
}
