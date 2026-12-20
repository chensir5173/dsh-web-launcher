//! 子进程执行助手：带超时、行读取、CREATE_NO_WINDOW。

use crate::args::launch_spec;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;
use tokio::io::AsyncBufReadExt;

/// 命令执行结果。
#[derive(Clone, Debug, Default)]
pub struct CmdOutput {
    pub success: bool,
    pub exit_code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
}

struct LineMsg {
    stderr: bool,
    text: String,
}

fn build_tokio_command(program: &str, args: &[String]) -> tokio::process::Command {
    let spec = launch_spec(program, args);
    let mut cmd = tokio::process::Command::new(&spec.program);
    crate::args::apply_std_launch(cmd.as_std_mut(), &spec);
    cmd.stdin(Stdio::null());
    cmd.stdout(Stdio::piped());
    cmd.stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.as_std_mut()
            .creation_flags(crate::args::CREATE_NO_WINDOW);
    }
    cmd
}

/// 执行命令并逐行回调 `on_line(text, is_stderr)`，带超时。
/// 超时后 kill 子进程并返回中文错误。
pub async fn run_streaming<F>(
    program: &str,
    args: &[String],
    timeout: Duration,
    on_line: F,
) -> Result<CmdOutput, String>
where
    F: FnMut(&str, bool),
{
    run_streaming_in_dir(program, args, timeout, None, on_line).await
}

/// 执行命令并收集输出；`cwd` 非空时在指定工作目录下运行。
async fn run_streaming_in_dir<F>(
    program: &str,
    args: &[String],
    timeout: Duration,
    cwd: Option<&Path>,
    mut on_line: F,
) -> Result<CmdOutput, String>
where
    F: FnMut(&str, bool),
{
    let mut cmd = build_tokio_command(program, args);
    if let Some(dir) = cwd {
        cmd.current_dir(dir);
    }
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("无法执行程序 {}：{}", program, e))?;

    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<LineMsg>();

    let t_out = stdout.map(|s| {
        let tx = tx.clone();
        tokio::spawn(async move {
            let mut lines = tokio::io::BufReader::new(s).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                if tx
                    .send(LineMsg {
                        stderr: false,
                        text: line,
                    })
                    .is_err()
                {
                    break;
                }
            }
        })
    });
    let t_err = stderr.map(|s| {
        let tx = tx.clone();
        tokio::spawn(async move {
            let mut lines = tokio::io::BufReader::new(s).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                if tx
                    .send(LineMsg {
                        stderr: true,
                        text: line,
                    })
                    .is_err()
                {
                    break;
                }
            }
        })
    });
    drop(tx);

    let mut out_buf = String::new();
    let mut err_buf = String::new();
    let deadline = tokio::time::Instant::now() + timeout;
    let mut timed_out = false;

    loop {
        tokio::select! {
            msg = rx.recv() => {
                match msg {
                    Some(m) => {
                        on_line(&m.text, m.stderr);
                        let buf = if m.stderr { &mut err_buf } else { &mut out_buf };
                        if buf.len() < 512 * 1024 {
                            buf.push_str(&m.text);
                            buf.push('\n');
                        }
                    }
                    None => break,
                }
            }
            _ = tokio::time::sleep_until(deadline) => {
                timed_out = true;
                let _ = child.start_kill();
                break;
            }
        }
    }

    if timed_out {
        let _ = tokio::time::timeout(Duration::from_secs(2), child.kill()).await;
        if let Some(h) = t_out {
            h.abort();
        }
        if let Some(h) = t_err {
            h.abort();
        }
        return Err(format!(
            "命令执行超时（{} 秒）：{} {}",
            timeout.as_secs(),
            program,
            args.join(" ")
        ));
    }

    let status = match tokio::time::timeout(Duration::from_secs(5), child.wait()).await {
        Ok(Ok(s)) => s,
        Ok(Err(e)) => return Err(format!("等待命令结束失败：{}", e)),
        Err(_) => {
            let _ = child.kill().await;
            return Err("等待命令结束超时".to_string());
        }
    };

    Ok(CmdOutput {
        success: status.success(),
        exit_code: status.code(),
        stdout: out_buf,
        stderr: err_buf,
    })
}

/// 执行命令并收集输出（不流式回调）。
pub async fn run_capture(
    program: &str,
    args: &[String],
    timeout: Duration,
) -> Result<CmdOutput, String> {
    run_streaming(program, args, timeout, |_, _| {}).await
}

/// 在指定工作目录执行命令并收集输出（不流式回调）。
pub async fn run_capture_in_dir(
    program: &str,
    args: &[String],
    timeout: Duration,
    cwd: &Path,
) -> Result<CmdOutput, String> {
    run_streaming_in_dir(program, args, timeout, Some(cwd), |_, _| {}).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn capture_echo_and_exit_code() {
        #[cfg(windows)]
        let (program, args) = (
            "cmd.exe",
            vec![
                "/D".to_string(),
                "/C".to_string(),
                "echo hello-runner".to_string(),
            ],
        );
        #[cfg(not(windows))]
        let (program, args) = (
            "sh",
            vec!["-c".to_string(), "echo hello-runner".to_string()],
        );
        let out = run_capture(program, &args, Duration::from_secs(10))
            .await
            .unwrap();
        assert!(out.success);
        assert_eq!(out.exit_code, Some(0));
        assert!(out.stdout.contains("hello-runner"), "{}", out.stdout);
    }

    #[tokio::test]
    async fn streaming_collects_stderr_and_failure() {
        #[cfg(windows)]
        let (program, args) = (
            "cmd.exe",
            vec![
                "/D".to_string(),
                "/C".to_string(),
                "echo out-line & echo err-line 1>&2 & exit /b 3".to_string(),
            ],
        );
        #[cfg(not(windows))]
        let (program, args) = (
            "sh",
            vec![
                "-c".to_string(),
                "echo out-line; echo err-line >&2; exit 3".to_string(),
            ],
        );
        let mut seen: Vec<(String, bool)> = Vec::new();
        let out = run_streaming(program, &args, Duration::from_secs(10), |text, is_err| {
            seen.push((text.to_string(), is_err));
        })
        .await
        .unwrap();
        assert!(!out.success);
        assert_eq!(out.exit_code, Some(3));
        assert!(
            seen.iter().any(|(t, e)| t.trim() == "out-line" && !*e),
            "{seen:?}"
        );
        assert!(
            seen.iter().any(|(t, e)| t.trim() == "err-line" && *e),
            "{seen:?}"
        );
    }

    #[tokio::test]
    async fn timeout_kills_slow_command() {
        #[cfg(windows)]
        let (program, args) = (
            "cmd.exe",
            vec![
                "/D".to_string(),
                "/C".to_string(),
                "ping -n 10 127.0.0.1 >nul".to_string(),
            ],
        );
        #[cfg(not(windows))]
        let (program, args) = ("sh", vec!["-c".to_string(), "sleep 10".to_string()]);
        let err = run_capture(program, &args, Duration::from_millis(300))
            .await
            .unwrap_err();
        assert!(err.contains("超时"), "{err}");
    }
}
