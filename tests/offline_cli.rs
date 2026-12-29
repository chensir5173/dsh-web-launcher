//! CB-28：启动器不在线时 `status` / `stop` 的离线语义。
//!
//! 测试只启动 fake dsh 并写入同一配置路径下的 retained-dsh.json；CLI 的 API
//! 端口故意指向无监听端口，以走「连接失败」才允许的离线分支。所有进程都在
//! 独立进程组中启动，并在测试结束前回收，避免留下孤儿或僵尸。

#![cfg(unix)]
#![allow(dead_code)]

#[path = "support/mod.rs"]
mod support;

use dsh_web_launcher::args::apply_dsh_process_isolation;
use dsh_web_launcher::config::{Config, save_config_atomic};
use dsh_web_launcher::process::extract_url;
use dsh_web_launcher::retention::{self, ProcessIdentity, RetainedRecord};
use dsh_web_launcher::runlog::{RunLogFile, new_run_id};
use std::fs;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::thread;
use std::time::{Duration, Instant};
use support::{ChildGuard, TestDir, fake_dsh_command, free_port, wait_for};

const WAIT: Duration = Duration::from_secs(15);

unsafe extern "C" {
    fn kill(pid: i32, sig: i32) -> i32;
}

/// 兜底清理：只用于本测试自己以 setsid 启动的 fake dsh 进程组。
struct GroupCleanup {
    pgid: Option<u32>,
}

impl GroupCleanup {
    fn new(pgid: u32) -> Self {
        Self { pgid: Some(pgid) }
    }

    fn disarm(&mut self) {
        self.pgid = None;
    }
}

impl Drop for GroupCleanup {
    fn drop(&mut self) {
        if let Some(pgid) = self.pgid {
            force_kill_group(pgid);
        }
    }
}

fn force_kill_group(pgid: u32) {
    if let Ok(p) = i32::try_from(pgid) {
        if p > 1 {
            // SAFETY: 仅向本测试自己创建的独立进程组发 SIGKILL。
            unsafe {
                let _ = kill(-p, 9);
                let _ = kill(p, 9);
            }
        }
    }
}

struct StartedFake {
    // 字段顺序有意义：先由 ChildGuard 回收/强杀根进程，再由 GroupCleanup 兜底整组。
    child: ChildGuard,
    cleanup: GroupCleanup,
    pid: u32,
    url: String,
    identity: ProcessIdentity,
    log_path: PathBuf,
    child_pid: Option<u32>,
}

impl StartedFake {
    fn kill_group_and_wait(&mut self) {
        force_kill_group(self.pid);
        let reaped =
            wait_for(Duration::from_secs(5), || self.child.try_wait().map(|_| ())).is_some();
        assert!(
            reaped,
            "fake dsh {} 未在 SIGKILL 后退出；stdout={:?} stderr={:?}",
            self.pid,
            self.child.stdout().text(),
            self.child.stderr().text()
        );
        if let Some(child_pid) = self.child_pid {
            let _ = wait_for(Duration::from_secs(3), || {
                retention::read_process_identity(child_pid)
                    .is_err()
                    .then_some(())
            });
        }
        self.cleanup.disarm();
    }
}

fn test_config() -> Config {
    Config {
        auto_start: false,
        open_window_on_launch: false,
        no_open: true,
        log_buffer_size: 200,
        ..Default::default()
    }
}

fn save_test_config(dir: &TestDir) -> PathBuf {
    let path = dir.join("config.json");
    save_config_atomic(&path, &test_config()).expect("写隔离测试配置");
    path
}

fn apply_fake_env(command: &mut Command, events: &Path, append_log: &Path) {
    command
        .env("FAKE_DSH_LOG", events)
        .env("FAKE_DSH_VERSION_FILE", "")
        .env("FAKE_DSH_PID_FILE", "")
        .env("FAKE_DSH_APPEND_LOG", append_log)
        .env("FAKE_DSH_HEARTBEAT_MS", "0")
        .env("FAKE_DSH_CHILD", "0")
        .env("FAKE_DSH_CHILD_PID_FILE", "")
        .env("FAKE_DSH_CHILD_PORT", "0")
        .env("FAKE_DSH_CHILD_LOG", "")
        .env("FAKE_DSH_CHILD_HEARTBEAT_MS", "0")
        .env("FAKE_DSH_AFTER_EXIT_MS", "0")
        .env("FAKE_DSH_READY_DELAY_MS", "20")
        .env("FAKE_DSH_EXIT_AFTER_MS", "0")
        .env("FAKE_DSH_FAIL_START", "0")
        .env("FAKE_DSH_FAIL_CODE", "7")
        .env("FAKE_DSH_IGNORE_SIGNALS", "0")
        .env("FAKE_DSH_NO_URL", "0");
}

fn start_fake(
    dir: &TestDir,
    config_path: &Path,
    ignore_signals: bool,
    with_child: bool,
) -> StartedFake {
    let run_id = new_run_id();
    let log_handle = RunLogFile::create(config_path, &run_id)
        .unwrap_or_else(|err| panic!("create run log for {run_id} failed: {err}"));
    let log_path = log_handle.path().to_path_buf();
    drop(log_handle);

    let port = free_port();
    let port_text = port.to_string();
    let events = dir.join(&format!("fake-events-{run_id}.jsonl"));
    let child_pid_file = dir.join(&format!("fake-child-{run_id}.pid"));
    let child_log = dir.join(&format!("fake-child-{run_id}.log"));
    let mut command = fake_dsh_command(&["--host", "127.0.0.1", "--port", &port_text, "--no-open"]);
    apply_fake_env(&mut command, &events, &log_path);
    command.env(
        "FAKE_DSH_IGNORE_SIGNALS",
        if ignore_signals { "1" } else { "0" },
    );
    if with_child {
        command
            .env("FAKE_DSH_CHILD", "1")
            .env("FAKE_DSH_CHILD_PID_FILE", &child_pid_file)
            .env("FAKE_DSH_CHILD_PORT", free_port().to_string())
            .env("FAKE_DSH_CHILD_LOG", &child_log)
            .env("FAKE_DSH_CHILD_HEARTBEAT_MS", "0");
    }
    apply_dsh_process_isolation(&mut command);
    let child = ChildGuard::spawn(command, format!("offline-cli fake dsh {run_id}"));
    let pid = child.pid();
    let cleanup = GroupCleanup::new(pid);

    let line = child
        .stdout()
        .wait_for_line("dsh web: http", WAIT)
        .unwrap_or_else(|| {
            panic!(
                "fake dsh {pid} 未公布 URL；stdout={:?} stderr={:?}",
                child.stdout().text(),
                child.stderr().text()
            )
        });
    let url = extract_url(&line).unwrap_or_else(|| panic!("无法从 {line:?} 提取 fake dsh URL"));
    wait_for(WAIT, || {
        fs::read_to_string(&log_path)
            .ok()
            .filter(|contents| contents.contains(&url))
            .map(|_| ())
    })
    .unwrap_or_else(|| panic!("fake dsh URL 未写入 {}", log_path.display()));
    let identity = retention::read_process_identity(pid)
        .unwrap_or_else(|err| panic!("读取 fake dsh {pid} 进程身份失败: {err}"));
    assert!(identity.is_complete(), "fake dsh 身份应完整: {identity:?}");
    let child_pid = if with_child {
        Some(
            wait_for(WAIT, || {
                fs::read_to_string(&child_pid_file)
                    .ok()
                    .and_then(|text| text.trim().parse::<u32>().ok())
            })
            .unwrap_or_else(|| panic!("fake dsh 子进程未写 PID 文件 {}", child_pid_file.display())),
        )
    } else {
        None
    };

    StartedFake {
        child,
        cleanup,
        pid,
        url,
        identity,
        log_path,
        child_pid,
    }
}

fn save_record_for(fake: &StartedFake, config_path: &Path) -> RetainedRecord {
    let record = RetainedRecord::new_retained(
        config_path,
        &run_id_from_log_path(config_path, &fake.log_path),
        fake.pid,
        fake.identity.clone(),
        &fake.url,
        "2026-01-02T03:04:05Z",
    )
    .expect("build retained record");
    retention::save_record(config_path, &record).expect("save retained record");
    record
}

fn run_id_from_log_path(config_path: &Path, log_path: &Path) -> String {
    let file = log_path
        .file_stem()
        .expect("log file stem")
        .to_string_lossy();
    let expected = dsh_web_launcher::runlog::log_path(config_path, &file)
        .expect("run log path should be valid");
    assert_eq!(
        expected, log_path,
        "log path 必须对应配置目录下 runs/<runId>.log"
    );
    file.into_owned()
}

fn save_record_for_pid(
    config_path: &Path,
    pid: u32,
    identity: ProcessIdentity,
    url: &str,
) -> RetainedRecord {
    let run_id = new_run_id();
    let log_handle = RunLogFile::create(config_path, &run_id).expect("create run log");
    let log_path = log_handle.path().to_path_buf();
    drop(log_handle);
    let record = RetainedRecord::new_retained(
        config_path,
        &run_id,
        pid,
        identity,
        url,
        "2026-01-02T03:04:05Z",
    )
    .expect("build retained record");
    retention::save_record(config_path, &record).expect("save retained record");
    assert_eq!(record.log_path, log_path.to_string_lossy());
    record
}

fn cli_command(config_path: &Path, api_port: u16, args: &[&str]) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_dsh-web-launcher"));
    cmd.arg("--api-port")
        .arg(api_port.to_string())
        .arg("--config")
        .arg(config_path)
        .args(args)
        .env_remove("DSH_LAUNCHER_API_PORT")
        .env_remove("DSH_LAUNCHER_CONFIG");
    cmd
}

fn run_cli(config_path: &Path, api_port: u16, args: &[&str]) -> Output {
    cli_command(config_path, api_port, args)
        .output()
        .expect("运行 launcher CLI 失败")
}

fn describe(out: &Output) -> String {
    format!(
        "exit={:?}\nstdout:\n{}\nstderr:\n{}",
        out.status.code(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

/// 跑 CLI 的同时在主线程不断回收 fake dsh，避免子进程退出后成为僵尸；
/// `kill(-pgid, 0)` 会一直把僵尸组当成仍存活，CLI 的 stop 将无法观察到整组消失。
fn run_cli_reaping(
    child: &mut ChildGuard,
    config_path: &Path,
    api_port: u16,
    args: &[&str],
) -> Output {
    let mut command = cli_command(config_path, api_port, args);
    let handle = thread::spawn(move || command.output().expect("运行 launcher CLI 失败"));
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let _ = child.try_wait();
        if handle.is_finished() {
            return handle.join().expect("CLI 线程 panic");
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            panic!(
                "CLI 未在 20s 内退出；args={args:?} stdout={:?} stderr={:?}",
                child.stdout().text(),
                child.stderr().text()
            );
        }
        thread::sleep(Duration::from_millis(10));
    }
}

fn start_http_error_server(status: u16) -> (u16, thread::JoinHandle<()>) {
    let listener = TcpListener::bind(("127.0.0.1", 0)).expect("绑定 HTTP 400 stub");
    let port = listener.local_addr().expect("stub 地址").port();
    let handle = thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("stub accept");
        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
        let mut buf = [0u8; 4096];
        let _ = stream.read(&mut buf);
        let body = "{\"error\":\"stub rejection\"}";
        let response = format!(
            "HTTP/1.1 {status} Bad Request\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        );
        stream.write_all(response.as_bytes()).expect("写 stub 响应");
        stream.flush().expect("flush stub 响应");
    });
    (port, handle)
}

#[test]
fn offline_status_reports_retained_dsh_without_starting_service_or_changing_config() {
    let dir = TestDir::new("offline-status");
    let config_path = save_test_config(&dir);
    let config_before = fs::read(&config_path).expect("read config before");
    let mut fake = start_fake(&dir, &config_path, false, false);
    let record = save_record_for(&fake, &config_path);
    let api_port = free_port();

    let out = run_cli(&config_path, api_port, &["status"]);
    let text = describe(&out);
    assert_eq!(out.status.code(), Some(0), "{text}");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("retained"), "{text}");
    assert!(stdout.contains(&format!("pid: {}", fake.pid)), "{text}");
    assert!(stdout.contains(&fake.url), "{text}");
    assert!(stdout.contains("2026-01-02T03:04:05Z"), "{text}");

    assert!(
        retention::load_record(&config_path)
            .expect("load record")
            .is_some()
    );
    assert!(
        Path::new(&record.log_path).exists(),
        "status 不应清理有效记录日志"
    );
    assert!(fake.child.is_running(), "status 不应触碰保留的 dsh");
    let addr: SocketAddr = ([127, 0, 0, 1], api_port).into();
    assert!(
        TcpStream::connect_timeout(&addr, Duration::from_millis(200)).is_err(),
        "离线 status 不应启动 API 服务"
    );
    assert_eq!(
        fs::read(&config_path).expect("read config after"),
        config_before,
        "离线 status 不应修改配置"
    );
}

#[test]
fn offline_stop_terminates_retained_dsh_tree_and_removes_record_and_log() {
    let dir = TestDir::new("offline-stop");
    let config_path = save_test_config(&dir);
    let mut fake = start_fake(&dir, &config_path, false, true);
    let child_pid = fake.child_pid.expect("child pid");
    assert!(
        retention::read_process_identity(child_pid).is_ok(),
        "fake dsh 子进程应先存活"
    );
    let record = save_record_for(&fake, &config_path);

    let out = run_cli_reaping(&mut fake.child, &config_path, free_port(), &["stop"]);
    let text = describe(&out);
    assert_eq!(out.status.code(), Some(0), "{text}");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("stopped"), "{text}");
    assert!(
        retention::load_record(&config_path)
            .expect("load record")
            .is_none(),
        "stop 成功后应删除 retained-dsh.json"
    );
    assert!(
        !Path::new(&record.log_path).exists(),
        "stop 成功后应删除运行日志"
    );
    assert!(
        fake.child.wait_timeout(Duration::from_secs(2)).is_some(),
        "stop 返回成功前 dsh 根进程应已退出"
    );
    assert!(
        wait_for(Duration::from_secs(3), || {
            retention::read_process_identity(child_pid)
                .is_err()
                .then_some(())
        })
        .is_some(),
        "stop 必须终止整棵 dsh 进程树（子进程 {child_pid}）"
    );
    fake.cleanup.disarm();
}

#[test]
fn offline_status_cleans_dead_record_without_signalling_anyone() {
    let dir = TestDir::new("offline-dead");
    let config_path = save_test_config(&dir);
    let mut fake = start_fake(&dir, &config_path, false, false);
    let record = save_record_for(&fake, &config_path);
    fake.kill_group_and_wait();
    assert!(
        retention::load_record(&config_path)
            .expect("load record")
            .is_some(),
        "fake dsh 退出后记录仍是陈旧候选"
    );

    let out = run_cli(&config_path, free_port(), &["status"]);
    let text = describe(&out);
    assert_eq!(out.status.code(), Some(0), "{text}");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("not running"), "{text}");
    assert!(stdout.contains("没有存活的保留 dsh"), "{text}");
    assert!(
        retention::load_record(&config_path)
            .expect("load record")
            .is_none(),
        "死 PID 的记录应被清理"
    );
    assert!(
        !Path::new(&record.log_path).exists(),
        "死 PID 的旧日志应被清理"
    );
}

#[test]
fn offline_stop_cleans_mismatched_pid_record_without_signalling_unrelated_process() {
    let dir = TestDir::new("offline-mismatch");
    let config_path = save_test_config(&dir);
    let mut sleeper_command = Command::new("sleep");
    sleeper_command.arg("60");
    let mut sleeper = ChildGuard::spawn(sleeper_command, "unrelated sleep");
    let sleeper_pid = sleeper.pid();
    let mut fake = start_fake(&dir, &config_path, false, false);
    // 记录用无关进程的 PID，却带着 fake dsh 的启动身份：应判为 PID 复用/不匹配。
    let record = save_record_for_pid(&config_path, sleeper_pid, fake.identity.clone(), &fake.url);
    assert!(sleeper.is_running(), "无关 sleep 进程应在 stop 前存活");

    let out = run_cli(&config_path, free_port(), &["stop"]);
    let text = describe(&out);
    assert_eq!(out.status.code(), Some(0), "{text}");
    assert!(
        retention::load_record(&config_path)
            .expect("load record")
            .is_none(),
        "不匹配记录应被清理"
    );
    assert!(
        !Path::new(&record.log_path).exists(),
        "不匹配记录的日志应被清理"
    );
    assert!(
        sleeper.try_wait().is_none(),
        "不匹配的 PID 不得收到任何终止信号（sleep 仍在运行）"
    );
    fake.kill_group_and_wait();
}

#[test]
fn offline_stop_keeps_record_when_retained_dsh_ignores_sigterm() {
    let dir = TestDir::new("offline-stuck");
    let config_path = save_test_config(&dir);
    let mut fake = start_fake(&dir, &config_path, true, false);
    let record = save_record_for(&fake, &config_path);
    let record_bytes = fs::read(retention::record_path(&config_path)).expect("read record bytes");

    let out = run_cli_reaping(&mut fake.child, &config_path, free_port(), &["stop"]);
    let text = describe(&out);
    assert_ne!(out.status.code(), Some(0), "终止失败必须返回非零：{text}");
    assert!(!out.stderr.is_empty(), "终止失败应打印错误：{text}");
    assert!(
        fake.child.try_wait().is_none(),
        "fake dsh 忽略 SIGTERM，stop 返回时它仍应存活"
    );
    assert!(
        retention::load_record(&config_path)
            .expect("load record")
            .is_some(),
        "终止失败必须保留 retained-dsh.json"
    );
    assert_eq!(
        fs::read(retention::record_path(&config_path)).expect("read record after"),
        record_bytes,
        "终止失败不得改写保留记录"
    );
    assert!(Path::new(&record.log_path).exists(), "终止失败不得删除日志");

    // 清理：SIGKILL 仅用于本测试自起的、故意忽略 SIGTERM 的 fake dsh。
    fake.kill_group_and_wait();
}

#[test]
fn http_error_does_not_fall_back_to_offline_status_or_stop() {
    let dir = TestDir::new("offline-http400");
    let config_path = save_test_config(&dir);
    let mut fake = start_fake(&dir, &config_path, false, false);
    let record = save_record_for(&fake, &config_path);

    for command in ["status", "stop"] {
        let (port, server) = start_http_error_server(400);
        let out = run_cli(&config_path, port, &[command]);
        let text = describe(&out);
        server.join().expect("HTTP 400 stub 线程");
        assert_eq!(out.status.code(), Some(1), "{command} 遇 HTTP 400：{text}");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("HTTP 400"),
            "{command} 应报告 HTTP 400：{text}"
        );
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            !stdout.contains(&fake.url),
            "{command} 在 HTTP 400 时不得降级为离线输出：{text}"
        );
        assert!(
            retention::load_record(&config_path)
                .expect("load record")
                .is_some(),
            "{command} 在 HTTP 400 时不得删除记录"
        );
        assert!(
            fake.child.try_wait().is_none(),
            "{command} 在 HTTP 400 时不得触碰 dsh"
        );
        assert!(Path::new(&record.log_path).exists());
    }
    fake.kill_group_and_wait();
}

#[test]
fn offline_status_and_stop_without_record_report_not_running() {
    let dir = TestDir::new("offline-absent");
    let config_path = save_test_config(&dir);
    for command in ["status", "stop"] {
        let out = run_cli(&config_path, free_port(), &[command]);
        let text = describe(&out);
        assert_eq!(out.status.code(), Some(0), "{command}: {text}");
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(stdout.contains("not running"), "{command}: {text}");
        assert!(stdout.contains("没有存活的保留 dsh"), "{command}: {text}");
        assert!(
            retention::load_record(&config_path)
                .expect("load record")
                .is_none(),
            "无记录时不应凭空写入 retained-dsh.json"
        );
    }
}
