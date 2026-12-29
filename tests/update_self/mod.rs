//! CR-26 Windows 真实进程集成测试的本地 helper。
//! 只拥有并清理本测试自己创建的 launcher / fake-dsh PID；不 tasklist、不碰未知进程。
#![allow(dead_code)]
pub mod update_flow;

use crate::support::{self, ChildGuard, TestDir};
use dsh_web_launcher::config::{Config, save_config_atomic};
use dsh_web_launcher::retention;
use std::fs;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;
use windows_sys::Win32::Foundation::CloseHandle;
use windows_sys::Win32::System::Threading::{OpenProcess, PROCESS_TERMINATE, TerminateProcess};

pub const CREATE_NEW_PROCESS_GROUP_FLAG: u32 = 0x0000_0200;
pub const CREATE_NEW_CONSOLE_FLAG: u32 = 0x0000_0010;

pub fn kill_pid(pid: u32) {
    if pid == 0 {
        return;
    }
    unsafe {
        let h = OpenProcess(PROCESS_TERMINATE, 0, pid);
        if !h.is_null() {
            TerminateProcess(h, 1);
            CloseHandle(h);
        }
    }
}

// Keep the generated helper ASCII-only: Windows PowerShell 5.1 reads BOM-less .ps1 with ANSI.
const CTRL_C_SCRIPT: &str = r#"param([Parameter(Mandatory=$true)][int]$TargetPid)
$ErrorActionPreference = 'Stop'
Add-Type @"
using System;
using System.Runtime.InteropServices;
public static class Cr26CtrlSender {
    [DllImport("kernel32.dll", SetLastError=true)] public static extern bool FreeConsole();
    [DllImport("kernel32.dll", SetLastError=true)] public static extern bool AttachConsole(uint dwProcessId);
    [DllImport("kernel32.dll", SetLastError=true)] public static extern bool GenerateConsoleCtrlEvent(uint dwCtrlEvent, uint dwProcessGroupId);
    [DllImport("kernel32.dll", SetLastError=true)] public static extern bool SetConsoleCtrlHandler(IntPtr handler, bool add);
}
"@
[Cr26CtrlSender]::FreeConsole() | Out-Null
if (-not [Cr26CtrlSender]::AttachConsole([uint32]$TargetPid)) {
    Write-Error "AttachConsole($TargetPid) failed: $([Runtime.InteropServices.Marshal]::GetLastWin32Error())"
    exit 2
}
# The helper ignores Ctrl+C for itself so its exit status stays observable.
if (-not [Cr26CtrlSender]::SetConsoleCtrlHandler([IntPtr]::Zero, $true)) {
    Write-Error "SetConsoleCtrlHandler failed: $([Runtime.InteropServices.Marshal]::GetLastWin32Error())"
    exit 3
}
if (-not [Cr26CtrlSender]::GenerateConsoleCtrlEvent(0, 0)) {
    Write-Error "GenerateConsoleCtrlEvent failed: $([Runtime.InteropServices.Marshal]::GetLastWin32Error())"
    exit 4
}
Start-Sleep -Milliseconds 200
exit 0
"#;

pub struct Sandbox {
    pub temp: TestDir,
    pub config: PathBuf,
    pub api_port: u16,
    pub dsh_port: u16,
    pub fake_log: PathBuf,
    pub append_log: PathBuf,
    pub pid_file: PathBuf,
    pub launcher: Option<ChildGuard>,
    pub owned_pids: Vec<u32>,
    pub env: Vec<(String, String)>,
    pub launcher_stdout: Vec<String>,
    pub ctrl_script: PathBuf,
}

impl Sandbox {
    pub fn new(label: &str) -> Sandbox {
        let temp = TestDir::new(label);
        let ports = support::free_ports(2);
        let api_port = ports[0];
        let dsh_port = ports[1];
        let config = temp.join("config.json");
        let cfg = Config {
            dsh_path: Some(support::fake_dsh_entry().to_string_lossy().into_owned()),
            host: Some("127.0.0.1".into()),
            port: Some(dsh_port as i64),
            auto_start: false,
            open_window_on_launch: false,
            keep_dsh_on_exit: false,
            auto_check_launcher_updates: false,
            ..Config::default()
        };
        save_config_atomic(&config, &cfg).expect("save test config");
        let fake_log = temp.join("fake-events.jsonl");
        let append_log = temp.join("fake-runtime.log");
        let pid_file = temp.join("fake.pid");
        let ctrl_script = temp.join("send_ctrl_c.ps1");
        fs::write(&ctrl_script, CTRL_C_SCRIPT).expect("write ctrl-c helper script");
        let mut env = vec![
            (
                "FAKE_DSH_LOG".to_string(),
                fake_log.to_string_lossy().into_owned(),
            ),
            (
                "FAKE_DSH_APPEND_LOG".to_string(),
                append_log.to_string_lossy().into_owned(),
            ),
            (
                "FAKE_DSH_PID_FILE".to_string(),
                pid_file.to_string_lossy().into_owned(),
            ),
            ("FAKE_DSH_READY_DELAY_MS".to_string(), "120".to_string()),
            ("FAKE_DSH_HEARTBEAT_MS".to_string(), "150".to_string()),
            ("FAKE_DSH_EXIT_AFTER_MS".to_string(), "0".to_string()),
        ];
        // 防止外部环境变量意外改变语义。
        for k in [
            "FAKE_DSH_NO_URL",
            "FAKE_DSH_FAIL_START",
            "FAKE_DSH_IGNORE_SIGNALS",
        ] {
            env.push((k.to_string(), "0".to_string()));
        }
        Sandbox {
            temp,
            config,
            api_port,
            dsh_port,
            fake_log,
            append_log,
            pid_file,
            launcher: None,
            owned_pids: Vec::new(),
            env,
            launcher_stdout: Vec::new(),
            ctrl_script,
        }
    }

    pub fn set_env(&mut self, key: &str, value: &str) {
        self.env.retain(|(k, _)| k != key);
        self.env.push((key.to_string(), value.to_string()));
    }

    pub fn spawn_served(&mut self) {
        let exe = PathBuf::from(env!("CARGO_BIN_EXE_dsh-web-launcher"));
        self.spawn_served_exe(&exe);
    }

    /// 启动指定真实 launcher 可执行文件（普通测试用构建，或临时受管安装目录内的副本）。
    pub fn spawn_served_exe(&mut self, exe: &Path) {
        assert!(self.launcher.is_none(), "launcher 已启动");
        // 后台 job 启动的进程可能继承「忽略 Ctrl+C」属性；不清掉时子进程即使注册了
        // 处理器也收不到 CTRL_C_EVENT。这里仅还原测试进程自身的正常控制台语义。
        unsafe {
            windows_sys::Win32::System::Console::SetConsoleCtrlHandler(None, 0);
        }
        let mut cmd = Command::new(exe);
        cmd.arg("--api-port")
            .arg(self.api_port.to_string())
            .arg("--config")
            .arg(&self.config)
            .args(["serve", "--no-window"]);
        for (k, v) in &self.env {
            cmd.env(k, v);
        }
        for k in [
            "DSH_LAUNCHER_INTERNAL_SUPERVISED_TX",
            "DSH_LAUNCHER_INTERNAL_HEALTH_FD",
            "DSH_LAUNCHER_INTERNAL_SUPERVISOR_ID",
            "DSH_LAUNCHER_INTERNAL_SUPERVISOR",
            "DSH_LAUNCHER_CONFIG",
        ] {
            cmd.env_remove(k);
        }
        // 独立新控制台：只让本测试创建的 launcher 拥有 Ctrl+C 目标控制台。
        cmd.creation_flags(CREATE_NEW_CONSOLE_FLAG);
        let guard = ChildGuard::spawn(cmd, "cr26-launcher");
        self.launcher = Some(guard);
        assert!(
            support::wait_until(Duration::from_secs(20), || {
                support::http_get("127.0.0.1", self.api_port, "/api/health")
                    .map(|r| r.status == 200)
                    .unwrap_or(false)
            }),
            "launcher API 未在 20s 内起来: {}",
            self.debug_text()
        );
    }

    pub fn api(&self, method: &str, path: &str, body: Option<&str>) -> (u16, String) {
        let body_text = body.unwrap_or("");
        let mut stream =
            TcpStream::connect(("127.0.0.1", self.api_port)).expect("connect launcher API");
        stream
            .set_read_timeout(Some(Duration::from_secs(30)))
            .unwrap();
        stream
            .set_write_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        let req = format!(
            "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body_text}",
            self.api_port,
            body_text.len()
        );
        stream.write_all(req.as_bytes()).unwrap();
        stream.flush().unwrap();
        let mut raw = Vec::new();
        let _ = stream.read_to_end(&mut raw);
        let text = String::from_utf8_lossy(&raw).into_owned();
        let (head, body) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
        let status = head
            .lines()
            .next()
            .and_then(|l| l.split_whitespace().nth(1))
            .and_then(|s| s.parse::<u16>().ok())
            .unwrap_or(0);
        (status, body.to_string())
    }

    pub fn status(&self) -> serde_json::Value {
        let (status, body) = self.api("GET", "/api/status", None);
        assert_eq!(status, 200, "GET /api/status 应 200: {body}");
        serde_json::from_str(&body)
            .unwrap_or_else(|e| panic!("status JSON 解析失败: {e}; body={body}"))
    }

    pub fn state(&self) -> String {
        self.status()
            .get("state")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string()
    }

    pub fn wait_state(&self, want: &str, timeout: Duration) -> bool {
        support::wait_until(timeout, || self.state() == want)
    }

    pub fn start(&mut self) -> u32 {
        let (status, body) = self.api("POST", "/api/start", Some("{}"));
        assert_eq!(status, 200, "POST /api/start 应 200: {body}");
        assert!(
            self.wait_state("running", Duration::from_secs(20)),
            "start 后未到 running: {}",
            self.debug_text()
        );
        assert!(
            support::wait_until(Duration::from_secs(10), || fs::read_to_string(
                &self.pid_file
            )
            .ok()
            .and_then(|s| s.trim().parse::<u32>().ok())
            .is_some()),
            "fake dsh pid file 未出现: {}",
            self.debug_text()
        );
        let root = self
            .status()
            .get("pid")
            .and_then(|v| v.as_u64())
            .expect("running status.pid") as u32;
        let node = self.fake_pid();
        assert!(
            support::pid_alive(root),
            "launcher 记录的 dsh 根进程应存活: {root}"
        );
        assert!(support::pid_alive(node), "fake-dsh node 进程应存活: {node}");
        for pid in [root, node] {
            if !self.owned_pids.contains(&pid) {
                self.owned_pids.push(pid);
            }
        }
        root
    }

    /// fake-dsh.mjs 自己写出的 node 进程 PID；Windows 下 launcher 跟踪的是
    /// fake-dsh.cmd (cmd.exe) 根进程，二者必须分别取证，不能用其中一个冒充另一个。
    pub fn fake_pid(&self) -> u32 {
        fs::read_to_string(&self.pid_file)
            .unwrap_or_default()
            .trim()
            .parse()
            .unwrap_or(0)
    }

    pub fn stop(&self) {
        let (status, body) = self.api("POST", "/api/stop", Some("{}"));
        assert_eq!(status, 200, "POST /api/stop 应 200: {body}");
    }

    pub fn restart(&self) {
        let (status, body) = self.api("POST", "/api/restart", Some("{}"));
        assert_eq!(status, 200, "POST /api/restart 应 200: {body}");
    }

    pub fn record(&self) -> Option<retention::RetainedRecord> {
        retention::load_record(&self.config).unwrap_or_else(|e| panic!("load retained record: {e}"))
    }

    /// 通过独立 PowerShell helper 附加到本测试 launcher 的私有控制台，发送真实 CTRL_C_EVENT。
    /// 不用 CTRL_BREAK：生产当前明确只监听 tokio::signal::ctrl_c（Windows 仅 CTRL_C_EVENT）。
    pub fn send_ctrl_c(&self) {
        let guard = self.launcher.as_ref().expect("launcher 已启动");
        let pid = guard.pid();
        let mut cmd = Command::new("powershell.exe");
        cmd.args([
            "-NoProfile",
            "-NonInteractive",
            "-ExecutionPolicy",
            "Bypass",
            "-File",
        ])
        .arg(&self.ctrl_script)
        .arg("-TargetPid")
        .arg(pid.to_string())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped());
        let mut child = cmd.spawn().expect("spawn powershell ctrl-c helper");
        let deadline = std::time::Instant::now() + Duration::from_secs(15);
        loop {
            match child.try_wait().expect("poll ctrl-c helper") {
                Some(status) => {
                    let mut err = String::new();
                    if let Some(mut stderr) = child.stderr.take() {
                        let _ = stderr.read_to_string(&mut err);
                    }
                    assert!(
                        status.success(),
                        "ctrl-c helper 失败: status={status:?} stderr={err}"
                    );
                    return;
                }
                None if std::time::Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(20))
                }
                None => {
                    let _ = child.kill();
                    let _ = child.wait();
                    panic!("ctrl-c helper 超时 15s");
                }
            }
        }
    }

    pub fn wait_launcher_exit(&mut self, timeout: Duration) -> Option<std::process::ExitStatus> {
        let guard = self.launcher.as_mut().expect("launcher 已启动");
        let out = guard.wait_timeout(timeout);
        if out.is_some() {
            self.launcher_stdout = guard.stdout().lines();
        }
        out
    }

    pub fn debug_text(&self) -> String {
        let mut out = String::new();
        if let Some(g) = &self.launcher {
            out.push_str("\n--- launcher stdout ---\n");
            out.push_str(&g.stdout().lines().join("\n"));
            out.push_str("\n--- launcher stderr ---\n");
            out.push_str(&g.stderr().lines().join("\n"));
        }
        out.push_str("\n--- fake append log ---\n");
        out.push_str(&fs::read_to_string(&self.append_log).unwrap_or_default());
        out.push_str("\n--- fake events ---\n");
        out.push_str(&fs::read_to_string(&self.fake_log).unwrap_or_default());
        out.push_str("\n--- retained ---\n");
        out.push_str(&fs::read_to_string(retention::record_path(&self.config)).unwrap_or_default());
        out
    }

    pub fn retained_path(&self) -> PathBuf {
        retention::record_path(&self.config)
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        // 先丢弃 launcher guard（仅终止本测试 spawn 的 launcher）。
        self.launcher = None;
        for pid in &self.owned_pids {
            if support::pid_alive(*pid) {
                kill_pid(*pid);
            }
        }
    }
}

pub fn file_contains(path: &Path, needle: &str) -> bool {
    fs::read_to_string(path)
        .map(|s| s.contains(needle))
        .unwrap_or(false)
}
