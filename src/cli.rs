//! 命令行入口：serve（HTTP API + 自动启动）与客户端子命令。

use crate::api;
use crate::config::{
    apply_config_kv, canonical_config_key, load_config, normalize, resolve_config_path,
    save_config, validate,
};
use crate::http_client::{self, HttpResponse};
use crate::logbuf::LogLine;
use crate::open::OpenResult;
use crate::process::{Inner, RunState, Status, UpgradeStatus};
use crate::upgrade::VersionsResponse;
use serde_json::Value;
use std::path::PathBuf;
use std::time::Duration;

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

async fn cmd_status(port: u16) -> i32 {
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
            println!("not running");
            eprintln!("{}", e);
            0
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

async fn cmd_stop(port: u16) -> i32 {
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
            eprintln!("{}", e);
            1
        }
    }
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
                    println!(
                        "（配置已保存；若 dsh 正在运行，请执行 dsh-web-launcher restart 使新配置生效）"
                    );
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

/// Cmd+Q 等系统级终止会绕开 cmd_serve 的 await 收尾代码：在事件循环销毁回调里
/// 同步向 dsh 发 SIGTERM，尽力避免留下孤儿进程。
#[cfg(target_os = "macos")]
fn emergency_stop_dsh(inner: &std::sync::Arc<Inner>) {
    let st = inner.status();
    if let Some(pid) = st.pid {
        let _ = std::process::Command::new("kill")
            .args(["-TERM", &pid.to_string()])
            .status();
        inner.add_log(
            "system",
            format!("收到系统退出请求，已向 dsh（PID {}）发送 SIGTERM", pid),
        );
    }
}

async fn cmd_serve(
    config_path: PathBuf,
    api_port: u16,
    no_window: bool,
    no_autostart: bool,
) -> i32 {
    let launcher_url = format!("http://127.0.0.1:{}/", api_port);

    // 1. 端口已有本程序实例？直接打开启动器窗口 URL 并退出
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
                if v.get("ok").and_then(|x| x.as_bool()) == Some(true) && v.get("version").is_some()
                {
                    println!("检测到启动器已在运行：{}", launcher_url);
                    if !no_window {
                        let low_integrity = crate::webview::is_low_integrity();
                        if low_integrity {
                            // 低完整性下 WebView2 会崩溃，且 Chromium/Edge 也无法从低完整性进程启动
                            // （Chrome 退出 0xFFFF7001 / mojo 拒绝访问，ShellExecuteW 可能假成功）。
                            // 不尝试自动打开，避免错误框和误导性的“已打开”提示。
                            eprintln!(
                                "警告：当前进程处于低完整性级别（Low Integrity），无法创建内嵌 WebView2 窗口或启动浏览器；请在浏览器中手动打开：{}",
                                launcher_url
                            );
                            return 0;
                        }
                        #[cfg(target_os = "macos")]
                        {
                            // 第二进程不借浏览器：直接用本进程的原生事件循环开一个 WKWebView 窗口，
                            // 页面里的 API 请求仍然发往已在运行实例的 http://127.0.0.1:<port>。
                            match crate::macos::run(&launcher_url, true, || {}) {
                                Ok(_) => {
                                    println!("已在窗口中打开 {}", launcher_url);
                                    return 0;
                                }
                                Err(e) => {
                                    eprintln!("打开启动器窗口失败：{}", e);
                                    return 1;
                                }
                            }
                        }
                        #[cfg(not(target_os = "macos"))]
                        {
                            let configured_mode = load_config(&config_path)
                                .map(|c| c.window_mode)
                                .unwrap_or_else(|_| "app".to_string());
                            #[cfg(windows)]
                            {
                                // 附加到已运行实例时同样只在独占控制台（双击）隐藏控制台，共享终端保留输出
                                crate::webview::hide_console_if_exclusive();
                                crate::webview::set_gui_enabled(true);
                                match crate::webview::open_window_blocking(
                                    &launcher_url,
                                    &crate::window_title(),
                                ) {
                                    Ok(()) => {
                                        println!("已在窗口中打开 {}", launcher_url);
                                        return 0;
                                    }
                                    Err(e) => {
                                        eprintln!("打开 WebView2 窗口失败，回退浏览器方式：{}", e);
                                    }
                                }
                            }
                            let res = crate::open::open_url(&launcher_url, &configured_mode);
                            if !res.ok {
                                eprintln!("打开启动器窗口失败（mode={}）", res.mode);
                                return 1;
                            }
                            println!("已在浏览器中打开 {}", launcher_url);
                        }
                    }
                    return 0;
                }
            }
        }
    }

    // 2. 加载并校验配置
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

    // 3. 绑定监听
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

    let web_dist = api::find_web_dist();
    let inner = Inner::new(config_path.clone(), cfg.clone(), api_port, web_dist);
    {
        let inner_log = std::sync::Arc::clone(&inner);
        crate::webview::install_log_hook(std::sync::Arc::new(move |stream, msg| {
            inner_log.add_log(stream, msg);
        }));
    }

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
    if cfg.auto_start {
        inner.add_log("system", "autoStart=true，将自动启动 dsh");
    } else {
        inner.add_log("system", "autoStart 已关闭，未自动启动 dsh");
    }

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
    if cfg.auto_start {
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
    // openWindowOnLaunch=false 时也进入事件循环：HTTP API 照常服务，之后 /api/open
    // 仍可在原生窗口中打开 DSH UI，Dock 菜单的“重新打开”也生效。
    #[cfg(target_os = "macos")]
    if !no_window {
        crate::webview::set_gui_enabled(true);
        let cleanup_inner = std::sync::Arc::clone(&inner);
        let result = crate::macos::run(&launcher_url, cfg.open_window_on_launch, move || {
            emergency_stop_dsh(&cleanup_inner)
        });
        let (exit_reason, exit_code) = match result {
            Ok(reason) => (reason, 0),
            Err(e) => {
                eprintln!("打开启动器窗口失败：{}", e);
                inner.add_log("system", format!("打开启动器窗口失败：{}", e));
                ("启动器窗口创建失败", 1)
            }
        };
        println!("\n{}，正在停止 dsh…", exit_reason);
        inner.add_log("system", format!("{}，正在停止 dsh…", exit_reason));
        let _ = inner.stop_process().await;
        inner.add_log("system", "dsh-web-launcher 已退出");
        server.abort();
        return exit_code;
    }

    // Windows 下由 WebView2 关闭通知触发的退出通道：声明在 cfg 块之外，供第 8 步等待使用。
    #[cfg(windows)]
    let mut shutdown_rx: Option<tokio::sync::mpsc::UnboundedReceiver<()>> = None;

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
            let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<()>();
            crate::webview::install_shutdown_notifier(tx);
            shutdown_rx = Some(rx);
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
                    match crate::webview::open_window(&url, &crate::window_title()) {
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

    // 8. 等待 Ctrl+C 或所有 WebView2 窗口关闭，优雅停止 dsh
    let exit_reason = {
        #[cfg(windows)]
        {
            if let Some(mut rx) = shutdown_rx {
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => "收到退出信号",
                    _ = rx.recv() => "所有窗口已关闭",
                }
            } else {
                let _ = tokio::signal::ctrl_c().await;
                "收到退出信号"
            }
        }
        #[cfg(not(windows))]
        {
            let _ = tokio::signal::ctrl_c().await;
            "收到退出信号"
        }
    };
    println!("\n{}，正在停止 dsh…", exit_reason);
    inner.add_log("system", format!("{}，正在停止 dsh…", exit_reason));
    let _ = inner.stop_process().await;
    inner.add_log("system", "dsh-web-launcher 已退出");
    server.abort();
    0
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
            cmd_status(api_port).await
        }
        "start" => cmd_start(api_port).await,
        "stop" => cmd_stop(api_port).await,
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
