//! 在 macOS 启动器创建 Tokio 运行时之前，导入交互式 zsh 导出的环境。
//!
//! 只读取标准输出中的一块 NUL 分隔环境；完整校验后才合并，失败不修改当前环境。
//! 这里不记录原始输出或变量值。安全边界与测试见模块末尾及 README。

#![cfg_attr(not(any(target_os = "macos", test)), allow(dead_code))]

use std::fmt;
use std::io::{self, Read};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, RecvTimeoutError, TryRecvError};
use std::thread;
use std::time::{Duration, Instant};

/// 单次交互式 zsh 采集的超时；超时会终止并回收采集子进程。
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) const LOAD_TIMEOUT: Duration = Duration::from_secs(5);
/// stdout 最多读取这么多字节，超过一个字节即判定超限且不应用任何变量。
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) const OUTPUT_LIMIT: usize = 1024 * 1024;
const READER_POLL: Duration = Duration::from_millis(10);
const LAUNCHER_ENV_PREFIX: &[u8] = b"DSH_LAUNCHER_";
const INTERNAL_ENV_PREFIX: &str = "DSH_LAUNCHER_INTERNAL_";

/// zsh 自身会维护或随本次 shell 临时变化的变量；不覆盖启动器已有值。
const SHELL_TRANSIENT_KEYS: &[&[u8]] = &[
    b"PWD",
    b"OLDPWD",
    b"SHLVL",
    b"_",
    b"RANDOM",
    b"SRANDOM",
    b"SECONDS",
    b"EPOCHSECONDS",
    b"EPOCHREALTIME",
    b"LINENO",
    b"TTY",
    b"TTYIDLE",
    b"HISTCMD",
    b"KEYMAP",
    b"ZSH_VERSION",
    b"ZSH_PATCHLEVEL",
    b"ZSH_NAME",
    b"ZSH_EVAL_CONTEXT",
    b"ZSH_SUBSHELL",
    b"ZSH_EXECUTION_STRING",
    b"ZSH_SCRIPT",
    b"ZSH_ARGZERO",
];

/// 采集或解析失败；只向用户报告分类，不携带原始输出或变量值。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CaptureError {
    SpawnFailed,
    IoFailed,
    TimedOut,
    OutputTooLarge,
    ShellFailed,
    InvalidOutput,
}

impl fmt::Display for CaptureError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let message = match self {
            Self::SpawnFailed => "无法启动 /bin/zsh",
            Self::IoFailed => "读取 zsh 启动环境失败",
            Self::TimedOut => "交互式 zsh 读取超时",
            Self::OutputTooLarge => "交互式 zsh 输出超过 1 MiB 上限",
            Self::ShellFailed => "交互式 zsh 未成功退出",
            Self::InvalidOutput => "未得到完整、有效的 zsh 导出环境",
        };
        f.write_str(message)
    }
}

/// 从带随机边界标记的输出中解析出的全部导出变量（保留原始字节）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CapturedEnvironment {
    entries: Vec<(Vec<u8>, Vec<u8>)>,
}

impl CapturedEnvironment {
    #[cfg(test)]
    fn from_parts(entries: &[(&[u8], &[u8])]) -> Self {
        Self {
            entries: entries
                .iter()
                .map(|(key, value)| (key.to_vec(), value.to_vec()))
                .collect(),
        }
    }
}

/// 一次合并的分类计数；不包含键名或值。
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ImportSummary {
    pub(crate) imported: usize,
    pub(crate) protected: usize,
    pub(crate) transient: usize,
}

/// 检查环境键是否带内部角色标记；受监看首启的子进程不再次执行 zsh。
pub(crate) fn has_internal_marker<K: AsRef<std::ffi::OsStr>>(
    keys: impl IntoIterator<Item = K>,
) -> bool {
    keys.into_iter().any(|key| {
        key.as_ref()
            .to_string_lossy()
            .starts_with(INTERNAL_ENV_PREFIX)
    })
}

/// 边界标记之外的启动横幅、提示或退出输出全部忽略；END 必须紧跟 NUL 边界。
fn parse_captured_environment(
    output: &[u8],
    start_marker: &[u8],
    end_marker: &[u8],
) -> Result<CapturedEnvironment, CaptureError> {
    if start_marker.is_empty() || end_marker.is_empty() {
        return Err(CaptureError::InvalidOutput);
    }
    let start = find_bytes(output, start_marker).ok_or(CaptureError::InvalidOutput)?;
    let body = &output[start + start_marker.len()..];
    let entries_end = if body.starts_with(end_marker) {
        // 极少数情况下 env 没有任何条目，此时 START 与 END 直接相邻。
        0
    } else {
        let mut boundary = Vec::with_capacity(end_marker.len() + 1);
        boundary.push(0);
        boundary.extend_from_slice(end_marker);
        find_bytes(body, &boundary).ok_or(CaptureError::InvalidOutput)?
    };
    if entries_end == 0 {
        return Ok(CapturedEnvironment {
            entries: Vec::new(),
        });
    }
    let mut entries = Vec::new();
    for entry in body[..entries_end].split(|byte| *byte == 0) {
        let equals = entry
            .iter()
            .position(|byte| *byte == b'=')
            .filter(|position| *position > 0)
            .ok_or(CaptureError::InvalidOutput)?;
        entries.push((entry[..equals].to_vec(), entry[equals + 1..].to_vec()));
    }
    Ok(CapturedEnvironment { entries })
}

fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || needle.len() > haystack.len() {
        return None;
    }
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

/// 判断单个导出变量的去向：启动器配置/内部变量保护优先于其他规则。
fn classify_key(key: &[u8]) -> ImportDecision {
    if key.starts_with(LAUNCHER_ENV_PREFIX) {
        ImportDecision::Protected
    } else if SHELL_TRANSIENT_KEYS.contains(&key) {
        ImportDecision::Transient
    } else {
        ImportDecision::Import
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ImportDecision {
    Import,
    Protected,
    Transient,
}

/// 仅对完整解析成功的集合逐项调用 setter；已有但未导出的变量保持原值。
fn import_captured_environment(
    captured: &CapturedEnvironment,
    mut setter: impl FnMut(&[u8], &[u8]),
) -> ImportSummary {
    let mut summary = ImportSummary::default();
    for (key, value) in &captured.entries {
        match classify_key(key) {
            ImportDecision::Import => {
                setter(key, value);
                summary.imported += 1;
            }
            ImportDecision::Protected => summary.protected += 1,
            ImportDecision::Transient => summary.transient += 1,
        }
    }
    summary
}

/// 只运行命令并读取受限 stdout；不记录输出，stderr 丢弃，stdin 为空。
fn run_bounded_command(
    command: &mut Command,
    timeout: Duration,
    output_limit: usize,
) -> Result<Vec<u8>, CaptureError> {
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    #[cfg(target_os = "macos")]
    {
        // 独立进程组：超时或输出超限时能连同 .zshrc 启动的子进程一起终止。
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    let mut child = command.spawn().map_err(|_| CaptureError::SpawnFailed)?;
    let Some(mut stdout) = child.stdout.take() else {
        stop_and_reap(&mut child);
        return Err(CaptureError::IoFailed);
    };
    let (sender, receiver) = mpsc::sync_channel::<io::Result<Vec<u8>>>(1);
    let reader = thread::spawn(move || {
        let mut output = Vec::new();
        let result = stdout
            .by_ref()
            .take(output_limit.saturating_add(1) as u64)
            .read_to_end(&mut output)
            .map(|_| output);
        let _ = sender.send(result);
    });
    let mut reader = Some(reader);
    let deadline = Instant::now().checked_add(timeout);
    let mut received = None;

    loop {
        if received.is_none() {
            match receiver.try_recv() {
                Ok(result) => {
                    received = Some(result);
                    if let Some(handle) = reader.take() {
                        let _ = handle.join();
                    }
                }
                Err(TryRecvError::Empty) => {}
                Err(TryRecvError::Disconnected) => {
                    if let Some(handle) = reader.take() {
                        let _ = handle.join();
                    }
                    stop_and_reap(&mut child);
                    return Err(CaptureError::IoFailed);
                }
            }
        }

        if let Some(result) = received.take() {
            let bytes = match result {
                Ok(bytes) if bytes.len() <= output_limit => bytes,
                Ok(_) => {
                    stop_and_reap(&mut child);
                    return Err(CaptureError::OutputTooLarge);
                }
                Err(_) => {
                    stop_and_reap(&mut child);
                    return Err(CaptureError::IoFailed);
                }
            };
            loop {
                match child.try_wait() {
                    Ok(Some(status)) if status.success() => return Ok(bytes),
                    Ok(Some(_)) => return Err(CaptureError::ShellFailed),
                    Ok(None) => {
                        if deadline.is_some_and(|limit| Instant::now() >= limit) {
                            stop_and_reap(&mut child);
                            return Err(CaptureError::TimedOut);
                        }
                        thread::sleep(READER_POLL);
                    }
                    Err(_) => {
                        stop_and_reap(&mut child);
                        return Err(CaptureError::IoFailed);
                    }
                }
            }
        }

        match child.try_wait() {
            Ok(Some(_)) => {
                // 子进程已退出，但读取线程可能稍后才能看到 EOF；继续受总时限约束。
                let remaining = deadline
                    .map(|limit| limit.saturating_duration_since(Instant::now()))
                    .unwrap_or(timeout);
                match receiver.recv_timeout(remaining) {
                    Ok(result) => {
                        if let Some(handle) = reader.take() {
                            let _ = handle.join();
                        }
                        received = Some(result);
                        continue;
                    }
                    Err(RecvTimeoutError::Timeout) => {
                        // zsh 可能已经退出，但 .zshrc 启动的后代仍持有 stdout；同样清理整个进程组。
                        stop_and_reap(&mut child);
                        return Err(CaptureError::TimedOut);
                    }
                    Err(RecvTimeoutError::Disconnected) => {
                        if let Some(handle) = reader.take() {
                            let _ = handle.join();
                        }
                        return Err(CaptureError::IoFailed);
                    }
                }
            }
            Ok(None) => {}
            Err(_) => {
                stop_and_reap(&mut child);
                return Err(CaptureError::IoFailed);
            }
        }
        if deadline.is_some_and(|limit| Instant::now() >= limit) {
            stop_and_reap(&mut child);
            return Err(CaptureError::TimedOut);
        }
        thread::sleep(READER_POLL);
    }
}

fn stop_and_reap(child: &mut Child) {
    #[cfg(target_os = "macos")]
    {
        unsafe extern "C" {
            #[link_name = "kill"]
            fn kill_process_group(pid: i32, signal: i32) -> i32;
        }
        // SAFETY: pid 来自尚未 wait 的子进程，且它创建时已被放入以自身 pid 为组号的进程组。
        if let Ok(pid) = i32::try_from(child.id()) {
            if pid > 1 {
                unsafe {
                    let _ = kill_process_group(-pid, 9);
                };
            }
        }
    }
    let _ = child.kill();
    let _ = child.wait();
}

#[cfg(target_os = "macos")]
fn probe_token() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    format!("DSH_WEB_LAUNCHER_ENV_{}_{:x}_", std::process::id(), nanos)
}

/// 在创建 Tokio 线程之前应用；仅正常 macOS 用户启动会执行，内部角色跳过。
#[cfg(target_os = "macos")]
pub(crate) fn load_startup_environment_for_macos() {
    use std::ffi::OsString;
    use std::os::unix::ffi::OsStringExt;

    if has_internal_marker(std::env::vars_os().map(|(key, _)| key)) {
        return;
    }
    let token = probe_token();
    let start_marker = format!("{token}S").into_bytes();
    let end_marker = format!("{token}E").into_bytes();
    // print 是 zsh 内建；绝对路径 env 不受用户 PATH / alias / function 影响。
    let script = format!(
        "builtin print -rn -- '{token}S'; command /usr/bin/env -0; builtin print -rn -- '{token}E'"
    );
    let mut command = Command::new("/bin/zsh");
    command.arg("-i").arg("-c").arg(script);
    let captured = run_bounded_command(&mut command, LOAD_TIMEOUT, OUTPUT_LIMIT)
        .and_then(|output| parse_captured_environment(&output, &start_marker, &end_marker));
    let captured = match captured {
        Ok(captured) => captured,
        Err(error) => {
            eprintln!("[dsh-web-launcher] 未能加载 zsh 启动环境：{error}；继续使用启动器现有环境");
            return;
        }
    };
    let _summary = import_captured_environment(&captured, |key, value| {
        let key = OsString::from_vec(key.to_vec());
        let value = OsString::from_vec(value.to_vec());
        // SAFETY: main 在创建 Tokio 或窗口线程前调用，采集线程已 join；此处单线程修改进程环境。
        unsafe { std::env::set_var(key, value) };
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn marker_output(body: &[u8]) -> Vec<u8> {
        let mut output = b"motd before probe\n".to_vec();
        output.extend_from_slice(b"<<START>>");
        output.extend_from_slice(body);
        output.extend_from_slice(b"<<END>>after probe\n");
        output
    }

    #[test]
    fn parses_nul_delimited_exports_and_ignores_noise() {
        let output = marker_output(b"PATH=/opt/bin:/usr/bin\0EMPTY=\0WITH_EQUALS=a=b=c\0");
        let parsed = parse_captured_environment(&output, b"<<START>>", b"<<END>>").unwrap();
        assert_eq!(
            parsed.entries,
            vec![
                (b"PATH".to_vec(), b"/opt/bin:/usr/bin".to_vec()),
                (b"EMPTY".to_vec(), Vec::new()),
                (b"WITH_EQUALS".to_vec(), b"a=b=c".to_vec()),
            ]
        );
    }

    #[test]
    fn preserves_non_utf8_values_and_newlines() {
        let output = marker_output(b"BIN=\xff\xfe\0LINES=a\nb\0");
        let parsed = parse_captured_environment(&output, b"<<START>>", b"<<END>>").unwrap();
        assert_eq!(parsed.entries[0], (b"BIN".to_vec(), vec![0xff, 0xfe]));
        assert_eq!(parsed.entries[1], (b"LINES".to_vec(), b"a\nb".to_vec()));
    }

    #[test]
    fn end_marker_must_be_at_nul_entry_boundary() {
        // 值里出现 END 字样时不提前结束；真正的 END 前面的 NUL 才是边界。
        let output = marker_output(b"A=x<<END>>y\0B=z\0");
        let parsed = parse_captured_environment(&output, b"<<START>>", b"<<END>>").unwrap();
        assert_eq!(
            parsed.entries,
            vec![
                (b"A".to_vec(), b"x<<END>>y".to_vec()),
                (b"B".to_vec(), b"z".to_vec()),
            ]
        );
    }

    #[test]
    fn accepts_an_empty_export_block_between_markers() {
        let parsed =
            parse_captured_environment(b"<<START>><<END>>", b"<<START>>", b"<<END>>").unwrap();
        assert!(parsed.entries.is_empty());
    }

    #[test]
    fn rejects_missing_markers_or_invalid_entries_without_partial_result() {
        for output in [
            &b"NO START A=1\0<<END>>"[..],
            &b"<<START>>A=1\0NO END"[..],
            &b"<<START>>A=1\0BROKEN\0<<END>>"[..],
            &b"<<START>>A=1\0=orphan\0<<END>>"[..],
        ] {
            assert_eq!(
                parse_captured_environment(output, b"<<START>>", b"<<END>>"),
                Err(CaptureError::InvalidOutput)
            );
        }
    }

    #[test]
    fn policy_imports_user_exports_including_path_and_empty_values() {
        for key in [
            &b"FOO"[..],
            &b"PATH"[..],
            &b"TMPDIR"[..],
            &b"ZDOTDIR"[..],
            &b"DSH_HOME"[..],
        ] {
            assert_eq!(classify_key(key), ImportDecision::Import);
        }
    }

    #[test]
    fn policy_protects_every_launcher_prefixed_variable() {
        for key in [
            &b"DSH_LAUNCHER_CONFIG"[..],
            &b"DSH_LAUNCHER_API_PORT"[..],
            &b"DSH_LAUNCHER_DSH_HOME"[..],
            &b"DSH_LAUNCHER_INTERNAL_SUPERVISED_TX"[..],
            &b"DSH_LAUNCHER_INTERNAL_HEALTH_FD"[..],
            &b"DSH_LAUNCHER_FUTURE_INTERNAL_VALUE"[..],
        ] {
            assert_eq!(classify_key(key), ImportDecision::Protected, "{key:?}");
        }
        assert_eq!(classify_key(b"dsh_launcher_config"), ImportDecision::Import);
    }

    #[test]
    fn policy_excludes_shell_transients() {
        for key in [
            &b"PWD"[..],
            &b"OLDPWD"[..],
            &b"SHLVL"[..],
            &b"_"[..],
            &b"RANDOM"[..],
            &b"SECONDS"[..],
            &b"EPOCHREALTIME"[..],
            &b"LINENO"[..],
            &b"ZSH_VERSION"[..],
            &b"ZSH_EXECUTION_STRING"[..],
        ] {
            assert_eq!(classify_key(key), ImportDecision::Transient, "{key:?}");
        }
        assert_eq!(classify_key(b"RANDOM_SEED"), ImportDecision::Import);
        assert_eq!(classify_key(b"PWD_NOTE"), ImportDecision::Import);
    }

    #[test]
    fn import_merges_exports_preserves_existing_and_counts_decisions() {
        let mut environment = BTreeMap::from([
            (b"KEEP_ME".to_vec(), b"launcher".to_vec()),
            (b"PATH".to_vec(), b"/usr/bin".to_vec()),
            (
                b"DSH_LAUNCHER_CONFIG".to_vec(),
                b"/trusted/config.json".to_vec(),
            ),
            (b"PWD".to_vec(), b"/launch/cwd".to_vec()),
            (b"SHLVL".to_vec(), b"2".to_vec()),
        ]);
        let captured = CapturedEnvironment::from_parts(&[
            (b"PATH", b"/custom/bin:/usr/bin"),
            (b"NEW_VAR", b"exported"),
            (b"EMPTY", b""),
            (b"KEEP_ME", b"rc value"),
            (b"DSH_LAUNCHER_CONFIG", b"/rc/override.json"),
            (b"DSH_LAUNCHER_INTERNAL_HEALTH_FD", b"999"),
            (b"PWD", b"/rc/changed"),
            (b"SHLVL", b"99"),
        ]);
        let summary = import_captured_environment(&captured, |key, value| {
            environment.insert(key.to_vec(), value.to_vec());
        });
        assert_eq!(
            summary,
            ImportSummary {
                imported: 4,
                protected: 2,
                transient: 2
            }
        );
        assert_eq!(environment[b"PATH".as_slice()], b"/custom/bin:/usr/bin");
        assert_eq!(environment[b"NEW_VAR".as_slice()], b"exported");
        assert_eq!(environment[b"EMPTY".as_slice()], b"");
        assert_eq!(environment[b"KEEP_ME".as_slice()], b"rc value");
        assert_eq!(
            environment[b"DSH_LAUNCHER_CONFIG".as_slice()],
            b"/trusted/config.json"
        );
        assert!(!environment.contains_key(b"DSH_LAUNCHER_INTERNAL_HEALTH_FD".as_slice()));
        assert_eq!(environment[b"PWD".as_slice()], b"/launch/cwd");
        assert_eq!(environment[b"SHLVL".as_slice()], b"2");
        assert!(environment.contains_key(b"KEEP_ME".as_slice()));
    }

    #[test]
    fn failed_parse_never_calls_merge_setter() {
        let output = marker_output(b"GOOD=1\0BROKEN\0");
        let parsed = parse_captured_environment(&output, b"<<START>>", b"<<END>>");
        assert!(parsed.is_err());
        // 只有 Ok 的完整集合才会传给导入逻辑；这里没有可部分应用的 CapturedEnvironment。
    }

    #[test]
    fn internal_role_marker_detection_skips_supervised_children_only() {
        use std::ffi::OsString;
        let keys = |values: &[&str]| values.iter().map(OsString::from).collect::<Vec<_>>();
        assert!(has_internal_marker(keys(&[
            "HOME",
            "DSH_LAUNCHER_INTERNAL_HEALTH_FD"
        ])));
        assert!(has_internal_marker(keys(&[
            "DSH_LAUNCHER_INTERNAL_SUPERVISED_TX"
        ])));
        assert!(!has_internal_marker(keys(&[
            "HOME",
            "DSH_LAUNCHER_CONFIG",
            "DSH_LAUNCHER_INTERNALISH"
        ])));
    }

    #[cfg(windows)]
    #[test]
    fn bounded_command_returns_stdout_and_handles_nonzero_exit() {
        let mut ok = Command::new("cmd.exe");
        ok.args(["/D", "/C", "echo hello"]);
        let output = run_bounded_command(&mut ok, Duration::from_secs(3), 64).unwrap();
        assert_eq!(String::from_utf8_lossy(&output).trim(), "hello");

        let mut failed = Command::new("cmd.exe");
        failed.args(["/D", "/C", "exit 3"]);
        assert_eq!(
            run_bounded_command(&mut failed, Duration::from_secs(3), 64),
            Err(CaptureError::ShellFailed)
        );
    }

    #[cfg(windows)]
    #[test]
    fn bounded_command_stops_reader_at_output_limit() {
        let mut command = Command::new("cmd.exe");
        command.args(["/D", "/C", "<nul set /p =0123456789"]);
        assert_eq!(
            run_bounded_command(&mut command, Duration::from_secs(3), 5),
            Err(CaptureError::OutputTooLarge)
        );
    }

    #[cfg(windows)]
    #[test]
    fn bounded_command_times_out_and_reaps_the_child() {
        let mut command = Command::new("powershell.exe");
        command.args([
            "-NoLogo",
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            "Start-Sleep -Seconds 5",
        ]);
        let started = Instant::now();
        assert_eq!(
            run_bounded_command(&mut command, Duration::from_millis(120), 1024),
            Err(CaptureError::TimedOut)
        );
        assert!(started.elapsed() < Duration::from_secs(3));
    }
}
