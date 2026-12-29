//! CB-29：进程级的退出保留、再次启动接管与在线/离线 status/stop 集成测试。
//!
//! 这些测试用真实的 dsh-web-launcher 二进制加载 fake dsh（含子进程），而不是
//! 直接驱动 Inner。覆盖：默认退出终止整棵 dsh 树；keepDshOnExit 退出后可再次
//! autoStart/普通启动接管且回填日志、不产生第二个 dsh；在线 API stop 与离线 CLI
//! status/stop 终止经身份校验的整棵树并清理保留记录/日志。
//!
//! 异常边界：SIGKILL（kill -9）、崩溃、断电不属于正常退出路径。协调器没有机会
//! 写 retained-dsh.json，本文件不把强杀后的接管或清理写成通过条件，也不保证
//! 发生异常终止时会保留任何进程。Windows 的同类真机验收见 CB-32；本文件在
//! Unix 上运行，POSIX 进程组语义不适用于 Windows。

#![cfg(unix)]
#![allow(dead_code)]

#[path = "support/mod.rs"]
mod support;

use dsh_web_launcher::config::{Config, save_config_atomic};
use serde_json::{Value, json};
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::thread;
use std::time::Duration;
use support::*;

unsafe extern "C" {
    fn kill(pid: i32, sig: i32) -> i32;
}

const LAUNCHER: &str = env!("CARGO_BIN_EXE_dsh-web-launcher");
const WAIT: Duration = Duration::from_secs(20);

/// 兜底清理本测试自己托管的 fake dsh 进程组（setsid 后 PGID == PID）。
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
            // SAFETY: 仅杀本测试通过启动器创建的 dsh 独立进程组。
            unsafe {
                let _ = kill(-p, 9);
                let _ = kill(p, 9);
            }
        }
    }
}

fn test_config(
    dsh_port: u16,
    keep_dsh_on_exit: bool,
    auto_start: bool,
    log_buffer_size: usize,
) -> Config {
    Config {
        dsh_path: Some(fake_dsh_entry().to_string_lossy().into_owned()),
        port: Some(i64::from(dsh_port)),
        auto_start,
        open_window_on_launch: false,
        keep_dsh_on_exit,
        log_buffer_size,
        ..Default::default()
    }
}

fn write_config(dir: &TestDir, cfg: &Config) -> PathBuf {
    let path = dir.join("config.json");
    save_config_atomic(&path, cfg).expect("写测试配置");
    path
}

fn base_command(dir: &TestDir, config_path: &Path, api_port: u16) -> Command {
    let mut cmd = Command::new(LAUNCHER);
    cmd.args([
        "serve",
        "--config",
        &config_path.to_string_lossy(),
        "--api-port",
        &api_port.to_string(),
        "--no-window",
    ]);
    cmd.env_remove("DSH_LAUNCHER_API_PORT")
        .env_remove("DSH_LAUNCHER_CONFIG")
        .env_remove("DSH_LAUNCHER_NPM")
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("FAKE_DSH_LOG", dir.join("fake-events.jsonl"))
        .env("FAKE_DSH_VERSION_FILE", "")
        .env("FAKE_DSH_PID_FILE", dir.join("fake-dsh.pid"))
        .env("FAKE_DSH_CHILD", "0")
        .env("FAKE_DSH_CHILD_PID_FILE", dir.join("fake-child.pid"))
        .env("FAKE_DSH_CHILD_PORT", "0")
        .env("FAKE_DSH_CHILD_LOG", dir.join("fake-child.log"))
        .env("FAKE_DSH_CHILD_HEARTBEAT_MS", "0")
        .env("FAKE_DSH_HEARTBEAT_MS", "0")
        .env("FAKE_DSH_APPEND_LOG", dir.join("fake-append.log"))
        .env("FAKE_DSH_AFTER_EXIT_MS", "0")
        .env("FAKE_DSH_READY_DELAY_MS", "20")
        .env("FAKE_DSH_NO_URL", "0")
        .env("FAKE_DSH_FAIL_START", "0")
        .env("FAKE_DSH_FAIL_CODE", "7")
        .env("FAKE_DSH_EXIT_AFTER_MS", "0")
        .env("FAKE_DSH_IGNORE_SIGNALS", "0")
        .env_remove("FAKE_NPM_FAIL")
        .env_remove("FAKE_NPM_FAIL_FILE");
    cmd
}

/// 让 fake dsh 额外拉起一个同进程组的子进程，并让根进程持续写持久日志心跳。
fn apply_child_env(cmd: &mut Command, dir: &TestDir, events: &Path, child_port: u16) {
    cmd.env("FAKE_DSH_LOG", events)
        .env("FAKE_DSH_HEARTBEAT_MS", "35")
        .env("FAKE_DSH_CHILD", "1")
        .env("FAKE_DSH_CHILD_PID_FILE", dir.join("fake-child.pid"))
        .env("FAKE_DSH_CHILD_PORT", child_port.to_string())
        .env("FAKE_DSH_CHILD_LOG", dir.join("fake-child.log"))
        .env("FAKE_DSH_CHILD_HEARTBEAT_MS", "0");
}

fn get_status(api_port: u16) -> Option<Value> {
    let reply = http_get("127.0.0.1", api_port, "/api/status").ok()?;
    if reply.status != 200 {
        return None;
    }
    serde_json::from_str(&reply.body).ok()
}

fn wait_status_state(api_port: u16, wanted: &str) -> Value {
    wait_for(DEFAULT_WAIT, || {
        let status = get_status(api_port)?;
        (status["state"].as_str() == Some(wanted)).then_some(status)
    })
    .unwrap_or_else(|| panic!("等待启动器状态 {wanted} 超时（api_port={api_port}）"))
}

fn wait_running(child: &ChildGuard, api_port: u16) -> (u32, String) {
    wait_for(DEFAULT_WAIT, || {
        let status = get_status(api_port)?;
        if status["state"] != "running" {
            return None;
        }
        let pid = status["pid"].as_u64()? as u32;
        let url = status["url"].as_str()?.to_string();
        (pid > 0 && !url.is_empty()).then_some((pid, url))
    })
    .unwrap_or_else(|| {
        panic!(
            "等待 dsh Running 超时；launcher stdout:\n{}\nstderr:\n{}",
            child.stdout().text(),
            child.stderr().text()
        )
    })
}

fn wait_child_pid(dir: &TestDir) -> u32 {
    let path = dir.join("fake-child.pid");
    wait_for(DEFAULT_WAIT, || {
        fs::read_to_string(&path).ok()?.trim().parse::<u32>().ok()
    })
    .unwrap_or_else(|| panic!("等待 fake dsh 子进程 PID 超时：{}", path.display()))
}

fn child_url(child_port: u16) -> String {
    format!("http://127.0.0.1:{child_port}/child")
}

fn wait_child_ready(child_port: u16) -> HttpReply {
    wait_for_http_ok(&child_url(child_port), DEFAULT_WAIT)
        .unwrap_or_else(|| panic!("fake dsh 子进程 HTTP 未就绪（port={child_port}）"))
}

fn post_json(port: u16, path: &str, body: &Value) -> (u16, String) {
    let body = serde_json::to_string(body).expect("序列化 POST JSON");
    let request = format!(
        "POST {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let mut stream = TcpStream::connect(("127.0.0.1", port)).expect("连接启动器 API");
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .expect("设置读超时");
    stream.write_all(request.as_bytes()).expect("发送 POST");
    let mut raw = String::new();
    stream.read_to_string(&mut raw).expect("读取 POST 响应");
    let status = raw
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse::<u16>().ok())
        .unwrap_or_else(|| panic!("无法解析 HTTP 响应：{raw}"));
    let body = raw
        .split_once("\r\n\r\n")
        .map(|(_, body)| body.to_string())
        .unwrap_or_default();
    (status, body)
}

fn read_record(dir: &TestDir) -> Value {
    let path = dir.join("retained-dsh.json");
    let text = fs::read_to_string(&path)
        .unwrap_or_else(|err| panic!("读取保留记录 {} 失败：{err}", path.display()));
    serde_json::from_str(&text).expect("保留记录应为 JSON")
}

fn append_marker(path: &Path, marker: &str) {
    let existing = fs::read_to_string(path).unwrap_or_default();
    let prefix = if existing.ends_with('\n') { "" } else { "\n" };
    let mut file = OpenOptions::new()
        .append(true)
        .open(path)
        .unwrap_or_else(|err| panic!("打开 {} 追加失败：{err}", path.display()));
    file.write_all(format!("{prefix}{marker}\n").as_bytes())
        .expect("追加回填标记");
    file.flush().expect("flush 回填标记");
}

fn wait_logs_contains(api_port: u16, needle: &str) -> Value {
    wait_for(DEFAULT_WAIT, || {
        let reply = http_get("127.0.0.1", api_port, "/api/logs").ok()?;
        if reply.status != 200 {
            return None;
        }
        let value: Value = serde_json::from_str(&reply.body).ok()?;
        let lines = value.get("lines")?.as_array()?;
        lines
            .iter()
            .any(|line| {
                line.get("text")
                    .and_then(Value::as_str)
                    .is_some_and(|text| text.contains(needle))
            })
            .then_some(value)
    })
    .unwrap_or_else(|| {
        panic!("GET /api/logs 未在 {DEFAULT_WAIT:?} 内回填标记 {needle:?}（api_port={api_port}）")
    })
}

fn cli_command(config_path: &Path, api_port: u16, args: &[&str]) -> Command {
    let mut cmd = Command::new(LAUNCHER);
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

#[test]
fn default_exit_stops_dsh_with_its_child_tree_and_never_retains() {
    let dir = TestDir::new("retention-integration-keep-false");
    let ports = free_ports(3);
    let (api_port, dsh_port, child_port) = (ports[0], ports[1], ports[2]);
    let config_path = write_config(&dir, &test_config(dsh_port, false, true, 200));
    let events = dir.join("fake-events.jsonl");
    let mut cmd = base_command(&dir, &config_path, api_port);
    apply_child_env(&mut cmd, &dir, &events, child_port);
    let mut launcher = ChildGuard::spawn(cmd, "retention-integration-keep-false");

    let (dsh_pid, _url) = wait_running(&launcher, api_port);
    let mut cleanup = GroupCleanup::new(dsh_pid);
    let child_pid = wait_child_pid(&dir);
    assert_ne!(child_pid, dsh_pid, "子进程 PID 必须不同于 dsh 根进程");
    wait_child_ready(child_port);
    assert!(pid_alive(child_pid), "fake dsh 子进程应活着");

    assert!(send_signal(launcher.pid(), SIGTERM), "向启动器发送 SIGTERM");
    let status = launcher
        .wait_timeout(Duration::from_secs(20))
        .unwrap_or_else(|| {
            panic!(
                "启动器未在 SIGTERM 后退出；stdout:\n{}\nstderr:\n{}",
                launcher.stdout().text(),
                launcher.stderr().text()
            )
        });
    assert!(
        status.success(),
        "默认退出应成功：status={status:?}\nstdout:\n{}\nstderr:\n{}",
        launcher.stdout().text(),
        launcher.stderr().text()
    );
    assert!(
        wait_until(DEFAULT_WAIT, || !pid_alive(dsh_pid)
            && !pid_alive(child_pid)),
        "keepDshOnExit=false 时退出应终止 dsh 根进程和子进程"
    );
    assert!(
        launcher.stdout().text().contains("已停止 dsh"),
        "退出报告应说明已停止 dsh：{}",
        launcher.stdout().text()
    );
    assert!(
        launcher.stderr().text().contains("收到退出信号（SIGTERM）"),
        "应记录 SIGTERM：{}",
        launcher.stderr().text()
    );
    assert!(
        !dir.join("retained-dsh.json").exists(),
        "默认退出不得遗留 retained-dsh.json"
    );
    cleanup.disarm();
}

/// 退出时保留的 dsh 在再次启动时应被接管（autoStart=true 与 false 两种配置）。
/// 接管不得 spawn 第二个 dsh/子进程；日志要从原持久文件回填，然后 online stop
/// 仍能终止整个验证过的 dsh 进程树并清理记录。
fn keep_true_relaunch_adopts(label: &str, auto_start: bool) {
    let dir = TestDir::new(label);
    let ports = free_ports(4);
    let (api_port, api_port2, dsh_port, child_port) = (ports[0], ports[1], ports[2], ports[3]);
    // 首次启动总是 autoStart=true 来拉起 dsh；第二次启动前再把它改成目标
    // auto_start，验证 autoStart=true / false 两种配置下都能接管存活 dsh。
    let mut cfg = test_config(dsh_port, true, true, 200);
    let mut config_path = write_config(&dir, &cfg);
    let events = dir.join("first-events.jsonl");
    let events2 = dir.join("second-events.jsonl");

    let mut cmd = base_command(&dir, &config_path, api_port);
    apply_child_env(&mut cmd, &dir, &events, child_port);
    let mut launcher = ChildGuard::spawn(cmd, format!("{label}-first"));

    let (dsh_pid, url) = wait_running(&launcher, api_port);
    let mut cleanup = GroupCleanup::new(dsh_pid);
    let child_pid = wait_child_pid(&dir);
    assert_ne!(child_pid, dsh_pid);
    wait_child_ready(child_port);
    let initial_status = get_status(api_port).expect("初始 status");
    let started_at = initial_status["startedAt"].clone();
    assert!(
        !started_at.is_null(),
        "初始 status 应带 startedAt：{initial_status}"
    );
    assert_eq!(
        events_named(&events, "start").len(),
        1,
        "首次启动应只向 fake dsh 发出一个 start 事件"
    );

    assert!(send_signal(launcher.pid(), SIGTERM), "向启动器发送 SIGTERM");
    let exit = launcher
        .wait_timeout(Duration::from_secs(20))
        .unwrap_or_else(|| {
            panic!(
                "keepDshOnExit=true 时启动器未退出；stdout:\n{}\nstderr:\n{}",
                launcher.stdout().text(),
                launcher.stderr().text()
            )
        });
    assert!(
        exit.success(),
        "保留退出应成功：status={exit:?}\nstdout:\n{}\nstderr:\n{}",
        launcher.stdout().text(),
        launcher.stderr().text()
    );
    assert!(
        launcher.stdout().text().contains("已保留 dsh 后台进程"),
        "退出报告应说明保留：{}",
        launcher.stdout().text()
    );

    let record = read_record(&dir);
    assert_eq!(record["state"], "retained");
    assert_eq!(record["pid"].as_u64(), Some(u64::from(dsh_pid)));
    assert_eq!(record["url"].as_str(), Some(url.as_str()));
    let log_path = PathBuf::from(
        record["logPath"]
            .as_str()
            .expect("保留记录应有 logPath 字段"),
    );
    assert!(log_path.is_file(), "持久日志应存在：{}", log_path.display());
    assert!(pid_alive(dsh_pid), "保留退出后 dsh 根进程应存活");
    assert!(pid_alive(child_pid), "保留退出后 dsh 子进程应存活");
    assert!(
        wait_for_http_ok(&url, DEFAULT_WAIT).is_some(),
        "保留退出后原 dsh URL 应继续服务"
    );
    wait_child_ready(child_port);
    let before = fs::metadata(&log_path).expect("读取持久日志元数据").len();
    assert!(
        wait_until(Duration::from_secs(3), || {
            fs::metadata(&log_path)
                .map(|meta| meta.len() > before)
                .unwrap_or(false)
        }),
        "保留期间 dsh 应继续向持久日志追加输出（before={before}）"
    );

    let marker = format!("retention-integration-backfill-{}", label);
    append_marker(&log_path, &marker);

    // 在第一次退出后把 autoStart 改成目标值（auto_start=false 是“关闭
    // autoStart 后仍须接管”的对照）。改配置不得影响已经保存的保留记录。
    cfg.auto_start = auto_start;
    config_path = write_config(&dir, &cfg);
    assert_eq!(read_record(&dir)["state"], "retained");

    // 第二次启动：config 的 auto_start = auto_start。若自动启动误触发，
    // 新的 fake dsh 会把 start 事件写进 events2，下面会明确失败。
    let mut cmd2 = base_command(&dir, &config_path, api_port2);
    apply_child_env(&mut cmd2, &dir, &events2, child_port);
    let mut launcher2 = ChildGuard::spawn(cmd2, format!("{label}-second"));

    let (pid2, url2) = wait_running(&launcher2, api_port2);
    assert_eq!(pid2, dsh_pid, "再次启动必须接管同一个 dsh PID");
    assert_eq!(url2, url, "接管后应使用原来记录的 URL");
    assert!(
        launcher2
            .stdout()
            .wait_for_line("已接管保留的 dsh", DEFAULT_WAIT)
            .is_some(),
        "再次启动应报告接管；stdout={:?}",
        launcher2.stdout().text()
    );
    let after = wait_status_state(api_port2, "running");
    assert_eq!(after["pid"].as_u64(), Some(u64::from(dsh_pid)));
    assert_eq!(after["startedAt"], started_at, "接管应保留最初 startedAt");
    let logs = wait_logs_contains(api_port2, &marker);
    let lines = logs["lines"].as_array().expect("/api/logs lines 数组");
    assert!(
        !lines.is_empty() && lines.len() <= 200,
        "接管回填/跟随的日志不得超过 logBufferSize：len={}",
        lines.len()
    );

    // 给 autoStart（若错误触发）和后台任务足够时间落定，再确认没有新 dsh。
    thread::sleep(Duration::from_millis(650));
    assert!(
        events_named(&events2, "start").is_empty(),
        "接管后 autoStart 不得再启动一个 dsh：{:?}",
        events_named(&events2, "start")
    );
    assert!(
        events_named(&events2, "child-spawned").is_empty(),
        "接管不得再次拉起 dsh 子进程：{:?}",
        events_named(&events2, "child-spawned")
    );
    assert_eq!(
        get_status(api_port2).expect("接管后 status")["pid"].as_u64(),
        Some(u64::from(dsh_pid))
    );
    assert!(pid_alive(dsh_pid) && pid_alive(child_pid));
    assert!(launcher2.is_running(), "接管后启动器应作为唯一管理者运行");

    // online stop：只停被接管的 dsh 树，不退出启动器。
    let (code, body) = post_json(api_port2, "/api/stop", &json!({}));
    let parsed: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
    assert_eq!(code, 200, "POST /api/stop 应返回 200：body={body:?}");
    assert_eq!(parsed["state"], "stopped", "stop 响应应为 stopped：{body}");
    let stopped = wait_status_state(api_port2, "stopped");
    assert_eq!(stopped["state"], "stopped");
    assert!(
        wait_until(DEFAULT_WAIT, || !pid_alive(dsh_pid)
            && !pid_alive(child_pid)),
        "online stop 必须终止接管 dsh 的根进程和子进程"
    );
    assert!(
        !dir.join("retained-dsh.json").exists(),
        "online stop 后保留记录应删除"
    );
    assert!(!log_path.exists(), "online stop 后该运行日志应删除");
    assert!(launcher2.is_running(), "online stop 不得让启动器退出");
    let health = http_get("127.0.0.1", api_port2, "/api/health").expect("stop 后 health");
    assert_eq!(health.status, 200, "stop 后启动器 API 应仍可用");

    // 收尾：state=stopped 下正常退出不写新记录。
    assert!(
        send_signal(launcher2.pid(), SIGTERM),
        "停止后向启动器发送 SIGTERM"
    );
    let exit2 = launcher2
        .wait_timeout(Duration::from_secs(20))
        .unwrap_or_else(|| {
            panic!(
                "停止 dsh 后启动器未退出：stderr={}",
                launcher2.stderr().text()
            )
        });
    assert!(exit2.success(), "停止 dsh 后退出启动器应成功：{exit2:?}");
    cleanup.disarm();
}

#[test]
fn keep_true_relaunch_with_autostart_enabled_adopts_without_spawn() {
    keep_true_relaunch_adopts("retention-integration-adopt-auto", true);
}

#[test]
fn keep_true_relaunch_with_autostart_disabled_adopts_without_spawn() {
    keep_true_relaunch_adopts("retention-integration-adopt-plain", false);
}

#[test]
fn retained_tree_is_visible_and_stoppable_by_offline_cli() {
    let dir = TestDir::new("retention-integration-offline");
    let ports = free_ports(3);
    let (api_port, dsh_port, child_port) = (ports[0], ports[1], ports[2]);
    let config_path = write_config(&dir, &test_config(dsh_port, true, true, 200));
    let events = dir.join("first-events.jsonl");
    let mut cmd = base_command(&dir, &config_path, api_port);
    apply_child_env(&mut cmd, &dir, &events, child_port);
    let mut launcher = ChildGuard::spawn(cmd, "retention-integration-offline");

    let (dsh_pid, url) = wait_running(&launcher, api_port);
    let mut cleanup = GroupCleanup::new(dsh_pid);
    let child_pid = wait_child_pid(&dir);
    assert_ne!(child_pid, dsh_pid);
    wait_child_ready(child_port);

    assert!(send_signal(launcher.pid(), SIGTERM), "向启动器发送 SIGTERM");
    let exit = launcher
        .wait_timeout(Duration::from_secs(20))
        .unwrap_or_else(|| panic!("启动器未退出：stderr={}", launcher.stderr().text()));
    assert!(exit.success(), "保留退出应成功：{exit:?}");
    let record = read_record(&dir);
    assert_eq!(record["state"], "retained");
    assert_eq!(record["pid"].as_u64(), Some(u64::from(dsh_pid)));
    assert_eq!(record["url"].as_str(), Some(url.as_str()));
    let log_path = PathBuf::from(record["logPath"].as_str().expect("logPath"));
    assert!(log_path.is_file());
    assert!(pid_alive(dsh_pid) && pid_alive(child_pid));
    assert!(wait_for_http_ok(&url, DEFAULT_WAIT).is_some());
    wait_child_ready(child_port);

    // 给 CLI 一个无人监听的端口：只有连接失败才允许离线回退。
    let offline_api_port = free_port();
    let config_before = fs::read(&config_path).expect("读取离线前配置");
    let starts_before = events_named(&events, "start").len();
    let status = run_cli(&config_path, offline_api_port, &["status"]);
    let status_text = describe(&status);
    assert_eq!(
        status.status.code(),
        Some(0),
        "离线 status 应退出 0：{status_text}"
    );
    let status_stdout = String::from_utf8_lossy(&status.stdout);
    assert!(
        status_stdout.contains("retained"),
        "离线 status 应报告 retained：{status_text}"
    );
    assert!(
        status_stdout.contains(&format!("pid: {dsh_pid}")),
        "离线 status 应报告 PID：{status_text}"
    );
    assert!(
        status_stdout.contains(&url),
        "离线 status 应报告 URL：{status_text}"
    );
    assert_eq!(
        fs::read(&config_path).expect("读取离线后配置"),
        config_before,
        "离线 status 不得改配置"
    );
    assert!(
        pid_alive(dsh_pid) && pid_alive(child_pid),
        "离线 status 不得触碰进程"
    );
    assert_eq!(
        events_named(&events, "start").len(),
        starts_before,
        "离线 status 不得启动 dsh"
    );

    let stop = run_cli(&config_path, offline_api_port, &["stop"]);
    let stop_text = describe(&stop);
    assert_eq!(
        stop.status.code(),
        Some(0),
        "离线 stop 应退出 0：{stop_text}"
    );
    let stop_stdout = String::from_utf8_lossy(&stop.stdout);
    assert!(
        stop_stdout.contains("stopped"),
        "离线 stop 应报告 stopped：{stop_text}"
    );
    assert!(
        wait_until(DEFAULT_WAIT, || !pid_alive(dsh_pid)
            && !pid_alive(child_pid)),
        "离线 stop 必须终止经身份校验的保留 dsh 整棵树"
    );
    assert!(
        !dir.join("retained-dsh.json").exists(),
        "离线 stop 后记录应删除"
    );
    assert!(!log_path.exists(), "离线 stop 后该运行日志应删除");
    assert_eq!(
        events_named(&events, "start").len(),
        starts_before,
        "离线 stop 不得启动 dsh"
    );
    cleanup.disarm();
}
