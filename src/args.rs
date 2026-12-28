//! 参数构建、dsh 路径解析、命令预览与 Windows cmd 包装。

use crate::config::Config;
use crate::logbuf::strip_ansi;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// Windows CREATE_NO_WINDOW 进程创建标志。
pub const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Windows CREATE_NEW_PROCESS_GROUP 进程创建标志：dsh 使用独立控制台组。
pub const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;

#[cfg(unix)]
unsafe extern "C" {
    fn setsid() -> i32;
}

/// GET /api/command-preview 的返回结构。
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct CommandPreview {
    pub program: String,
    pub args: Vec<String>,
    #[serde(rename = "commandLine")]
    pub command_line: String,
}

/// 实际要 spawn 的程序与参数（Windows 下是 cmd.exe /D /S /C "..."）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LaunchSpec {
    pub program: String,
    pub args: Vec<String>,
    /// Windows 下 cmd.exe 的原始命令行尾部（含 /D /S /C 与外层引号），用 raw_arg 传递，
    /// 避免 Rust 对嵌入引号的反斜杠转义破坏 cmd 解析。
    pub raw_line: Option<String>,
}

/// 按契约顺序构建 dsh 参数：
/// `--profile <profile> [--host <host>] [--port <port>] [--public-url <url>]
///  [每个 trustedHost: --trusted-host <h>] [--no-open] [--tls-cert <c> --tls-key <k>] [extraArgs...]`
pub fn build_dsh_args(cfg: &Config) -> Vec<String> {
    let mut args: Vec<String> = Vec::new();
    args.push("--profile".to_string());
    args.push(cfg.profile.clone());

    if let Some(host) = &cfg.host {
        if !host.trim().is_empty() {
            args.push("--host".to_string());
            args.push(host.clone());
        }
    }
    if let Some(port) = cfg.port {
        args.push("--port".to_string());
        args.push(port.to_string());
    }
    if let Some(url) = &cfg.public_url {
        if !url.trim().is_empty() {
            args.push("--public-url".to_string());
            args.push(url.clone());
        }
    }
    for host in &cfg.trusted_hosts {
        let host = host.trim();
        if !host.is_empty() {
            args.push("--trusted-host".to_string());
            args.push(host.to_string());
        }
    }
    if cfg.no_open {
        args.push("--no-open".to_string());
    }
    if let (Some(cert), Some(key)) = (&cfg.tls_cert, &cfg.tls_key) {
        if !cert.trim().is_empty() && !key.trim().is_empty() {
            args.push("--tls-cert".to_string());
            args.push(cert.clone());
            args.push("--tls-key".to_string());
            args.push(key.clone());
        }
    }
    for extra in &cfg.extra_args {
        if !extra.is_empty() {
            args.push(extra.clone());
        }
    }
    args
}

fn is_path_like(name: &str) -> bool {
    name.contains('/') || name.contains('\\') || name.contains(':')
}

fn search_path(name: &str) -> Option<String> {
    if is_path_like(name) {
        let p = Path::new(name);
        return if p.is_file() {
            Some(name.to_string())
        } else {
            None
        };
    }
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        if dir.as_os_str().is_empty() {
            continue;
        }
        let candidate: PathBuf = dir.join(name);
        if candidate.is_file() {
            return Some(candidate.to_string_lossy().to_string());
        }
    }
    None
}

/// 解析 dsh 可执行文件：
/// config.dshPath → PATH 中 dsh.cmd/dsh.exe/dsh.bat/dsh → %APPDATA%\\npm\\dsh.cmd → 退回 "dsh.cmd"。
pub fn resolve_dsh(cfg: &Config) -> String {
    if let Some(explicit) = &cfg.dsh_path {
        let explicit = explicit.trim();
        if !explicit.is_empty() {
            if is_path_like(explicit) {
                return explicit.to_string();
            }
            if Path::new(explicit).is_file() {
                return explicit.to_string();
            }
            // 显式写了命令名（如 "dsh" 或 "dsh.cmd"）：按 Windows 可执行扩展补全后再找
            if Path::new(explicit).extension().is_none() {
                for ext in ["cmd", "exe", "bat"] {
                    let with_ext = format!("{}.{}", explicit, ext);
                    if let Some(found) = search_path(&with_ext) {
                        return found;
                    }
                    if Path::new(&with_ext).is_file() {
                        return with_ext;
                    }
                }
            }
            if let Some(found) = search_path(explicit) {
                return found;
            }
            return explicit.to_string();
        }
    }
    for name in ["dsh.cmd", "dsh.exe", "dsh.bat", "dsh"] {
        if let Some(found) = search_path(name) {
            return found;
        }
    }
    if let Some(appdata) = std::env::var_os("APPDATA") {
        if !appdata.is_empty() {
            let candidate = PathBuf::from(appdata).join("npm").join("dsh.cmd");
            if candidate.is_file() {
                return candidate.to_string_lossy().to_string();
            }
        }
    }
    "dsh.cmd".to_string()
}

/// cmd.exe 参数引用：含空格或 shell 特殊字符时加双引号并转义内部引号。
pub fn quote_arg(arg: &str) -> String {
    if arg.is_empty() {
        return "\"\"".to_string();
    }
    let needs_quote = arg.chars().any(|c| {
        c.is_whitespace()
            || matches!(
                c,
                '"' | '&' | '|' | '<' | '>' | '^' | '(' | ')' | '%' | '!' | ';' | ','
            )
    });
    if !needs_quote {
        return arg.to_string();
    }
    let mut out = String::with_capacity(arg.len() + 2);
    out.push('"');
    let mut backslashes = 0usize;
    for c in arg.chars() {
        match c {
            '\\' => {
                backslashes += 1;
                out.push('\\');
            }
            '"' => {
                for _ in 0..=backslashes {
                    out.push('\\');
                }
                out.push('"');
                backslashes = 0;
            }
            _ => {
                backslashes = 0;
                out.push(c);
            }
        }
    }
    for _ in 0..backslashes {
        out.push('\\');
    }
    out.push('"');
    out
}

/// 把程序与参数拼成一行可读命令（按 cmd 规则引用）。
pub fn format_command_line(program: &str, args: &[String]) -> String {
    let mut out = quote_arg(program);
    for a in args {
        out.push(' ');
        out.push_str(&quote_arg(a));
    }
    out
}

/// 生成实际 spawn 的 LaunchSpec。
/// Windows：`cmd.exe /D /S /C ""<program>" <args>..."`；其它平台直接执行。
pub fn launch_spec(program: &str, args: &[String]) -> LaunchSpec {
    #[cfg(windows)]
    {
        let inner = format_command_line(program, args);
        let wrapped = format!("\"{}\"", inner);
        let raw = format!("/D /S /C {}", wrapped);
        LaunchSpec {
            program: "cmd.exe".to_string(),
            args: vec![
                "/D".to_string(),
                "/S".to_string(),
                "/C".to_string(),
                wrapped,
            ],
            raw_line: Some(raw),
        }
    }
    #[cfg(not(windows))]
    {
        LaunchSpec {
            program: program.to_string(),
            args: args.to_vec(),
            raw_line: None,
        }
    }
}

/// 把 LaunchSpec 应用到 std::process::Command。
/// Windows 下通过 CommandExt::raw_arg 传原始 cmd 命令行，保证 `cmd /D /S /C ""path" args"` 语义正确。
pub fn apply_std_launch(cmd: &mut std::process::Command, spec: &LaunchSpec) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        if let Some(raw) = &spec.raw_line {
            cmd.raw_arg(format!(" {}", raw));
            return;
        }
    }
    cmd.args(&spec.args);
}

/// 仅给 dsh 主进程及其子任务树加运行隔离：POSIX 在 exec 前 `setsid`
/// 建立独立会话/进程组；Windows 使用 `CREATE_NEW_PROCESS_GROUP`（与
/// `CREATE_NO_WINDOW` 组合）。不要把本函数复用到 runner/插件的普通命令。
/// `setsid` 失败会阻止 spawn，错误沿 `Command::spawn` 返回给调用方。
pub fn apply_dsh_process_isolation(cmd: &mut std::process::Command) {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // SAFETY: pre_exec 在 fork 后、exec 前运行；setsid 是 async-signal-safe 的
        // 系统调用，闭包不分配内存，也不修改共享状态。
        unsafe {
            cmd.pre_exec(|| {
                if setsid() == -1 {
                    Err(std::io::Error::last_os_error())
                } else {
                    Ok(())
                }
            });
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP);
    }
    #[cfg(all(not(unix), not(windows)))]
    {
        let _ = cmd;
    }
}

/// 当前配置对应的命令预览（不执行）。
pub fn command_preview(cfg: &Config) -> CommandPreview {
    let program = resolve_dsh(cfg);
    let args = build_dsh_args(cfg);
    let command_line = format_command_line(&program, &args);
    CommandPreview {
        program,
        args,
        command_line,
    }
}

fn looks_like_version(s: &str) -> bool {
    let core = s.split(['-', '+']).next().unwrap_or("");
    let parts: Vec<&str> = core.split('.').collect();
    parts.len() >= 2
        && parts
            .iter()
            .all(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()))
}

/// 从 `dsh --version` 的输出中提取版本号（如 0.2.2-rc.5）。
pub fn parse_version_output(raw: &str) -> Option<String> {
    let cleaned = strip_ansi(raw);
    for tok in cleaned.split_whitespace() {
        let mut t = tok.trim_matches(|c: char| {
            !(c.is_ascii_alphanumeric() || c == '.' || c == '-' || c == '+')
        });
        if let Some(pos) = t.rfind('/') {
            t = &t[pos + 1..];
        }
        let t = t.trim_end_matches('.');
        let t = t
            .strip_prefix('v')
            .or_else(|| t.strip_prefix('V'))
            .unwrap_or(t);
        if looks_like_version(t) {
            return Some(t.to_string());
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn full_config() -> Config {
        Config {
            profile: "web".into(),
            dsh_path: Some("C:\\tools\\dsh.cmd".into()),
            host: Some("0.0.0.0".into()),
            port: Some(8080),
            no_open: true,
            public_url: Some("https://launcher.example.com".into()),
            trusted_hosts: vec!["a.example".into(), "b.example".into()],
            tls_cert: Some("cert.pem".into()),
            tls_key: Some("key.pem".into()),
            extra_args: vec!["--foo".into(), "bar baz".into()],
            auto_start: true,
            open_window_on_launch: true,
            window_mode: "app".into(),
            log_buffer_size: 5000,
            ..Default::default()
        }
    }

    #[test]
    fn args_follow_contract_order() {
        let args = build_dsh_args(&full_config());
        assert_eq!(
            args,
            vec![
                "--profile",
                "web",
                "--host",
                "0.0.0.0",
                "--port",
                "8080",
                "--public-url",
                "https://launcher.example.com",
                "--trusted-host",
                "a.example",
                "--trusted-host",
                "b.example",
                "--no-open",
                "--tls-cert",
                "cert.pem",
                "--tls-key",
                "key.pem",
                "--foo",
                "bar baz",
            ]
            .into_iter()
            .map(String::from)
            .collect::<Vec<_>>()
        );
    }

    #[test]
    fn args_omit_nulls_and_no_open_false() {
        let cfg = Config {
            profile: "web".into(),
            no_open: false,
            ..Default::default()
        };
        assert_eq!(
            build_dsh_args(&cfg),
            vec!["--profile".to_string(), "web".to_string()]
        );
    }

    #[test]
    fn args_port_zero_is_passed() {
        let cfg = Config {
            port: Some(0),
            ..Default::default()
        };
        let args = build_dsh_args(&cfg);
        let idx = args.iter().position(|a| a == "--port").unwrap();
        assert_eq!(args[idx + 1], "0");
    }

    #[test]
    fn preview_uses_config_and_dsh_path() {
        let cfg = full_config();
        let p = command_preview(&cfg);
        assert_eq!(p.program, "C:\\tools\\dsh.cmd");
        assert!(
            p.args
                .starts_with(&["--profile".to_string(), "web".to_string()])
        );
        assert!(p.command_line.contains("--profile web"));
        let v = serde_json::to_value(&p).unwrap();
        assert!(v.get("program").is_some());
        assert!(v.get("args").is_some());
        assert!(v.get("commandLine").is_some());
    }

    #[test]
    fn quoting_handles_spaces_and_specials() {
        assert_eq!(quote_arg("plain"), "plain");
        assert_eq!(quote_arg("--profile"), "--profile");
        assert_eq!(quote_arg("bar baz"), "\"bar baz\"");
        assert_eq!(quote_arg("https://x/?a=1&b=2"), "\"https://x/?a=1&b=2\"");
        assert_eq!(quote_arg(""), "\"\"");
        assert_eq!(
            format_command_line(
                "C:\\Program Files\\dsh.cmd",
                &["--profile".into(), "web".into()]
            ),
            "\"C:\\Program Files\\dsh.cmd\" --profile web"
        );
    }

    #[test]
    fn windows_launch_spec_wraps_with_cmd() {
        let spec = launch_spec("C:\\a b\\dsh.cmd", &["--profile".into(), "web".into()]);
        #[cfg(windows)]
        {
            assert_eq!(spec.program, "cmd.exe");
            assert_eq!(
                &spec.args[..3],
                &["/D".to_string(), "/S".to_string(), "/C".to_string()]
            );
            assert_eq!(spec.args[3], "\"\"C:\\a b\\dsh.cmd\" --profile web\"");
            assert_eq!(
                spec.raw_line.as_deref(),
                Some("/D /S /C \"\"C:\\a b\\dsh.cmd\" --profile web\"")
            );
        }
        #[cfg(not(windows))]
        {
            assert_eq!(spec.program, "C:\\a b\\dsh.cmd");
            assert_eq!(spec.args, vec!["--profile".to_string(), "web".to_string()]);
        }
    }

    #[test]
    fn parse_versions_from_various_outputs() {
        assert_eq!(parse_version_output("0.2.2\n"), Some("0.2.2".into()));
        assert_eq!(
            parse_version_output("dsh 0.2.2-rc.5"),
            Some("0.2.2-rc.5".into())
        );
        assert_eq!(
            parse_version_output("\x1b[32m0.3.0\x1b[0m\r\n"),
            Some("0.3.0".into())
        );
        assert_eq!(parse_version_output("v1.2.3"), Some("1.2.3".into()));
        assert_eq!(
            parse_version_output("dsh/0.2.0 (win32)"),
            Some("0.2.0".into())
        );
        assert_eq!(parse_version_output("no version here"), None);
        assert_eq!(parse_version_output(""), None);
    }
}
