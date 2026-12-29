//! CR-26：真实 Windows launcher 受管安装 + fake-dsh 持续输出子进程 + 真实 supervisor。
//!
//! 边界（必须如实保留）：临时受管安装的“旧版/新版”都由本次测试构建的真实
//! `dsh-web-launcher.exe` 复制而成，只以不同的受管安装标识/事务/备份目录代表两个安装。
//! 测试驱动真实的 handoff、boot marker、supervisor、切换、健康门与回滚代码；不经
//! `/api/launcher-update/start` 的下载/提交流水线（其 GitHub URL 在离线测试中不可达）。
#![cfg(windows)]

use super::{Sandbox, kill_pid};
use crate::support;
use dsh_web_launcher::process::{DshRun, DshRunOrigin, RunState};
use dsh_web_launcher::retention::{self, SystemObserver};
use dsh_web_launcher::update::{backup, boot, handoff, platform, supervisor, transaction as tx};
use dsh_web_launcher::{config, runlog};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, ExitStatus};
use std::time::{Duration, Instant};

const OLD_VERSION: &str = "0.1.6";
const ACTUAL_VERSION: &str = env!("CARGO_PKG_VERSION");
const WAIT: Duration = Duration::from_secs(20);
const RELS: [&str; 3] = ["dsh-web-launcher.exe", "launcher-install.json", "README.md"];

fn installed_marker(version: &str) -> String {
    format!(
        "{{\"schemaVersion\":1,\"version\":\"{version}\",\"platform\":\"windows-x64\",\"arch\":\"x64\",\"entrypoint\":\"dsh-web-launcher.exe\",\"managed\":true}}"
    )
}

fn build_exe() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_dsh-web-launcher"))
}

struct SupervisorGuard {
    child: Child,
}

impl SupervisorGuard {
    fn wait_exit(&mut self, timeout: Duration) -> Option<ExitStatus> {
        let deadline = Instant::now() + timeout;
        loop {
            match self.child.try_wait().expect("poll supervisor child") {
                Some(status) => return Some(status),
                None if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(30)),
                None => return None,
            }
        }
    }
}

impl Drop for SupervisorGuard {
    fn drop(&mut self) {
        if self.child.try_wait().ok().flatten().is_none() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

struct UpdateFixture {
    pub sb: Sandbox,
    pub txid: String,
    pub target_version: String,
    pub txdir: PathBuf,
    pub install_root: PathBuf,
    pub installed_exe: PathBuf,
    pub args: Vec<String>,
    pub supervisor: Option<SupervisorGuard>,
}

fn http_json(port: u16, path: &str) -> serde_json::Value {
    let reply = support::http_get("127.0.0.1", port, path)
        .unwrap_or_else(|e| panic!("GET {path} 失败: {e}"));
    assert_eq!(reply.status, 200, "GET {path} 应 200: {}", reply.body);
    serde_json::from_str(&reply.body)
        .unwrap_or_else(|e| panic!("GET {path} 非 JSON: {e}: {}", reply.body))
}

fn parse_after(text: &str, prefix: &str) -> Option<u32> {
    let i = text.find(prefix)? + prefix.len();
    let digits: String = text[i..]
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .collect();
    digits.parse().ok()
}

fn same_executable(left: &str, right: &Path) -> bool {
    let norm = |p: &Path| -> String {
        let canon = fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
        let s = canon.to_string_lossy().into_owned();
        s.strip_prefix(r"\\?\").unwrap_or(&s).to_ascii_lowercase()
    };
    norm(Path::new(left)) == norm(right)
}

fn recover_claimed_pid(txdir: &Path) -> Option<u32> {
    let raw = fs::read_to_string(txdir.join("recovery-relaunch.claimed")).ok()?;
    let line = raw.lines().find(|line| line.trim().starts_with("pid="))?;
    line.trim().strip_prefix("pid=")?.parse().ok()
}

impl UpdateFixture {
    /// 建立临时受管旧安装与到 Switching 的真实事务；启动旧安装的真实 launcher 并启动 fake-dsh。
    fn prepare(label: &str, target_version: &str) -> Self {
        let mut sb = Sandbox::new(label);
        let mut cfg = config::load_config(&sb.config).expect("load test config");
        cfg.keep_dsh_on_exit = true;
        config::save_config_atomic(&sb.config, &cfg)
            .expect("enable keepDshOnExit for graceful handoff");
        let install_root = sb.temp.join("managed-install");
        fs::create_dir_all(&install_root).expect("create managed install root");
        let installed_exe = install_root.join("dsh-web-launcher.exe");
        fs::copy(build_exe(), &installed_exe)
            .expect("copy real launcher into managed installation");
        fs::write(
            install_root.join("launcher-install.json"),
            installed_marker(OLD_VERSION),
        )
        .expect("write old install marker");
        fs::write(install_root.join("README.md"), "old README\n").expect("write old README");
        fs::write(install_root.join("unmanaged-user-note.txt"), "keep-me\n")
            .expect("write unmanaged user file");

        sb.spawn_served_exe(&installed_exe);
        let old_pid = sb.launcher.as_ref().expect("old launcher guard").pid();
        let _root = sb.start();
        let _node = sb.fake_pid();
        let args = vec![
            "--api-port".to_string(),
            sb.api_port.to_string(),
            "--config".to_string(),
            sb.config.to_string_lossy().into_owned(),
            "serve".to_string(),
            "--no-window".to_string(),
        ];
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
        let spec = tx::TransactionSpec {
            transaction_id: None,
            version: target_version.to_string(),
            install_root: install_root.to_string_lossy().into_owned(),
            managed_paths,
            launch_context: tx::LaunchContext {
                executable: installed_exe.to_string_lossy().into_owned(),
                args: args.clone(),
                config_path: sb.config.to_string_lossy().into_owned(),
                platform: "windows-x64".to_string(),
                current_version: OLD_VERSION.to_string(),
                pid: old_pid,
                started_at: "2026-12-28T03:00:00Z".to_string(),
            },
        };
        let first =
            tx::begin_transaction(&sb.config, &spec).expect("begin real update transaction");
        let txid = first.transaction_id.clone();
        let txdir = tx::transaction_dir(&sb.config, &txid).expect("transaction dir");
        let txroot = txdir.join("unpacked");
        fs::create_dir_all(&txroot).expect("create unpacked dir");
        fs::copy(build_exe(), txroot.join("dsh-web-launcher.exe"))
            .expect("stage real new launcher bytes");
        fs::write(
            txroot.join("launcher-install.json"),
            installed_marker(target_version),
        )
        .expect("stage new install marker");
        fs::write(txroot.join("README.md"), "new README\n").expect("stage new README");
        for phase in [
            tx::TransactionPhase::Downloading,
            tx::TransactionPhase::Verifying,
            tx::TransactionPhase::Unpacked,
            tx::TransactionPhase::HandoffPrepared,
            tx::TransactionPhase::CommitPending,
            tx::TransactionPhase::Switching,
        ] {
            tx::advance_transaction_phase(&txdir, phase, None, None, None)
                .expect("advance prepared update phase");
        }
        let prepared = tx::load_transaction(&txdir)
            .expect("load tx")
            .state
            .expect("tx state");
        assert_eq!(prepared.phase, tx::TransactionPhase::Switching);
        // 正常运行中不应有 retained 记录；record 只会在旧 launcher 收到真实 Ctrl+C 优雅退出后落盘。
        assert!(
            sb.record().is_none(),
            "运行中的旧 launcher 不应提前写 handoff 记录"
        );
        Self {
            sb,
            txid,
            target_version: target_version.to_string(),
            txdir,
            install_root,
            installed_exe,
            args,
            supervisor: None,
        }
    }

    fn dump(&self) -> String {
        format!(
            "{}\n--- supervisor.log ---\n{}\n--- tx state ---\n{}\n--- claim ---\n{}",
            self.sb.debug_text(),
            fs::read_to_string(tx::supervisor_log_path(&self.txdir)).unwrap_or_default(),
            fs::read_to_string(tx::state_path(&self.txdir)).unwrap_or_default(),
            fs::read_to_string(self.txdir.join("recovery-relaunch.claimed")).unwrap_or_default(),
        )
    }

    /// 旧 launcher 经真实 CTRL_C_EVENT 优雅退出，保留 dsh；随后由真实 handoff API 写 update 记录。
    /// 这一步是测试直接驱动 handoff 边界，不冒充 /api/launcher-update/start 完整服务。
    fn hand_off_after_old_exit(&mut self) -> (u32, u32) {
        let root = self
            .sb
            .status()
            .get("pid")
            .and_then(|v| v.as_u64())
            .expect("old running pid") as u32;
        let node = self.sb.fake_pid();
        let log_before = fs::read_to_string(&self.sb.append_log).unwrap_or_default();
        self.sb.send_ctrl_c();
        let exit = self.sb.wait_launcher_exit(Duration::from_secs(15));
        assert!(
            exit.map(|s| s.success()).unwrap_or(false),
            "旧 launcher 优雅退出应成功: {}",
            self.dump()
        );
        assert!(
            support::wait_until(WAIT, || self.sb.record().is_some()),
            "优雅退出应保留 record: {}",
            self.dump()
        );
        let legacy = self.sb.record().expect("legacy retained record");
        assert_eq!(legacy.pid, root, "legacy record 指向原 dsh 根 PID");
        assert!(
            support::pid_alive(root) && support::pid_alive(node),
            "旧 launcher 退出不得终止 dsh 根/子进程"
        );
        assert!(
            support::wait_until(Duration::from_secs(10), || fs::read_to_string(
                &self.sb.append_log
            )
            .unwrap_or_default()
            .len()
                > log_before.len() + 20),
            "旧 launcher 退出后 dsh 日志应继续追加"
        );
        let identity = retention::read_process_identity(root).expect("read live dsh identity");
        assert!(identity.is_complete());
        let log_path = runlog::log_path(&self.sb.config, &legacy.run_id).expect("run log path");
        let log_position = fs::metadata(&log_path).expect("run log metadata").len();
        let run = DshRun {
            run_id: legacy.run_id.clone(),
            pid: root,
            identity: Some(identity),
            url: Some(legacy.url.clone()),
            started_at: legacy.started_at.clone(),
            log_path,
            origin: DshRunOrigin::Managed,
            process_group: None,
            job_assigned: true,
            log_position,
        };
        let input = handoff::UpdateHandoffInput {
            config_path: self.sb.config.clone(),
            transaction_id: self.txid.clone(),
            target_version: self.target_version.clone(),
            state: RunState::Running,
            pid: Some(root),
            run: Some(run),
            url: Some(legacy.url.clone()),
        };
        let committed = handoff::commit_update_handoff(&input, &SystemObserver)
            .unwrap_or_else(|e| panic!("真实 handoff 写入失败: {e}\n{}", self.dump()));
        assert_eq!(
            committed.record.transaction_id.as_deref(),
            Some(self.txid.as_str())
        );
        assert_eq!(
            committed.record.target_version.as_deref(),
            Some(self.target_version.as_str())
        );
        let marker = boot::new_update_restart_marker(&self.txid, &self.target_version)
            .expect("new real boot restart marker");
        boot::save_update_restart_marker(&self.sb.config, &marker)
            .expect("persist real boot restart marker");
        self.sb.launcher = None;
        (root, node)
    }

    fn start_supervisor(&mut self) {
        assert!(self.supervisor.is_none());
        let sid = tx::new_supervisor_id();
        let mut cmd = supervisor::build_supervisor_command(&build_exe(), &self.txdir, &sid)
            .expect("build real supervisor command");
        for (key, value) in &self.sb.env {
            cmd.env(key, value);
        }
        let child =
            platform::spawn_detached_supervisor(&mut cmd).expect("spawn detached real supervisor");
        self.supervisor = Some(SupervisorGuard { child });
    }

    fn wait_supervisor_terminal(&mut self, timeout: Duration) -> tx::SupervisorState {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(state) =
                tx::load_supervisor_state(&self.txdir).expect("load real supervisor state")
                && matches!(
                    state.status,
                    tx::SupervisorStatus::Exited | tx::SupervisorStatus::Failed
                )
            {
                return state;
            }
            if Instant::now() >= deadline {
                panic!("supervisor 未在 {:?} 内到终态: {}", timeout, self.dump());
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn register_supervised_launcher(&mut self, expected_version: &str) {
        let log = fs::read_to_string(tx::supervisor_log_path(&self.txdir)).unwrap_or_default();
        let new_pid = parse_after(&log, "受监看新实例已启动：pid=")
            .unwrap_or_else(|| panic!("supervisor log 未记录新实例 PID: {}", self.dump()));
        let identity = retention::read_process_identity(new_pid).unwrap_or_else(|e| {
            panic!(
                "新 launcher 应在受监看 PID {new_pid} 上存活: {e:?}\n{}",
                self.dump()
            )
        });
        assert!(
            same_executable(&identity.executable, &self.installed_exe),
            "受监看 PID {new_pid} 必须执行自本次临时受管安装: {}",
            identity.executable
        );
        if !self.sb.owned_pids.contains(&new_pid) {
            self.sb.owned_pids.push(new_pid);
        }
        assert!(
            support::wait_until(WAIT, || support::http_get(
                "127.0.0.1",
                self.sb.api_port,
                "/api/health"
            )
            .map(|r| r.status == 200)
            .unwrap_or(false)),
            "提交后新 launcher 应开放正常 API: {}",
            self.dump()
        );
        let health = http_json(self.sb.api_port, "/api/health");
        assert_eq!(health.get("ok").and_then(|v| v.as_bool()), Some(true));
        assert_eq!(
            health.get("version").and_then(|v| v.as_str()),
            Some(expected_version),
            "新实例健康应答 version 来自真实 CARGO_PKG_VERSION"
        );
    }

    fn register_recovered_launcher(&mut self) {
        assert!(
            support::wait_until(WAIT, || recover_claimed_pid(&self.txdir).is_some()),
            "回滚未写 recovery-relaunch.claimed PID: {}",
            self.dump()
        );
        let pid = recover_claimed_pid(&self.txdir).expect("recovery claim PID");
        let identity = retention::read_process_identity(pid).unwrap_or_else(|e| {
            panic!("恢复的旧 launcher 应存活 pid={pid}: {e:?}\n{}", self.dump())
        });
        assert!(
            same_executable(&identity.executable, &self.installed_exe),
            "恢复 PID {pid} 必须执行自恢复后的安装: {}",
            identity.executable
        );
        if !self.sb.owned_pids.contains(&pid) {
            self.sb.owned_pids.push(pid);
        }
    }

    fn assert_no_signal_events(&self) {
        let bad: Vec<_> = support::read_jsonl(&self.sb.fake_log)
            .into_iter()
            .filter(|v| {
                matches!(
                    v.get("event").and_then(|e| e.as_str()),
                    Some("signal" | "signal-ignored")
                )
            })
            .collect();
        assert!(bad.is_empty(), "不得向 dsh 发送终止信号: {bad:?}");
    }
}

impl Drop for UpdateFixture {
    fn drop(&mut self) {
        // 先直接取走并终止/等待本夹具 supervisor，绝不让它继续驻留并响应子进程退出。
        if let Some(mut supervisor) = self.supervisor.take()
            && supervisor.child.try_wait().ok().flatten().is_none()
        {
            let _ = supervisor.child.kill();
            let _ = supervisor.child.wait();
        }
        // 再清理 supervisor/recovery 创建的真实 launcher（包括 panic 时尚未登记的）。
        // 必须同时满足：PID 来自本夹具自己的 tx 日志/claim，且 OS 身份 executable 精确等于本夹具临时安装 exe。
        let log = fs::read_to_string(tx::supervisor_log_path(&self.txdir)).unwrap_or_default();
        let mut candidates = Vec::new();
        if let Some(pid) = parse_after(&log, "受监看新实例已启动：pid=") {
            candidates.push(pid);
        }
        if let Some(pid) = recover_claimed_pid(&self.txdir) {
            candidates.push(pid);
        }
        for pid in candidates {
            let Ok(identity) = retention::read_process_identity(pid) else {
                continue;
            };
            if identity.is_complete() && same_executable(&identity.executable, &self.installed_exe)
            {
                if support::pid_alive(pid) {
                    kill_pid(pid);
                    assert!(
                        support::wait_until(Duration::from_secs(5), || !support::pid_alive(pid)),
                        "自己的 launcher PID {pid} 未被回收"
                    );
                }
                if !self.sb.owned_pids.contains(&pid) {
                    self.sb.owned_pids.push(pid);
                }
            }
        }
    }
}

#[test]
fn update_success_real_install_supervisor_commits_new_version_adopts_same_dsh() {
    let mut fx = UpdateFixture::prepare("cr26-update-success", ACTUAL_VERSION);
    let (root, node) = fx.hand_off_after_old_exit();
    let update_record = fx.sb.record().expect("update handoff record");
    assert_eq!(
        update_record.pid, root,
        "update handoff 必须记录原 dsh 根 PID"
    );
    assert_eq!(
        update_record.transaction_id.as_deref(),
        Some(fx.txid.as_str())
    );
    assert_eq!(
        update_record.target_version.as_deref(),
        Some(ACTUAL_VERSION)
    );
    assert!(
        !update_record.run_id.is_empty(),
        "update handoff 必须关联真实 runId"
    );
    assert!(
        support::pid_alive(root) && support::pid_alive(node),
        "handoff 后 dsh 根/子进程持续存活"
    );
    let log_before = fs::read_to_string(&fx.sb.append_log).unwrap_or_default();
    fx.start_supervisor();
    let sup = fx.wait_supervisor_terminal(Duration::from_secs(35));
    fx.register_supervised_launcher(ACTUAL_VERSION);
    let status = fx
        .supervisor
        .as_mut()
        .expect("supervisor guard")
        .wait_exit(Duration::from_secs(10));
    assert!(
        status.map(|s| s.code() == Some(0)).unwrap_or(false),
        "成功监督者应以 0 退出: {:?}\n{}",
        status,
        fx.dump()
    );
    assert_eq!(sup.status, tx::SupervisorStatus::Exited, "{}", fx.dump());
    assert_eq!(sup.detail, "监督者已完成首次启动健康提交", "{}", fx.dump());
    let view = tx::load_transaction(&fx.txdir)
        .expect("load tx")
        .state
        .expect("tx state");
    assert_eq!(view.phase, tx::TransactionPhase::Committed);
    assert_eq!(
        view.result.as_ref().map(|r| r.outcome),
        Some(tx::TransactionOutcome::Success)
    );
    let sup_log = fs::read_to_string(tx::supervisor_log_path(&fx.txdir)).unwrap_or_default();
    for needle in [
        "受监看新实例已启动：pid=",
        "首次启动健康检查通过：version=",
        "事务已持久提交为 committed/success",
        "上一版备份索引轮换完成：transactionId=",
    ] {
        assert!(
            sup_log.contains(needle),
            "真实 supervisor 日志缺少 {needle:?}: {}\n{}",
            sup_log,
            fx.dump()
        );
    }
    assert_eq!(fx.sb.state(), "running");
    let new_status = fx.sb.status();
    assert_eq!(
        new_status.get("pid").and_then(|v| v.as_u64()),
        Some(root as u64),
        "新版接管同一 dsh 根 PID，无第二个: {}",
        fx.dump()
    );
    assert_eq!(fx.sb.fake_pid(), node, "新版接管后 fake-dsh node PID 不变");
    assert_eq!(
        support::events_named(&fx.sb.fake_log, "start").len(),
        1,
        "更新全过程 fake-dsh 只应启动一次"
    );
    fx.assert_no_signal_events();
    let url = new_status.get("url").and_then(|v| v.as_str()).unwrap_or("");
    assert!(
        url.contains(&format!(":{}", fx.sb.dsh_port)),
        "应保持配置端口: {url}"
    );
    assert_eq!(
        http_json(fx.sb.dsh_port, "/health")
            .get("ok")
            .and_then(|v| v.as_bool()),
        Some(true),
        "dsh 原端口应持续可服务"
    );
    let now_log = fs::read_to_string(&fx.sb.append_log).unwrap_or_default();
    assert!(
        support::wait_until(Duration::from_secs(10), || fs::read_to_string(
            &fx.sb.append_log
        )
        .unwrap_or_default()
        .len()
            > now_log.len().max(log_before.len()) + 20),
        "提交前后日志持续追加"
    );
    fx.assert_no_signal_events();
    assert_eq!(
        fs::read_to_string(fx.install_root.join("launcher-install.json")).unwrap(),
        installed_marker(ACTUAL_VERSION)
    );
    assert_eq!(
        fs::read_to_string(fx.install_root.join("README.md")).unwrap(),
        "new README\n"
    );
    assert_eq!(
        fs::read_to_string(fx.install_root.join("unmanaged-user-note.txt")).unwrap(),
        "keep-me\n",
        "非受管文件不得被切换删除"
    );
    let index = backup::load_backup_index(&fx.sb.config)
        .expect("load backup index")
        .expect("successful rotation should retain previous");
    let previous = index.previous;
    assert_eq!(previous.version, OLD_VERSION);
    assert_eq!(previous.source_transaction_id, fx.txid);
    assert_eq!(previous.install_root, fx.install_root.to_string_lossy());
    assert_eq!(previous.entrypoint, "dsh-web-launcher.exe");
    assert_eq!(previous.platform, "windows-x64");
    let prev_root = PathBuf::from(&previous.backup_root);
    assert!(
        prev_root.starts_with(fx.sb.temp.path()),
        "上一版备份必须位于本测试隔离目录: {}",
        prev_root.display()
    );
    assert_eq!(
        fs::read_to_string(prev_root.join("README.md")).unwrap(),
        "old README\n"
    );
    assert_eq!(
        fs::read_to_string(prev_root.join("launcher-install.json")).unwrap(),
        installed_marker(OLD_VERSION)
    );
    assert_eq!(
        fs::read(prev_root.join("dsh-web-launcher.exe")).unwrap(),
        fs::read(build_exe()).unwrap(),
        "上一版 exe 应保留旧安装的真实构建字节"
    );

    // 新版普通 restart：清更新记录、终止旧 dsh、重建一个新的 dsh，同一新版 launcher 仍服务。
    fx.sb.restart();
    assert!(
        support::wait_until(WAIT, || fx.sb.state() == "running"
            && fx.sb.fake_pid() != 0
            && fx.sb.fake_pid() != node),
        "新版普通 restart 应换成新 dsh 实例: {}",
        fx.dump()
    );
    let new_root = fx
        .sb
        .status()
        .get("pid")
        .and_then(|v| v.as_u64())
        .expect("restart root") as u32;
    let new_node = fx.sb.fake_pid();
    for pid in [new_root, new_node] {
        if !fx.sb.owned_pids.contains(&pid) {
            fx.sb.owned_pids.push(pid);
        }
    }
    assert_ne!(new_root, root);
    assert_ne!(new_node, node);
    assert!(support::wait_until(WAIT, || support::pid_alive(new_root)
        && support::pid_alive(new_node)));
    assert!(
        support::wait_until(WAIT, || !support::pid_alive(root)
            && !support::pid_alive(node)),
        "普通 restart 应终止被接管旧 dsh"
    );
    assert_eq!(
        support::events_named(&fx.sb.fake_log, "start").len(),
        2,
        "restart 恰好再启动一个 dsh"
    );
    assert!(
        fx.sb.record().is_none(),
        "新版普通 restart 必须清 retained 记录"
    );
    assert!(!fx.sb.retained_path().exists(), "retained-dsh.json 应删除");
    assert_eq!(
        http_json(fx.sb.api_port, "/api/health")
            .get("version")
            .and_then(|v| v.as_str()),
        Some(ACTUAL_VERSION)
    );
    fx.sb.stop();
    assert!(support::wait_until(WAIT, || fx.sb.state() == "stopped"));
    assert!(
        support::wait_until(WAIT, || !support::pid_alive(new_root)
            && !support::pid_alive(new_node)),
        "新版普通 stop 必须回收其 dsh 进程树"
    );
    assert!(fx.sb.record().is_none());
}

#[test]
fn first_start_health_version_mismatch_rolls_back_real_launcher_and_old_restart_clears_record() {
    // 两个安装都由本测试构建的真实 exe 复制：健康门 expected 取事务目标版本；候选真实应答来自 CARGO_PKG_VERSION。
    // 故意把候选事务/安装标识标成另一个合法稳定版本，使真实健康通道观察到 version 不一致并走真实的回滚恢复。
    let misleading_target = if ACTUAL_VERSION == "0.1.8" {
        "0.1.9"
    } else {
        "0.1.8"
    };
    assert_ne!(
        ACTUAL_VERSION, misleading_target,
        "本失败用例必须制造真实健康 version 不一致"
    );
    let mut fx = UpdateFixture::prepare("cr26-update-health-rollback", misleading_target);
    let (root, node) = fx.hand_off_after_old_exit();
    let pending = fx.sb.record().expect("update handoff record");
    assert!(matches!(pending.purpose, retention::RecordPurpose::Update));
    assert_eq!(pending.pid, root);
    let log_before = fs::read_to_string(&fx.sb.append_log).unwrap_or_default();
    fx.start_supervisor();
    let sup = fx.wait_supervisor_terminal(Duration::from_secs(35));
    fx.register_recovered_launcher();
    let exit = fx
        .supervisor
        .as_mut()
        .expect("supervisor guard")
        .wait_exit(Duration::from_secs(10));
    assert!(
        exit.map(|s| s.code() == Some(0)).unwrap_or(false),
        "真实回滚恢复路径结束监督者应以 0 退出: {:?}\n{}",
        exit,
        fx.dump()
    );
    assert_eq!(
        sup.status,
        tx::SupervisorStatus::Exited,
        "首启健康失败后应恢复旧版并退出监督者（不是提交成功）: {}",
        fx.dump()
    );
    assert!(
        sup.detail.contains("已恢复旧安装并启动旧版本 pid="),
        "失败 detail 应说明实际恢复并启动旧版: {}",
        fx.dump()
    );
    assert!(
        sup.detail.contains("不是更新成功"),
        "失败 detail 不应被误报为更新成功: {}",
        fx.dump()
    );
    let view = tx::load_transaction(&fx.txdir)
        .expect("load tx")
        .state
        .expect("tx state");
    assert_eq!(
        view.phase,
        tx::TransactionPhase::RolledBackHealthFailed,
        "{}",
        fx.dump()
    );
    let result = view.result.as_ref().expect("rollback result");
    assert_eq!(
        result.outcome,
        tx::TransactionOutcome::FirstStartFailedRolledBack
    );
    let sup_log = fs::read_to_string(tx::supervisor_log_path(&fx.txdir)).unwrap_or_default();
    assert!(
        sup_log.contains("受监看新实例已启动：pid="),
        "失败前确曾启动受监看真实新实例: {}\n{}",
        sup_log,
        fx.dump()
    );
    assert!(
        !sup_log.contains("首次启动健康检查通过"),
        "该健康 version 不一致场景不得出现健康通过: {}\n{}",
        sup_log,
        fx.dump()
    );
    assert_eq!(
        http_json(fx.sb.api_port, "/api/health")
            .get("version")
            .and_then(|v| v.as_str()),
        Some(ACTUAL_VERSION),
        "恢复后的真实旧安装副本仍在服务；其 self-report version 来自当前测试构建，不代表安装了历史发行版"
    );
    assert!(
        support::wait_until(WAIT, || fx.sb.state() == "running"),
        "恢复的旧版应接管原 dsh 并回到 running: {}",
        fx.dump()
    );
    let recovered = fx.sb.status();
    assert_eq!(
        recovered.get("pid").and_then(|v| v.as_u64()),
        Some(root as u64),
        "回滚恢复后旧版必须接管同一个真实 dsh 根 PID: {}",
        fx.dump()
    );
    assert_eq!(fx.sb.fake_pid(), node, "回滚恢复后 fake-dsh node PID 不变");
    assert_eq!(
        support::events_named(&fx.sb.fake_log, "start").len(),
        1,
        "更新失败回滚/恢复全程不得启动第二个 dsh"
    );
    fx.assert_no_signal_events();
    let url = recovered.get("url").and_then(|v| v.as_str()).unwrap_or("");
    assert!(
        url.contains(&format!(":{}", fx.sb.dsh_port)),
        "恢复后 dsh 应保持原配置端口: {url}"
    );
    assert_eq!(
        http_json(fx.sb.dsh_port, "/health")
            .get("ok")
            .and_then(|v| v.as_bool()),
        Some(true),
        "恢复后 dsh 原端口持续可服务"
    );
    let after_len = fs::read_to_string(&fx.sb.append_log)
        .unwrap_or_default()
        .len();
    assert!(
        support::wait_until(Duration::from_secs(10), || fs::read_to_string(
            &fx.sb.append_log
        )
        .unwrap_or_default()
        .len()
            > after_len.max(log_before.len()) + 20),
        "回滚恢复后持续日志应继续追加"
    );
    fx.assert_no_signal_events();
    let retained = fx
        .sb
        .record()
        .expect("recovered old launcher should keep update handoff record");
    assert!(matches!(retained.purpose, retention::RecordPurpose::Update));
    assert_eq!(retained.pid, root);
    assert_eq!(retained.transaction_id.as_deref(), Some(fx.txid.as_str()));
    assert_eq!(retained.target_version.as_deref(), Some(misleading_target));
    // 真实文件回滚：受管文件恢复旧标识/旧 README，非受管用户文件原样；没有成功备份轮换索引。
    assert_eq!(
        fs::read_to_string(fx.install_root.join("launcher-install.json")).unwrap(),
        installed_marker(OLD_VERSION)
    );
    assert_eq!(
        fs::read_to_string(fx.install_root.join("README.md")).unwrap(),
        "old README\n"
    );
    assert_eq!(
        fs::read_to_string(fx.install_root.join("unmanaged-user-note.txt")).unwrap(),
        "keep-me\n"
    );
    assert_eq!(
        fs::read(fx.installed_exe.clone()).unwrap(),
        fs::read(build_exe()).unwrap(),
        "回滚后的 exe 应是旧安装保存的本次测试构建字节"
    );
    assert!(
        backup::load_backup_index(&fx.sb.config)
            .expect("load backup index")
            .is_none(),
        "首启失败不得产生成功轮换的上一版备份索引"
    );

    // 恢复的旧安装继续真实运行；普通 restart 清交接记录并换一个新 dsh，普通 stop 回收该新 dsh。
    fx.sb.restart();
    assert!(
        support::wait_until(WAIT, || fx.sb.state() == "running"
            && fx.sb.fake_pid() != 0
            && fx.sb.fake_pid() != node),
        "恢复旧版普通 restart 应起新 dsh: {}",
        fx.dump()
    );
    let next_root = fx
        .sb
        .status()
        .get("pid")
        .and_then(|v| v.as_u64())
        .expect("restart root") as u32;
    let next_node = fx.sb.fake_pid();
    for pid in [next_root, next_node] {
        if !fx.sb.owned_pids.contains(&pid) {
            fx.sb.owned_pids.push(pid);
        }
    }
    assert_ne!(next_root, root);
    assert_ne!(next_node, node);
    assert!(
        support::wait_until(WAIT, || !support::pid_alive(root)
            && !support::pid_alive(node)),
        "恢复旧版 restart 应终止它接管的原 dsh"
    );
    assert!(support::wait_until(WAIT, || support::pid_alive(next_root)
        && support::pid_alive(next_node)));
    assert_eq!(
        support::events_named(&fx.sb.fake_log, "start").len(),
        2,
        "回滚恢复后一次普通 restart 恰好再起一个 dsh"
    );
    assert!(
        fx.sb.record().is_none(),
        "恢复旧版的普通 restart 必须清更新记录"
    );
    assert!(!fx.sb.retained_path().exists());
    assert_eq!(
        http_json(fx.sb.api_port, "/api/health")
            .get("version")
            .and_then(|v| v.as_str()),
        Some(ACTUAL_VERSION)
    );
    fx.sb.stop();
    assert!(support::wait_until(WAIT, || fx.sb.state() == "stopped"));
    assert!(
        support::wait_until(WAIT, || !support::pid_alive(next_root)
            && !support::pid_alive(next_node)),
        "恢复旧版普通 stop 必须回收新 dsh 进程树"
    );
    assert!(fx.sb.record().is_none());
}

#[test]
fn pending_update_without_supervisor_keeps_dsh_then_next_launcher_adopts_and_stop_clears_record() {
    let mut fx = UpdateFixture::prepare("cr26-update-pending-no-supervisor", ACTUAL_VERSION);
    let (root, node) = fx.hand_off_after_old_exit();
    // 不启动 supervisor：旧 launcher 已退出，新安装尚未切换；记录和 dsh 必须独立存活。
    let baseline = fs::read_to_string(&fx.sb.append_log)
        .unwrap_or_default()
        .len();
    let record = fx.sb.record().expect("pending update record");
    assert!(matches!(record.purpose, retention::RecordPurpose::Update));
    assert_eq!(record.transaction_id.as_deref(), Some(fx.txid.as_str()));
    assert_eq!(record.target_version.as_deref(), Some(ACTUAL_VERSION));
    assert!(
        support::wait_until(Duration::from_secs(10), || fs::read_to_string(
            &fx.sb.append_log
        )
        .unwrap_or_default()
        .len()
            > baseline + 40),
        "暂无人接管时 dsh 仍应持续输出追加日志"
    );
    std::thread::sleep(Duration::from_millis(450));
    assert!(
        support::pid_alive(root) && support::pid_alive(node),
        "暂无人接管不得影响 dsh 根/子进程"
    );
    let still = fx
        .sb
        .record()
        .expect("pending record must persist without takeover");
    assert!(matches!(still.purpose, retention::RecordPurpose::Update));
    assert_eq!(still.pid, root);
    assert_eq!(still.transaction_id.as_deref(), Some(fx.txid.as_str()));
    assert_eq!(support::events_named(&fx.sb.fake_log, "start").len(), 1);
    fx.assert_no_signal_events();
    let view = tx::load_transaction(&fx.txdir)
        .expect("load pending tx")
        .state
        .expect("pending tx state");
    assert_eq!(
        view.phase,
        tx::TransactionPhase::Switching,
        "无人接管时事务不应被伪推进"
    );
    assert!(
        fx.supervisor.is_none(),
        "本阶段故意没有监督者或任何 launcher 接管"
    );
    assert_eq!(
        fs::read_to_string(fx.install_root.join("launcher-install.json")).unwrap(),
        installed_marker(OLD_VERSION),
        "尚未切换，安装仍为旧标识"
    );

    // 下一次启动真实的当前已安装 launcher：按真实 boot marker + 严格 update handoff 验证接管同一 dsh。
    fx.sb.spawn_served_exe(&fx.installed_exe);
    assert!(
        fx.sb.wait_state("running", WAIT),
        "下次启动应自动接管未完成的 update handoff: {}",
        fx.dump()
    );
    assert_eq!(
        fx.sb.status().get("pid").and_then(|v| v.as_u64()),
        Some(root as u64),
        "下次启动必须接管原 dsh 根 PID，不得另起第二个: {}",
        fx.dump()
    );
    assert_eq!(
        fx.sb.fake_pid(),
        node,
        "下次启动接管后 fake-dsh node PID 不变"
    );
    assert_eq!(
        support::events_named(&fx.sb.fake_log, "start").len(),
        1,
        "接管不得新增 dsh start 事件"
    );
    fx.assert_no_signal_events();
    assert_eq!(
        http_json(fx.sb.api_port, "/api/health")
            .get("version")
            .and_then(|v| v.as_str()),
        Some(ACTUAL_VERSION)
    );
    let adopted = fx.sb.status();
    assert!(
        adopted
            .get("url")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .contains(&format!(":{}", fx.sb.dsh_port))
    );
    assert_eq!(
        http_json(fx.sb.dsh_port, "/health")
            .get("ok")
            .and_then(|v| v.as_bool()),
        Some(true),
        "接管后原 dsh 端口持续健康"
    );
    let after_adopt = fs::read_to_string(&fx.sb.append_log)
        .unwrap_or_default()
        .len();
    assert!(
        support::wait_until(Duration::from_secs(10), || fs::read_to_string(
            &fx.sb.append_log
        )
        .unwrap_or_default()
        .len()
            > after_adopt + 20),
        "接管后日志持续追加"
    );
    let adopted_record = fx
        .sb
        .record()
        .expect("takeover should retain record until explicit stop/restart");
    assert!(matches!(
        adopted_record.purpose,
        retention::RecordPurpose::Update
    ));
    assert_eq!(adopted_record.pid, root);
    assert_eq!(
        adopted_record.transaction_id.as_deref(),
        Some(fx.txid.as_str())
    );
    fx.assert_no_signal_events();

    // 普通 stop：清记录并回收同一 dsh 进程树；不改变事务（没有监督者推进）。
    fx.sb.stop();
    assert!(
        support::wait_until(WAIT, || fx.sb.state() == "stopped"),
        "普通 stop 后应为 stopped: {}",
        fx.dump()
    );
    assert!(
        support::wait_until(WAIT, || !support::pid_alive(root)
            && !support::pid_alive(node)),
        "普通 stop 必须回收已接管的原 dsh 进程树"
    );
    assert!(
        fx.sb.record().is_none(),
        "普通 stop 必须清 update 交接记录: {}",
        fx.dump()
    );
    assert!(
        !fx.sb.retained_path().exists(),
        "retained-dsh.json 应被普通 stop 删除"
    );
    let after_stop = tx::load_transaction(&fx.txdir)
        .expect("load pending tx after stop")
        .state
        .expect("tx state");
    assert_eq!(
        after_stop.phase,
        tx::TransactionPhase::Switching,
        "普通 stop 不是监督者事务提交，不得伪造 Committed"
    );
}
