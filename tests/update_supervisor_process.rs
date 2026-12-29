#![cfg(unix)]
#![allow(dead_code)]
//! CR-19：事务目录内独立监督者入口、复制件自足运行、分离启动与 OS 锁占用零副作用。
//!
//! 真实监督者主流程测试只在 macOS 跑（retention::SystemObserver 需 macOS/Windows 身份读取）；
//! 非 macOS 的 Unix 上入口/锁占用类测试仍可编译运行，身份依赖项显式跳过。

#[path = "support/mod.rs"]
mod support;

use dsh_web_launcher::retention::{SystemObserver, current_platform};
use dsh_web_launcher::update::platform;
use dsh_web_launcher::update::supervisor::{
    self, INTERNAL_SUPERVISOR_ENV, INTERNAL_SUPERVISOR_ID_ENV,
};
use dsh_web_launcher::update::transaction::{
    self as tx, LaunchContext, SupervisorStatus, TransactionLockRole, TransactionPath,
    TransactionPhase, TransactionSpec,
};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};
use support::{ChildGuard, SIGKILL, TestDir, pid_alive, send_signal, wait_until};

const LAUNCHER: &str = env!("CARGO_BIN_EXE_dsh-web-launcher");
const TX_ID: &str = "upd-cr19test0000000000000000000001";
const READY_TIMEOUT: Duration = Duration::from_secs(20);
const STOP_TIMEOUT: Duration = Duration::from_secs(10);

fn config_path(dir: &TestDir) -> PathBuf {
    dir.join("config.json")
}

fn tx_dir(dir: &TestDir) -> PathBuf {
    tx::transaction_dir(&config_path(dir), TX_ID).expect("事务目录")
}

fn install_root(dir: &TestDir) -> PathBuf {
    dir.join("install-root")
}

fn spec(dir: &TestDir) -> TransactionSpec {
    let root = install_root(dir);
    let root_text = root.to_string_lossy().into_owned();
    TransactionSpec {
        transaction_id: Some(TX_ID.to_string()),
        version: "0.2.0".to_string(),
        install_root: root_text.clone(),
        managed_paths: vec![TransactionPath::new(
            format!("{root_text}/dsh-web-launcher.exe"),
            "unpacked/dsh-web-launcher.exe",
            "backup/dsh-web-launcher.exe",
        )],
        launch_context: LaunchContext {
            executable: format!("{root_text}/dsh-web-launcher.exe"),
            args: vec!["serve".to_string(), "--no-window".to_string()],
            config_path: config_path(dir).to_string_lossy().into_owned(),
            platform: current_platform().to_string(),
            current_version: "0.1.7".to_string(),
            pid: std::process::id(),
            started_at: "2026-12-26T05:00:00Z".to_string(),
        },
    }
}

fn begin(dir: &TestDir) {
    tx::begin_transaction(&config_path(dir), &spec(dir)).expect("begin_transaction");
}

fn tree_snapshot(dir: &Path) -> Vec<(String, u8, Vec<u8>)> {
    fn walk(root: &Path, cur: &Path, out: &mut Vec<(String, u8, Vec<u8>)>) {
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
            let meta = fs::symlink_metadata(&path).expect("元数据");
            if meta.is_dir() {
                out.push((format!("{rel}/"), 0, Vec::new()));
                walk(root, &path, out);
            } else {
                out.push((
                    rel,
                    meta.permissions().mode() as u8,
                    fs::read(&path).expect("读文件"),
                ));
            }
        }
    }
    let mut out = Vec::new();
    walk(dir, dir, &mut out);
    out
}

/// 兜底清理非本进程亲子的监督者进程：SIGTERM 后等待退出，超时 SIGKILL。
fn stop_supervisor(pid: u32) {
    if !pid_alive(pid) {
        return;
    }
    platform::request_supervisor_exit(pid);
    if !wait_until(STOP_TIMEOUT, || !pid_alive(pid)) {
        send_signal(pid, SIGKILL);
        wait_until(STOP_TIMEOUT, || !pid_alive(pid));
    }
}

/// 清理本测试直接 spawn 的监督者子进程：先 SIGTERM 并回收（避免僵尸让 pid_alive 失真），超时强杀。
fn stop_supervisor_child(pid: u32, child: &mut std::process::Child) {
    let _ = stop_supervisor_child_status(pid, child);
}

fn stop_supervisor_child_status(pid: u32, child: &mut std::process::Child) -> bool {
    platform::request_supervisor_exit(pid);
    if child_wait_timeout(child, STOP_TIMEOUT).is_some() {
        return true;
    }
    let _ = child.kill();
    let _ = child.wait();
    false
}

fn child_wait_timeout(
    child: &mut std::process::Child,
    timeout: Duration,
) -> Option<std::process::ExitStatus> {
    let deadline = Instant::now() + timeout;
    loop {
        if let Ok(Some(status)) = child.try_wait() {
            return Some(status);
        }
        if Instant::now() >= deadline {
            return None;
        }
        thread::sleep(Duration::from_millis(20));
    }
}

fn wait_for_lock_released(dir: &Path) -> bool {
    wait_until(STOP_TIMEOUT, || {
        match tx::inspect_transaction_lock(dir, &SystemObserver) {
            Ok(status) => !status.held,
            Err(_) => false,
        }
    })
}

fn run_supervisor_once(tx_dir: &Path, supervisor_id: &str) -> std::process::Output {
    Command::new(LAUNCHER)
        .env(INTERNAL_SUPERVISOR_ENV, tx_dir)
        .env(INTERNAL_SUPERVISOR_ID_ENV, supervisor_id)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("运行监督者二进制")
}

#[test]
fn help_output_never_lists_internal_supervisor_role() {
    let output = Command::new(LAUNCHER)
        .arg("--help")
        .output()
        .expect("运行 --help");
    assert!(output.status.success(), "--help 应以 0 退出");
    let text = String::from_utf8_lossy(&output.stdout);
    assert!(
        !text.contains(INTERNAL_SUPERVISOR_ENV),
        "--help 不得暴露内部监督者环境变量"
    );
    assert!(
        !text.contains("supervisor"),
        "--help 不得出现 supervisor 内部角色：\n{text}"
    );
    assert!(!supervisor::is_internal_supervisor_invocation());
    assert!(
        supervisor::raw_supervisor_env().is_none()
            || !supervisor::is_internal_supervisor_invocation()
    );
}

#[test]
fn supervisor_acquires_lock_writes_state_log_and_copies_executable() {
    let temp = TestDir::new("cr19-supervisor-ready");
    begin(&temp);
    let dir = tx_dir(&temp);
    let mut launched =
        supervisor::spawn_supervisor_from(Path::new(LAUNCHER), &dir).expect("spawn supervisor");
    let record = match supervisor::wait_for_supervisor_running(&dir, READY_TIMEOUT) {
        Ok(record) => record,
        Err(err) => {
            stop_supervisor_child(launched.pid, &mut launched.child);
            panic!("监督者未就绪：{err}");
        }
    };
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        assert_eq!(record.pid, launched.pid);
        assert_eq!(record.supervisor_id, launched.supervisor_id);
        assert_eq!(record.transaction_id, TX_ID);
        assert!(record.identity.is_complete());
        let copied = PathBuf::from(&record.executable);
        assert!(copied.is_absolute());
        assert_eq!(
            copied.file_name().and_then(|n| n.to_str()),
            Some("supervisor-bin")
        );
        assert_eq!(copied.parent(), Some(dir.as_path()));
        assert!(copied.is_file(), "复制件应存在：{}", copied.display());
        let source_bytes = fs::read(LAUNCHER).expect("读源可执行文件");
        let copied_bytes = fs::read(&copied).expect("读复制件");
        assert_eq!(copied_bytes.len(), source_bytes.len());
        assert_eq!(copied_bytes, source_bytes, "复制件字节应与源一致");
        let mode = fs::metadata(&copied)
            .expect("复制件元数据")
            .permissions()
            .mode();
        assert_ne!(mode & 0o111, 0, "复制件应具有可执行位（mode={mode:o}）");
        let status = tx::inspect_transaction_lock(&dir, &SystemObserver).expect("inspect lock");
        assert!(status.held, "监督者应持有 OS 锁");
        let lock_record = status.record.expect("锁记录");
        assert_eq!(lock_record.role, TransactionLockRole::Supervisor);
        assert_eq!(lock_record.pid, launched.pid);
        assert_eq!(
            lock_record.supervisor_id.as_deref(),
            Some(launched.supervisor_id.as_str())
        );
        let state = tx::load_supervisor_state(&dir)
            .expect("读 supervisor.json")
            .expect("supervisor.json");
        assert_eq!(state.status, SupervisorStatus::Running);
        assert_eq!(
            state.supervisor.as_ref().map(|r| r.supervisor_id.as_str()),
            Some(launched.supervisor_id.as_str())
        );
        let log = fs::read_to_string(tx::supervisor_log_path(&dir)).expect("读 supervisor.log");
        assert!(log.contains("监督者就绪"), "日志含就绪标记：{log}");
        assert!(log.contains(&launched.supervisor_id));
        // 事务状态仍为 Created，监督者只写 supervisor.* 不动 state.json。
        let view = tx::load_transaction(&dir).expect("load tx");
        assert_eq!(
            view.state.as_ref().map(|s| s.phase),
            Some(TransactionPhase::Created)
        );
    }));
    // 优雅退出：发送 SIGTERM，等待进程退出并释放锁并记录 Exited。
    if let Err(payload) = result {
        stop_supervisor_child(launched.pid, &mut launched.child);
        std::panic::resume_unwind(payload);
    }
    let exited = stop_supervisor_child_status(launched.pid, &mut launched.child);
    assert!(exited, "监督者应响应 SIGTERM 退出");
    assert!(wait_for_lock_released(&dir), "监督者退出后应释放事务锁");
    let state = tx::load_supervisor_state(&dir)
        .expect("读 supervisor.json")
        .expect("supervisor.json");
    assert_eq!(state.status, SupervisorStatus::Exited);
    let log = fs::read_to_string(tx::supervisor_log_path(&dir)).expect("读 supervisor.log");
    assert!(log.contains("退出请求"), "日志应记录退出：{log}");
}

#[test]
fn second_supervisor_observes_held_lock_and_changes_nothing() {
    let temp = TestDir::new("cr19-supervisor-held");
    begin(&temp);
    let dir = tx_dir(&temp);
    let mut launched =
        supervisor::spawn_supervisor_from(Path::new(LAUNCHER), &dir).expect("spawn supervisor");
    if let Err(err) = supervisor::wait_for_supervisor_running(&dir, READY_TIMEOUT) {
        stop_supervisor_child(launched.pid, &mut launched.child);
        panic!("监督者未就绪：{err}");
    }
    let before = tree_snapshot(&dir);
    let output = run_supervisor_once(&dir, "sup-second00000000000000000000002");
    let code = output.status.code();
    let stderr = String::from_utf8_lossy(&output.stderr);
    let after = tree_snapshot(&dir);
    stop_supervisor_child(launched.pid, &mut launched.child);
    assert_eq!(code, Some(3), "被占用时应以退出码 3 返回：stderr={stderr}");
    assert!(
        stderr.contains("事务锁已被占用"),
        "stderr 应说明锁被占用：{stderr}"
    );
    assert_eq!(before, after, "被拒路径不得修改事务目录任何文件");
    assert!(wait_for_lock_released(&dir), "清理后应释放锁");
}

#[test]
fn copied_supervisor_runs_after_original_installation_removed() {
    let temp = TestDir::new("cr19-supervisor-copy");
    begin(&temp);
    let dir = tx_dir(&temp);
    let install = temp.join("install");
    fs::create_dir_all(&install).expect("创建临时安装目录");
    let original = install.join("dsh-web-launcher");
    fs::copy(LAUNCHER, &original).expect("复制原安装可执行文件");
    fs::set_permissions(&original, fs::Permissions::from_mode(0o755)).expect("设置可执行权限");
    let copied = supervisor::copy_supervisor_executable(&original, &dir).expect("复制监督者复制件");
    let original_digest = fs::read(&original).expect("读原始文件");
    assert_eq!(fs::read(&copied).expect("读复制件"), original_digest);
    fs::remove_dir_all(&install).expect("移走原安装");
    assert!(!original.exists());
    let executor =
        supervisor::copy_supervisor_executable(&copied, &dir).expect("以复制件为源再复制");
    let mut cmd = Command::new(&executor);
    cmd.env(INTERNAL_SUPERVISOR_ENV, &dir);
    cmd.env(
        INTERNAL_SUPERVISOR_ID_ENV,
        "sup-copy00000000000000000000000001",
    );
    let mut child = platform::spawn_detached_supervisor(&mut cmd).expect("从复制件启动监督者");
    let pid = child.id();
    let record = match supervisor::wait_for_supervisor_running(&dir, READY_TIMEOUT) {
        Ok(record) => record,
        Err(err) => {
            stop_supervisor_child(pid, &mut child);
            panic!("复制件监督者未就绪：{err}");
        }
    };
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        assert_eq!(record.pid, pid);
        assert_eq!(record.supervisor_id, "sup-copy00000000000000000000000001");
        assert_eq!(record.executable, executor.to_string_lossy());
        assert_eq!(fs::read(&executor).expect("读复制件"), original_digest);
    }));
    stop_supervisor_child(pid, &mut child);
    if let Err(payload) = result {
        std::panic::resume_unwind(payload);
    }
    assert!(wait_for_lock_released(&dir));
}

#[test]
fn supervisor_is_in_new_session_and_survives_parent_exit_and_sigkill() {
    for mode in ["exit", "sigkill"] {
        let label = format!("cr19-detach-{mode}");
        let sub = TestDir::new(&label);
        begin(&sub);
        let dir = tx_dir(&sub);
        let mut cmd = Command::new(std::env::current_exe().expect("当前测试可执行文件"));
        cmd.arg("supervisor_parent_helper")
            .arg("--exact")
            .arg("--ignored")
            .arg("--nocapture")
            .env("CR19_HELPER_MODE", mode)
            .env("CR19_HELPER_TX_DIR", &dir)
            .env("CR19_HELPER_LAUNCHER", LAUNCHER);
        let mut parent = ChildGuard::spawn(cmd, label);
        let line = parent
            .wait_for_stdout("HELPER_SUPERVISOR_PID=", Duration::from_secs(20))
            .unwrap_or_else(|| {
                panic!(
                    "父助手未输出监督者 PID：stdout={} stderr={}",
                    parent.stdout().text(),
                    parent.stderr().text()
                )
            });
        let sup_pid: u32 = line
            .split("HELPER_SUPERVISOR_PID=")
            .nth(1)
            .and_then(|v| v.trim().parse().ok())
            .expect("解析监督者 PID");
        let sid_line = parent
            .stdout()
            .lines()
            .into_iter()
            .find(|l| l.contains("HELPER_PARENT_SID="))
            .expect("父 SID 行");
        let parent_sid: u32 = sid_line
            .split("HELPER_PARENT_SID=")
            .nth(1)
            .and_then(|v| v.trim().parse().ok())
            .expect("解析父 SID");
        let record = match supervisor::wait_for_supervisor_running(&dir, READY_TIMEOUT) {
            Ok(record) => record,
            Err(err) => {
                parent.kill();
                parent.wait_timeout(STOP_TIMEOUT);
                stop_supervisor(sup_pid);
                panic!("监督者未就绪（{mode}）：{err}");
            }
        };
        let result = std::panic::catch_unwind(|| {
            assert_eq!(record.pid, sup_pid);
            let sup_sid = platform::process_session_id(sup_pid).expect("读取监督者 SID");
            let sup_pgid = platform::process_group_id(sup_pid).expect("读取监督者 PGID");
            assert_eq!(sup_sid, sup_pid, "监督者应为新 session leader");
            assert_eq!(sup_pgid, sup_pid, "监督者应为新进程组 leader");
            assert_ne!(sup_sid, parent_sid, "监督者 session 不得与父相同");
        });
        if mode == "exit" {
            let status = parent
                .wait_timeout(Duration::from_secs(10))
                .expect("父进程正常退出");
            assert!(status.success(), "父助手应正常退出");
        } else {
            parent.kill();
            parent.wait_timeout(Duration::from_secs(10));
        }
        if let Err(payload) = result {
            parent.kill();
            stop_supervisor(sup_pid);
            std::panic::resume_unwind(payload);
        }
        let survived = wait_until(Duration::from_secs(5), || pid_alive(sup_pid));
        if !survived {
            stop_supervisor(sup_pid);
            panic!("父进程 {mode} 后监督者不应退出");
        }
        let log_path = tx::supervisor_log_path(&dir);
        assert!(log_path.is_file(), "监督者日志应存在");
        // 监督者应仍持有 OS 锁。
        let lock = tx::inspect_transaction_lock(&dir, &SystemObserver).expect("inspect lock");
        assert!(lock.held, "父退出后监督者仍应持锁");
        stop_supervisor(sup_pid);
        assert!(wait_for_lock_released(&dir), "清理后锁应释放（{mode}）");
    }
}

#[test]
fn supervisor_rejects_invalid_environment_and_invalid_dir() {
    let temp = TestDir::new("cr19-supervisor-invalid");
    begin(&temp);
    let dir = tx_dir(&temp);
    // 相对路径或非法 ID 不触发内部角色。
    let output = Command::new(LAUNCHER)
        .env(INTERNAL_SUPERVISOR_ENV, "relative/path/upd-x")
        .arg("--help")
        .output()
        .expect("运行 --help");
    assert!(output.status.success(), "非法相对路径应按普通 CLI 处理");
    // 合法事务目录但给一个非法 supervisorId → 退出码 2 且零副作用。
    let before = tree_snapshot(&dir);
    let output = run_supervisor_once(&dir, "bad id!");
    let after = tree_snapshot(&dir);
    assert_eq!(output.status.code(), Some(2));
    assert_eq!(before, after);
}

/// 子进程 helper：以父进程身份拉起监督者后按模式正常退出或被测试强杀。
#[test]
#[ignore = "由 CR-19 父退出/被杀测试以子进程方式驱动（CR19_HELPER_MODE）"]
fn supervisor_parent_helper() {
    let Ok(mode) = std::env::var("CR19_HELPER_MODE") else {
        return;
    };
    let dir = PathBuf::from(std::env::var("CR19_HELPER_TX_DIR").expect("CR19_HELPER_TX_DIR"));
    let launcher =
        PathBuf::from(std::env::var("CR19_HELPER_LAUNCHER").expect("CR19_HELPER_LAUNCHER"));
    let parent_sid = platform::process_session_id(std::process::id()).unwrap_or(0);
    let launched = supervisor::spawn_supervisor_from(&launcher, &dir).expect("父助手拉起监督者");
    println!("HELPER_PARENT_SID={parent_sid}");
    println!("HELPER_SUPERVISOR_PID={}", launched.pid);
    println!("HELPER_SUPERVISOR_ID={}", launched.supervisor_id);
    let _ = std::io::Write::flush(&mut std::io::stdout());
    match mode.as_str() {
        "exit" => {
            // 立即正常退出。
            return;
        }
        "sigkill" => loop {
            thread::sleep(Duration::from_secs(60));
        },
        other => panic!("未知助手模式：{other}"),
    }
}
