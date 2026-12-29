//! CB-03 fixture 冒烟测试：证明 tests/support/mod.rs 与 tests/fake-dsh/fake-dsh.mjs 的可观察行为。
//!
//! 运行：
//!   cargo test --test fixture_smoke --offline
//!
//! 推荐把 TMPDIR/TMP/TEMP 指到 `0-AI-WorkSpace/tests/<task-slug>/`；不设时使用系统临时目录。
//! 所有测试子进程都由 ChildGuard 兜底清理；端口一律来自 free_port()。

#[allow(dead_code)]
#[path = "support/mod.rs"]
mod support;

use serde_json::Value;
use std::fs;
use std::net::TcpListener;
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};
use support::*;

const WAIT: Duration = DEFAULT_WAIT;

fn parse_json(text: &str) -> Value {
    serde_json::from_str(text).unwrap_or_else(|e| panic!("不是合法 JSON: {e}\n{text}"))
}

fn url_from_line(line: &str) -> String {
    line.split("dsh web: ")
        .nth(1)
        .unwrap_or_else(|| panic!("URL 行格式不对: {line}"))
        .trim()
        .to_string()
}

/// 起一个 fake dsh：统一 FAKE_DSH_LOG 到 TestDir 内，额外 env 逐项传入。
fn start_fake(
    label: &str,
    dir: &TestDir,
    args: &[&str],
    envs: &[(&str, &str)],
) -> (ChildGuard, std::path::PathBuf) {
    let log = dir.join("fake-dsh.jsonl");
    let mut cmd = fake_dsh_command(args);
    cmd.env("FAKE_DSH_LOG", &log);
    for (key, value) in envs {
        cmd.env(key, value);
    }
    (ChildGuard::spawn(cmd, label), log)
}

#[test]
fn temp_dir_is_isolated_and_cleaned_up() {
    let dir = TestDir::new("fixture-smoke-temp");
    let path = dir.path().to_path_buf();
    let root = repo_root();
    assert!(path.is_dir(), "TestDir 应创建目录");
    assert!(is_allowed_test_tmp_location(&path));
    assert_ne!(path, root, "临时目录不能是仓库根");
    assert_ne!(
        path.parent(),
        Some(root.as_path()),
        "临时目录不能直接放在仓库根"
    );

    dir.write("nested/a.txt", "hello");
    assert_eq!(dir.read("nested/a.txt"), "hello");

    let other = TestDir::new("fixture-smoke-temp");
    let other_path = other.path().to_path_buf();
    assert_ne!(path, other_path, "每个 TestDir 应互不相同");
    drop(other);
    assert!(!other_path.exists(), "TestDir Drop 应递归删除目录");
    drop(dir);
    assert!(!path.exists(), "TestDir Drop 应递归删除目录");
}

#[test]
fn free_ports_are_distinct_and_bindable() {
    let ports = free_ports(2);
    assert_eq!(ports.len(), 2);
    assert_ne!(ports[0], ports[1]);
    let listeners: Vec<TcpListener> = ports
        .iter()
        .map(|p| TcpListener::bind(("127.0.0.1", *p)).expect("free_ports 返回的端口应可绑定"))
        .collect();
    assert_eq!(listeners.len(), 2);
}

#[test]
fn wait_helpers_respect_timeout_and_poll_until_ready() {
    let started = Instant::now();
    assert!(!wait_until(Duration::from_millis(120), || false));
    assert!(started.elapsed() >= Duration::from_millis(100));
    assert_eq!(wait_for(Duration::from_millis(120), || None::<u8>), None);

    let calls = AtomicUsize::new(0);
    let got = wait_for(Duration::from_secs(2), || {
        let n = calls.fetch_add(1, Ordering::SeqCst);
        (n >= 3).then_some(n)
    });
    assert_eq!(got, Some(3));
    assert_eq!(calls.load(Ordering::SeqCst), 4);
}

#[test]
fn fake_dsh_prints_pid_and_url_and_serves_http() {
    let dir = TestDir::new("fake-dsh-serves");
    let port = free_port();
    let port_text = port.to_string();
    let pid_file = dir.join("dsh.pid");
    let pid_file_text = pid_file.to_string_lossy().into_owned();
    let (mut dsh, log) = start_fake(
        "fake-dsh-serves",
        &dir,
        &[
            "--profile",
            "web",
            "--port",
            port_text.as_str(),
            "--no-open",
        ],
        &[("FAKE_DSH_PID_FILE", pid_file_text.as_str())],
    );

    let url_line = dsh
        .wait_for_stdout("dsh web: http://", WAIT)
        .expect("应打印 dsh web URL");
    let url = url_from_line(&url_line);
    assert_eq!(
        url,
        format!("http://127.0.0.1:{port}/?token=test_token_123")
    );

    let pid_line = wait_for(WAIT, || {
        dsh.stdout()
            .lines()
            .into_iter()
            .find(|l| l.contains("fake-dsh: pid="))
    })
    .expect("stdout 应打印 PID");
    assert_eq!(pid_line.trim(), format!("fake-dsh: pid={}", dsh.pid()));

    let pid_from_file =
        wait_for(WAIT, || fs::read_to_string(&pid_file).ok()).expect("PID 文件应存在");
    assert_eq!(pid_from_file.trim(), dsh.pid().to_string());

    let reply = wait_for_http_ok(&url, WAIT).expect("打印出的 URL 应返回 HTTP 200");
    assert_eq!(reply.status, 200);
    let body = parse_json(&reply.body);
    assert_eq!(body["ok"].as_bool(), Some(true));
    assert_eq!(body["role"].as_str(), Some("dsh"));
    assert_eq!(body["pid"].as_u64(), Some(dsh.pid() as u64));

    let health = http_get_url(&format!("http://127.0.0.1:{port}/health")).expect("GET /health");
    assert_eq!(health.status, 200);
    assert_eq!(parse_json(&health.body)["ok"].as_bool(), Some(true));
    let missing =
        http_get_url(&format!("http://127.0.0.1:{port}/not-found")).expect("GET /not-found");
    assert_eq!(missing.status, 404);

    let ready = wait_for_event(&log, "ready", WAIT).expect("JSONL 应有 ready 事件");
    assert_eq!(ready["url"].as_str(), Some(url.as_str()));
    assert_eq!(ready["pid"].as_u64(), Some(dsh.pid() as u64));
    let listening = events_named(&log, "listening");
    assert_eq!(
        listening.first().and_then(|e| e["port"].as_u64()),
        Some(port as u64)
    );

    dsh.terminate();
    let status = dsh.wait_timeout(WAIT).expect("SIGTERM 后应退出");
    assert!(status.success(), "SIGTERM 应以 0 退出: {status:?}");
    let exit = wait_for_event(&log, "exit", WAIT).expect("exit 事件");
    assert_eq!(exit["source"].as_str(), Some("signal:SIGTERM"));
    assert_eq!(exit["pid"].as_u64(), Some(dsh.pid() as u64));
}

#[test]
fn fake_dsh_child_process_is_observable_and_dies_with_parent() {
    let dir = TestDir::new("fake-dsh-child");
    let port = free_port();
    let port_text = port.to_string();
    let child_port = free_port();
    let child_pid_file = dir.join("child.pid");
    let child_log = dir.join("child.log");
    let envs = [
        ("FAKE_DSH_CHILD", "1".to_string()),
        (
            "FAKE_DSH_CHILD_PID_FILE",
            child_pid_file.to_string_lossy().into_owned(),
        ),
        ("FAKE_DSH_CHILD_PORT", child_port.to_string()),
        (
            "FAKE_DSH_CHILD_LOG",
            child_log.to_string_lossy().into_owned(),
        ),
        ("FAKE_DSH_CHILD_HEARTBEAT_MS", "50".to_string()),
        ("FAKE_DSH_READY_DELAY_MS", "30".to_string()),
    ];
    let env_refs: Vec<(&str, &str)> = envs.iter().map(|(k, v)| (*k, v.as_str())).collect();
    let (mut dsh, log) = start_fake(
        "fake-dsh-child",
        &dir,
        &["--port", port_text.as_str()],
        &env_refs,
    );

    let child_start = wait_for_event(&log, "child-start", WAIT).expect("应记录 child-start 事件");
    let child_pid = child_start["pid"].as_u64().expect("child pid") as u32;
    assert_ne!(child_pid, dsh.pid(), "子进程 pid 应与 fake dsh 不同");
    assert_eq!(child_start["parent"].as_u64(), Some(dsh.pid() as u64));

    let child_pid_text =
        wait_for(WAIT, || fs::read_to_string(&child_pid_file).ok()).expect("子进程 PID 文件");
    assert_eq!(child_pid_text.trim(), child_pid.to_string());
    assert!(pid_alive(child_pid), "子进程应存活");

    let child_reply = wait_for_http_ok(&format!("http://127.0.0.1:{child_port}/child"), WAIT)
        .expect("子进程 HTTP 应可访问");
    let child_body = parse_json(&child_reply.body);
    assert_eq!(child_body["role"].as_str(), Some("child"));
    assert_eq!(child_body["pid"].as_u64(), Some(child_pid as u64));

    let beat = wait_for(WAIT, || {
        dsh.stdout()
            .lines()
            .into_iter()
            .find(|l| l.contains("fake-dsh-child: heartbeat"))
    })
    .expect("子进程心跳应出现在共享 stdout 中");
    assert!(beat.contains(&format!("pid={child_pid}")));

    let child_log_text = wait_for(WAIT, || {
        let text = fs::read_to_string(&child_log).ok()?;
        text.contains("fake-dsh-child: heartbeat").then_some(text)
    })
    .expect("子进程心跳应写入 FAKE_DSH_CHILD_LOG");
    assert!(child_log_text.contains(&format!("pid={child_pid}")));

    dsh.terminate();
    assert!(
        dsh.wait_timeout(WAIT).is_some(),
        "SIGTERM 后 fake dsh 应退出"
    );
    assert!(
        wait_until(WAIT, || !pid_alive(child_pid)),
        "父进程退出后子进程应随之退出"
    );
    assert!(
        wait_for_event(&log, "child-exit", WAIT).is_some(),
        "JSONL 应记录 child-exit 事件"
    );
}

#[test]
fn heartbeat_append_log_and_after_exit_writer_are_observable() {
    let dir = TestDir::new("fake-dsh-heartbeat");
    let port = free_port();
    let port_text = port.to_string();
    let append_log = dir.join("runtime.log");
    let append_text = append_log.to_string_lossy().into_owned();
    let (mut dsh, log) = start_fake(
        "fake-dsh-heartbeat",
        &dir,
        &["--port", port_text.as_str()],
        &[
            ("FAKE_DSH_APPEND_LOG", append_text.as_str()),
            ("FAKE_DSH_HEARTBEAT_MS", "40"),
            ("FAKE_DSH_READY_DELAY_MS", "20"),
            ("FAKE_DSH_AFTER_EXIT_MS", "150"),
        ],
    );

    let beats = wait_for_event_count(&log, "heartbeat", 3, WAIT).expect("至少 3 条 heartbeat 事件");
    let seqs: Vec<u64> = beats.iter().filter_map(|e| e["seq"].as_u64()).collect();
    assert!(
        seqs.windows(2).all(|w| w[0] < w[1]),
        "heartbeat seq 应递增: {seqs:?}"
    );
    assert_eq!(seqs.first().copied(), Some(1));

    let stdout_beat = wait_for(WAIT, || {
        dsh.stdout()
            .lines()
            .into_iter()
            .find(|l| l.contains("fake-dsh: heartbeat"))
    })
    .expect("stdout 应有心跳行");
    assert!(stdout_beat.contains(&format!("pid={}", dsh.pid())));

    let appended = fs::read_to_string(&append_log).expect("FAKE_DSH_APPEND_LOG 应存在");
    assert!(appended.contains("dsh web: http://"), "持久日志应含 URL 行");
    assert!(
        appended.contains("fake-dsh: heartbeat"),
        "持久日志应含心跳行"
    );

    dsh.terminate();
    assert!(dsh.wait_timeout(WAIT).is_some(), "SIGTERM 后应退出");
    assert!(
        wait_for(WAIT, || {
            fs::read_to_string(&append_log)
                .ok()
                .filter(|t| t.contains("fake-dsh: exit source=signal:SIGTERM"))
        })
        .is_some(),
        "退出时应向持久日志追加 exit 行"
    );

    let after = wait_for(WAIT, || {
        let text = fs::read_to_string(&append_log).ok()?;
        text.contains("fake-dsh: after-exit").then_some(text)
    })
    .expect("退出后 detached writer 应再追加 after-exit 行");
    assert!(after.contains(&format!("pid={}", dsh.pid())));

    let after_ev = wait_for_event(&log, "after-exit", WAIT).expect("after-exit 事件");
    assert!(
        after_ev["payload"]
            .as_str()
            .is_some_and(|p| p.contains(&format!("pid={}", dsh.pid())))
    );
}

#[test]
fn failure_mode_fail_start_exits_with_fail_code_and_no_url() {
    let dir = TestDir::new("fake-dsh-fail-start");
    let (mut dsh, log) = start_fake(
        "fake-dsh-fail-start",
        &dir,
        &["--port", "0"],
        &[("FAKE_DSH_FAIL_START", "1"), ("FAKE_DSH_FAIL_CODE", "9")],
    );
    let status = dsh.wait_timeout(WAIT).expect("FAIL_START 应快速退出");
    assert_eq!(status.code(), Some(9));
    assert!(
        dsh.wait_for_stderr("simulated startup failure", WAIT)
            .is_some(),
        "stderr 应说明启动失败"
    );
    assert!(
        !dsh.stdout().text().contains("dsh web: http"),
        "失败启动不得打印 URL"
    );
    let fail_event = wait_for_event(&log, "start-failure", WAIT).expect("start-failure 事件");
    assert_eq!(fail_event["code"].as_u64(), Some(9));
}

#[test]
fn failure_mode_exit_after_ready_reports_crash_code() {
    let dir = TestDir::new("fake-dsh-exit-after");
    let (mut dsh, log) = start_fake(
        "fake-dsh-exit-after",
        &dir,
        &["--port", "0"],
        &[
            ("FAKE_DSH_READY_DELAY_MS", "10"),
            ("FAKE_DSH_EXIT_AFTER_MS", "80"),
            ("FAKE_DSH_FAIL_CODE", "7"),
        ],
    );
    let url_line = dsh
        .wait_for_stdout("dsh web: http://", WAIT)
        .expect("先应就绪打印 URL");
    assert!(url_line.contains("token=test_token_123"));
    let status = dsh.wait_timeout(WAIT).expect("EXIT_AFTER 后应自行退出");
    assert_eq!(status.code(), Some(7));
    let exit = wait_for_event(&log, "exit", WAIT).expect("exit 事件");
    assert_eq!(exit["source"].as_str(), Some("exit-after"));
}

#[test]
fn failure_mode_no_url_stays_alive_without_printing_url() {
    let dir = TestDir::new("fake-dsh-no-url");
    let (mut dsh, log) = start_fake(
        "fake-dsh-no-url",
        &dir,
        &["--port", "0"],
        &[("FAKE_DSH_NO_URL", "1"), ("FAKE_DSH_READY_DELAY_MS", "20")],
    );
    let listening = wait_for_event(&log, "listening", WAIT).expect("应 listening");
    wait_for_event(&log, "ready-suppressed", WAIT).expect("应记录 ready-suppressed");
    let port = listening["port"].as_u64().expect("listening.port") as u16;
    let health = wait_for(WAIT, || http_get("127.0.0.1", port, "/health").ok())
        .expect("/health 应可访问（虽然没打印 URL）");
    assert_eq!(health.status, 200);
    thread::sleep(Duration::from_millis(150));
    assert!(
        dsh.try_wait().is_none(),
        "NO_URL 时应继续运行（一直 Starting）"
    );
    assert!(
        !dsh.stdout().text().contains("dsh web: http"),
        "不应打印 URL 行"
    );
    dsh.terminate();
    assert!(dsh.wait_timeout(WAIT).is_some());
}

#[test]
fn failure_mode_port_in_use_reports_listen_error() {
    let holder = TcpListener::bind(("127.0.0.1", 0)).expect("占住端口");
    let port = holder.local_addr().expect("local_addr").port();
    let port_text = port.to_string();
    let dir = TestDir::new("fake-dsh-port-in-use");
    let (mut dsh, log) = start_fake(
        "fake-dsh-port-in-use",
        &dir,
        &["--port", port_text.as_str()],
        &[],
    );
    let status = dsh.wait_timeout(WAIT).expect("端口被占时应退出");
    assert!(!status.success());
    assert_eq!(status.code(), Some(7));
    let err_line = dsh
        .wait_for_stderr("listen error", WAIT)
        .expect("stderr 应报告 listen error");
    assert!(
        err_line.contains("EADDRINUSE"),
        "stderr 应含 EADDRINUSE: {err_line}"
    );
    assert!(wait_for_event(&log, "listen-error", WAIT).is_some());
    drop(holder);
}

#[cfg(unix)]
#[test]
fn failure_mode_ignore_signals_needs_force_kill() {
    use std::os::unix::process::ExitStatusExt;

    let dir = TestDir::new("fake-dsh-ignore-signals");
    let (mut dsh, log) = start_fake(
        "fake-dsh-ignore-signals",
        &dir,
        &["--port", "0"],
        &[
            ("FAKE_DSH_IGNORE_SIGNALS", "1"),
            ("FAKE_DSH_READY_DELAY_MS", "10"),
        ],
    );
    dsh.wait_for_stdout("dsh web: http://", WAIT)
        .expect("应就绪");

    dsh.terminate();
    let ignored = wait_for_event(&log, "signal-ignored", WAIT).expect("应记录 signal-ignored 事件");
    assert_eq!(ignored["signal"].as_str(), Some("SIGTERM"));
    thread::sleep(Duration::from_millis(150));
    assert!(
        dsh.try_wait().is_none(),
        "FAKE_DSH_IGNORE_SIGNALS=1 时应忽略 SIGTERM"
    );

    dsh.kill();
    let status = dsh.wait_timeout(WAIT).expect("SIGKILL 后应退出");
    assert_eq!(status.code(), None, "被信号杀死没有退出码");
    assert_eq!(status.signal(), Some(SIGKILL));
}

#[test]
fn child_guard_drop_kills_leftover_process() {
    let mut cmd = Command::new("node");
    cmd.args(["-e", "setInterval(() => {}, 1000);"]);
    let guard = ChildGuard::spawn(cmd, "node-sleeper");
    let pid = guard.pid();
    assert!(
        wait_for(WAIT, || pid_alive(pid).then_some(())).is_some(),
        "子进程应存活"
    );
    drop(guard);
    assert!(
        wait_until(WAIT, || !pid_alive(pid)),
        "ChildGuard Drop 后应清理子进程"
    );
}
