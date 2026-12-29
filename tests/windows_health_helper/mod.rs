#![cfg(windows)]
#![allow(dead_code)]

//! Windows 受监看健康通道的真实子进程 helper：由监督者从安装目录启动真实 exe
//! （集成测试可执行文件的副本），通过生产健康路由与继承句柄报告写入函数完成握手。
//! 行为由可执行文件旁的 `win-health-helper-spec.json` 指定，避免并行测试改写进程全局环境。

use crate::support::{ChildGuard, TestDir, pid_alive, wait_until};
use dsh_web_launcher::update::health;
use dsh_web_launcher::update::{supervisor, transaction as tx};
use serde_json::{Value, json};
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

pub const HELPER_TEST_NAME: &str = "win_health_helper::windows_supervised_health_helper";
pub const DECOY_TEST_NAME: &str = "win_health_helper::windows_health_decoy_process";

fn record(marker_dir: &Path, name: &str, content: &str) {
    fs::write(marker_dir.join(name), content).expect("write helper marker");
}

fn wait_for_stop(marker_dir: &Path, seconds: u64) {
    let stop = marker_dir.join("stop");
    let deadline = Instant::now() + Duration::from_secs(seconds);
    while !stop.exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn raw_write_line(handle: usize, line: &str) {
    use std::os::windows::io::FromRawHandle;
    // SAFETY: 测试 helper 从监督者继承的唯一写端，本进程只接管一次并关闭。
    let mut file = unsafe { fs::File::from_raw_handle(handle as std::os::windows::io::RawHandle) };
    file.write_all(line.as_bytes())
        .expect("write raw report line");
    file.flush().expect("flush raw report");
}

fn raw_close(handle: usize) {
    use std::os::windows::io::FromRawHandle;
    // SAFETY: 同上；只关闭继承写端，不写任何字节。
    drop(unsafe { fs::File::from_raw_handle(handle as std::os::windows::io::RawHandle) });
}

fn build_report(port: u16, tx: &str, instance_id: &str, pid: u32) -> health::SupervisedReport {
    health::SupervisedReport {
        schema_version: health::HEALTH_SCHEMA_VERSION,
        port,
        challenge: health::HealthChallenge::generate().expect("generate challenge"),
        transaction_id: tx.to_string(),
        instance_id: instance_id.to_string(),
        pid,
    }
}

fn helper_healthy(marker_dir: &Path, tx: &str, report_fd: usize) {
    let pid = std::process::id();
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("build helper tokio runtime");
    let outcome = rt.block_on(async {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind helper health port");
        let port = listener.local_addr().expect("helper local addr").port();
        let challenge = health::HealthChallenge::generate().expect("generate challenge");
        record(marker_dir, "challenge.txt", challenge.as_str());
        let instance_id = format!("win-health-helper-{pid}");
        let (commit_tx, commit_rx) = tokio::sync::oneshot::channel::<()>();
        let router = health::supervised_health_router(
            challenge.clone(),
            tx.to_string(),
            instance_id.clone(),
            pid,
            commit_tx,
        );
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });
        let report = health::SupervisedReport {
            schema_version: health::HEALTH_SCHEMA_VERSION,
            port,
            challenge,
            transaction_id: tx.to_string(),
            instance_id,
            pid,
        };
        // 生产报告写入路径：只写继承的匿名管道句柄并立即关闭，不落盘、不写日志。
        health::write_report_line_to_fd(&report, report_fd).expect("write supervised report");
        let outcome = tokio::time::timeout(health::SUPERVISED_COMMIT_WAIT, commit_rx).await;
        server.abort();
        outcome
    });
    match outcome {
        Ok(Ok(())) => record(marker_dir, "commit-received.txt", tx),
        other => panic!("healthy helper did not receive supervisor commit: {other:?}"),
    }
    // 提交后继续作为新版实例存活，直到测试主动写入 stop 标记（模拟真实新版常驻）。
    wait_for_stop(marker_dir, 180);
}

fn handle_stub_connection(mut stream: std::net::TcpStream, body: &str) {
    let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
    let mut buf = [0u8; 4096];
    let _ = stream.read(&mut buf);
    let response = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        body.len(),
        body
    );
    let _ = stream.write_all(response.as_bytes());
    let _ = stream.flush();
}

fn helper_wrong_version(marker_dir: &Path, tx: &str, report_fd: usize) {
    let pid = std::process::id();
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).expect("bind wrong-version stub");
    let port = listener
        .local_addr()
        .expect("wrong-version stub addr")
        .port();
    let body = json!({
        "schemaVersion": health::HEALTH_SCHEMA_VERSION,
        "ok": true,
        "version": format!("{}-wrong", env!("CARGO_PKG_VERSION")),
        "transactionId": tx,
        "instanceId": format!("win-health-stub-{pid}"),
        "pid": pid,
    })
    .to_string();
    let report = health::SupervisedReport {
        schema_version: health::HEALTH_SCHEMA_VERSION,
        port,
        challenge: health::HealthChallenge::generate().expect("generate challenge"),
        transaction_id: tx.to_string(),
        instance_id: format!("win-health-stub-{pid}"),
        pid,
    };
    health::write_report_line_to_fd(&report, report_fd).expect("write wrong-version report");
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            handle_stub_connection(stream, &body);
        }
    });
    wait_for_stop(marker_dir, 180);
}

fn helper_health_router_variant(marker_dir: &Path, tx: &str, report_fd: usize, variant: &str) {
    let pid = std::process::id();
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("build helper tokio runtime");
    rt.block_on(async {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind variant health port");
        let port = listener.local_addr().expect("variant local addr").port();
        let report_challenge =
            health::HealthChallenge::generate().expect("generate report challenge");
        let router_challenge = if variant == "wrong_health_challenge" {
            health::HealthChallenge::generate().expect("generate other challenge")
        } else {
            report_challenge.clone()
        };
        let router_pid = if variant == "wrong_health_pid" {
            pid.wrapping_add(1)
        } else {
            pid
        };
        let instance_id = format!("win-health-variant-{pid}");
        let (commit_tx, _commit_rx) = tokio::sync::oneshot::channel::<()>();
        let router = health::supervised_health_router(
            router_challenge,
            tx.to_string(),
            instance_id.clone(),
            router_pid,
            commit_tx,
        );
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });
        let report = health::SupervisedReport {
            schema_version: health::HEALTH_SCHEMA_VERSION,
            port,
            challenge: report_challenge,
            transaction_id: tx.to_string(),
            instance_id,
            pid,
        };
        health::write_report_line_to_fd(&report, report_fd).expect("write variant report");
        let stop = marker_dir.join("stop");
        while !stop.exists() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        server.abort();
    });
}

/// 被监督者启动的“新版 launcher”真实进程（测试可执行文件副本）。
#[test]
#[ignore]
fn windows_supervised_health_helper() {
    let exe = std::env::current_exe().expect("helper current_exe");
    let spec_path = exe.with_file_name("win-health-helper-spec.json");
    let spec_text = fs::read_to_string(&spec_path)
        .unwrap_or_else(|err| panic!("read helper spec {}: {err}", spec_path.display()));
    let spec: Value = serde_json::from_str(&spec_text).expect("helper spec json");
    let behavior = spec["behavior"]
        .as_str()
        .expect("helper behavior")
        .to_string();
    let marker_dir = PathBuf::from(spec["markerDir"].as_str().expect("helper markerDir"));
    fs::create_dir_all(&marker_dir).expect("create helper marker dir");
    let pid = std::process::id();
    record(&marker_dir, "helper-pid.txt", &pid.to_string());
    if behavior == "early_exit" {
        std::process::exit(7);
    }
    if behavior == "silent" {
        wait_for_stop(&marker_dir, 180);
        return;
    }
    let tx = std::env::var(health::INTERNAL_SUPERVISED_TX_ENV).expect("supervised tx env");
    let fd_text = std::env::var(health::INTERNAL_HEALTH_FD_ENV).expect("health fd env");
    let report_fd: health::HealthReportHandle =
        fd_text.trim().parse().expect("numeric inherited handle");
    match behavior.as_str() {
        "healthy" => helper_healthy(&marker_dir, &tx, report_fd),
        "malformed_report" => {
            raw_write_line(report_fd, "not-a-supervised-report\n");
            wait_for_stop(&marker_dir, 180);
        }
        "closed_report_alive" => {
            raw_close(report_fd);
            wait_for_stop(&marker_dir, 180);
        }
        "wrong_report_tx" => {
            let report = build_report(
                9,
                "upd-other-transaction-0000",
                &format!("win-health-helper-{pid}"),
                pid,
            );
            health::write_report_line_to_fd(&report, report_fd).expect("write wrong-tx report");
            wait_for_stop(&marker_dir, 180);
        }
        "wrong_report_pid" => {
            let decoy = spec["decoyPid"].as_u64().expect("decoyPid") as u32;
            let report = build_report(9, &tx, &format!("win-health-helper-{pid}"), decoy);
            health::write_report_line_to_fd(&report, report_fd).expect("write wrong-pid report");
            wait_for_stop(&marker_dir, 180);
        }
        "wrong_version" => helper_wrong_version(&marker_dir, &tx, report_fd),
        "wrong_health_pid" => {
            helper_health_router_variant(&marker_dir, &tx, report_fd, "wrong_health_pid")
        }
        "wrong_health_challenge" => {
            helper_health_router_variant(&marker_dir, &tx, report_fd, "wrong_health_challenge")
        }
        other => panic!("unknown helper behavior {other}"),
    }
}

/// 不代表任何受监看实例的独立常驻进程：用于验证监督者绝不误杀无关进程/别的新实例。
#[test]
#[ignore]
fn windows_health_decoy_process() {
    std::thread::sleep(Duration::from_secs(150));
}

// ===== 集成场景夹具（tests/update_windows_health.rs 与 tests/update_recovery_supervisor_windows.rs 共用） =====

pub const OLD_VERSION: &str = "0.1.6";
pub const NEW_VERSION: &str = env!("CARGO_PKG_VERSION");
pub const RELS: &[&str] = &["dsh-web-launcher.exe", "launcher-install.json", "README.md"];

pub fn marker_for(version: &str) -> String {
    format!(
        "{{\"schemaVersion\":1,\"version\":\"{version}\",\"platform\":\"windows-x64\",\"arch\":\"x64\",\"entrypoint\":\"dsh-web-launcher.exe\",\"managed\":true}}"
    )
}

/// 结束并回收一个真实子进程，取得一个可确定已退出的 PID（不复用）。
pub fn dead_pid() -> u32 {
    let mut child = Command::new("cmd")
        .args(["/C", "exit"])
        .spawn()
        .expect("spawn cmd exit");
    let pid = child.id();
    let status = child.wait().expect("wait cmd exit");
    assert!(status.success(), "cmd exit 应成功");
    assert!(!pid_alive(pid), "已回收的子进程应已退出");
    pid
}

pub fn helper_args() -> Vec<String> {
    [
        "--ignored",
        "--exact",
        HELPER_TEST_NAME,
        "--nocapture",
        "--test-threads=1",
        "--color",
        "never",
    ]
    .iter()
    .map(|arg| arg.to_string())
    .collect()
}

fn advance_plain(dir: &Path, phase: dsh_web_launcher::update::transaction::TransactionPhase) {
    tx::advance_transaction_phase(dir, phase, None, None, None)
        .unwrap_or_else(|err| panic!("推进 {} 失败：{err}", phase.as_str()));
}

/// 一次真实监督者场景：旧安装、已到 Switching 的事务、真实替代 exe 与独立无关 decoy 进程。
/// Drop 时写 stop 让协作者 helper 退出、回收 decoy，并由 SupervisorRun 兜底结束监督者，避免失败用例残留进程。
pub struct Scenario {
    pub decoy: ChildGuard,
    pub decoy_pid: u32,
    pub temp: TestDir,
    pub config: PathBuf,
    pub install_root: PathBuf,
    pub txdir: PathBuf,
    pub marker_dir: PathBuf,
    pub old_exe: Vec<u8>,
    pub new_exe: Vec<u8>,
}

impl Drop for Scenario {
    fn drop(&mut self) {
        let _ = fs::write(self.marker_dir.join("stop"), "cleanup");
        if let Ok(text) = fs::read_to_string(self.marker_dir.join("helper-pid.txt"))
            && let Ok(pid) = text.trim().parse::<u32>()
        {
            let _ = wait_until(Duration::from_secs(3), || !pid_alive(pid));
        }
    }
}

impl Scenario {
    /// behavior 取值见本模块 helper 测试：healthy / malformed_report / closed_report_alive /
    /// wrong_report_tx / wrong_report_pid / wrong_version / wrong_health_pid /
    /// wrong_health_challenge / silent / early_exit / spawn_fail（新版 exe 非合法 PE，spawn 必然失败）。
    pub fn prepare(label: &str, tx_id: &str, behavior: &str) -> Scenario {
        let temp = TestDir::new(label);
        let config = temp.join("config.json");
        fs::write(&config, "{}").expect("write minimal config");
        let install_root = temp.join("install-root");
        fs::create_dir_all(&install_root).expect("create old install root");
        let launcher = env!("CARGO_BIN_EXE_dsh-web-launcher");
        let old_exe = fs::read(launcher).expect("read real launcher exe");
        let new_exe = fs::read(std::env::current_exe().expect("current test exe"))
            .expect("read test exe as replacement launcher");
        fs::write(install_root.join("dsh-web-launcher.exe"), &old_exe).expect("write old launcher");
        fs::write(
            install_root.join("launcher-install.json"),
            marker_for(OLD_VERSION),
        )
        .expect("write old marker");
        fs::write(install_root.join("README.md"), "old README\n").expect("write old readme");
        fs::write(install_root.join("unmanaged-user-note.txt"), "keep me\n")
            .expect("write unrelated file");

        let mut decoy_cmd = Command::new(std::env::current_exe().expect("current test exe"));
        decoy_cmd.args([
            "--ignored",
            "--exact",
            DECOY_TEST_NAME,
            "--nocapture",
            "--test-threads=1",
            "--color",
            "never",
        ]);
        let decoy = ChildGuard::spawn(decoy_cmd, "win-health-decoy");
        let decoy_pid = decoy.pid();
        assert!(pid_alive(decoy_pid), "无关 decoy 进程应先真实存活");

        let managed_paths = RELS
            .iter()
            .map(|rel| {
                tx::TransactionPath::new(
                    install_root.join(rel).to_string_lossy().into_owned(),
                    format!("unpacked/{rel}"),
                    format!("backup/{rel}"),
                )
            })
            .collect();
        let args = if behavior == "spawn_fail" {
            vec!["--version".to_string()]
        } else {
            helper_args()
        };
        let spec = tx::TransactionSpec {
            transaction_id: Some(tx_id.to_string()),
            version: NEW_VERSION.to_string(),
            install_root: install_root.to_string_lossy().into_owned(),
            managed_paths,
            launch_context: tx::LaunchContext {
                executable: install_root
                    .join("dsh-web-launcher.exe")
                    .to_string_lossy()
                    .into_owned(),
                args,
                config_path: config.to_string_lossy().into_owned(),
                platform: "windows-x64".to_string(),
                current_version: OLD_VERSION.to_string(),
                pid: dead_pid(),
                started_at: "2026-12-28T03:00:00Z".to_string(),
            },
        };
        tx::begin_transaction(&config, &spec).expect("begin real transaction");
        let txdir = tx::transaction_dir(&config, tx_id).expect("transaction directory");
        for rel in RELS {
            let path = txdir.join("unpacked").join(rel);
            fs::create_dir_all(path.parent().expect("unpacked parent"))
                .expect("create unpacked dir");
            let body: Vec<u8> = match *rel {
                "dsh-web-launcher.exe" => {
                    if behavior == "spawn_fail" {
                        b"not-a-real-pe-executable\n".to_vec()
                    } else {
                        new_exe.clone()
                    }
                }
                "launcher-install.json" => marker_for(NEW_VERSION).into_bytes(),
                _ => b"new README\n".to_vec(),
            };
            fs::write(path, body).expect("write staged new file");
        }
        for phase in [
            tx::TransactionPhase::Downloading,
            tx::TransactionPhase::Verifying,
            tx::TransactionPhase::Unpacked,
            tx::TransactionPhase::HandoffPrepared,
            tx::TransactionPhase::CommitPending,
            tx::TransactionPhase::Switching,
        ] {
            advance_plain(&txdir, phase);
        }

        // 放在安装目录（不受 managed_paths 管理）旁：switch/rollback 都不会动它。
        let marker_dir = temp.join("helper");
        fs::create_dir_all(&marker_dir).expect("create helper marker dir");
        let helper_spec = json!({
            "behavior": behavior,
            "markerDir": marker_dir.to_string_lossy().to_string(),
            "decoyPid": decoy_pid,
        });
        fs::write(
            install_root.join("win-health-helper-spec.json"),
            helper_spec.to_string(),
        )
        .expect("write helper spec");

        Scenario {
            decoy,
            decoy_pid,
            temp,
            config,
            install_root,
            txdir,
            marker_dir,
            old_exe,
            new_exe,
        }
    }

    /// 从真实的、已构建的 launcher 可执行文件拉起真实脱离子进程监督者。
    pub fn start_supervisor(&self) -> SupervisorRun {
        let spawn = supervisor::spawn_supervisor_from(
            Path::new(env!("CARGO_BIN_EXE_dsh-web-launcher")),
            &self.txdir,
        )
        .expect("spawn detached real supervisor");
        SupervisorRun { spawn }
    }

    /// helper 已写出的自身 PID（写入时机早于任何行为分支）。
    pub fn helper_pid(&self) -> Option<u32> {
        fs::read_to_string(self.marker_dir.join("helper-pid.txt"))
            .ok()
            .and_then(|text| text.trim().parse::<u32>().ok())
    }

    pub fn wait_helper_pid(&self, timeout: Duration) -> u32 {
        wait_until(timeout, || self.helper_pid().is_some());
        self.helper_pid().unwrap_or_else(|| {
            panic!(
                "helper 未写出 helper-pid.txt（marker_dir={}）",
                self.marker_dir.display()
            )
        })
    }

    pub fn log(&self) -> String {
        fs::read_to_string(self.txdir.join("supervisor.log")).unwrap_or_default()
    }
}

/// 监督者子进程句柄守卫：正常路径显式 wait；任何 panic 展开时仍 kill+wait，避免脱离子进程残留。
pub struct SupervisorRun {
    pub spawn: supervisor::SupervisorSpawn,
}

impl Drop for SupervisorRun {
    fn drop(&mut self) {
        match self.spawn.child.try_wait() {
            Ok(Some(_)) => {}
            _ => {
                let _ = self.spawn.child.kill();
                let _ = self.spawn.child.wait();
            }
        }
    }
}

/// 轮询监督者终态；超时 panic（由 SupervisorRun::drop 与 Scenario::drop 兜底清理）。
pub fn wait_supervisor_terminal(txdir: &Path, timeout: Duration) -> tx::SupervisorState {
    let deadline = Instant::now() + timeout;
    loop {
        match tx::load_supervisor_state(txdir) {
            Ok(Some(state))
                if matches!(
                    state.status,
                    tx::SupervisorStatus::Exited | tx::SupervisorStatus::Failed
                ) =>
            {
                return state;
            }
            Ok(state) if Instant::now() < deadline => {
                let _ = state;
                std::thread::sleep(Duration::from_millis(25));
            }
            Ok(state) => panic!("等待监督者终态超时：{state:?}"),
            Err(err) if Instant::now() < deadline => {
                let _ = err;
                std::thread::sleep(Duration::from_millis(25));
            }
            Err(err) => panic!("读取监督者状态失败：{err}"),
        }
    }
}

pub fn count_occurrences(haystack: &str, needle: &str) -> usize {
    haystack.match_indices(needle).count()
}

pub fn claim_pid(claim_path: &Path) -> u32 {
    let text = fs::read_to_string(claim_path).expect("read recovery claim");
    text.trim()
        .strip_prefix("pid=")
        .expect("claim pid=<pid>")
        .parse::<u32>()
        .expect("numeric claim pid")
}
