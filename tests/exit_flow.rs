//! CB-15 退出收尾集成测试：真实 fake-dsh 子进程树、原子保留记录、失败中止/重试与在线 stop。
//!
//! 运行：cargo test --test exit_flow --offline
//! 测试环境变量在进程内共享，所有用例持有 ENV_LOCK 串行执行；临时文件全部落在 TestDir。

#![allow(dead_code)]

#[path = "support/mod.rs"]
mod support;

use dsh_web_launcher::api;
use dsh_web_launcher::config::Config;
use dsh_web_launcher::lifecycle::{ExitAdmission, ExitSource, LifecyclePhase};
use dsh_web_launcher::operations::NewOperation;
use dsh_web_launcher::process::{DshRun, ExitCompletion, ExitReport, Inner, RunState};
use dsh_web_launcher::retention::{self, RetainedRecord};
use serde_json::Value;
use std::ffi::OsStr;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};
use support::*;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

static ENV_LOCK: LazyLock<tokio::sync::Mutex<()>> = LazyLock::new(|| tokio::sync::Mutex::new(()));

#[derive(Default)]
struct EnvRestore {
    saved: Vec<(&'static str, Option<std::ffi::OsString>)>,
}

impl EnvRestore {
    fn set(&mut self, key: &'static str, value: impl AsRef<OsStr>) {
        let old = std::env::var_os(key);
        self.saved.push((key, old));
        // SAFETY: ENV_LOCK 串行化本测试二进制的全部环境写入。
        unsafe { std::env::set_var(key, value) };
    }
}

impl Drop for EnvRestore {
    fn drop(&mut self) {
        for (key, old) in self.saved.drain(..).rev() {
            // SAFETY: 仅在本测试仍持有 ENV_LOCK 时恢复原值。
            unsafe {
                match old {
                    Some(value) => std::env::set_var(key, value),
                    None => std::env::remove_var(key),
                }
            }
        }
    }
}

/// 兜底强制清理一个独立进程组（主进程及其子进程），只在断言失败/超时收尾时使用。
struct GroupCleanup {
    pid: Option<u32>,
}

impl GroupCleanup {
    fn new(pid: u32) -> Self {
        Self { pid: Some(pid) }
    }

    fn disarm(&mut self) {
        self.pid = None;
    }
}

fn force_kill_group(pid: u32) {
    #[cfg(unix)]
    unsafe extern "C" {
        fn kill(pid: i32, sig: i32) -> i32;
    }
    #[cfg(unix)]
    {
        if let Ok(p) = i32::try_from(pid) {
            if p > 1 {
                // SAFETY: 只向本次测试记录的独立进程组/主进程发 SIGKILL。
                unsafe {
                    kill(-p, 9);
                    kill(p, 9);
                }
            }
        }
    }
    #[cfg(windows)]
    {
        let _ = std::process::Command::new("taskkill")
            .args(["/PID", &pid.to_string(), "/T", "/F"])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
    }
}

impl Drop for GroupCleanup {
    fn drop(&mut self) {
        if let Some(pid) = self.pid {
            force_kill_group(pid);
        }
    }
}

fn baseline_env(env: &mut EnvRestore, dir: &TestDir) -> PathBuf {
    let events = dir.join("fake-events.jsonl");
    env.set("FAKE_DSH_LOG", &events);
    env.set("FAKE_DSH_PID_FILE", dir.join("fake.pid"));
    env.set("FAKE_DSH_CHILD", "0");
    env.set("FAKE_DSH_CHILD_PID_FILE", "");
    env.set("FAKE_DSH_CHILD_PORT", "0");
    env.set("FAKE_DSH_CHILD_LOG", "");
    env.set("FAKE_DSH_CHILD_HEARTBEAT_MS", "0");
    env.set("FAKE_DSH_HEARTBEAT_MS", "0");
    env.set("FAKE_DSH_APPEND_LOG", "");
    env.set("FAKE_DSH_AFTER_EXIT_MS", "0");
    env.set("FAKE_DSH_READY_DELAY_MS", "20");
    env.set("FAKE_DSH_NO_URL", "0");
    env.set("FAKE_DSH_FAIL_START", "0");
    env.set("FAKE_DSH_FAIL_CODE", "7");
    env.set("FAKE_DSH_EXIT_AFTER_MS", "0");
    env.set("FAKE_DSH_IGNORE_SIGNALS", "0");
    events
}

fn config_for(dsh_port: u16, keep_dsh_on_exit: bool) -> Config {
    Config {
        auto_start: false,
        open_window_on_launch: false,
        log_buffer_size: 200,
        port: Some(dsh_port as i64),
        dsh_path: Some(fake_dsh_entry().to_string_lossy().into_owned()),
        keep_dsh_on_exit,
        ..Default::default()
    }
}

fn install_cleanup_hook(inner: &Arc<Inner>) -> Arc<AtomicBool> {
    let called = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&called);
    inner.set_exit_host_cleanup(move || {
        flag.store(true, Ordering::SeqCst);
        Ok(())
    });
    called
}

fn wait_running(inner: &Arc<Inner>) -> (u32, String, DshRun) {
    wait_for(DEFAULT_WAIT, || {
        let st = inner.status();
        if st.state != RunState::Running {
            return None;
        }
        let pid = st.pid?;
        let url = st.url?;
        let run = inner.dsh_run().filter(|r| r.pid == pid)?;
        Some((pid, url, run))
    })
    .unwrap_or_else(|| panic!("fake-dsh 未达到 Running: {:?}", inner.status()))
}

async fn finish_and_wait_report(inner: &Arc<Inner>) -> ExitReport {
    let _rx = inner
        .start_exit_finalization()
        .expect("Finalizing 阶段应能启动退出收尾");

    tokio::time::timeout(Duration::from_secs(12), inner.wait_exit_finalization())
        .await
        .expect("退出收尾不得无限等待")
        .expect("收尾应发布结果")
}

fn record_file(dir: &TestDir) -> PathBuf {
    dir.join("retained-dsh.json")
}

fn json(path: &std::path::Path) -> Value {
    let text =
        fs::read_to_string(path).unwrap_or_else(|e| panic!("读取 {} 失败：{e}", path.display()));
    serde_json::from_str(&text).unwrap_or_else(|e| panic!("解析 {} 失败：{e}", path.display()))
}

fn assert_no_owned_tmp(dir: &TestDir) {
    for entry in fs::read_dir(dir.path()).expect("read_dir temp dir") {
        let name = entry
            .expect("dir entry")
            .file_name()
            .to_string_lossy()
            .into_owned();
        assert!(
            !(name.starts_with("retained-dsh.json.") && name.ends_with(".tmp")),
            "保留记录临时文件未清理: {name}"
        );
    }
}

async fn stop_and_confirm_dead(inner: &Arc<Inner>, cleanup: &mut GroupCleanup, pid: u32) {
    let stopped = inner.stop_process().await;
    assert_eq!(
        stopped.state,
        RunState::Stopped,
        "清理 stop 状态: {stopped:?}"
    );
    assert!(stopped.pid.is_none());
    assert!(
        wait_until(DEFAULT_WAIT, || !pid_alive(pid)),
        "SIGTERM 后 dsh {pid} 应退出"
    );
    cleanup.disarm();
}

async fn api_request(port: u16, method: &str, path: &str) -> (u16, Value) {
    let mut stream = TcpStream::connect(("127.0.0.1", port))
        .await
        .expect("connect API");
    let request = format!(
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\nContent-Length: 0\r\n\r\n"
    );
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).await.unwrap();
    let text = String::from_utf8_lossy(&raw).into_owned();
    let (head, body) = text
        .split_once("\r\n\r\n")
        .unwrap_or_else(|| panic!("malformed HTTP response: {text:?}"));
    let status = head
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse::<u16>().ok())
        .unwrap_or_else(|| panic!("missing status: {head:?}"));
    let parsed = serde_json::from_str(body)
        .unwrap_or_else(|e| panic!("API {path} body not JSON ({e}): {body:?}"));
    (status, parsed)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn keep_true_running_atomically_retains_dsh_and_keeps_writing_logs() {
    let _lock = ENV_LOCK.lock().await;
    let dir = TestDir::new("exit-flow-retain");
    let mut env = EnvRestore::default();
    let events = baseline_env(&mut env, &dir);
    env.set("FAKE_DSH_HEARTBEAT_MS", "35");
    let config_path = dir.join("config.json");
    let inner = Inner::new(
        config_path.clone(),
        config_for(free_port(), true),
        free_port(),
        None,
    );
    let hook = install_cleanup_hook(&inner);

    let status = inner.start_process().expect("start fake-dsh");
    let pid = status.pid.expect("started pid");
    let mut cleanup = GroupCleanup::new(pid);
    let (pid, url, run) = wait_running(&inner);
    assert!(
        wait_for(DEFAULT_WAIT, || {
            fs::read_to_string(&run.log_path)
                .ok()
                .filter(|text| text.contains("fake-dsh: heartbeat seq="))
        })
        .is_some(),
        "保留前持久日志应已有心跳"
    );
    let log_before = fs::read_to_string(&run.log_path).unwrap();

    assert_eq!(
        inner.try_admit_exit(ExitSource::Tray),
        ExitAdmission::Finalizing
    );
    assert_eq!(inner.lifecycle.phase(), LifecyclePhase::Finalizing);
    let report = finish_and_wait_report(&inner).await;
    let record = match report.outcome.clone() {
        Ok(ExitCompletion::Retained {
            record,
            record_path,
        }) => {
            assert_eq!(
                record_path,
                record_file(&dir),
                "记录必须位于配置同目录固定路径"
            );
            record
        }
        other => panic!("应保留 dsh，实际 report={report:?}, other={other:?}"),
    };
    assert_eq!(record.pid, pid);
    assert_eq!(record.url, url);
    assert_eq!(record.run_id, run.run_id);
    assert_eq!(record.log_path, run.log_path.to_string_lossy());
    record
        .validate_for_config(&config_path)
        .expect("记录校验通过");
    assert!(hook.load(Ordering::SeqCst), "成功收尾应执行宿主清理 hook");
    assert_eq!(inner.lifecycle.phase(), LifecyclePhase::Exited);
    assert_eq!(
        inner.status().state,
        RunState::Running,
        "保留不向 dsh 发信号"
    );
    assert_eq!(inner.status().pid, Some(pid));
    assert_eq!(inner.status().url.as_deref(), Some(url.as_str()));
    assert!(pid_alive(pid), "保留后 dsh 仍应存活");
    wait_for_http_ok(&url, DEFAULT_WAIT).expect("保留后原 URL 应继续服务");
    assert!(
        events_named(&events, "signal").is_empty(),
        "保留路径不得发 SIGTERM"
    );
    assert!(events_named(&events, "signal-ignored").is_empty());
    let on_disk = json(&record_file(&dir));
    assert_eq!(on_disk["state"], "retained");
    assert_eq!(on_disk["pid"].as_u64(), Some(pid as u64));
    assert_eq!(on_disk["url"].as_str(), Some(url.as_str()));
    assert_eq!(
        on_disk["logPath"].as_str(),
        Some(run.log_path.to_string_lossy().as_ref())
    );
    assert_no_owned_tmp(&dir);

    tokio::time::sleep(Duration::from_millis(180)).await;
    let log_after = fs::read_to_string(&run.log_path).expect("读取追加心跳");
    assert!(
        log_after.len() > log_before.len() && log_after.contains("fake-dsh: heartbeat seq="),
        "启动器收尾完成后 dsh 应继续向原持久日志追加输出"
    );
    wait_for_http_ok(&url, DEFAULT_WAIT).expect("日志继续增长时 URL 仍应服务");

    stop_and_confirm_dead(&inner, &mut cleanup, pid).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn keep_false_stops_dsh_tree_and_never_retains() {
    let _lock = ENV_LOCK.lock().await;
    let dir = TestDir::new("exit-flow-keep-false");
    let mut env = EnvRestore::default();
    let events = baseline_env(&mut env, &dir);
    let child_pid_file = dir.join("child.pid");
    env.set("FAKE_DSH_CHILD", "1");
    env.set("FAKE_DSH_CHILD_PID_FILE", &child_pid_file);
    let inner = Inner::new(
        dir.join("config.json"),
        config_for(free_port(), false),
        free_port(),
        None,
    );
    let hook = install_cleanup_hook(&inner);
    let status = inner.start_process().expect("start fake-dsh");
    let pid = status.pid.expect("pid");
    let mut cleanup = GroupCleanup::new(pid);
    let (pid, _url, _run) = wait_running(&inner);
    let child_pid = wait_for(DEFAULT_WAIT, || {
        fs::read_to_string(&child_pid_file)
            .ok()
            .and_then(|s| s.trim().parse::<u32>().ok())
    })
    .expect("fake-dsh 子进程 pid");
    assert_ne!(child_pid, pid);
    assert!(pid_alive(child_pid), "dsh 子进程应活着");
    assert!(
        wait_for_event(&events, "child-start", DEFAULT_WAIT).is_some(),
        "fake-dsh 子进程应完成启动"
    );

    assert_eq!(
        inner.try_admit_exit(ExitSource::Tray),
        ExitAdmission::Finalizing
    );
    let report = finish_and_wait_report(&inner).await;
    match &report.outcome {
        Ok(ExitCompletion::Stopped {
            pid: stopped_pid,
            state,
        }) => {
            assert_eq!(*stopped_pid, Some(pid));
            assert_eq!(*state, RunState::Stopped);
        }
        other => panic!("keep=false 应走停止，report={report:?}, other={other:?}"),
    }
    assert!(hook.load(Ordering::SeqCst));
    assert_eq!(inner.lifecycle.phase(), LifecyclePhase::Exited);
    assert_eq!(inner.status().state, RunState::Stopped);
    assert!(inner.status().pid.is_none());
    assert!(!record_file(&dir).exists(), "keep=false 不得写保留记录");
    assert_no_owned_tmp(&dir);
    assert!(
        wait_until(DEFAULT_WAIT, || !pid_alive(pid) && !pid_alive(child_pid)),
        "keep=false 应终止 dsh 及其子进程树"
    );
    // Windows 的树终止走 TerminateProcess，不会产生 Node 可观测的 POSIX signal 事件；上面两项存活断言已证明树已真正退出。
    #[cfg(unix)]
    assert!(
        events_named(&events, "signal").len() >= 1,
        "应真实向 dsh 发终止信号"
    );
    cleanup.disarm();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn keep_true_starting_dsh_is_stopped_not_retained() {
    let _lock = ENV_LOCK.lock().await;
    let dir = TestDir::new("exit-flow-starting");
    let mut env = EnvRestore::default();
    let events = baseline_env(&mut env, &dir);
    env.set("FAKE_DSH_NO_URL", "1");
    let inner = Inner::new(
        dir.join("config.json"),
        config_for(free_port(), true),
        free_port(),
        None,
    );
    let hook = install_cleanup_hook(&inner);
    let status = inner.start_process().expect("start fake-dsh");
    let pid = status.pid.expect("pid");
    let mut cleanup = GroupCleanup::new(pid);
    assert!(
        wait_until(DEFAULT_WAIT, || {
            let st = inner.status();
            st.state == RunState::Starting && st.pid == Some(pid) && st.url.is_none()
        }),
        "fake-dsh 应停在 Starting 无 URL: {:?}",
        inner.status()
    );
    assert!(
        wait_for_event(&events, "ready-suppressed", DEFAULT_WAIT).is_some(),
        "fake-dsh 已监听但未打印 URL"
    );
    assert_eq!(
        inner.try_admit_exit(ExitSource::Tray),
        ExitAdmission::Finalizing
    );
    let report = finish_and_wait_report(&inner).await;
    match &report.outcome {
        Ok(ExitCompletion::Stopped {
            pid: stopped_pid,
            state,
        }) => {
            assert_eq!(*stopped_pid, Some(pid));
            assert_eq!(*state, RunState::Stopped);
        }
        other => panic!("Starting 即使 keep=true 也不得保留，report={report:?}, other={other:?}"),
    }
    assert!(hook.load(Ordering::SeqCst));
    assert_eq!(inner.lifecycle.phase(), LifecyclePhase::Exited);
    assert_eq!(inner.status().state, RunState::Stopped);
    assert!(!record_file(&dir).exists(), "Starting 不写保留记录");
    assert!(
        wait_until(DEFAULT_WAIT, || !pid_alive(pid)),
        "Starting dsh 应被终止"
    );
    cleanup.disarm();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn keep_true_stopped_dsh_finishes_without_record_or_process() {
    let _lock = ENV_LOCK.lock().await;
    let dir = TestDir::new("exit-flow-stopped");
    let mut env = EnvRestore::default();
    let events = baseline_env(&mut env, &dir);
    let inner = Inner::new(
        dir.join("config.json"),
        config_for(free_port(), true),
        free_port(),
        None,
    );
    let hook = install_cleanup_hook(&inner);
    assert_eq!(inner.status().state, RunState::Stopped);
    assert_eq!(
        inner.try_admit_exit(ExitSource::Tray),
        ExitAdmission::Finalizing
    );
    let report = finish_and_wait_report(&inner).await;
    match &report.outcome {
        Ok(ExitCompletion::Stopped { pid, state }) => {
            assert_eq!(*pid, None);
            assert_eq!(*state, RunState::Stopped);
        }
        other => panic!("Stopped 不保留，report={report:?}, other={other:?}"),
    }
    assert!(hook.load(Ordering::SeqCst));
    assert_eq!(inner.lifecycle.phase(), LifecyclePhase::Exited);
    assert!(!record_file(&dir).exists());
    assert!(read_jsonl(&events).is_empty(), "不应启动任何 dsh 进程");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn keep_true_error_dsh_is_not_retained() {
    let _lock = ENV_LOCK.lock().await;
    let dir = TestDir::new("exit-flow-error");
    let mut env = EnvRestore::default();
    let events = baseline_env(&mut env, &dir);
    env.set("FAKE_DSH_EXIT_AFTER_MS", "90");
    env.set("FAKE_DSH_FAIL_CODE", "7");
    let inner = Inner::new(
        dir.join("config.json"),
        config_for(free_port(), true),
        free_port(),
        None,
    );
    let hook = install_cleanup_hook(&inner);
    let status = inner.start_process().expect("start fake-dsh");
    let pid = status.pid.expect("pid");
    let mut cleanup = GroupCleanup::new(pid);
    let (_, _, _) = wait_running(&inner);
    let errored = wait_for(DEFAULT_WAIT, || {
        let st = inner.status();
        (st.state == RunState::Error).then_some(st)
    })
    .expect("fake-dsh 应崩溃进入 Error");
    assert!(errored.url.is_none() || errored.pid.is_none());
    assert!(
        wait_until(DEFAULT_WAIT, || !pid_alive(pid)),
        "崩溃进程应已退出"
    );
    cleanup.disarm();

    assert_eq!(
        inner.try_admit_exit(ExitSource::Tray),
        ExitAdmission::Finalizing
    );
    let report = finish_and_wait_report(&inner).await;
    match &report.outcome {
        Ok(ExitCompletion::Stopped {
            pid: stopped_pid,
            state,
        }) => {
            assert_eq!(*stopped_pid, None);
            assert_eq!(*state, RunState::Error);
        }
        other => panic!("Error 状态即使 keep=true 也不得保留，report={report:?}, other={other:?}"),
    }
    assert!(hook.load(Ordering::SeqCst));
    assert_eq!(inner.lifecycle.phase(), LifecyclePhase::Exited);
    assert!(!record_file(&dir).exists(), "崩溃 Error 不写保留记录");
    assert!(
        events_named(&events, "exit-after").is_empty(),
        "exit-after 是事件来源字段而非事件名"
    );
    assert!(!events_named(&events, "exit").is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn retain_record_failure_aborts_without_signal_then_retry_succeeds() {
    let _lock = ENV_LOCK.lock().await;
    let dir = TestDir::new("exit-flow-record-failure");
    let mut env = EnvRestore::default();
    let events = baseline_env(&mut env, &dir);
    let config_path = dir.join("config.json");
    let inner = Inner::new(
        config_path.clone(),
        config_for(free_port(), true),
        free_port(),
        None,
    );
    let hook = install_cleanup_hook(&inner);
    let status = inner.start_process().expect("start fake-dsh");
    let pid = status.pid.expect("pid");
    let mut cleanup = GroupCleanup::new(pid);
    let (pid, url, _run) = wait_running(&inner);

    // 以活动操作触发守卫路径；同时作为旧 guard id 已消费、失败中止后不恢复的验证。
    let operation = inner
        .begin_operation(NewOperation::plugin_write("CB-15 测试操作", "等待守卫确认"))
        .expect("register operation");
    let guard_id = match inner.try_admit_exit(ExitSource::Tray) {
        ExitAdmission::GuardPending { guard_id, created } => {
            assert!(created, "首次退出应创建守卫");
            guard_id
        }
        other => panic!("活动操作存在时应进入 GuardPending，实际 {other:?}"),
    };
    inner.confirm_guard(&guard_id).expect("确认守卫");
    assert_eq!(inner.lifecycle.phase(), LifecyclePhase::Finalizing);
    assert!(
        inner.confirm_guard(&guard_id).is_err(),
        "同一个 guard id 确认后必须已消费，不能重放"
    );

    // 确定性写失败：记录目标被同名目录占据，rename 失败并清理临时文件。
    let target = record_file(&dir);
    fs::create_dir(&target).expect("创建阻塞目录");
    let report = finish_and_wait_report(&inner).await;
    let error = match &report.outcome {
        Err(error) => error.clone(),
        other => panic!("保留记录写失败应中止退出，report={report:?}, other={other:?}"),
    };
    assert!(error.contains("保留"), "错误应说明保留失败: {error}");
    assert_eq!(
        inner.lifecycle.phase(),
        LifecyclePhase::Normal,
        "中止退出应恢复 Normal"
    );
    assert!(
        !hook.load(Ordering::SeqCst),
        "中止退出不得执行宿主清理/隐藏窗口"
    );
    assert!(!inner.mark_exited(), "中止后不应能标记 Exited");
    assert_eq!(inner.lifecycle.phase(), LifecyclePhase::Normal);
    assert!(
        inner.confirm_guard(&guard_id).is_err(),
        "旧 guard id 在失败恢复 Normal 后不得复活"
    );
    let after_fail = inner.status();
    assert_eq!(after_fail.state, RunState::Running);
    assert_eq!(after_fail.pid, Some(pid));
    assert_eq!(after_fail.url.as_deref(), Some(url.as_str()));
    assert!(pid_alive(pid), "写记录失败不得杀 dsh");
    wait_for_http_ok(&url, WAIT_HTTP).expect("中止退出后原 URL 应继续服务");
    assert!(
        events_named(&events, "signal").is_empty(),
        "写失败分支不得发 SIGTERM"
    );
    assert!(events_named(&events, "signal-ignored").is_empty());
    assert!(fs::metadata(&target).unwrap().is_dir(), "阻塞目录保持不动");
    assert_no_owned_tmp(&dir);
    assert!(inner.exit_report().is_some_and(|r| r.outcome.is_err()));

    // 修正失败原因后允许重新发起退出；旧操作已取消，drop 后登记表为空。
    drop(operation);
    fs::remove_dir(&target).expect("移除阻塞目录");
    assert_eq!(inner.lifecycle.registry().len(), 0, "drop 后操作应已注销");
    assert_eq!(
        inner.try_admit_exit(ExitSource::Tray),
        ExitAdmission::Finalizing
    );
    let retry = finish_and_wait_report(&inner).await;
    match &retry.outcome {
        Ok(ExitCompletion::Retained {
            record,
            record_path,
        }) => {
            assert_eq!(record.pid, pid);
            assert_eq!(record.url, url);
            assert_eq!(record_path, &record_file(&dir));
        }
        other => panic!("修正后重试应成功保留，retry={retry:?}, other={other:?}"),
    }
    assert!(hook.load(Ordering::SeqCst), "重试成功才执行宿主清理");
    assert_eq!(inner.lifecycle.phase(), LifecyclePhase::Exited);
    assert!(pid_alive(pid), "重试保留后 dsh 仍活");
    wait_for_http_ok(&url, WAIT_HTTP).expect("重试保留后 URL 可访问");
    assert!(record_file(&dir).is_file());

    stop_and_confirm_dead(&inner, &mut cleanup, pid).await;
}

/// 等待服务就绪的独立超时常量（support::DEFAULT_WAIT 的别名，避免误用短超时）。
const WAIT_HTTP: Duration = Duration::from_secs(8);

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_timeout_aborts_exit_and_keeps_truthful_live_state() {
    let _lock = ENV_LOCK.lock().await;
    let dir = TestDir::new("exit-flow-stop-timeout");
    let mut env = EnvRestore::default();
    let events = baseline_env(&mut env, &dir);
    env.set("FAKE_DSH_IGNORE_SIGNALS", "1");
    env.set("FAKE_DSH_READY_DELAY_MS", "10");
    let inner = Inner::new(
        dir.join("config.json"),
        config_for(free_port(), false),
        free_port(),
        None,
    );
    let hook = install_cleanup_hook(&inner);
    let status = inner.start_process().expect("start fake-dsh");
    let pid = status.pid.expect("pid");
    let mut cleanup = GroupCleanup::new(pid);
    let (pid, url, _run) = wait_running(&inner);

    assert_eq!(
        inner.try_admit_exit(ExitSource::Tray),
        ExitAdmission::Finalizing
    );
    let started = Instant::now();
    let report = finish_and_wait_report(&inner).await;
    let elapsed = started.elapsed();
    let error = match &report.outcome {
        Err(error) => error.clone(),
        other => panic!("dsh 忽略 SIGTERM 时收尾应超时中止，report={report:?}, other={other:?}"),
    };
    assert!(
        error.contains("停止 dsh 超时"),
        "超时错误应如实说明: {error}"
    );
    assert!(
        elapsed >= Duration::from_millis(4700),
        "应走真实 5s 等待上限，而不是提前假报停止；elapsed={elapsed:?}"
    );
    assert_eq!(
        inner.lifecycle.phase(),
        LifecyclePhase::Normal,
        "超时应中止退出恢复 Normal"
    );
    assert!(
        !hook.load(Ordering::SeqCst),
        "中止退出不得隐藏窗口/走宿主清理"
    );
    let state = inner.status();
    assert_eq!(
        state.state,
        RunState::Error,
        "超时状态应如实标为 Error: {state:?}"
    );
    assert_eq!(state.pid, Some(pid), "仍存活时不得清空 PID");
    assert_eq!(
        state.url.as_deref(),
        Some(url.as_str()),
        "仍存活时不得清空 URL"
    );
    assert!(
        state
            .error
            .as_deref()
            .is_some_and(|e| e.contains("停止 dsh 超时")),
        "status.error 应包含超时原因: {state:?}"
    );
    assert!(pid_alive(pid), "忽略 SIGTERM 的 dsh 仍应真实存活");
    wait_for_http_ok(&url, WAIT_HTTP).expect("超时后仍活着的 dsh 应继续服务");
    assert!(
        !events_named(&events, "signal-ignored").is_empty(),
        "dsh 应记录了收到的 SIGTERM"
    );
    assert!(!record_file(&dir).exists(), "非保留分支不写记录");

    // 兜底 SIGKILL 清理；dsh 是独立进程组组长。
    force_kill_group(pid);
    assert!(
        wait_until(DEFAULT_WAIT, || !pid_alive(pid)),
        "SIGKILL 后 dsh {pid} 应退出"
    );
    cleanup.disarm();
}

// Windows runner 经 cmd.exe 传参；多行脚本会被截断，故保持单行。
const OP_SCRIPT: &str = r#"const {spawn} = require('child_process'); const fs = require('fs'); fs.writeFileSync(process.env.OP_CHILD_PID_FILE, String(process.pid)); const gc = spawn(process.execPath, ['-e', 'setInterval(()=>{},1000);'], {stdio:'ignore'}); fs.writeFileSync(process.env.OP_GRANDCHILD_PID_FILE, String(gc.pid)); setInterval(()=>{},1000);"#;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn confirmed_exit_cancels_pending_operation_and_kills_its_tree_but_retains_dsh() {
    let _lock = ENV_LOCK.lock().await;
    let dir = TestDir::new("exit-flow-operation");
    let mut env = EnvRestore::default();
    let events = baseline_env(&mut env, &dir);
    let op_child_file = dir.join("op-child.pid");
    let op_grandchild_file = dir.join("op-grandchild.pid");
    env.set("OP_CHILD_PID_FILE", &op_child_file);
    env.set("OP_GRANDCHILD_PID_FILE", &op_grandchild_file);
    let inner = Inner::new(
        dir.join("config.json"),
        config_for(free_port(), true),
        free_port(),
        None,
    );
    let hook = install_cleanup_hook(&inner);
    let status = inner.start_process().expect("start fake-dsh");
    let dsh_pid = status.pid.expect("pid");
    let mut dsh_cleanup = GroupCleanup::new(dsh_pid);
    let (dsh_pid, url, _run) = wait_running(&inner);

    let operation = inner
        .begin_operation(NewOperation::plugin_write(
            "CB-15 长操作",
            "启动独立子进程树并等待",
        ))
        .expect("register operation");
    let task_scope = Arc::clone(operation.scope());
    let runner_scope = Arc::clone(operation.scope());
    let args = vec!["-e".to_string(), OP_SCRIPT.to_string()];
    let operation_task = tokio::spawn(async move {
        let _operation = operation;
        let _ = dsh_web_launcher::runner::run_capture_in_scope(
            &runner_scope,
            "node",
            &args,
            Duration::from_secs(120),
        )
        .await;
        // 即便子进程树已被取消清理，业务任务仍故意永不自行完成：证明收尾不等待它。
        std::future::pending::<()>().await;
    });
    task_scope.register_task(&operation_task);

    let child_pid = wait_for(DEFAULT_WAIT, || {
        fs::read_to_string(&op_child_file)
            .ok()
            .and_then(|s| s.trim().parse::<u32>().ok())
    })
    .expect("operation child pid file");
    let mut op_cleanup = GroupCleanup::new(child_pid);
    let grandchild_pid = wait_for(DEFAULT_WAIT, || {
        fs::read_to_string(&op_grandchild_file)
            .ok()
            .and_then(|s| s.trim().parse::<u32>().ok())
    })
    .expect("operation grandchild pid file");
    assert_ne!(child_pid, dsh_pid);
    assert_ne!(grandchild_pid, child_pid);
    assert!(
        pid_alive(child_pid) && pid_alive(grandchild_pid),
        "操作子进程树应真实存活"
    );
    assert_eq!(inner.lifecycle.registry().len(), 1, "活动操作应已登记");

    let guard_id = match inner.try_admit_exit(ExitSource::Tray) {
        ExitAdmission::GuardPending { guard_id, created } => {
            assert!(created, "首次退出应创建守卫");
            guard_id
        }
        other => panic!("活动操作存在时应进入 GuardPending，实际 {other:?}"),
    };
    assert_eq!(inner.lifecycle.phase(), LifecyclePhase::GuardPending);
    assert!(
        inner
            .lifecycle
            .snapshot()
            .exit_guard
            .is_some_and(|g| g.id == guard_id),
        "守卫视图应展示当前 guard id"
    );
    inner.confirm_guard(&guard_id).expect("确认守卫");
    assert_eq!(inner.lifecycle.phase(), LifecyclePhase::Finalizing);
    assert!(
        inner.confirm_guard(&guard_id).is_err(),
        "确认后的 guard id 必须一次性消费"
    );

    let started = Instant::now();
    let report = finish_and_wait_report(&inner).await;
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "确认后不得等待业务任务自然完成；elapsed={:?}",
        started.elapsed()
    );
    match &report.outcome {
        Ok(ExitCompletion::Retained { record, .. }) => {
            assert_eq!(record.pid, dsh_pid);
            assert_eq!(record.url, url);
        }
        other => panic!("有操作时 keep=true 仍应保留 dsh，report={report:?}, other={other:?}"),
    }
    assert!(hook.load(Ordering::SeqCst));
    assert_eq!(inner.lifecycle.phase(), LifecyclePhase::Exited);
    assert!(
        wait_until(Duration::from_secs(4), || {
            !pid_alive(child_pid) && !pid_alive(grandchild_pid)
        }),
        "收尾必须终止操作子进程及其孙进程（follower={}, grandchild={}）",
        pid_alive(child_pid),
        pid_alive(grandchild_pid)
    );
    op_cleanup.disarm();
    let join_outcome = tokio::time::timeout(Duration::from_secs(2), operation_task)
        .await
        .expect("被取消业务任务应已被 abort 并可回收");
    assert!(
        join_outcome.as_ref().is_err_and(|e| e.is_cancelled()),
        "业务任务应以 cancelled 终止: {join_outcome:?}"
    );
    assert_eq!(inner.lifecycle.registry().len(), 0, "操作应已注销");
    assert!(pid_alive(dsh_pid), "操作清理不得误杀保留 dsh");
    wait_for_http_ok(&url, WAIT_HTTP).expect("保留 dsh 应继续服务");
    assert!(record_file(&dir).is_file());
    assert!(
        events_named(&events, "signal").is_empty(),
        "保留分支不向 dsh 发 SIGTERM"
    );
    assert!(events_named(&events, "signal-ignored").is_empty());

    stop_and_confirm_dead(&inner, &mut dsh_cleanup, dsh_pid).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn http_stop_keeps_launcher_alive_never_exits_or_retains_and_clears_owned_record() {
    let _lock = ENV_LOCK.lock().await;
    let dir = TestDir::new("exit-flow-http-stop");
    let mut env = EnvRestore::default();
    let _events = baseline_env(&mut env, &dir);
    let config_path = dir.join("config.json");
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind API listener");
    let api_port = listener.local_addr().unwrap().port();
    listener.set_nonblocking(true).unwrap();
    let listener = tokio::net::TcpListener::from_std(listener).expect("tokio API listener");
    let inner = Inner::new(
        config_path.clone(),
        config_for(free_port(), true),
        api_port,
        None,
    );
    let hook = install_cleanup_hook(&inner);
    let app = api::build_router(Arc::clone(&inner));
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let (status, _) = api_request(api_port, "POST", "/api/start").await;
    assert_eq!(status, 200, "POST /api/start 成功");
    let mut first_cleanup = GroupCleanup::new(inner.status().pid.expect("started pid"));
    let (pid1, _url1, _run1) = wait_running(&inner);
    assert_eq!(inner.lifecycle.phase(), LifecyclePhase::Normal);

    let (status, stop1) = api_request(api_port, "POST", "/api/stop").await;
    assert_eq!(status, 200, "POST /api/stop 成功: {stop1}");
    assert_eq!(stop1["state"], "stopped", "在线 stop 返回 Stopped: {stop1}");
    assert!(stop1["pid"].is_null(), "在线 stop 清掉 pid: {stop1}");
    assert!(
        wait_until(DEFAULT_WAIT, || !pid_alive(pid1)),
        "stop 后首次 dsh 应退出"
    );
    first_cleanup.disarm();
    assert_eq!(
        inner.lifecycle.phase(),
        LifecyclePhase::Normal,
        "stop 不得进入退出收尾"
    );
    assert!(inner.exit_report().is_none(), "stop 不得创建退出收尾报告");
    assert!(!hook.load(Ordering::SeqCst), "stop 不得隐藏窗口走宿主清理");
    assert!(
        !record_file(&dir).exists(),
        "keep=true 时在线 stop 也不得写保留记录"
    );

    // 启动器仍然活着，可以再次 start 到新运行对象。
    let (status, start2) = api_request(api_port, "POST", "/api/start").await;
    assert_eq!(status, 200, "stop 后启动器仍在并可重新 start: {start2}");
    let mut second_cleanup = GroupCleanup::new(inner.status().pid.expect("restarted pid"));
    let (pid2, url2, run2) = wait_running(&inner);
    assert_ne!(pid2, pid1, "重新启动应使用新 dsh 进程");

    // 人为放置一条确实属于本受管运行对象的旧记录，验证在线 stop 只清理相关记录。
    let identity = retention::read_process_identity(pid2).expect("read fresh identity");
    let record = RetainedRecord::new_retained(
        &config_path,
        &run2.run_id,
        pid2,
        identity,
        &url2,
        &run2.started_at,
    )
    .expect("build owned retained record");
    let saved = retention::save_record(&config_path, &record).expect("save owned record");
    assert_eq!(saved, record_file(&dir));
    assert!(saved.is_file());

    let (status, stop2) = api_request(api_port, "POST", "/api/stop").await;
    assert_eq!(status, 200, "restart 后 POST /api/stop 成功: {stop2}");
    assert_eq!(stop2["state"], "stopped", "在线 stop 返回 Stopped: {stop2}");
    assert!(stop2["pid"].is_null());
    assert!(
        wait_until(DEFAULT_WAIT, || !pid_alive(pid2)),
        "第二次 dsh 应退出"
    );
    second_cleanup.disarm();
    assert!(
        !record_file(&dir).exists(),
        "在线 stop 应删除属于当前受管进程的旧保留记录"
    );
    assert_no_owned_tmp(&dir);
    assert_eq!(
        inner.lifecycle.phase(),
        LifecyclePhase::Normal,
        "stop 操作永不退出/进入 Finalizing"
    );
    assert!(inner.exit_report().is_none(), "stop 不得触发退出收尾");
    assert!(!hook.load(Ordering::SeqCst), "stop 不得隐藏窗口");
    let final_status = inner.status();
    assert_eq!(final_status.state, RunState::Stopped);
    assert_eq!(final_status.pid, None);
    assert_eq!(final_status.url, None);
}
