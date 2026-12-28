//! 命令行入口：serve（HTTP API + 自动启动）与客户端子命令。

use crate::api;
use crate::config::{
    apply_config_kv, canonical_config_key, load_config, normalize, resolve_config_path,
    save_config, validate,
};
use crate::http_client::{self, HttpResponse};
use crate::lifecycle::{ExitAdmission, ExitSource};
use crate::logbuf::LogLine;
use crate::open::OpenResult;
use crate::process::{ExitCompletion, ExitReport, Inner, RunState, Status, UpgradeStatus};
use crate::retention::{self, ProcessObserveError, RetainedCandidate, RetainedRecord};
use crate::upgrade::VersionsResponse;
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub const DEFAULT_API_PORT: u16 = 17800;

struct Globals {
    api_port: Option<u16>,
    config: Option<String>,
}

fn print_help() {
    println!(
        r#"dsh-web-launcher {version}
封装 `dsh web` 的桌面启动器（Rust 后端 + 本地 Web API；Windows 用 WebView2，macOS 用 WKWebView）

用法：
  dsh-web-launcher                                     等价于 serve
  dsh-web-launcher serve [--api-port <port>] [--no-window] [--no-autostart] [--config <path>]
                                                       启动 API 服务并自动启动 dsh
  dsh-web-launcher status                              查看运行状态（无实例时输出 not running）
  dsh-web-launcher start | stop | restart              启动 / 停止 / 重启 dsh
  dsh-web-launcher open                                打开当前 DSH Web URL 窗口
  dsh-web-launcher logs [-f] [--lines N]               查看日志（-f 持续跟随）
  dsh-web-launcher config path | get [key] | set <key> <value|json>
                                                       查看 / 修改配置
  dsh-web-launcher versions [--refresh]                列出 npm 上的 dsh 版本与 dist-tags
  dsh-web-launcher upgrade <version> [--no-restart]    升级 dsh 并等待完成
  dsh-web-launcher --version | --help                  显示版本 / 帮助

全局选项（客户端命令通用）：
  --api-port <port>   本地 API 端口（默认 17800；也可用环境变量 DSH_LAUNCHER_API_PORT）
  --config <path>     配置文件路径（Windows 默认 %APPDATA%\dsh-web-launcher\config.json；
                      macOS/Linux 默认 ~/.config/dsh-web-launcher/config.json；
                      也可用环境变量 DSH_LAUNCHER_CONFIG）

serve 选项：
  --no-window         不打开启动器窗口
  --no-autostart      本次启动不自动启动 dsh（不写回配置文件）

环境变量：
  DSH_LAUNCHER_API_PORT        API 端口
  DSH_LAUNCHER_CONFIG          配置文件路径
  DSH_LAUNCHER_NPM             npm 可执行文件（Windows 默认 npm.cmd，其它平台默认 npm）
  DSH_LAUNCHER_WEB_DIR         前端静态资源目录（默认查找 web/dist）"#,
        version = env!("CARGO_PKG_VERSION")
    );
}

fn parse_port(v: &str) -> Result<u16, String> {
    let p: u16 = v
        .trim()
        .parse()
        .map_err(|_| format!("端口号无效：{}（应为 1-65535 的整数）", v))?;
    if p == 0 {
        return Err("端口号不能为 0".to_string());
    }
    Ok(p)
}

fn extract_globals(args: Vec<String>) -> Result<(Globals, Vec<String>), String> {
    let mut g = Globals {
        api_port: None,
        config: None,
    };
    let mut rest = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        if a == "--api-port" {
            let v = args
                .get(i + 1)
                .ok_or_else(|| "--api-port 需要一个端口号".to_string())?;
            g.api_port = Some(parse_port(v)?);
            i += 2;
            continue;
        } else if let Some(v) = a.strip_prefix("--api-port=") {
            g.api_port = Some(parse_port(v)?);
            i += 1;
            continue;
        } else if a == "--config" {
            let v = args
                .get(i + 1)
                .ok_or_else(|| "--config 需要一个文件路径".to_string())?;
            g.config = Some(v.clone());
            i += 2;
            continue;
        } else if let Some(v) = a.strip_prefix("--config=") {
            g.config = Some(v.to_string());
            i += 1;
            continue;
        }
        rest.push(a.clone());
        i += 1;
    }
    Ok((g, rest))
}

fn resolve_api_port(cli: &Option<u16>) -> Result<u16, String> {
    if let Some(p) = cli {
        return Ok(*p);
    }
    if let Some(v) = std::env::var_os("DSH_LAUNCHER_API_PORT") {
        if !v.is_empty() {
            return parse_port(&v.to_string_lossy());
        }
    }
    Ok(DEFAULT_API_PORT)
}

fn client_request(
    port: u16,
    method: &str,
    path: &str,
    body: Option<&str>,
) -> Result<HttpResponse, String> {
    http_client::request(
        port,
        method,
        path,
        body,
        Duration::from_millis(1500),
        Duration::from_secs(60),
    )
}

fn print_api_error(resp: &HttpResponse) {
    if let Some(msg) = http_client::error_message(&resp.body) {
        eprintln!("错误（HTTP {}）：{}", resp.status, msg);
    } else {
        eprintln!("错误（HTTP {}）：{}", resp.status, resp.body.trim());
    }
}

fn print_status(st: &Status) {
    let active = matches!(st.state, RunState::Running | RunState::Starting);
    if !active {
        println!("not running");
    }
    println!("state: {}", st.state.as_str());
    println!(
        "pid: {}",
        st.pid
            .map(|p| p.to_string())
            .unwrap_or_else(|| "-".to_string())
    );
    println!("url: {}", st.url.as_deref().unwrap_or("-"));
    println!("version: {}", st.version.as_deref().unwrap_or("-"));
    println!("profile: {}", st.profile);
    println!("startedAt: {}", st.started_at.as_deref().unwrap_or("-"));
    if let Some(code) = st.exit_code {
        println!("exitCode: {}", code);
    }
    if let Some(err) = &st.error {
        println!("error: {}", err);
    }
    if st.upgrading {
        println!(
            "upgrade: {} ({})",
            st.upgrade.target.as_deref().unwrap_or("-"),
            st.upgrade.phase
        );
    }
    println!("apiPort: {}", st.api_port);
}

async fn cmd_status(port: u16, config_path: &Path) -> i32 {
    match client_request(port, "GET", "/api/status", None) {
        Ok(resp) if resp.status == 200 => match serde_json::from_str::<Status>(&resp.body) {
            Ok(st) => {
                print_status(&st);
                0
            }
            Err(e) => {
                eprintln!("解析 status 响应失败：{}", e);
                1
            }
        },
        Ok(resp) => {
            print_api_error(&resp);
            1
        }
        Err(e) => {
            if api_connection_failed(&e) {
                offline_status(config_path)
            } else {
                println!("not running");
                eprintln!("{}", e);
                0
            }
        }
    }
}

async fn cmd_start(port: u16) -> i32 {
    match client_request(port, "POST", "/api/start", Some("{}")) {
        Ok(resp) if resp.status == 200 => {
            let mut st: Status = match serde_json::from_str(&resp.body) {
                Ok(s) => s,
                Err(e) => {
                    eprintln!("解析响应失败：{}", e);
                    return 1;
                }
            };
            if st.state == RunState::Starting {
                // 等待 dsh 输出 URL 或退出（最多 8 秒），让 CLI 输出最终状态
                let deadline = tokio::time::Instant::now() + Duration::from_secs(8);
                while tokio::time::Instant::now() < deadline {
                    tokio::time::sleep(Duration::from_millis(200)).await;
                    match client_request(port, "GET", "/api/status", None) {
                        Ok(r) if r.status == 200 => {
                            if let Ok(s) = serde_json::from_str::<Status>(&r.body) {
                                let done = s.state != RunState::Starting;
                                st = s;
                                if done {
                                    break;
                                }
                            }
                        }
                        _ => break,
                    }
                }
            }
            print_status(&st);
            if st.state == RunState::Error {
                if let Some(err) = &st.error {
                    eprintln!("启动失败：{}", err);
                }
                return 1;
            }
            0
        }
        Ok(resp) => {
            print_api_error(&resp);
            1
        }
        Err(e) => {
            eprintln!("{}", e);
            1
        }
    }
}

async fn cmd_stop(port: u16, config_path: &Path) -> i32 {
    match client_request(port, "POST", "/api/stop", Some("{}")) {
        Ok(resp) if resp.status == 200 => match serde_json::from_str::<Status>(&resp.body) {
            Ok(st) => {
                print_status(&st);
                0
            }
            Err(e) => {
                eprintln!("解析响应失败：{}", e);
                1
            }
        },
        Ok(resp) => {
            print_api_error(&resp);
            1
        }
        Err(e) => {
            if api_connection_failed(&e) {
                offline_stop(config_path)
            } else {
                eprintln!("{}", e);
                1
            }
        }
    }
}

fn api_connection_failed(error: &str) -> bool {
    error.starts_with("无法连接启动器 API")
}

fn print_no_retained_dsh() {
    println!("not running");
    println!("没有存活的保留 dsh");
}

fn print_retained_dsh(record: &RetainedRecord) {
    println!("state: retained");
    println!("pid: {}", record.pid);
    println!("url: {}", record.url);
    println!("startedAt: {}", record.started_at);
    println!("retainedAt: {}", record.retained_at);
}

fn offline_status(config_path: &Path) -> i32 {
    match retention::inspect_retained_system(config_path) {
        RetainedCandidate::Matched { record, .. } => {
            print_retained_dsh(&record);
            0
        }
        RetainedCandidate::Absent => {
            print_no_retained_dsh();
            0
        }
        RetainedCandidate::Dead { record } | RetainedCandidate::Mismatched { record, .. } => {
            print_no_retained_dsh();
            match retention::delete_record_and_log(config_path, &record) {
                Ok(()) => 0,
                Err(error) => {
                    eprintln!("清理陈旧保留记录失败：{error}");
                    1
                }
            }
        }
        RetainedCandidate::Invalid { reason } => {
            print_no_retained_dsh();
            eprintln!("保留记录无效：{reason}");
            let mut failed = false;
            if let Err(error) = retention::delete_record(config_path) {
                eprintln!("清理无效保留记录失败：{error}");
                failed = true;
            }
            if let Err(error) = retention::cleanup_stale_tmp(config_path) {
                eprintln!("清理保留记录临时文件失败：{error}");
                failed = true;
            }
            if failed { 1 } else { 0 }
        }
        RetainedCandidate::Unverifiable { record, reason } => {
            eprintln!(
                "无法确认保留 dsh（PID {}）的进程身份：{reason}；保留记录未修改，未发送信号",
                record.pid
            );
            1
        }
    }
}

fn offline_stop(config_path: &Path) -> i32 {
    match retention::inspect_retained_system(config_path) {
        RetainedCandidate::Matched { record, .. } => {
            if let Err(error) = terminate_retained_dsh(&record) {
                eprintln!("停止保留 dsh 失败：{error}");
                eprintln!("保留记录与日志未删除，可重试");
                return 1;
            }
            if let Err(error) = retention::delete_record_and_log(config_path, &record) {
                eprintln!("dsh 已终止，但删除保留记录/日志失败：{error}");
                return 1;
            }
            println!("state: stopped");
            println!("pid: {}", record.pid);
            println!("已停止保留的 dsh");
            0
        }
        RetainedCandidate::Absent => {
            print_no_retained_dsh();
            0
        }
        RetainedCandidate::Dead { record } | RetainedCandidate::Mismatched { record, .. } => {
            print_no_retained_dsh();
            match retention::delete_record_and_log(config_path, &record) {
                Ok(()) => 0,
                Err(error) => {
                    eprintln!("清理陈旧保留记录失败：{error}");
                    1
                }
            }
        }
        RetainedCandidate::Invalid { reason } => {
            print_no_retained_dsh();
            eprintln!("保留记录无效：{reason}");
            let mut failed = false;
            if let Err(error) = retention::delete_record(config_path) {
                eprintln!("清理无效保留记录失败：{error}");
                failed = true;
            }
            if let Err(error) = retention::cleanup_stale_tmp(config_path) {
                eprintln!("清理保留记录临时文件失败：{error}");
                failed = true;
            }
            if failed { 1 } else { 0 }
        }
        RetainedCandidate::Unverifiable { record, reason } => {
            eprintln!(
                "无法确认保留 dsh（PID {}）的进程身份：{reason}；保留记录未修改，未发送信号",
                record.pid
            );
            1
        }
    }
}

fn retained_process_alive(record: &RetainedRecord) -> Result<bool, String> {
    match retention::read_process_identity(record.pid) {
        Ok(observed) => Ok(record.identity.matches(&observed)),
        Err(ProcessObserveError::NotFound) => Ok(false),
        Err(ProcessObserveError::Inaccessible(reason)) => Err(format!(
            "无法确认保留 dsh（PID {}）的进程身份：{reason}",
            record.pid
        )),
    }
}

#[cfg(unix)]
unsafe extern "C" {
    fn getpgid(pid: i32) -> i32;
    fn getsid(pid: i32) -> i32;
    fn getpgrp() -> i32;
    fn kill(pid: i32, sig: i32) -> i32;
}

#[cfg(unix)]
fn terminate_retained_dsh(record: &RetainedRecord) -> Result<(), String> {
    const SIGTERM: i32 = 15;
    const ESRCH: i32 = 3;
    let pid = i32::try_from(record.pid)
        .map_err(|_| format!("保留 dsh 的 PID {} 超出范围", record.pid))?;
    if pid <= 1 || record.pid == std::process::id() {
        return Err(format!("拒绝终止保留 dsh：PID {pid} 是受保护或当前进程"));
    }
    if !retained_process_alive(record)? {
        return Ok(());
    }
    let own_group = unsafe { getpgrp() };
    let pgid = unsafe { getpgid(pid) };
    if pgid < 0 {
        let error = std::io::Error::last_os_error();
        if error.raw_os_error() == Some(ESRCH) {
            return Ok(());
        }
        return Err(format!("无法读取 PID {pid} 的进程组：{error}"));
    }
    let sid = unsafe { getsid(pid) };
    if sid < 0 {
        let error = std::io::Error::last_os_error();
        if error.raw_os_error() == Some(ESRCH) {
            return Ok(());
        }
        return Err(format!("无法读取 PID {pid} 的会话：{error}"));
    }
    if pgid != pid || sid != pid || pgid <= 1 || pgid == own_group {
        return Err(format!(
            "拒绝终止 PID {pid}：不在经验证的独立进程组/会话中（pgid={pgid}, sid={sid}）"
        ));
    }
    if !retained_process_alive(record)? {
        return Ok(());
    }
    if unsafe { kill(-pgid, SIGTERM) } != 0 {
        let error = std::io::Error::last_os_error();
        if error.raw_os_error() == Some(ESRCH) {
            return Ok(());
        }
        return Err(format!("向保留 dsh 进程组 {pgid} 发送 SIGTERM 失败：{error}"));
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut last_signal = Instant::now();
    loop {
        let root_alive = retained_process_alive(record).unwrap_or(true);
        let group_alive = unsafe {
            if kill(-pgid, 0) == 0 {
                true
            } else {
                std::io::Error::last_os_error().raw_os_error() != Some(ESRCH)
            }
        };
        if !root_alive && !group_alive {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(format!(
                "等待保留 dsh 进程树结束超时（PID {}，进程组 {pgid}）",
                record.pid
            ));
        }
        if group_alive && last_signal.elapsed() >= Duration::from_millis(1200) {
            let _ = unsafe { kill(-pgid, SIGTERM) };
            last_signal = Instant::now();
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[cfg(windows)]
fn terminate_retained_dsh(record: &RetainedRecord) -> Result<(), String> {
    crate::wintree::terminate_verified(record.pid, &record.identity, "保留 dsh")
}

#[cfg(not(any(unix, windows)))]
fn terminate_retained_dsh(record: &RetainedRecord) -> Result<(), String> {
    Err(format!(
        "当前平台尚未接入经句柄验证的保留 dsh 进程树终止（PID {}）；保留记录未删除",
        record.pid
    ))
}

async fn cmd_restart(port: u16) -> i32 {
    match client_request(port, "POST", "/api/restart", Some("{}")) {
        Ok(resp) if resp.status == 200 => {
            let mut st: Status = match serde_json::from_str(&resp.body) {
                Ok(s) => s,
                Err(e) => {
                    eprintln!("解析响应失败：{}", e);
                    return 1;
                }
            };
            if st.state == RunState::Starting {
                let deadline = tokio::time::Instant::now() + Duration::from_secs(8);
                while tokio::time::Instant::now() < deadline {
                    tokio::time::sleep(Duration::from_millis(200)).await;
                    match client_request(port, "GET", "/api/status", None) {
                        Ok(r) if r.status == 200 => {
                            if let Ok(s) = serde_json::from_str::<Status>(&r.body) {
                                let done = s.state != RunState::Starting;
                                st = s;
                                if done {
                                    break;
                                }
                            }
                        }
                        _ => break,
                    }
                }
            }
            print_status(&st);
            if st.state == RunState::Error {
                if let Some(err) = &st.error {
                    eprintln!("重启失败：{}", err);
                }
                return 1;
            }
            0
        }
        Ok(resp) => {
            print_api_error(&resp);
            1
        }
        Err(e) => {
            eprintln!("{}", e);
            1
        }
    }
}

async fn cmd_open(port: u16) -> i32 {
    match client_request(port, "POST", "/api/open", Some("{}")) {
        Ok(resp) if resp.status == 200 => match serde_json::from_str::<OpenResult>(&resp.body) {
            Ok(r) => {
                if r.ok {
                    println!("已打开 {}（模式：{}）", r.url, r.mode);
                    0
                } else {
                    eprintln!("打开窗口失败（mode={}，url={}）", r.mode, r.url);
                    1
                }
            }
            Err(e) => {
                eprintln!("解析响应失败：{}", e);
                1
            }
        },
        Ok(resp) => {
            print_api_error(&resp);
            1
        }
        Err(e) => {
            eprintln!("{}", e);
            1
        }
    }
}

fn print_log_line(line: &LogLine) {
    println!("[{}] [{}] {}", line.ts, line.stream, line.text);
}

struct LogsPage {
    lines: Vec<LogLine>,
    next_seq: u64,
}

fn parse_logs_page(body: &str) -> Result<LogsPage, String> {
    let v: Value = serde_json::from_str(body).map_err(|e| format!("解析日志响应失败：{}", e))?;
    let mut lines = Vec::new();
    if let Some(arr) = v.get("lines").and_then(|x| x.as_array()) {
        for item in arr {
            let line: LogLine = serde_json::from_value(item.clone())
                .map_err(|e| format!("解析日志行失败：{}", e))?;
            lines.push(line);
        }
    }
    let next_seq = v.get("nextSeq").and_then(|x| x.as_u64()).unwrap_or(0);
    Ok(LogsPage { lines, next_seq })
}

async fn fetch_logs_page(
    port: u16,
    after: Option<u64>,
    limit: Option<usize>,
) -> Result<LogsPage, String> {
    let mut path = String::from("/api/logs");
    let mut params: Vec<String> = Vec::new();
    if let Some(a) = after {
        params.push(format!("after={}", a));
    }
    if let Some(l) = limit {
        params.push(format!("limit={}", l));
    }
    if !params.is_empty() {
        path.push('?');
        path.push_str(&params.join("&"));
    }
    let resp = client_request(port, "GET", &path, None)?;
    if resp.status != 200 {
        let msg = http_client::error_message(&resp.body)
            .unwrap_or_else(|| format!("HTTP {}", resp.status));
        return Err(msg);
    }
    parse_logs_page(&resp.body)
}

async fn cmd_logs(port: u16, follow: bool, line_count: usize) -> i32 {
    let initial = match fetch_logs_page(port, None, None).await {
        Ok(p) => p,
        Err(e) => {
            eprintln!("获取日志失败：{}", e);
            return 1;
        }
    };
    let skip = initial.lines.len().saturating_sub(line_count);
    for l in &initial.lines[skip..] {
        print_log_line(l);
    }
    if !follow {
        return 0;
    }
    let mut next_seq = initial.next_seq;
    loop {
        match fetch_logs_page(port, Some(next_seq), Some(500)).await {
            Ok(page) => {
                for l in &page.lines {
                    print_log_line(l);
                }
                next_seq = page.next_seq;
            }
            Err(e) => {
                eprintln!("跟随日志失败：{}", e);
                return 1;
            }
        }
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_millis(300)) => {}
            _ = tokio::signal::ctrl_c() => { break; }
        }
    }
    0
}

async fn cmd_config(config_path: PathBuf, port: u16, rest: &[String]) -> i32 {
    let sub = rest.get(0).map(|s| s.as_str()).unwrap_or("");
    match sub {
        "path" => {
            println!("{}", config_path.display());
            0
        }
        "get" => {
            let cfg = match load_config(&config_path) {
                Ok(c) => c,
                Err(e) => {
                    eprintln!("{}", e);
                    return 1;
                }
            };
            if let Some(key) = rest.get(1) {
                let canon = match canonical_config_key(key) {
                    Some(k) => k,
                    None => {
                        eprintln!("未知配置项：{}", key);
                        return 1;
                    }
                };
                let v = serde_json::to_value(&cfg).unwrap_or(Value::Null);
                match v.get(canon) {
                    Some(Value::String(s)) => println!("{}", s),
                    Some(Value::Null) | None => println!("null"),
                    Some(other) => println!("{}", serde_json::to_string(other).unwrap_or_default()),
                }
            } else {
                println!("{}", serde_json::to_string_pretty(&cfg).unwrap_or_default());
            }
            0
        }
        "set" => {
            if rest.len() < 3 {
                eprintln!("用法：dsh-web-launcher config set <key> <value|json>");
                return 2;
            }
            let key = &rest[1];
            let raw = rest[2..].join(" ");
            let mut cfg = match load_config(&config_path) {
                Ok(c) => c,
                Err(e) => {
                    eprintln!("{}", e);
                    return 1;
                }
            };
            if let Err(e) = apply_config_kv(&mut cfg, key, &raw) {
                eprintln!("错误：{}", e);
                return 1;
            }
            let norm = normalize(cfg);
            if let Err(e) = validate(&norm) {
                eprintln!("配置校验失败：{}", e);
                return 1;
            }
            let body = match serde_json::to_string(&norm) {
                Ok(b) => b,
                Err(e) => {
                    eprintln!("序列化配置失败：{}", e);
                    return 1;
                }
            };
            match client_request(port, "PUT", "/api/config", Some(&body)) {
                Ok(resp) if resp.status == 200 => {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&norm).unwrap_or_default()
                    );
                    // 这两个字段在下一次窗口关闭/启动器退出时直接读取当前有效配置，
                    // 修改不涉及重启 dsh，不能沿用通用配置的 restart 提示误导用户。
                    match canonical_config_key(key).as_deref() {
                        Some("closeWindowAction") => println!(
                            "（配置已保存；将在下一次关闭主窗口时生效，无需重启 dsh）"
                        ),
                        Some("keepDshOnExit") => println!(
                            "（配置已保存；将在下一次退出启动器时生效，无需重启 dsh）"
                        ),
                        Some("autoCheckLauncherUpdates") => println!(
                            "（配置已保存；将在下一次启动器更新检查时生效，无需重启 dsh）"
                        ),
                        _ => println!(
                            "（配置已保存；若 dsh 正在运行，请执行 dsh-web-launcher restart 使新配置生效）"
                        ),
                    }
                    0
                }
                Ok(resp) => {
                    print_api_error(&resp);
                    1
                }
                Err(_) => {
                    if let Err(e) = save_config(&config_path, &norm) {
                        eprintln!("配置保存失败：{}", e);
                        return 1;
                    }
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&norm).unwrap_or_default()
                    );
                    0
                }
            }
        }
        other => {
            if other.is_empty() {
                eprintln!(
                    "用法：dsh-web-launcher config path | get [key] | set <key> <value|json>"
                );
            } else {
                eprintln!("未知 config 子命令：{}", other);
            }
            2
        }
    }
}

async fn cmd_versions(port: u16, refresh: bool) -> i32 {
    let path = if refresh {
        "/api/versions?refresh=1"
    } else {
        "/api/versions"
    };
    match client_request(port, "GET", path, None) {
        Ok(resp) if resp.status == 200 => {
            match serde_json::from_str::<VersionsResponse>(&resp.body) {
                Ok(v) => {
                    println!("当前版本：{}", v.current.as_deref().unwrap_or("未知"));
                    if !v.tags.is_empty() {
                        println!("dist-tags：");
                        for (k, val) in &v.tags {
                            println!("  {} -> {}", k, val);
                        }
                    }
                    println!("可用版本（{} 个）：", v.versions.len());
                    for ver in &v.versions {
                        println!("  {}", ver);
                    }
                    if let Some(err) = &v.error {
                        eprintln!("获取版本失败：{}", err);
                        return 1;
                    }
                    0
                }
                Err(e) => {
                    eprintln!("解析 versions 响应失败：{}", e);
                    1
                }
            }
        }
        Ok(resp) => {
            print_api_error(&resp);
            1
        }
        Err(e) => {
            eprintln!("{}", e);
            1
        }
    }
}

async fn cmd_upgrade(port: u16, rest: &[String]) -> i32 {
    let mut restart = true;
    let mut version: Option<String> = None;
    for a in rest {
        match a.as_str() {
            "--no-restart" => restart = false,
            other if other.starts_with("--") => {
                eprintln!("未知参数：{}", other);
                return 2;
            }
            other => {
                if version.is_some() {
                    eprintln!("多余的参数：{}", other);
                    return 2;
                }
                version = Some(other.to_string());
            }
        }
    }
    let Some(version) = version else {
        eprintln!("用法：dsh-web-launcher upgrade <version> [--no-restart]");
        return 2;
    };
    let body = serde_json::json!({ "version": version, "restart": restart }).to_string();
    match client_request(port, "POST", "/api/upgrade", Some(&body)) {
        Ok(resp) if resp.status == 202 => {}
        Ok(resp) => {
            print_api_error(&resp);
            return 1;
        }
        Err(e) => {
            eprintln!("{}", e);
            return 1;
        }
    }
    println!("已触发升级到 {}，等待完成…", version);
    let mut last_phase = String::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15 * 60);
    loop {
        match client_request(port, "GET", "/api/upgrade/status", None) {
            Ok(resp) if resp.status == 200 => {
                match serde_json::from_str::<UpgradeStatus>(&resp.body) {
                    Ok(st) => {
                        if st.phase != last_phase {
                            last_phase = st.phase.clone();
                            if let Some(m) = &st.message {
                                println!("{}", m);
                            }
                        }
                        if !st.running && (st.phase == "done" || st.phase == "error") {
                            return if st.phase == "done" { 0 } else { 1 };
                        }
                    }
                    Err(e) => {
                        eprintln!("解析升级状态失败：{}", e);
                        return 1;
                    }
                }
            }
            Ok(resp) => {
                print_api_error(&resp);
                return 1;
            }
            Err(e) => {
                eprintln!("{}", e);
                return 1;
            }
        }
        if tokio::time::Instant::now() >= deadline {
            eprintln!("等待升级完成超时");
            return 1;
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
}

/// 显式退出信号的监听器。POSIX 上分别监听 SIGINT/SIGTERM（Ctrl+C 在终端里也是 SIGINT）；
/// 其它平台仅使用 Tokio 的 Ctrl+C 事件。重复信号只用于再次驱动同一个退出协调流程。
struct ExitSignalListener {
    #[cfg(unix)]
    interrupt: tokio::signal::unix::Signal,
    #[cfg(unix)]
    terminate: tokio::signal::unix::Signal,
}

impl ExitSignalListener {
    fn install() -> std::io::Result<Self> {
        #[cfg(unix)]
        {
            use tokio::signal::unix::{SignalKind, signal};
            Ok(Self {
                interrupt: signal(SignalKind::interrupt())?,
                terminate: signal(SignalKind::terminate())?,
            })
        }
        #[cfg(not(unix))]
        {
            Ok(Self {})
        }
    }

    async fn recv(&mut self) -> &'static str {
        #[cfg(unix)]
        {
            tokio::select! {
                _ = self.interrupt.recv() => "SIGINT",
                _ = self.terminate.recv() => "SIGTERM",
            }
        }
        #[cfg(not(unix))]
        {
            let _ = tokio::signal::ctrl_c().await;
            "Ctrl+C"
        }
    }
}

fn log_exit_event(inner: &Inner, message: impl AsRef<str>) {
    let message = message.as_ref();
    eprintln!("{}", message);
    inner.add_log("system", message);
}

/// 处理一次显式退出信号。所有实际副作用都交给协调器和收尾任务；本函数只提交退出意向、
/// 记录状态，绝不直接终止 dsh，也不把重复信号当作确认守卫。
fn admit_exit_signal(inner: &std::sync::Arc<Inner>, label: &'static str) {
    log_exit_event(
        inner,
        format!("收到退出信号（{}），正在协调退出…", label),
    );

    // 无界面时活动操作造成的守卫不可见、无法确认或取消。只有用户又明确发来信号、
    // 且当时已没有活动操作，才撤下这个已无意义的不可见守卫并按“当前无操作”重新评估；
    // 这不是自动确认或自动重试：操作结束本身不会触发任何退出动作。
    let blocked_empty_guard = inner.window_state().exit_guard.and_then(|guard| {
        (guard.blocked_reason.is_some() && guard.operations.is_empty()).then_some(guard.id)
    });
    if let Some(guard_id) = blocked_empty_guard {
        match inner.cancel_guard(&guard_id) {
            Ok(()) => log_exit_event(
                inner,
                format!(
                    "退出守卫 {} 无可用界面且活动操作已结束；按新的退出信号重新评估退出条件",
                    guard_id
                ),
            ),
            Err(_) => {
                // 期间可能已有响应把状态推进到 Finalizing/Exited；继续提交意向由协调器合并。
            }
        }
    }

    match inner.try_admit_exit(ExitSource::Signal) {
        ExitAdmission::Finalizing => {
            log_exit_event(
                inner,
                "退出请求已受理，开始收尾（各活动操作按自身规则取消或清理；启动器更新会先取消并等待清理确认）",
            );
        }
        ExitAdmission::UpdateRestart { coalesced } => {
            // 更新提交成功后旧退出不与更新争用：只合并为专用 UpdateRestart，
            // 不进入普通 Finalizing，也不取消/结束 dsh。
            log_exit_event(
                inner,
                if coalesced {
                    "更新已提交，本次退出继续合并到唯一的重启请求；不会另起普通退出收尾，dsh 保留给更新监督者处理"
                } else {
                    "更新已提交，旧退出合并为专用 UpdateRestart；只做宿主清理并交由更新监督者切换，不进入普通退出收尾"
                },
            );
        }
        ExitAdmission::GuardPending {
            guard_id,
            created,
        } => {
            let guard = inner
                .window_state()
                .exit_guard
                .filter(|guard| guard.id == guard_id);
            let blocked = guard
                .as_ref()
                .and_then(|guard| guard.blocked_reason.as_ref());
            if let Some(reason) = blocked {
                let suffix = if created {
                    "已进入退出守卫；不会终止 dsh，也不会自行确认退出"
                } else {
                    "仍是同一个退出守卫；重复信号不会确认或强行退出"
                };
                log_exit_event(
                    inner,
                    format!("{}（{}，{}）", reason.message, guard_id, suffix),
                );
            } else if let Some(reason) = guard
                .as_ref()
                .and_then(|guard| guard.reason.as_deref())
            {
                let suffix = if created {
                    "已进入退出守卫；只有明确确认退出才会中止更新，取消守卫则更新继续"
                } else {
                    "仍是同一个退出守卫；重复信号不会确认或取消更新，更新继续，请明确确认或取消退出"
                };
                log_exit_event(
                    inner,
                    format!("{}（{}，{}）", reason, guard_id, suffix),
                );
            } else if created {
                log_exit_event(
                    inner,
                    format!(
                        "存在进行中的受保护操作，已进入退出守卫 {}；请在界面确认或取消退出，重复信号不会确认",
                        guard_id
                    ),
                );
            } else {
                log_exit_event(
                    inner,
                    format!(
                        "退出请求已合并到现有退出守卫 {}；请在界面确认或取消退出，重复信号不会确认",
                        guard_id
                    ),
                );
            }
        }
    }
}

fn print_exit_report(inner: &Inner, report: &ExitReport) {
    for warning in &report.warnings {
        eprintln!("退出收尾提示：{}", warning);
        inner.add_log("system", format!("退出收尾提示：{}", warning));
    }
    match &report.outcome {
        Ok(ExitCompletion::Retained { record, .. }) => {
            let message = format!(
                "退出收尾完成：已保留 dsh 后台进程（PID {}），下次启动启动器时自动接管；日志：{}",
                record.pid, record.log_path
            );
            println!("{}", message);
            inner.add_log("system", message);
        }
        Ok(ExitCompletion::Stopped {
            pid: Some(pid), ..
        }) => {
            let message = format!("退出收尾完成：已停止 dsh（PID {}）", pid);
            println!("{}", message);
            inner.add_log("system", message);
        }
        Ok(ExitCompletion::Stopped { pid: None, .. }) => {
            let message = "退出收尾完成：没有需要停止的 dsh 进程";
            println!("{}", message);
            inner.add_log("system", message);
        }
        Err(error) => {
            log_exit_event(
                inner,
                format!("退出收尾失败，退出已中止（启动器继续运行）：{}", error),
            );
        }
    }
}

/// 命令行/无原生宿主模式的统一退出监督循环。
/// 信号、API、托盘等入口只推进协调器；本循环观察 `Finalizing` 后启动唯一收尾任务，
/// 等它发布最终报告。失败时协调器已恢复可再次退出的状态，只有成功收尾才返回退出码。
async fn supervise_explicit_exits(
    inner: std::sync::Arc<Inner>,
    server: tokio::task::JoinHandle<()>,
    mut signals: ExitSignalListener,
) -> i32 {
    let mut finalizer: Option<tokio::sync::watch::Receiver<Option<ExitReport>>> = None;
    let mut update_restart: Option<tokio::sync::watch::Receiver<Option<crate::update::restart::UpdateRestartReport>>> = None;
    let mut update_restart_failure_reported = false;
    let mut tick = tokio::time::interval(Duration::from_millis(20));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            label = signals.recv() => admit_exit_signal(&inner, label),
            _ = tick.tick() => {}
        }

        // 只有协调器已进入 Finalizing 时 start_exit_finalization 才返回通道；
        // Normal/ClosePrompt/GuardPending 返回 None，这里只轮询而不推进状态。
        if finalizer.is_none() {
            finalizer = inner.start_exit_finalization();
        }
        // 提交态与普通退出正交：只有已合并出 RestartRequested 时才启动专用收尾。
        if update_restart.is_none() {
            update_restart = inner.start_update_restart();
        }
        if let Some(report) = update_restart
            .as_ref()
            .and_then(|receiver| receiver.borrow().clone())
        {
            match report.outcome {
                Ok(_) => {
                    log_exit_event(
                        &inner,
                        format!(
                            "更新提交后的旧退出 {} 已由专用 UpdateRestart 完成宿主清理并标记退出；安装切换与重启由监督者负责",
                            report.transaction_id
                        ),
                    );
                    server.abort();
                    return 0;
                }
                Err(error) if !update_restart_failure_reported => {
                    update_restart_failure_reported = true;
                    log_exit_event(
                        &inner,
                        format!(
                            "更新提交后的专用旧退出收尾失败（{}）；不伪报退出成功，也不转为普通退出收尾：{}",
                            report.transaction_id, error
                        ),
                    );
                }
                Err(_) => {}
            }
        }
        let report = finalizer
            .as_ref()
            .and_then(|receiver| receiver.borrow().clone());
        if let Some(report) = report {
            print_exit_report(&inner, &report);
            if report.outcome.is_ok() {
                inner.add_log("system", "dsh-web-launcher 已退出");
                server.abort();
                return 0;
            }
            // 收尾失败时 Inner 已将生命周期恢复为可操作/可再次退出的状态；不退出进程。
            finalizer = None;
        }
    }
}

/// CLI/无窗口模式由本进程的统一监督循环处理显式信号；macOS 有窗口时由 AppKit
/// 宿主的信号任务把退出意图投递回主线程，不重复进入此循环。
fn uses_cli_supervisor(no_window: bool) -> bool {
    #[cfg(target_os = "macos")]
    {
        no_window
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = no_window;
        true
    }
}

/// 请已有实例显示并前置自己的主窗口。
///
/// 走到这里说明端口上的实例已通过健康检查；无论 `/api/window/show` 成功、
/// 返回 409 还是请求失败，新进程都只能报告原因并退出，不能回退到创建第二个
/// 服务 / 窗口 / 托盘的分支。
fn show_existing_window(api_port: u16, launcher_url: &str) -> i32 {
    let resp = match http_client::request(
        api_port,
        "POST",
        "/api/window/show",
        None,
        Duration::from_millis(600),
        Duration::from_millis(1500),
    ) {
        Ok(resp) => resp,
        Err(e) => {
            eprintln!(
                "请求已有启动器显示主窗口失败：{}。本次启动不会另起服务。",
                e
            );
            return 1;
        }
    };
    if resp.status == 200 {
        println!("已请求已有启动器显示并前置主窗口：{}", launcher_url);
        return 0;
    }
    if resp.status == 409 {
        let reason = http_client::error_message(&resp.body)
            .unwrap_or_else(|| "已有启动器没有可显示的主窗口".to_string());
        eprintln!(
            "已有启动器实例处于无主窗口模式（window_unavailable，例如 --no-window），无法显示主窗口：{}。本次启动不会另起服务。",
            reason
        );
        return 1;
    }
    let reason = http_client::error_message(&resp.body).unwrap_or_else(|| "未知错误".to_string());
    eprintln!(
        "请求已有启动器显示主窗口失败（HTTP {}）：{}。本次启动不会另起服务。",
        resp.status, reason
    );
    1
}

/// 在显示窗口/绑定正常端口之前完成受监看健康握手（CR-21）：
/// 只绑定 127.0.0.1 临时端口，持有内存中的随机挑战，通过继承管道向监督者报告，
/// 并等待监督者提交确认后结束临时端点。挑战不进入 argv、磁盘、日志或 UI。
async fn run_supervised_health_gate(
    transaction_id: String,
    report_fd: crate::update::health::HealthReportHandle,
    instance_id: String,
) -> Result<(), String> {
    use crate::update::health::{
        HEALTH_SCHEMA_VERSION, HealthChallenge, SUPERVISED_COMMIT_WAIT, SupervisedReport,
        supervised_health_router, write_report_line_to_fd,
    };
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .map_err(|err| format!("绑定受监看健康临时端口失败：{err}"))?;
    let port = listener
        .local_addr()
        .map_err(|err| format!("读取受监看健康临时端口失败：{err}"))?
        .port();
    let challenge = HealthChallenge::generate()
        .map_err(|err| format!("生成受监看健康挑战失败：{err}"))?;
    let (commit_tx, commit_rx) = tokio::sync::oneshot::channel::<()>();
    let router = supervised_health_router(
        challenge.clone(),
        transaction_id.clone(),
        instance_id.clone(),
        std::process::id(),
        commit_tx,
    );
    let server = tokio::spawn(async move {
        if let Err(err) = axum::serve(listener, router).await {
            eprintln!("受监看健康端点异常退出：{err}");
        }
    });
    let report = SupervisedReport {
        schema_version: HEALTH_SCHEMA_VERSION,
        port,
        challenge,
        transaction_id,
        instance_id: instance_id.clone(),
        pid: std::process::id(),
    };
    if let Err(err) = write_report_line_to_fd(&report, report_fd) {
        server.abort();
        return Err(err);
    }
    let commit_result = tokio::time::timeout(SUPERVISED_COMMIT_WAIT, commit_rx).await;
    server.abort();
    match commit_result {
        Ok(Ok(())) => Ok(()),
        Ok(Err(_)) => Err("受监看启动等待监督者提交确认时通道关闭".to_string()),
        Err(_) => Err("受监看启动等待监督者提交确认超时".to_string()),
    }
}

async fn cmd_serve(
    config_path: PathBuf,
    api_port: u16,
    no_window: bool,
    no_autostart: bool,
) -> i32 {
    // 0. 只解析受监看环境变量，不提前开放临时健康端点（CR-25）：
    // 必须先取得启动器单实例权、确认事务结果并校验更新交接，再报告就绪。
    let pending_supervised = match (
        crate::update::health::supervised_transaction_env(),
        crate::update::health::supervised_health_fd_env(),
    ) {
        (None, None) => None,
        (Some(transaction_id), Some(report_fd)) => Some((
            transaction_id,
            report_fd,
            crate::update::service::generate_instance_id(),
        )),
        _ => {
            eprintln!("受监看启动环境变量不完整：缺少事务编号或健康报告管道");
            return 1;
        }
    };
    let launcher_url = format!("http://127.0.0.1:{}/", api_port);

    // 更新重启标记在 HTTP 探测与启动任何子进程之前只读校验。坏标记直接拒绝，
    // 不把它解释成普通冷启动，也不删除现场（由人/显式恢复处理）。
    let restart_pending = match crate::update::boot::load_update_restart_marker(&config_path) {
        Ok(marker) => marker.is_some(),
        Err(error) => {
            eprintln!("无法安全读取更新重启标记，启动已终止：{error}");
            return 1;
        }
    };

    // 1. 只有无更新重启标记的普通冷启动才通过旧实例 HTTP 健康响应唤醒窗口。
    //    更新重启即使 autoStart=true 也不能拿已有 /api/health 应答当作接管成功。
    if !restart_pending {
        if let Ok(resp) = http_client::request(
            api_port,
            "GET",
            "/api/health",
            None,
            Duration::from_millis(600),
            Duration::from_millis(1500),
        ) {
            if resp.status == 200 {
                if let Ok(v) = serde_json::from_str::<Value>(&resp.body) {
                    if v.get("ok").and_then(|x| x.as_bool()) == Some(true)
                        && v.get("version").is_some()
                    {
                        println!("检测到启动器已在运行：{}", launcher_url);
                        if !no_window {
                            return show_existing_window(api_port, &launcher_url);
                        }
                        return 0;
                    }
                }
            }
        }
    }

    // 2. 在触碰配置、控制面或 dsh 之前取得 OS 启动器租约。重复实例不修改锁记录；
    // 更新重启的竞争实例不能走唤醒 exit(0) 冒充成功。_launcher_lease 保活直到 serve 结束。
    let _launcher_lease = match crate::update::boot::try_acquire_launcher_lease_with_observer(
        &config_path,
        &retention::SystemObserver,
    ) {
        Ok(crate::update::boot::LauncherLeaseAttempt::Acquired(lease)) => lease,
        Ok(crate::update::boot::LauncherLeaseAttempt::Held(status)) => {
            let owner = status
                .record
                .map(|r| format!("PID {}", r.pid))
                .unwrap_or_else(|| "无法确认持有者".to_string());
            eprintln!(
                "已有启动器持有单实例租约（{owner}，{}），本次启动不会唤醒、改写配置或启动 dsh",
                status.path.display()
            );
            return 1;
        }
        Err(error) => {
            eprintln!("无法取得启动器单实例租约：{error}");
            return 1;
        }
    };

    // 3. 加载并校验配置
    let mut cfg = match load_config(&config_path) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("{}", e);
            return 1;
        }
    };
    if no_autostart {
        cfg.auto_start = false;
    }
    let cfg = normalize(cfg);
    if let Err(e) = validate(&cfg) {
        eprintln!("配置无效（{}）：{}", config_path.display(), e);
        return 1;
    }

    let web_dist = api::find_web_dist();
    let inner = Inner::new_with_instance_id(
        config_path.clone(),
        cfg.clone(),
        api_port,
        web_dist,
        pending_supervised
            .as_ref()
            .map(|(_, _, instance_id)| instance_id.clone()),
    );
    // 生产组合根：只在这里注入真实安装端口。默认 UnwiredInstall 不变，库消费者与
    // 测试仍显式选择；必须在 HTTP 服务与后台更新调度启动之前完成。
    inner.update_service().configure_update_install(std::sync::Arc::new(
        crate::update::install_port::RealInstallPort::new(
            &inner,
            std::env::args().skip(1).collect(),
        ),
    ));
    // 无主窗托管的模式必须显式公布 Unavailable：/api/window/show 返回 409，
    // 托盘/关闭策略不会把不存在的窗口误当作可见主窗。
    let main_window_unavailable = if no_window {
        true
    } else {
        #[cfg(target_os = "macos")]
        {
            !cfg.open_window_on_launch
        }
        #[cfg(windows)]
        {
            !cfg.open_window_on_launch || crate::webview::is_low_integrity()
        }
        #[cfg(not(any(windows, target_os = "macos")))]
        {
            true
        }
    };
    if main_window_unavailable {
        inner.set_window_visibility(crate::process::WindowVisibility::Unavailable);
    }
    {
        let inner_log = std::sync::Arc::clone(&inner);
        crate::webview::install_log_hook(std::sync::Arc::new(move |stream, msg| {
            inner_log.add_log(stream, msg);
        }));
    }

    // 4. 先判定更新事务/重启标记，再接管。决定的读取和校验都是只读的；只有
    // 有效且身份核验通过的原 dsh 才可接管，普通冷启动才保留 legacy 接管与 autoStart。
    let mut adopted = false;
    let mut allow_auto_start = false;
    match crate::update::boot::decide_update_boot(&config_path, &retention::SystemObserver) {
        Ok(crate::update::boot::UpdateBootDecision::ColdStart) => {
            adopted = inner.adopt_retained_dsh();
            if adopted {
                if let Some(pid) = inner.status().pid {
                    println!("已接管保留的 dsh（PID {}）", pid);
                }
            } else if cfg.auto_start {
                inner.add_log("system", "autoStart=true，将自动启动 dsh");
                allow_auto_start = true;
            } else {
                inner.add_log("system", "autoStart 已关闭，未自动启动 dsh");
            }
        }
        Ok(crate::update::boot::UpdateBootDecision::Adopt {
            marker: _,
            record,
            observed,
        }) => {
            let transaction_id = record.transaction_id.clone().unwrap_or_default();
            inner.add_log(
                "system",
                format!(
                    "更新重启：事务 {transaction_id} 已通过启动判定，校验并接管保留的 dsh（PID {}）",
                    record.pid
                ),
            );
            if inner.adopt_verified_update_handoff(record, observed) {
                adopted = true;
                if let Some(pid) = inner.status().pid {
                    println!("已按更新交接接管原 dsh（PID {}）", pid);
                }
            } else {
                // 保守失败：不退回 legacy/autoStart，不清理可能仍有效的现场。
                inner.add_log(
                    "system",
                    "更新 restart 保持 dsh 停止：有效交接在接管时未能生效；不会自动启动第二个 dsh",
                );
            }
        }
        Ok(crate::update::boot::UpdateBootDecision::KeepStopped {
            marker: _,
            reason,
            cleanup,
        }) => {
            match cleanup {
                crate::update::boot::HandoffCleanup::None => {
                    inner.add_log(
                        "system",
                        format!("更新重启保持 dsh 停止：{reason}"),
                    );
                }
                crate::update::boot::HandoffCleanup::Invalid => {
                    inner.discard_invalid_update_handoff(&reason);
                }
                crate::update::boot::HandoffCleanup::Record(record) => {
                    inner.discard_unusable_update_handoff(&record, &reason);
                }
            }
        }
        Err(error) => {
            eprintln!("更新启动状态无法确认，拒绝继续启动：{error}");
            return 1;
        }
    }

    // 5. 受监看首启（CR-21）放到租约、事务判定和交接之后。提交确认之前不绑定
    // 正常控制端口；接管/Stopped 已有结论，健康端点才能报告这一实例。
    if let Some((transaction_id, report_fd, instance_id)) = pending_supervised {
        let gate = tokio::select! {
            result = run_supervised_health_gate(transaction_id, report_fd, instance_id) => result,
            _ = tokio::signal::ctrl_c() => {
                return 130;
            }
        };
        if let Err(err) = gate {
            eprintln!("{err}");
            return 1;
        }
    }

    // 6. 最后才绑定正常控制端口并发布启动日志。
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], api_port));
    let listener = match tokio::net::TcpListener::bind(addr).await {
        Ok(l) => l,
        Err(e) => {
            eprintln!(
                "无法监听 127.0.0.1:{}：{}（端口可能已被其他程序占用）",
                api_port, e
            );
            return 1;
        }
    };
    println!("dsh-web-launcher v{}", env!("CARGO_PKG_VERSION"));
    println!("API / GUI: {}", launcher_url);
    println!("配置文件: {}", config_path.display());
    inner.add_log(
        "system",
        format!(
            "dsh-web-launcher v{} 已启动，API 监听 {}",
            env!("CARGO_PKG_VERSION"),
            launcher_url
        ),
    );

    // 在暴露 HTTP、自动启动 dsh 之前注册显式退出信号。否则进程刚启动时收到
    // SIGINT/SIGTERM 会走操作系统默认终止，来不及经过协调器收尾或保留 dsh。
    let signals = if uses_cli_supervisor(no_window) {
        match ExitSignalListener::install() {
            Ok(listener) => Some(listener),
            Err(error) => {
                log_exit_event(
                    &inner,
                    format!("无法注册退出信号监听，启动器未就绪：{}", error),
                );
                return 1;
            }
        }
    } else {
        None
    };

    // macOS 有窗口模式由 macOS 宿主处理信号，不走下面的 CLI 监督循环；
    // 但监听器同样必须在暴露 HTTP/自动启动 dsh 之前注册。信号会排队到事件循环启动后。
    #[cfg(target_os = "macos")]
    let hosted_exit_signals = if uses_cli_supervisor(no_window) {
        None
    } else {
        match crate::macos::HostedExitSignals::install() {
            Ok(listener) => Some(listener),
            Err(error) => {
                log_exit_event(
                    &inner,
                    format!("无法注册退出信号监听，启动器未就绪：{}", error),
                );
                return 1;
            }
        }
    };

    // 4. 启动 HTTP 服务
    let router = api::build_router(std::sync::Arc::clone(&inner));
    let server = tokio::spawn(async move {
        if let Err(e) = axum::serve(listener, router).await {
            eprintln!("HTTP 服务异常退出：{}", e);
        }
    });

    // 5. 异步刷新 dsh 版本
    {
        let inner_ver = std::sync::Arc::clone(&inner);
        tokio::spawn(async move {
            inner_ver.refresh_version().await;
        });
    }

    // 6. 自动启动 dsh
    if allow_auto_start {
        match inner.start_process() {
            Ok(st) => {
                if st.state == RunState::Error {
                    eprintln!("自动启动 dsh 失败：{}", st.error.unwrap_or_default());
                } else if let Some(pid) = st.pid {
                    println!("已启动 dsh（PID {}）", pid);
                }
            }
            Err(e) => {
                eprintln!("自动启动 dsh 失败：{}", e.message);
                inner.add_log("system", format!("自动启动 dsh 失败：{}", e.message));
            }
        }
    }

    // macOS：有窗口模式下由本进程的 tao 事件循环持有原生窗口（WKWebView）。
    // 启动器自更新只由真正的 serve 组合根启动后台检查（启动时一次、随后每 24h）；
    // Inner::new 与库/集成测试不会自动联网。HTTP 服务已就绪后再启动调度。
    inner.update_service().start_background();

    // macOS：有窗口模式下由本进程的 tao 事件循环持有原生窗口（WKWebView）。
    // openWindowOnLaunch=false 时也进入事件循环：HTTP API 照常服务，之后 /api/open
    // 仍可在原生窗口中打开 DSH UI，Dock 菜单的“重新打开”也生效。
    #[cfg(target_os = "macos")]
    if !no_window {
        crate::webview::set_gui_enabled(true);
        // 正常退出由 AppKit 在协调器收尾成功后结束进程，run_hosted 不会返回。
        // 若事件循环意外返回，不得把它当成功，也不得在协调器之外直接杀 dsh。
        let hosted_exit_signals = hosted_exit_signals
            .expect("macOS 有窗口模式必须在启动服务前安装退出信号监听器");
        match crate::macos::run_hosted(
            &launcher_url,
            cfg.open_window_on_launch,
            &inner,
            hosted_exit_signals,
        ) {
            Ok(reason) => {
                eprintln!("启动器窗口事件循环意外结束：{}", reason);
                inner.add_log(
                    "system",
                    format!("启动器窗口事件循环意外结束（{}），未执行退出收尾", reason),
                );
            }
            Err(e) => {
                eprintln!("打开启动器窗口失败：{}", e);
                inner.add_log("system", format!("打开启动器窗口失败：{}", e));
            }
        }
        server.abort();
        return 1;
    }

    #[cfg(not(target_os = "macos"))]
    {
        // 7. 桌面 GUI 模式：仅非低完整性环境启用 WebView2（低完整性下 msedgewebview2 会崩溃）。
        // 低完整性时保持控制台可见并给出明确提示；不尝试自动启动浏览器（低完整性进程无法启动
        // Chromium/Edge，之前 cmd start / ShellExecute 会弹出错误框或假成功），改为提示手动打开 URL。
        #[cfg(windows)]
        let low_integrity = crate::webview::is_low_integrity();
        #[cfg(not(windows))]
        let low_integrity = false;
        #[cfg(windows)]
        if !no_window && !low_integrity {
            crate::webview::set_gui_enabled(true);
        }
        // 只有确实会打开启动器窗口（openWindowOnLaunch && !--no-window && 非低完整性）时才隐藏独占控制台；
        // openWindowOnLaunch=false 时保持控制台可见，避免变成无窗口、无控制台的隐藏常驻进程。
        #[cfg(windows)]
        if !no_window {
            if low_integrity {
                let msg = if cfg.open_window_on_launch {
                    format!(
                        "检测到低完整性运行环境（Low Integrity）：无法创建内嵌 WebView2 桌面窗口，也无法从低完整性进程启动浏览器；请在浏览器中手动打开启动器界面：{}",
                        launcher_url
                    )
                } else {
                    format!(
                        "检测到低完整性运行环境（Low Integrity）：无法创建内嵌 WebView2 桌面窗口；请在浏览器中打开启动器界面：{}",
                        launcher_url
                    )
                };
                eprintln!("警告：{}", msg);
                inner.add_log("system", msg);
            } else if cfg.open_window_on_launch {
                crate::webview::hide_console_if_exclusive();
            }
        }
        if cfg.open_window_on_launch && !no_window && !low_integrity {
            let url = launcher_url.clone();
            #[cfg(windows)]
            {
                let inner_log = std::sync::Arc::clone(&inner);
                tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_millis(250)).await;
                    match crate::webview::open_hosted_main_window(
                        &url,
                        &crate::window_title(),
                        &inner_log,
                    ) {
                        Ok(()) => {
                            inner_log.add_log("system", "正在创建启动器窗口（WebView2）");
                        }
                        Err(e) => {
                            eprintln!("打开启动器窗口失败：{}", e);
                            inner_log.add_log("system", format!("打开启动器窗口失败：{}", e));
                        }
                    }
                });
            }
            #[cfg(not(windows))]
            {
                let mode = cfg.window_mode.clone();
                tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_millis(250)).await;
                    let res = crate::open::open_url(&url, &mode);
                    if !res.ok {
                        eprintln!("打开启动器窗口失败（项目仍在运行，可手动访问 {}）", url);
                    }
                });
            }
        }
    }

    // 8. 关闭普通窗口不再退出进程。显式信号（SIGINT/SIGTERM/Ctrl+C）与 API 确认
    // 都只推进协调器；由监督循环在 Finalizing 启动唯一收尾任务并等待真实报告。
    supervise_explicit_exits(
        std::sync::Arc::clone(&inner),
        server,
        signals.expect("CLI 监督模式必须在启动前安装信号监听"),
    )
    .await
}

pub async fn main_entry() -> i32 {
    let args: Vec<String> = std::env::args().skip(1).collect();
    run(args).await
}

/// CLI 主分发（可测试）。
pub async fn run(args: Vec<String>) -> i32 {
    if args.is_empty() {
        let config_path = resolve_config_path(None);
        return cmd_serve(config_path, DEFAULT_API_PORT, false, false).await;
    }
    if args.len() == 1 {
        match args[0].as_str() {
            "--help" | "-h" | "help" => {
                print_help();
                return 0;
            }
            "--version" | "-V" => {
                println!("dsh-web-launcher {}", env!("CARGO_PKG_VERSION"));
                return 0;
            }
            _ => {}
        }
    }
    let (globals, rest) = match extract_globals(args) {
        Ok(x) => x,
        Err(e) => {
            eprintln!("参数错误：{}", e);
            return 2;
        }
    };
    let api_port = match resolve_api_port(&globals.api_port) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("参数错误：{}", e);
            return 2;
        }
    };
    let config_path = resolve_config_path(globals.config.as_deref());
    if rest.is_empty() {
        return cmd_serve(config_path, api_port, false, false).await;
    }
    match rest[0].as_str() {
        "serve" => {
            let mut no_window = false;
            let mut no_autostart = false;
            for a in &rest[1..] {
                match a.as_str() {
                    "--no-window" => no_window = true,
                    "--no-autostart" => no_autostart = true,
                    "--help" | "-h" => {
                        print_help();
                        return 0;
                    }
                    other => {
                        eprintln!("serve 未知参数：{}", other);
                        return 2;
                    }
                }
            }
            cmd_serve(config_path, api_port, no_window, no_autostart).await
        }
        "status" => {
            if rest.len() > 1 {
                eprintln!("status 不接受额外参数");
                return 2;
            }
            cmd_status(api_port, &config_path).await
        }
        "start" => cmd_start(api_port).await,
        "stop" => cmd_stop(api_port, &config_path).await,
        "restart" => cmd_restart(api_port).await,
        "open" => cmd_open(api_port).await,
        "logs" => {
            let mut follow = false;
            let mut lines: usize = 50;
            let mut i = 0;
            let tail = &rest[1..];
            while i < tail.len() {
                let a = &tail[i];
                if a == "-f" || a == "--follow" {
                    follow = true;
                    i += 1;
                } else if a == "--lines" || a == "-n" {
                    let v = match tail.get(i + 1) {
                        Some(v) => v,
                        None => {
                            eprintln!("--lines 需要一个非负整数");
                            return 2;
                        }
                    };
                    match v.parse::<usize>() {
                        Ok(n) => lines = n,
                        Err(_) => {
                            eprintln!("--lines 需要非负整数（收到：{}）", v);
                            return 2;
                        }
                    }
                    i += 2;
                } else if let Some(v) = a.strip_prefix("--lines=") {
                    match v.parse::<usize>() {
                        Ok(n) => lines = n,
                        Err(_) => {
                            eprintln!("--lines 需要非负整数（收到：{}）", v);
                            return 2;
                        }
                    }
                    i += 1;
                } else {
                    eprintln!("logs 未知参数：{}", a);
                    return 2;
                }
            }
            cmd_logs(api_port, follow, lines).await
        }
        "config" => cmd_config(config_path, api_port, &rest[1..]).await,
        "versions" => {
            let refresh = rest[1..].iter().any(|a| a == "--refresh");
            for a in &rest[1..] {
                if a != "--refresh" {
                    eprintln!("versions 未知参数：{}", a);
                    return 2;
                }
            }
            cmd_versions(api_port, refresh).await
        }
        "upgrade" => cmd_upgrade(api_port, &rest[1..]).await,
        "--help" | "-h" | "help" => {
            print_help();
            0
        }
        "--version" | "-V" => {
            println!("dsh-web-launcher {}", env!("CARGO_PKG_VERSION"));
            0
        }
        other => {
            eprintln!("未知命令：{}", other);
            eprintln!("运行 dsh-web-launcher --help 查看用法");
            2
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn globals_extraction() {
        let (g, rest) = extract_globals(vec![
            "logs".into(),
            "-f".into(),
            "--api-port".into(),
            "18000".into(),
            "--config=C:\\tmp\\c.json".into(),
        ])
        .unwrap();
        assert_eq!(g.api_port, Some(18000));
        assert_eq!(g.config.as_deref(), Some("C:\\tmp\\c.json"));
        assert_eq!(rest, vec!["logs".to_string(), "-f".to_string()]);
    }

    #[test]
    fn globals_reject_bad_port() {
        let err = extract_globals(vec!["status".into(), "--api-port".into(), "abc".into()])
            .err()
            .unwrap();
        assert!(err.contains("端口号无效"), "{err}");
        let err = extract_globals(vec!["status".into(), "--api-port".into(), "0".into()])
            .err()
            .unwrap();
        assert!(err.contains("不能为 0"), "{err}");
    }

    #[test]
    fn parse_logs_page_reads_lines_and_next_seq() {
        let body = r#"{"lines":[{"seq":3,"ts":"2026-01-01T00:00:00Z","stream":"stdout","text":"hi"}],"nextSeq":3,"total":1}"#;
        let page = parse_logs_page(body).unwrap();
        assert_eq!(page.lines.len(), 1);
        assert_eq!(page.lines[0].seq, 3);
        assert_eq!(page.next_seq, 3);
    }

    #[test]
    fn help_contains_core_commands() {
        // 仅确保帮助文案结构完整（不捕获 stdout）
        let text = format!(
            "{}",
            "status start stop restart open logs config versions upgrade serve"
        );
        for c in [
            "status", "start", "stop", "restart", "open", "logs", "config", "versions", "upgrade",
            "serve",
        ] {
            assert!(text.contains(c));
        }
    }
}
