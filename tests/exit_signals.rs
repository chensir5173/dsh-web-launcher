#![cfg(unix)]
//! CB-21：真实启动器二进制的显式退出信号集成测试（POSIX SIGINT/SIGTERM）。
//! 验证信号进入协调器、收尾结果、保持 dsh 与否、无界面退出守卫以及重复信号不确认。
//! Windows 的 Ctrl+C 使用同一协调器路径，但原生信号投递需在 Windows 验收。

#[allow(dead_code)]
#[path = "support/mod.rs"]
mod support;

use dsh_web_launcher::config::{Config, save_config_atomic};
use serde_json::Value;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::thread;
use std::time::Duration;
use support::*;

/// 兜底清理测试里被启动器保留（启动器退出后无人管理）的 dsh 进程组。
struct KillOnDrop(Option<u32>);

impl KillOnDrop {
    fn new(pid: u32) -> Self {
        Self(Some(pid))
    }

    fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        if let Some(pid) = self.0 {
            force_kill_tree(pid);
        }
    }
}

fn force_kill_tree(pid: u32) {
    unsafe extern "C" {
        fn kill(pid: i32, sig: i32) -> i32;
    }
    if pid > 1 && pid <= i32::MAX as u32 {
        let p = pid as i32;
        unsafe {
            kill(-p, SIGKILL);
            kill(p, SIGKILL);
        }
    }
}

fn base_config(dsh_port: u16, keep_dsh_on_exit: bool) -> Config {
    Config {
        dsh_path: Some(fake_dsh_entry().to_string_lossy().into_owned()),
        port: Some(i64::from(dsh_port)),
        auto_start: true,
        open_window_on_launch: false,
        keep_dsh_on_exit,
        log_buffer_size: 200,
        ..Default::default()
    }
}

fn write_config(dir: &TestDir, cfg: &Config) -> PathBuf {
    let path = dir.join("config.json");
    save_config_atomic(&path, cfg).expect("写测试配置");
    path
}

fn base_command(dir: &TestDir, config_path: &Path, api_port: u16) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_dsh-web-launcher"));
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

fn get_status(api_port: u16) -> Option<Value> {
    let reply = http_get("127.0.0.1", api_port, "/api/status").ok()?;
    if reply.status != 200 {
        return None;
    }
    serde_json::from_str(&reply.body).ok()
}

/// 等待 fake dsh 就绪，返回 (dsh pid, url)；失败时带上 launcher 日志。
fn wait_running(child: &ChildGuard, api_port: u16) -> (u32, String) {
    wait_for(DEFAULT_WAIT, || {
        let Some(status) = get_status(api_port) else {
            return None;
        };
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

fn post_json(port: u16, path: &str, body: &Value) -> (u16, String) {
    let body = serde_json::to_string(body).expect("序列化 POST JSON");
    let request = format!(
        "POST {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let mut stream = TcpStream::connect(("127.0.0.1", port)).expect("连接启动器 API");
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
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

fn stderr_occurrences(child: &ChildGuard, needle: &str) -> usize {
    child
        .stderr()
        .lines()
        .iter()
        .filter(|line| line.contains(needle))
        .count()
}

fn wait_stderr_count(child: &ChildGuard, needle: &str, count: usize, timeout: Duration) -> bool {
    wait_until(timeout, || stderr_occurrences(child, needle) >= count)
}

#[test]
fn sigterm_keep_false_stops_dsh_and_exits_zero() {
    let dir = TestDir::new("exit-signals-term");
    let ports = free_ports(2);
    let (api_port, dsh_port) = (ports[0], ports[1]);
    let config_path = write_config(&dir, &base_config(dsh_port, false));
    let mut child = ChildGuard::spawn(
        base_command(&dir, &config_path, api_port),
        "exit-signals-term",
    );

    let (dsh_pid, _url) = wait_running(&child, api_port);
    let mut dsh_guard = KillOnDrop::new(dsh_pid);
    assert!(send_signal(child.pid(), SIGTERM), "向启动器发送 SIGTERM");

    let status = child
        .wait_timeout(Duration::from_secs(15))
        .unwrap_or_else(|| {
            panic!(
                "启动器未在 SIGTERM 后退出；stdout:\n{}\nstderr:\n{}",
                child.stdout().text(),
                child.stderr().text()
            )
        });
    assert!(
        status.success(),
        "SIGTERM 收尾应成功退出：status={status:?}\nstdout:\n{}\nstderr:\n{}",
        child.stdout().text(),
        child.stderr().text()
    );
    assert!(
        wait_until(DEFAULT_WAIT, || !pid_alive(dsh_pid)),
        "keep=false 时 SIGTERM 收尾必须停止 dsh（pid={dsh_pid}）"
    );
    dsh_guard.disarm();

    let stdout = child.stdout().text();
    let stderr = child.stderr().text();
    assert!(
        stdout.contains("已停止 dsh"),
        "退出报告应包含停止结果：{stdout}"
    );
    assert!(
        stderr.contains("收到退出信号（SIGTERM）"),
        "应记录收到 SIGTERM：{stderr}"
    );
    assert!(
        !dir.join("retained-dsh.json").exists(),
        "keep=false 不得遗留保留记录"
    );
}

#[test]
fn sigint_keep_true_retains_running_dsh_and_log_keeps_growing() {
    let dir = TestDir::new("exit-signals-int");
    let ports = free_ports(2);
    let (api_port, dsh_port) = (ports[0], ports[1]);
    let config_path = write_config(&dir, &base_config(dsh_port, true));
    let events = dir.join("fake-events.jsonl");
    let mut cmd = base_command(&dir, &config_path, api_port);
    cmd.env("FAKE_DSH_HEARTBEAT_MS", "40")
        .env("FAKE_DSH_LOG", &events);
    let mut child = ChildGuard::spawn(cmd, "exit-signals-int");

    let (dsh_pid, _url) = wait_running(&child, api_port);
    let mut dsh_guard = KillOnDrop::new(dsh_pid);
    assert!(send_signal(child.pid(), SIGINT), "向启动器发送 SIGINT");
    let status = child
        .wait_timeout(Duration::from_secs(15))
        .unwrap_or_else(|| {
            panic!(
                "启动器未在 SIGINT 后退出；stdout:\n{}\nstderr:\n{}",
                child.stdout().text(),
                child.stderr().text()
            )
        });
    assert!(
        status.success(),
        "SIGINT 收尾应成功退出：status={status:?}\nstdout:\n{}\nstderr:\n{}",
        child.stdout().text(),
        child.stderr().text()
    );
    let stdout = child.stdout().text();
    let stderr = child.stderr().text();
    assert!(
        stdout.contains("已保留 dsh 后台进程"),
        "退出报告应说明保留 dsh：{stdout}"
    );
    assert!(
        stderr.contains("收到退出信号（SIGINT）"),
        "应记录收到 SIGINT：{stderr}"
    );

    let record_path = dir.join("retained-dsh.json");
    let record: Value = serde_json::from_str(
        &std::fs::read_to_string(&record_path).expect("保留记录必须已原子落盘"),
    )
    .expect("保留记录应为 JSON");
    assert_eq!(record["state"], "retained");
    assert_eq!(record["pid"].as_u64(), Some(u64::from(dsh_pid)));
    let identity = &record["identity"];
    assert!(
        identity["platform"].as_str().is_some_and(|s| !s.is_empty()),
        "保留记录应带平台身份：{record}"
    );
    assert!(
        identity["startToken"]
            .as_str()
            .is_some_and(|s| !s.is_empty()),
        "保留记录应带 OS 启动标识：{record}"
    );
    assert!(
        identity["executable"]
            .as_str()
            .is_some_and(|s| !s.is_empty()),
        "保留记录应带可执行文件绝对路径：{record}"
    );
    assert!(
        record["url"]
            .as_str()
            .is_some_and(|url| url.starts_with("http://127.0.0.1:")),
        "保留记录应带 dsh URL：{record}"
    );
    let log_path = PathBuf::from(record["logPath"].as_str().expect("保留记录应带日志路径"));
    assert!(
        log_path.is_file(),
        "保留日志文件应存在：{}",
        log_path.display()
    );
    assert!(
        pid_alive(dsh_pid),
        "keep=true 时 dsh 应在启动器退出后继续存活"
    );

    let before = std::fs::metadata(&log_path).expect("读取日志元数据").len();
    assert!(
        wait_until(Duration::from_secs(3), || {
            std::fs::metadata(&log_path)
                .map(|meta| meta.len() > before)
                .unwrap_or(false)
        }),
        "保留的 dsh 仍存活，持久日志应继续追加（before={before}）"
    );
    assert!(pid_alive(dsh_pid), "验证日志增长后 dsh 仍应存活");

    force_kill_tree(dsh_pid);
    assert!(
        wait_until(DEFAULT_WAIT, || !pid_alive(dsh_pid)),
        "清理后保留 dsh 进程组应消失"
    );
    dsh_guard.disarm();
}

#[test]
fn repeated_signals_respect_no_ui_guard_then_new_signal_after_operation_completes_finalizes() {
    let dir = TestDir::new("exit-signals-guard");
    let ports = free_ports(2);
    let (api_port, dsh_port) = (ports[0], ports[1]);
    let config_path = write_config(&dir, &base_config(dsh_port, false));

    let npm_script = repo_root()
        .join("tests")
        .join("fake-npm")
        .join("fake-npm.mjs");
    let script_text = npm_script.to_string_lossy();
    assert!(
        !script_text.contains('\''),
        "仓库路径不应包含单引号：{script_text}"
    );
    let wrapper = dir.join("fake-npm-wrapper.sh");
    std::fs::write(
        &wrapper,
        format!("#!/bin/sh\nexec node '{script_text}' \"$@\"\n"),
    )
    .expect("写 fake npm wrapper");
    std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755))
        .expect("chmod wrapper");

    let npm_log = dir.join("fake-npm.jsonl");
    let dsh_events = dir.join("fake-events.jsonl");
    let mut cmd = base_command(&dir, &config_path, api_port);
    cmd.env("DSH_LAUNCHER_NPM", &wrapper)
        .env("FAKE_NPM_LOG", &npm_log)
        .env("FAKE_NPM_DELAY_MS", "1500")
        .env("FAKE_DSH_LOG", &dsh_events);
    let mut child = ChildGuard::spawn(cmd, "exit-signals-guard");

    let (dsh_pid, _url) = wait_running(&child, api_port);
    let mut dsh_guard = KillOnDrop::new(dsh_pid);
    let (post_status, post_body) = post_json(
        api_port,
        "/api/upgrade",
        &serde_json::json!({"version": "0.2.2-rc.5", "restart": false}),
    );
    assert_eq!(post_status, 202, "升级请求应被接受：{post_body}");

    assert!(
        wait_for(DEFAULT_WAIT, || {
            let status = get_status(api_port)?;
            (status["upgrading"] == true).then_some(())
        })
        .is_some(),
        "等待受保护升级操作进入安装阶段超时；stdout:\n{}\nstderr:\n{}",
        child.stdout().text(),
        child.stderr().text()
    );

    assert!(
        send_signal(child.pid(), SIGTERM),
        "升级中发送第一次 SIGTERM"
    );
    assert!(
        wait_stderr_count(&child, "BlockedNoUi", 1, Duration::from_secs(3)),
        "无界面活动操作应进入带原因的退出守卫；stderr:\n{}",
        child.stderr().text()
    );
    assert!(
        child.is_running(),
        "无界面退出守卫必须保持启动器运行，不得自行确认退出"
    );
    assert!(
        pid_alive(dsh_pid),
        "活动升级操作未停止 dsh 时，退出守卫不得杀死仍在运行的 dsh（pid={dsh_pid}）"
    );

    assert!(
        send_signal(child.pid(), SIGTERM),
        "升级中发送第二次 SIGTERM"
    );
    assert!(
        child
            .wait_for_stderr("仍是同一个退出守卫", Duration::from_secs(3))
            .is_some(),
        "重复信号必须合并到同一个退出守卫；stderr:\n{}",
        child.stderr().text()
    );
    let duplicate_logs = stderr_occurrences(&child, "仍是同一个退出守卫");
    assert!(
        duplicate_logs >= 1,
        "第二次信号应记录重复信号未确认：{duplicate_logs}"
    );
    assert!(child.is_running(), "重复信号不得强行退出");
    let mid_status = get_status(api_port).expect("守卫期间状态 API 仍可用");
    assert_eq!(
        mid_status["upgrading"], true,
        "第二次信号后升级应仍在进行：{mid_status}"
    );
    assert_eq!(
        mid_status["state"], "running",
        "dsh 应仍由升级操作保留运行：{mid_status}"
    );
    assert!(pid_alive(dsh_pid), "重复信号不得杀死运行中的 dsh");

    assert!(
        wait_for(Duration::from_secs(15), || {
            let status = get_status(api_port)?;
            (status["upgrading"] == false).then_some(())
        })
        .is_some(),
        "等待升级完成超时；stdout:\n{}\nstderr:\n{}",
        child.stdout().text(),
        child.stderr().text()
    );
    let finished_status = get_status(api_port).expect("升级结束后状态 API 可用");
    assert_eq!(
        finished_status["upgrade"]["phase"], "done",
        "fake npm 升级应完成：{finished_status}"
    );
    thread::sleep(Duration::from_millis(300));
    assert!(
        child.is_running(),
        "活动操作结束不得自动确认或重试退出守卫；stdout:\n{}\nstderr:\n{}",
        child.stdout().text(),
        child.stderr().text()
    );
    assert!(
        pid_alive(dsh_pid),
        "restart=false 的升级完成应保留原 dsh 运行，且不得自动确认或退出"
    );

    let third = send_signal(child.pid(), SIGTERM);
    assert!(third, "活动操作结束后发送新的 SIGTERM");
    let status = child
        .wait_timeout(Duration::from_secs(15))
        .unwrap_or_else(|| {
            panic!(
                "新信号重新评估无界面退出守卫后应完成收尾；stdout:\n{}\nstderr:\n{}",
                child.stdout().text(),
                child.stderr().text()
            )
        });
    assert!(
        status.success(),
        "收尾应成功退出：status={status:?}\nstdout:\n{}\nstderr:\n{}",
        child.stdout().text(),
        child.stderr().text()
    );
    let stderr = child.stderr().text();
    assert!(
        stderr.contains("按新的退出信号重新评估"),
        "新信号应记录对无界面旧守卫的重新评估：{stderr}"
    );
    assert_eq!(
        stderr_occurrences(&child, "已进入退出守卫"),
        1,
        "重复信号应复用同一守卫，不得重复创建守卫：{stderr}"
    );
    assert!(
        wait_until(DEFAULT_WAIT, || !pid_alive(dsh_pid)),
        "第三次信号凭确认后的 keep=false 收尾才停止 dsh"
    );
    dsh_guard.disarm();
    assert!(
        npm_log.is_file(),
        "升级安装应真实调用 fake npm：wrapper={} npmLog={} finishedStatus={finished_status}\nstdout:\n{}\nstderr:\n{stderr}",
        wrapper.display(),
        npm_log.display(),
        child.stdout().text(),
    );
    assert!(
        !dir.join("retained-dsh.json").exists(),
        "keep=false 且升级已停止 dsh，不应留下保留记录"
    );
}
