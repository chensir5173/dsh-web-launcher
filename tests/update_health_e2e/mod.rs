//! CR-21 macOS e2e：真实监督者二进制 + 隔离事务目录 + 受监看新实例入口脚本。
//!
//! 覆盖正常健康提交/备份轮换/新版常驻，以及错误版本、错误挑战、错误事务/PID/
//! 实例编号、旧服务占端口、重复实例、提前退出、报告管道异常、报告校验失败、
//! 固定 60s 预算超时、旧进程仍存活不切换、切换校验失败不改安装根。

use super::support::{SIGKILL, TestDir, pid_alive, send_signal, wait_until};
use dsh_web_launcher::config::{Config, save_config_atomic};
use dsh_web_launcher::retention::SystemObserver;
use dsh_web_launcher::update::backup;
use dsh_web_launcher::update::platform;
use dsh_web_launcher::update::release;
use dsh_web_launcher::update::supervisor;
use dsh_web_launcher::update::transaction as tx;
use serde_json::json;
use std::fs;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::thread;
use std::time::{Duration, Instant};

const LAUNCHER: &str = env!("CARGO_BIN_EXE_dsh-web-launcher");
const ENTRY_REL: &str = "Contents/MacOS/dsh-web-launcher";
const OLD_VERSION: &str = "1.2.3";
const NEW_VERSION: &str = "1.2.4";
const WRONG_VERSION: &str = "9.9.9";
const OTHER_TX: &str = "upd-other0000000000000000000000000000";
const COMMIT_MESSAGE: &str = "首次启动健康检查通过，更新已提交";
const READY_TIMEOUT: Duration = Duration::from_secs(20);
const EXIT_TIMEOUT: Duration = Duration::from_secs(35);
const SLOW_TIMEOUT: Duration = Duration::from_secs(90);

const SCRIPT_TEMPLATE: &str = r#####"
#!/usr/bin/python3
import json
import os
import socket
import sys
import time

BEHAVIOR = "%BEHAVIOR%"
MARKER_DIR = "%MARKER_DIR%"
OLD_PORT = int("%OLD_PORT%")
DUP_PORT = int("%DUP_PORT%")
TARGET_VERSION = "1.2.4"
WRONG_VERSION = "9.9.9"
OTHER_TX = "upd-other0000000000000000000000000000"


def mark(name, value):
    with open(os.path.join(MARKER_DIR, name), "w", encoding="utf-8") as handle:
        handle.write(str(value))


def read_request(conn):
    data = b""
    while b"\r\n\r\n" not in data:
        chunk = conn.recv(4096)
        if not chunk:
            break
        data += chunk
    head = data.split(b"\r\n\r\n", 1)[0].decode("latin1")
    lines = head.split("\r\n")
    parts = lines[0].split(" ") if lines else []
    method = parts[0] if len(parts) > 0 else ""
    path = parts[1] if len(parts) > 1 else ""
    headers = {}
    for line in lines[1:]:
        if ":" in line:
            key, value = line.split(":", 1)
            headers[key.strip().lower()] = value.strip()
    return method, path, headers


def respond(conn, status, reason, payload):
    body = json.dumps(payload).encode("utf-8")
    head = (
        "HTTP/1.1 %d %s\r\n"
        "Content-Type: application/json\r\n"
        "Content-Length: %d\r\n"
        "Connection: close\r\n\r\n" % (status, reason, len(body))
    )
    conn.sendall(head.encode("latin1") + body)
    conn.close()


def main():
    tx = os.environ.get("DSH_LAUNCHER_INTERNAL_SUPERVISED_TX", "")
    fd_text = os.environ.get("DSH_LAUNCHER_INTERNAL_HEALTH_FD", "")
    os.makedirs(MARKER_DIR, exist_ok=True)
    mark("started.pid", os.getpid())
    mark("started.tx", tx)
    mark("started.fd", fd_text)
    if BEHAVIOR == "exit_early":
        sys.exit(7)
    if BEHAVIOR == "close_fd_exit":
        try:
            os.close(int(fd_text))
        except Exception:
            pass
        sys.exit(7)
    if BEHAVIOR == "close_fd_alive":
        try:
            os.close(int(fd_text))
        except Exception:
            pass
        time.sleep(120)
        return 0
    if BEHAVIOR == "wait_forever_no_report":
        time.sleep(120)
        return 0
    challenge = os.urandom(16).hex()
    mark("challenge", challenge)
    instance = "inst-" + os.urandom(6).hex()
    mark("instance", instance)
    server = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    server.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    server.bind(("127.0.0.1", 0))
    server.listen(8)
    port = server.getsockname()[1]
    mark("port", port)
    report = {
        "schemaVersion": 1,
        "port": port,
        "challenge": challenge,
        "transactionId": tx,
        "instanceId": instance,
        "pid": os.getpid(),
    }
    raw_line = json.dumps(report)
    if BEHAVIOR == "bad_report":
        raw_line = "{not json"
    elif BEHAVIOR == "report_not_object":
        raw_line = "[]"
    elif BEHAVIOR == "wrong_report_schema":
        report["schemaVersion"] = 2
        raw_line = json.dumps(report)
    elif BEHAVIOR == "wrong_report_tx":
        report["transactionId"] = OTHER_TX
        raw_line = json.dumps(report)
    elif BEHAVIOR == "wrong_report_pid":
        report["pid"] = os.getpid() + 1
        raw_line = json.dumps(report)
    elif BEHAVIOR == "bad_report_instance":
        report["instanceId"] = ""
        raw_line = json.dumps(report)
    elif BEHAVIOR == "old_service_port":
        report["port"] = OLD_PORT
        raw_line = json.dumps(report)
    elif BEHAVIOR == "dup_instance_port":
        report["port"] = DUP_PORT
        raw_line = json.dumps(report)
    with os.fdopen(int(fd_text), "w", encoding="utf-8") as handle:
        handle.write(raw_line + "\n")
        handle.flush()
    if BEHAVIOR == "no_health_response":
        held = []
        while True:
            conn, _ = server.accept()
            held.append(conn)
    served_challenge = "f" * 32 if BEHAVIOR == "wrong_challenge_report" else challenge
    while True:
        conn, _ = server.accept()
        try:
            method, path, headers = read_request(conn)
            got = headers.get("x-launcher-health-challenge", "")
            if got != served_challenge:
                respond(
                    conn,
                    403,
                    "Forbidden",
                    {"code": "challenge_rejected", "error": "健康挑战不匹配"},
                )
                continue
            if method == "POST" and path == "/api/health/commit":
                mark("commit", "committed")
                respond(conn, 200, "OK", {"ok": True})
                continue
            if method == "GET" and path == "/api/health":
                doc = {
                    "schemaVersion": 1,
                    "ok": True,
                    "version": WRONG_VERSION if BEHAVIOR == "wrong_health_version" else TARGET_VERSION,
                    "transactionId": OTHER_TX if BEHAVIOR == "wrong_health_tx" else tx,
                    "instanceId": "" if BEHAVIOR == "bad_health_instance" else instance,
                    "pid": os.getpid() + 1 if BEHAVIOR == "wrong_health_pid" else os.getpid(),
                }
                respond(conn, 200, "OK", doc)
                continue
            respond(conn, 404, "Not Found", {"error": "not found"})
        except Exception:
            try:
                conn.close()
            except Exception:
                pass


if __name__ == "__main__":
    sys.exit(main())
"#####;

fn next_tx_id() -> String {
    static COUNTER: AtomicU32 = AtomicU32::new(1);
    let n = COUNTER.fetch_add(1, Ordering::SeqCst);
    format!("upd-cr21e2e{:032}", n)
}

fn write_script(path: &Path, body: &str) {
    fs::create_dir_all(path.parent().expect("parent")).expect("create parent");
    fs::write(path, body).expect("write script");
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).expect("chmod 755");
}

fn marker_json(version: &str, platform: &str) -> String {
    let arch = match platform {
        "macos-x64" => "x64",
        "macos-arm64" => "arm64",
        other => panic!("unexpected platform {other}"),
    };
    format!(
        "{{\"schemaVersion\":1,\"version\":\"{version}\",\"platform\":\"{platform}\",\"arch\":\"{arch}\",\"entrypoint\":\"{ENTRY_REL}\",\"managed\":true}}"
    )
}

fn write_macos_app(app_root: &Path, version: &str, platform: &str) {
    let entry = app_root.join(ENTRY_REL);
    write_script(
        &entry,
        &format!("#!/bin/sh\nprintf '%s\\n' 'launcher-{version}'\n"),
    );
    fs::create_dir_all(app_root.join("Contents/Resources")).expect("Resources");
    fs::write(
        app_root.join("Contents/Resources/launcher-install.json"),
        marker_json(version, platform),
    )
    .expect("marker");
    fs::write(
        app_root.join("Contents/Info.plist"),
        format!(
            "<plist><dict><key>CFBundleShortVersionString</key><string>{version}</string></dict></plist>"
        ),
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

fn render_script(
    behavior: &str,
    marker_dir: &Path,
    old_port: Option<u16>,
    dup_port: Option<u16>,
) -> String {
    let marker_dir = marker_dir.to_string_lossy();
    let script = SCRIPT_TEMPLATE
        .replace("%BEHAVIOR%", behavior)
        .replace("%MARKER_DIR%", &marker_dir)
        .replace(
            "%OLD_PORT%",
            &old_port
                .map(|p| p.to_string())
                .unwrap_or_else(|| "0".to_string()),
        )
        .replace(
            "%DUP_PORT%",
            &dup_port
                .map(|p| p.to_string())
                .unwrap_or_else(|| "0".to_string()),
        );
    // 原始字符串在首行引号后带了换行；shebang 必须是文件第一行，去掉前导空白。
    script.trim_start_matches('\n').to_string()
}

fn write_config(config: &Path) {
    let cfg = Config {
        auto_start: false,
        open_window_on_launch: false,
        auto_check_launcher_updates: false,
        ..Default::default()
    };
    save_config_atomic(config, &cfg).expect("save config");
}

fn read_marker(marker_dir: &Path, name: &str) -> Option<String> {
    fs::read_to_string(marker_dir.join(name))
        .ok()
        .map(|text| text.trim().to_string())
}

/// 让 launch_context.pid 指向一个已退出且保持僵尸的子进程：SystemObserver 对僵尸返回
/// NotFound，且 PID 不被复用，监督者可立即确认旧启动器已退出。
fn exited_launcher_zombie() -> (u32, Child) {
    let child = Command::new("/bin/sh")
        .args(["-c", "exit 0"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn short-lived launcher");
    let pid = child.id();
    thread::sleep(Duration::from_millis(80));
    (pid, child)
}

struct StaticServer {
    port: u16,
    stop: Arc<AtomicBool>,
    join: Option<thread::JoinHandle<()>>,
}

impl StaticServer {
    fn start(body: String) -> Self {
        let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind static server");
        let port = listener.local_addr().expect("local_addr").port();
        listener.set_nonblocking(true).expect("set_nonblocking");
        let stop = Arc::new(AtomicBool::new(false));
        let stop_thread = Arc::clone(&stop);
        let join = thread::spawn(move || {
            while !stop_thread.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
                        let mut buf = [0u8; 4096];
                        let _ = stream.read(&mut buf);
                        let raw = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        );
                        let _ = stream.write_all(raw.as_bytes());
                        let _ = stream.flush();
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });
        Self {
            port,
            stop,
            join: Some(join),
        }
    }
}

impl Drop for StaticServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

struct SupervisorGuard {
    child: Child,
    pid: u32,
}

impl SupervisorGuard {
    fn try_wait(&mut self) -> Option<std::process::ExitStatus> {
        self.child.try_wait().ok().flatten()
    }

    fn wait_timeout(&mut self, timeout: Duration) -> Option<std::process::ExitStatus> {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(status) = self.try_wait() {
                return Some(status);
            }
            if Instant::now() >= deadline {
                return None;
            }
            thread::sleep(Duration::from_millis(20));
        }
    }
}

impl Drop for SupervisorGuard {
    fn drop(&mut self) {
        if self.try_wait().is_some() {
            return;
        }
        let _ = platform::request_supervisor_exit(self.pid);
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            if self.try_wait().is_some() {
                return;
            }
            if Instant::now() >= deadline {
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn wait_ready_or_exit(guard: &mut SupervisorGuard, tx_dir: &Path) -> Result<(), String> {
    let deadline = Instant::now() + READY_TIMEOUT;
    let mut last = String::from("尚未观察到 supervisor.json");
    loop {
        if guard.try_wait().is_some() {
            return Ok(());
        }
        match tx::load_supervisor_state(tx_dir) {
            Ok(Some(state)) => {
                last = format!("status={} detail={}", state.status.as_str(), state.detail);
                if matches!(
                    state.status,
                    tx::SupervisorStatus::Running
                        | tx::SupervisorStatus::Failed
                        | tx::SupervisorStatus::Exited
                ) {
                    return Ok(());
                }
            }
            Ok(None) => {}
            Err(err) => last = err,
        }
        if Instant::now() >= deadline {
            return Err(format!("等待监督者就绪或退出超时：{last}"));
        }
        thread::sleep(Duration::from_millis(20));
    }
}

fn wait_for_lock_released(tx_dir: &Path) -> bool {
    wait_until(
        Duration::from_secs(10),
        || match tx::inspect_transaction_lock(tx_dir, &SystemObserver) {
            Ok(status) => !status.held,
            Err(_) => false,
        },
    )
}

#[allow(clippy::too_many_arguments)]
fn setup_install(
    temp: &TestDir,
    tx_id: &str,
    behavior: &str,
    marker_dir: &Path,
    launch_pid: u32,
    old_managed: bool,
    old_port: Option<u16>,
    dup_port: Option<u16>,
) -> (PathBuf, PathBuf, PathBuf) {
    let config = temp.join("config.json");
    write_config(&config);
    let platform = release::host_platform().expect("host platform");
    let install_root = temp.join("DSH Web Launcher.app");
    let executable = install_root.join(ENTRY_REL);
    let spec = tx::TransactionSpec {
        transaction_id: Some(tx_id.to_string()),
        version: NEW_VERSION.to_string(),
        install_root: install_root.to_string_lossy().into_owned(),
        managed_paths: vec![tx::TransactionPath::new(
            executable.to_string_lossy().into_owned(),
            format!("unpacked/DSH Web Launcher.app/{ENTRY_REL}"),
            format!("backup/DSH Web Launcher.app/{ENTRY_REL}"),
        )],
        launch_context: tx::LaunchContext {
            executable: executable.to_string_lossy().into_owned(),
            args: vec!["serve".to_string(), "--no-window".to_string()],
            config_path: config.to_string_lossy().into_owned(),
            platform: platform.to_string(),
            current_version: OLD_VERSION.to_string(),
            pid: launch_pid,
            started_at: "2026-12-26T04:00:00Z".to_string(),
        },
    };
    tx::begin_transaction(&config, &spec).expect("begin_transaction");
    let tx_dir = tx::transaction_dir(&config, tx_id).expect("transaction_dir");
    if old_managed {
        write_macos_app(&install_root, OLD_VERSION, platform);
    }
    let new_app = tx_dir.join("unpacked/DSH Web Launcher.app");
    write_macos_app(&new_app, NEW_VERSION, platform);
    write_script(
        &new_app.join(ENTRY_REL),
        &render_script(behavior, marker_dir, old_port, dup_port),
    );
    for phase in [
        tx::TransactionPhase::Downloading,
        tx::TransactionPhase::Verifying,
        tx::TransactionPhase::Unpacked,
        tx::TransactionPhase::HandoffPrepared,
        tx::TransactionPhase::CommitPending,
    ] {
        tx::advance_transaction_phase(&tx_dir, phase, None, None, None)
            .unwrap_or_else(|err| panic!("推进 {} 失败：{err}", phase.as_str()));
    }
    (config, tx_dir, install_root)
}

struct CaseOptions {
    label: String,
    behavior: String,
    tx_id: String,
    old_managed: bool,
    wait_timeout: Duration,
}

fn options(label: &str, behavior: &str) -> CaseOptions {
    CaseOptions {
        label: label.to_string(),
        behavior: behavior.to_string(),
        tx_id: next_tx_id(),
        old_managed: true,
        wait_timeout: EXIT_TIMEOUT,
    }
}

struct CaseRun {
    _temp: TestDir,
    _servers: Vec<StaticServer>,
    config: PathBuf,
    tx_id: String,
    tx_dir: PathBuf,
    install_root: PathBuf,
    exit_code: Option<i32>,
    supervisor: Option<tx::SupervisorState>,
    log: String,
    tx_state: tx::TransactionState,
    started_pid: Option<u32>,
    started_tx: Option<String>,
    started_fd: Option<String>,
    report_port: Option<u16>,
    report_challenge: Option<String>,
    report_instance: Option<String>,
    commit_seen: bool,
    child_alive_at_exit: bool,
    lock_released: bool,
    zombie: Option<Child>,
}

impl Drop for CaseRun {
    fn drop(&mut self) {
        if let Some(pid) = self.started_pid
            && pid_alive(pid)
        {
            let _ = send_signal(pid, SIGKILL);
            let _ = wait_until(Duration::from_secs(3), || !pid_alive(pid));
        }
        if let Some(mut child) = self.zombie.take() {
            let _ = child.wait();
        }
    }
}

fn run_case(options: CaseOptions) -> CaseRun {
    let temp = TestDir::new(&options.label);
    let marker_dir = temp.join("markers");
    fs::create_dir_all(&marker_dir).expect("marker dir");
    let mut servers: Vec<StaticServer> = Vec::new();
    let mut old_port: Option<u16> = None;
    let mut dup_port: Option<u16> = None;
    if options.behavior == "old_service_port" {
        let server = StaticServer::start(
            json!({"ok": true, "version": "0.1.7", "configPath": "/tmp/old-launcher-config.json"})
                .to_string(),
        );
        old_port = Some(server.port);
        servers.push(server);
    } else if options.behavior == "dup_instance_port" {
        let body = json!({
            "schemaVersion": 1,
            "ok": true,
            "version": NEW_VERSION,
            "transactionId": options.tx_id,
            "instanceId": "inst-duplicate",
            "pid": 1,
        })
        .to_string();
        let server = StaticServer::start(body);
        dup_port = Some(server.port);
        servers.push(server);
    }
    let (launch_pid, zombie) = exited_launcher_zombie();
    let (config, tx_dir, install_root) = setup_install(
        &temp,
        &options.tx_id,
        &options.behavior,
        &marker_dir,
        launch_pid,
        options.old_managed,
        old_port,
        dup_port,
    );
    let spawned =
        supervisor::spawn_supervisor_from(Path::new(LAUNCHER), &tx_dir).expect("spawn supervisor");
    let mut guard = SupervisorGuard {
        child: spawned.child,
        pid: spawned.pid,
    };
    if let Err(err) = wait_ready_or_exit(&mut guard, &tx_dir) {
        let log = fs::read_to_string(tx::supervisor_log_path(&tx_dir)).unwrap_or_default();
        panic!("监督者未就绪也未退出：{err}\n{log}");
    }
    let status = match guard.wait_timeout(options.wait_timeout) {
        Some(status) => status,
        None => {
            let log = fs::read_to_string(tx::supervisor_log_path(&tx_dir)).unwrap_or_default();
            let state = tx::load_supervisor_state(&tx_dir)
                .ok()
                .flatten()
                .map(|state| format!("{} {}", state.status.as_str(), state.detail))
                .unwrap_or_default();
            panic!(
                "监督者未在 {:?} 内退出：{state}\n{log}",
                options.wait_timeout
            );
        }
    };
    let exit_code = status.code();
    let lock_released = wait_for_lock_released(&tx_dir);
    let supervisor = tx::load_supervisor_state(&tx_dir).expect("load supervisor state");
    let tx_state = tx::load_transaction(&tx_dir)
        .expect("load transaction")
        .state
        .expect("transaction state");
    let log = fs::read_to_string(tx::supervisor_log_path(&tx_dir)).unwrap_or_default();
    let started_pid =
        read_marker(&marker_dir, "started.pid").and_then(|text| text.parse::<u32>().ok());
    let started_tx = read_marker(&marker_dir, "started.tx");
    let started_fd = read_marker(&marker_dir, "started.fd");
    let report_port = read_marker(&marker_dir, "port").and_then(|text| text.parse::<u16>().ok());
    let report_challenge = read_marker(&marker_dir, "challenge");
    let report_instance = read_marker(&marker_dir, "instance");
    let commit_seen = marker_dir.join("commit").exists();
    let child_alive_at_exit = started_pid.map(pid_alive).unwrap_or(false);
    CaseRun {
        _temp: temp,
        _servers: servers,
        config,
        tx_id: options.tx_id,
        tx_dir,
        install_root,
        exit_code,
        supervisor,
        log,
        tx_state,
        started_pid,
        started_tx,
        started_fd,
        report_port,
        report_challenge,
        report_instance,
        commit_seen,
        child_alive_at_exit,
        lock_released,
        zombie: Some(zombie),
    }
}

fn assert_rolled_back_health_failure(run: &CaseRun, expected_detail_fragment: &str) {
    assert_eq!(
        run.exit_code,
        Some(0),
        "首次启动健康失败须在恢复旧版并启动旧版后正常结束：{}",
        run.log
    );
    assert_eq!(
        run.tx_state.phase,
        tx::TransactionPhase::RolledBackHealthFailed
    );
    let result = run
        .tx_state
        .result
        .as_ref()
        .expect("健康失败恢复必须写入事务结果");
    assert_eq!(
        result.outcome,
        tx::TransactionOutcome::FirstStartFailedRolledBack
    );
    assert!(
        result
            .message
            .starts_with("首次启动健康检查失败：已恢复旧版 1.2.3，未保留新版为当前安装。"),
        "result.message={}",
        result.message
    );
    let sup = run.supervisor.as_ref().expect("supervisor state");
    assert_eq!(
        sup.status,
        tx::SupervisorStatus::Exited,
        "detail={}",
        sup.detail
    );
    assert!(
        sup.detail.contains(expected_detail_fragment),
        "supervisor detail={:?} 未包含 {:?}",
        sup.detail,
        expected_detail_fragment
    );
    assert!(
        sup.detail.contains("已恢复旧安装并启动旧版本 pid="),
        "supervisor detail={}",
        sup.detail
    );
    assert!(run.log.contains("监督者已结束："), "{}", run.log);
    assert!(run.log.contains("已恢复旧安装并启动旧版本"), "{}", run.log);
    assert!(run.lock_released, "监督者退出后必须释放事务锁");
    assert!(!run.commit_seen, "健康失败时不得通知新实例提交");
    assert!(
        !run.child_alive_at_exit,
        "健康失败必须结束监督者创建的新实例"
    );
    assert!(
        !backup::backup_index_path(&run.config).exists(),
        "健康失败不得轮换上一版备份索引"
    );
    let marker = fs::read_to_string(
        run.install_root
            .join("Contents/Resources/launcher-install.json"),
    )
    .expect("restored old marker");
    assert!(
        marker.contains("\"1.2.3\""),
        "首次启动健康失败必须从完整备份恢复旧版 1.2.3：{marker}"
    );
}

fn assert_no_challenge_in_tree(root: &Path, challenge: &str) -> usize {
    let needle = challenge.as_bytes();
    let mut stack = vec![root.to_path_buf()];
    let mut scanned = 0usize;
    while let Some(path) = stack.pop() {
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.is_dir() {
            if let Ok(entries) = fs::read_dir(&path) {
                for entry in entries.flatten() {
                    stack.push(entry.path());
                }
            }
        } else if meta.is_file() {
            let bytes = fs::read(&path).unwrap_or_default();
            scanned += 1;
            assert!(
                !bytes.windows(needle.len()).any(|window| window == needle),
                "健康挑战不应写入磁盘文件：{}",
                path.display()
            );
        }
    }
    scanned
}

// ---------------------------------------------------------------------------
// 正常路径
// ---------------------------------------------------------------------------

#[test]
fn macos_supervisor_health_commit_rotates_backup_and_new_instance_survives() {
    let run = run_case(options("cr21-e2e-ok", "ok"));
    assert_eq!(run.exit_code, Some(0), "log:\n{}", run.log);
    assert_eq!(run.tx_state.phase, tx::TransactionPhase::Committed);
    let result = run.tx_state.result.as_ref().expect("transaction result");
    assert_eq!(result.outcome, tx::TransactionOutcome::Success);
    assert_eq!(result.message, COMMIT_MESSAGE);
    assert!(result.at.ends_with('Z'), "result.at={}", result.at);
    assert!(run.tx_state.supervisor.is_some());
    let sup = run.supervisor.as_ref().expect("supervisor state");
    assert_eq!(sup.status, tx::SupervisorStatus::Exited);
    assert_eq!(sup.detail, "监督者已完成首次启动健康提交");
    assert!(run.lock_released, "监督者退出后必须释放事务锁");
    assert!(run.commit_seen, "新实例必须收到 commit 通知");
    assert!(run.child_alive_at_exit, "监督者退出后新版必须继续常驻");
    let started_pid = run.started_pid.expect("started.pid marker");
    assert!(started_pid > 1, "新版 PID 无效：{started_pid}");
    assert_eq!(run.started_tx.as_deref(), Some(run.tx_id.as_str()));
    let started_fd = run.started_fd.as_deref().unwrap_or("");
    assert!(
        started_fd.parse::<i32>().map(|fd| fd > 0).unwrap_or(false),
        "受监看新实例应收到合法健康报告 FD：{started_fd}"
    );
    let marker = fs::read_to_string(
        run.install_root
            .join("Contents/Resources/launcher-install.json"),
    )
    .expect("installed marker");
    assert!(marker.contains("\"1.2.4\""), "installed marker={marker}");
    for needle in [
        "监督者就绪：",
        "受管文件切换完成：layout=BundleRoot",
        "监督者进入首次启动健康检查阶段",
        "受监看新实例已启动：",
        "首次启动健康检查通过：",
        "事务已持久提交为 committed/success",
        "上一版备份索引轮换完成：",
        "已通知新实例结束受监看启动",
        "监督者已完成首次启动健康提交并结束驻留",
    ] {
        assert!(
            run.log.contains(needle),
            "监督者日志缺少「{needle}」：\n{}",
            run.log
        );
    }
    let instance = run.report_instance.as_ref().expect("instance marker");
    assert!(
        run.log.contains(&format!("instanceId={instance}")),
        "{}",
        run.log
    );
    assert!(
        run.log.contains(&format!("transactionId={}", run.tx_id)),
        "{}",
        run.log
    );
    assert!(
        run.log.contains(&format!("pid={started_pid}")),
        "{}",
        run.log
    );
    assert!(run.log.contains("alreadyPromoted=false"), "{}", run.log);

    let index_path = backup::backup_index_path(&run.config);
    let index_text = fs::read_to_string(&index_path).expect("backup-index.json");
    let index: backup::BackupIndex = serde_json::from_str(&index_text).expect("parse backup index");
    assert_eq!(index.schema_version, 1);
    assert_eq!(index.previous.version, OLD_VERSION);
    assert_eq!(index.previous.source_transaction_id, run.tx_id);
    assert_eq!(
        index.previous.install_root,
        run.install_root.to_string_lossy()
    );
    assert_eq!(
        index.previous.backup_root,
        backup::previous_install_root(&run.config).to_string_lossy()
    );
    assert_eq!(index.previous.entrypoint, ENTRY_REL);
    assert_eq!(index.previous.platform, release::host_platform().unwrap());
    let previous_root = backup::previous_install_root(&run.config);
    let previous_marker =
        fs::read_to_string(previous_root.join("Contents/Resources/launcher-install.json"))
            .expect("previous marker");
    assert!(
        previous_marker.contains("\"1.2.3\""),
        "previous marker: {previous_marker}"
    );
    let previous_entry = fs::read_to_string(previous_root.join(ENTRY_REL)).expect("previous entry");
    assert!(
        previous_entry.contains("launcher-1.2.3"),
        "{previous_entry}"
    );

    let challenge = run.report_challenge.as_ref().expect("challenge marker");
    assert_eq!(challenge.len(), 32, "challenge marker={challenge}");
    let scanned_tx = assert_no_challenge_in_tree(&run.tx_dir, challenge);
    assert!(scanned_tx >= 4, "应扫描到事务文件，实际 {scanned_tx}");
    let scanned_prev = assert_no_challenge_in_tree(&previous_root, challenge);
    assert!(scanned_prev >= 4, "应扫描到备份文件，实际 {scanned_prev}");
    let scanned_install = assert_no_challenge_in_tree(&run.install_root, challenge);
    assert!(
        scanned_install >= 4,
        "应扫描到安装根文件，实际 {scanned_install}"
    );
}

// ---------------------------------------------------------------------------
// 健康响应校验失败
// ---------------------------------------------------------------------------

#[test]
fn macos_health_rejects_wrong_version_from_new_instance() {
    let run = run_case(options("cr21-e2e-wrong-version", "wrong_health_version"));
    assert_rolled_back_health_failure(
        &run,
        "首次启动健康检查失败：健康版本不符：期望 1.2.4，实际 9.9.9",
    );
    assert!(
        run.log
            .contains("首次启动健康检查失败：健康版本不符：期望 1.2.4，实际 9.9.9"),
        "{}",
        run.log
    );
}

#[test]
fn macos_health_rejects_wrong_challenge_between_report_and_service() {
    let run = run_case(options(
        "cr21-e2e-wrong-challenge",
        "wrong_challenge_report",
    ));
    assert_rolled_back_health_failure(&run, "首次启动健康检查失败：健康挑战被拒绝（403）");
}

#[test]
fn macos_health_rejects_wrong_transaction_in_health_response() {
    let run = run_case(options("cr21-e2e-wrong-health-tx", "wrong_health_tx"));
    assert_rolled_back_health_failure(
        &run,
        &format!(
            "首次启动健康检查失败：健康事务编号不符：期望 {}，实际 {OTHER_TX}",
            run.tx_id
        ),
    );
}

#[test]
fn macos_health_rejects_wrong_pid_in_health_response() {
    let run = run_case(options("cr21-e2e-wrong-health-pid", "wrong_health_pid"));
    assert_rolled_back_health_failure(&run, "首次启动健康检查失败：健康响应 PID 不符：期望");
}

#[test]
fn macos_health_rejects_invalid_instance_id_in_health_response() {
    let run = run_case(options(
        "cr21-e2e-bad-health-instance",
        "bad_health_instance",
    ));
    assert_rolled_back_health_failure(&run, "首次启动健康检查失败：健康响应实例编号无效");
}

#[test]
fn macos_health_rejects_old_service_on_reported_port() {
    let run = run_case(options("cr21-e2e-old-service", "old_service_port"));
    assert_rolled_back_health_failure(
        &run,
        "首次启动健康检查失败：健康响应格式无效：健康响应缺少 schemaVersion",
    );
}

#[test]
fn macos_health_rejects_duplicate_instance_on_reported_port() {
    let run = run_case(options("cr21-e2e-dup-instance", "dup_instance_port"));
    assert_rolled_back_health_failure(&run, "首次启动健康检查失败：健康响应 PID 不符：期望");
}

// ---------------------------------------------------------------------------
// 提前退出、管道异常与报告校验失败
// ---------------------------------------------------------------------------

#[test]
fn macos_supervisor_reports_early_exit_code() {
    let run = run_case(options("cr21-e2e-exit-early", "exit_early"));
    assert_rolled_back_health_failure(&run, "新版首次启动在健康检查前退出（退出码 Some(7)）");
    assert!(run.started_pid.is_some(), "脚本应先写入 started.pid");
}

#[test]
fn macos_supervisor_reports_early_exit_when_report_fd_closes_before_exit() {
    let run = run_case(options("cr21-e2e-close-fd-exit", "close_fd_exit"));
    assert_rolled_back_health_failure(&run, "新版首次启动在健康检查前退出（退出码 Some(7)）");
}

#[test]
fn macos_supervisor_terminates_instance_that_closes_report_fd_and_stays_alive() {
    let run = run_case(options("cr21-e2e-close-fd-alive", "close_fd_alive"));
    assert_rolled_back_health_failure(&run, "受监看启动报告为空（继承管道提前关闭）");
    assert!(run.started_pid.is_some(), "脚本应先写入 started.pid");
}

#[test]
fn macos_supervisor_rejects_malformed_startup_report_line() {
    let run = run_case(options("cr21-e2e-bad-report", "bad_report"));
    assert_rolled_back_health_failure(&run, "受监看启动报告不是合法 JSON：");
}

#[test]
fn macos_supervisor_rejects_non_object_startup_report() {
    let run = run_case(options("cr21-e2e-report-not-object", "report_not_object"));
    assert_rolled_back_health_failure(&run, "受监看启动报告必须是 JSON 对象");
}

#[test]
fn macos_supervisor_rejects_wrong_report_schema_version() {
    let run = run_case(options("cr21-e2e-report-schema", "wrong_report_schema"));
    assert_rolled_back_health_failure(&run, "不支持的受监看启动报告版本：2");
}

#[test]
fn macos_supervisor_rejects_report_for_other_transaction() {
    let run = run_case(options("cr21-e2e-report-tx", "wrong_report_tx"));
    assert_rolled_back_health_failure(
        &run,
        &format!("受监看启动报告事务编号 {OTHER_TX} 与当前事务不符"),
    );
}

#[test]
fn macos_supervisor_rejects_report_with_wrong_pid() {
    let run = run_case(options("cr21-e2e-report-pid", "wrong_report_pid"));
    assert_rolled_back_health_failure(&run, "受监看启动报告 PID ");
    let sup = run.supervisor.as_ref().expect("supervisor state");
    assert!(
        sup.detail.contains("与刚创建实例 PID "),
        "detail={}",
        sup.detail
    );
    assert!(sup.detail.contains("不符"), "detail={}", sup.detail);
}

#[test]
fn macos_supervisor_rejects_report_with_invalid_instance_id() {
    let run = run_case(options("cr21-e2e-report-instance", "bad_report_instance"));
    assert_rolled_back_health_failure(&run, "受监看启动报告实例编号无效");
}

// ---------------------------------------------------------------------------
// 固定 60s 预算超时（两类路径各一条；可与其他测试并行）
// ---------------------------------------------------------------------------

#[test]
fn macos_supervisor_times_out_waiting_for_startup_report() {
    let mut opts = options("cr21-e2e-report-timeout", "wait_forever_no_report");
    opts.wait_timeout = SLOW_TIMEOUT;
    let run = run_case(opts);
    assert_rolled_back_health_failure(&run, "首次启动健康检查超时：等待受监看启动报告");
    assert!(run.started_pid.is_some());
}

#[test]
fn macos_supervisor_times_out_when_health_api_never_responds() {
    let mut opts = options("cr21-e2e-health-timeout", "no_health_response");
    opts.wait_timeout = SLOW_TIMEOUT;
    let run = run_case(opts);
    assert_rolled_back_health_failure(&run, "首次启动健康检查超时：健康端点不可达：");
    assert!(run.started_pid.is_some());
}

// ---------------------------------------------------------------------------
// 旧进程仍存活 / 切换校验失败
// ---------------------------------------------------------------------------

#[test]
fn macos_supervisor_waits_for_live_old_launcher_and_stops_gracefully() {
    let temp = TestDir::new("cr21-e2e-live-old");
    let marker_dir = temp.join("markers");
    fs::create_dir_all(&marker_dir).expect("marker dir");
    let tx_id = next_tx_id();
    let (_config, tx_dir, install_root) = setup_install(
        &temp,
        &tx_id,
        "ok",
        &marker_dir,
        std::process::id(),
        true,
        None,
        None,
    );
    let old_marker_before =
        fs::read_to_string(install_root.join("Contents/Resources/launcher-install.json"))
            .expect("old marker");
    let spawned =
        supervisor::spawn_supervisor_from(Path::new(LAUNCHER), &tx_dir).expect("spawn supervisor");
    let mut guard = SupervisorGuard {
        child: spawned.child,
        pid: spawned.pid,
    };
    let record = match supervisor::wait_for_supervisor_running(&tx_dir, READY_TIMEOUT) {
        Ok(record) => record,
        Err(err) => panic!("等待监督者就绪失败：{err}"),
    };
    assert_eq!(record.pid, guard.pid);
    thread::sleep(Duration::from_millis(600));
    assert!(guard.try_wait().is_none(), "旧启动器仍存活时监督者不得退出");
    let state = tx::load_transaction(&tx_dir)
        .expect("load transaction")
        .state
        .expect("transaction state");
    assert_eq!(state.phase, tx::TransactionPhase::CommitPending);
    let old_marker_after =
        fs::read_to_string(install_root.join("Contents/Resources/launcher-install.json"))
            .expect("old marker");
    assert_eq!(old_marker_before, old_marker_after);
    assert!(old_marker_after.contains("\"1.2.3\""));
    assert!(
        !marker_dir.join("started.pid").exists(),
        "旧进程未退出前不得启动新版"
    );
    assert!(platform::request_supervisor_exit(guard.pid), "发送 SIGTERM");
    let status = guard
        .wait_timeout(EXIT_TIMEOUT)
        .expect("监督者应响应 SIGTERM 退出");
    assert_eq!(status.code(), Some(0));
    assert!(wait_for_lock_released(&tx_dir));
    let sup = tx::load_supervisor_state(&tx_dir)
        .expect("load supervisor state")
        .expect("supervisor state");
    assert_eq!(sup.status, tx::SupervisorStatus::Exited);
    assert_eq!(sup.detail, "监督者已退出");
    let log = fs::read_to_string(tx::supervisor_log_path(&tx_dir)).expect("supervisor log");
    assert!(log.contains("监督者收到退出请求，释放事务锁"), "{log}");
    assert!(
        !log.contains("受管文件切换完成"),
        "旧进程存活时不应切换：{log}"
    );
    let final_state = tx::load_transaction(&tx_dir)
        .expect("load transaction")
        .state
        .expect("transaction state");
    assert_eq!(final_state.phase, tx::TransactionPhase::CommitPending);
}

#[test]
fn macos_supervisor_switch_validation_failure_leaves_phase_and_install_unchanged() {
    let mut opts = options("cr21-e2e-switch-fail", "ok");
    opts.old_managed = false;
    let run = run_case(opts);
    assert_eq!(run.exit_code, Some(12), "log:\n{}", run.log);
    assert_eq!(run.tx_state.phase, tx::TransactionPhase::CommitPending);
    assert!(run.tx_state.result.is_none());
    assert!(!run.install_root.exists(), "校验失败不得创建或替换安装根");
    let sup = run.supervisor.as_ref().expect("supervisor state");
    assert_eq!(sup.status, tx::SupervisorStatus::Failed);
    assert!(
        sup.detail
            .contains("切换受管安装失败（stage=Validation phase=Some(CommitPending)）："),
        "detail={}",
        sup.detail
    );
    assert!(
        sup.detail.contains("旧版安装根") && sup.detail.contains("不是可识别的受管安装"),
        "detail={}",
        sup.detail
    );
    assert!(run.log.contains("监督者失败："), "{}", run.log);
    assert!(run.lock_released, "监督者失败后必须释放事务锁");
    assert!(run.started_pid.is_none(), "校验失败不应启动新版");
    assert!(!run.commit_seen);
    assert!(!backup::backup_index_path(&run.config).exists());
}
