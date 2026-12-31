//! 事务目录内独立监督者角色（CR-19）。
//!
//! 监督者是最初从当前启动器可执行文件复制到事务目录、去掉安装目录依赖的内部角色，
//! 由旧启动器以脱离子进程方式拉起，取得事务 OS 独占锁并写 `supervisor.json`/
//! `supervisor.log`。它不进入公开 CLI 帮助，也不由普通 serve 路径直接调用。
//!
//! 本模块只负责起点到「持锁驻留」；健康挑战、切换/提交与回滚由后续模块接入。

use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::retention::{ProcessIdentity, ProcessObserveError, ProcessObserver, SystemObserver};
use crate::timefmt;
use crate::update::backup;
use crate::update::delivery;
use crate::update::health;
use crate::update::platform;
use crate::update::recovery;
use crate::update::switch;
use crate::update::transaction as tx;

/// 识别内部监督者角色的私有环境变量。值 = 事务目录的绝对路径。
/// 该变量不写入公开 `--help`、不写入事务状态或日志。
pub const INTERNAL_SUPERVISOR_ENV: &str = "DSH_LAUNCHER_INTERNAL_SUPERVISOR";
/// 旧启动器生成、传给子进程的监督者 ID，保证锁记录与 `supervisor.json` 一致。
pub const INTERNAL_SUPERVISOR_ID_ENV: &str = "DSH_LAUNCHER_INTERNAL_SUPERVISOR_ID";
/// 事务目录内监督者可执行文件复制件的文件名。
pub const SUPERVISOR_EXECUTABLE_FILE: &str = "supervisor-bin";
/// 等待监督者就绪的轮询间隔。
const POLL_INTERVAL: Duration = Duration::from_millis(40);
/// 等待监督者取得锁并就绪的最长预算。
pub const SUPERVISOR_READY_TIMEOUT: Duration = Duration::from_secs(15);
/// 监督者驻留轮询间隔（等待旧进程退出或事务阶段推进）。
const IDLE_ROLL: Duration = Duration::from_millis(100);
/// 首次启动健康检查或提交失败时监督者的退出码。
const SUPERVISOR_COMMIT_FAILED_EXIT: i32 = 12;

/// 旧启动器拉起监督者后得到的结果。
/// 保留 `child` 句柄仅用于避免调用方进程成为僵尸（不等待、不 join、不 kill）；
/// 正常交权流程中旧启动器随即退出，由系统接管回收。
pub struct SupervisorSpawn {
    pub pid: u32,
    pub supervisor_id: String,
    pub child: std::process::Child,
}

/// 读取并校验内部监督者角色的事务目录；不是内部角色或路径非法返回 `None`。
pub fn internal_supervisor_dir_from_env() -> Option<PathBuf> {
    let value = std::env::var_os(INTERNAL_SUPERVISOR_ENV)?;
    let text = value.to_str()?;
    if text.is_empty() || text.chars().any(|c| c.is_control()) {
        return None;
    }
    let dir = PathBuf::from(text);
    if !dir.is_absolute() {
        return None;
    }
    let tx_id = dir.file_name()?.to_str()?;
    if tx::validate_transaction_id(tx_id).is_err() {
        return None;
    }
    Some(dir)
}

fn internal_supervisor_id_from_env() -> Option<String> {
    let value = std::env::var_os(INTERNAL_SUPERVISOR_ID_ENV)?;
    let text = value.to_str()?;
    if text.is_empty()
        || text.len() > 128
        || !text
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return None;
    }
    Some(text.to_string())
}

/// 进程入口：当存在内部监督者环境变量时运行监督者角色并返回退出码。
/// 普通启动（变量缺失）返回 `None`，由正常 CLI/窗口路径接管。
pub fn run_from_env() -> Option<i32> {
    let dir = internal_supervisor_dir_from_env()?;
    let requested_id = match std::env::var_os(INTERNAL_SUPERVISOR_ID_ENV) {
        None => None,
        Some(raw) => match internal_supervisor_id_from_env() {
            Some(id) => Some(id),
            None => {
                let _ = raw;
                eprintln!("内部监督者：supervisorId 环境变量无效");
                return Some(2);
            }
        },
    };
    Some(run_supervisor_inner(
        &dir,
        requested_id.as_deref(),
        &SystemObserver,
    ))
}

/// 同步执行监督者主流程并返回退出码（内部角色专用，不进入普通 serve 路径）。
pub fn run_supervisor(transaction_dir: &Path) -> i32 {
    run_supervisor_with(transaction_dir, &SystemObserver)
}

/// 可注入进程观察器的监督者主流程。
/// 1. 取得事务 OS 独占锁（角色 supervisor，带唯一 supervisorId）；Held 时零副作用非零退出；
/// 2. 将当前可执行文件复制到事务目录并核验字节与权限；
/// 3. 记录自我进程身份，写 supervisor.json（starting → running）与 supervisor.log；
/// 4. 驻留并持有锁，直到收到退出条件或外部终止。
pub fn run_supervisor_with(transaction_dir: &Path, observer: &dyn ProcessObserver) -> i32 {
    run_supervisor_inner(transaction_dir, None, observer)
}

fn run_supervisor_inner(
    transaction_dir: &Path,
    requested_supervisor_id: Option<&str>,
    observer: &dyn ProcessObserver,
) -> i32 {
    let tx_id = match transaction_dir
        .file_name()
        .and_then(|name| name.to_str())
        .map(str::to_string)
    {
        Some(id) if tx::validate_transaction_id(&id).is_ok() => id,
        _ => {
            eprintln!("内部监督者：事务目录名无效：{}", transaction_dir.display());
            return 2;
        }
    };
    let supervisor_id = match requested_supervisor_id {
        Some(id) => id.to_string(),
        None => tx::new_supervisor_id(),
    };
    if let Some(bad) = requested_supervisor_id
        && tx::validate_transaction_id(bad).is_err()
    {
        eprintln!("内部监督者：supervisorId 无效");
        return 2;
    }
    let lock = match tx::try_acquire_transaction_lock_with_observer(
        transaction_dir,
        tx::TransactionLockRole::Supervisor,
        Some(&supervisor_id),
        observer,
    ) {
        Ok(tx::AcquireLockOutcome::Acquired(lock)) => lock,
        Ok(tx::AcquireLockOutcome::Held(status)) => {
            // Held 路径只读：不改锁记录、不写状态或日志，直接非零退出。
            eprintln!(
                "内部监督者：事务锁已被占用（verification={:?}），不修改任何文件。",
                status.verification
            );
            return 3;
        }
        Err(err) => {
            eprintln!("内部监督者：获取事务锁失败：{err}");
            return 4;
        }
    };

    // 尽早安装优雅退出信号处理器（SIGTERM/SIGINT），避免就绪信号丢失。
    platform::install_supervisor_shutdown_handlers();
    let started_at = timefmt::now_rfc3339();
    let mut state = tx::SupervisorState::initial(&tx_id, &started_at);
    state.status = tx::SupervisorStatus::Starting;
    // starting 状态允许不带身份（validate: starting 可 Some/None）；这里先存无身份的 starting，
    // 复制件与身份就绪后再写入包含 SupervisorRecord 的 running 状态。
    state.supervisor = None;
    if let Err(err) = tx::save_supervisor_state(transaction_dir, &state) {
        let _ = tx::append_supervisor_log(
            transaction_dir,
            &format!("保存监督者 starting 状态失败：{err}"),
        );
        let _ = lock.release();
        return 5;
    }

    let source_exe = match std::env::current_exe() {
        Ok(path) => path,
        Err(err) => {
            fail_supervisor(
                transaction_dir,
                lock,
                &tx_id,
                "读取当前可执行文件路径失败",
                &err.to_string(),
            );
            return 6;
        }
    };
    let copied_exe = match copy_supervisor_executable(&source_exe, transaction_dir) {
        Ok(path) => path,
        Err(err) => {
            fail_supervisor(
                transaction_dir,
                lock,
                &tx_id,
                "复制监督者可执行文件失败",
                &err,
            );
            return 7;
        }
    };
    let pid = std::process::id();
    let identity: ProcessIdentity = match observer.observe(pid) {
        Ok(identity) => identity,
        Err(err) => {
            fail_supervisor(
                transaction_dir,
                lock,
                &tx_id,
                "读取监督者自身进程身份失败",
                &err.to_string(),
            );
            return 8;
        }
    };
    let mut record =
        match tx::SupervisorRecord::new(&tx_id, pid, identity, copied_exe.to_string_lossy()) {
            Ok(record) => record,
            Err(err) => {
                fail_supervisor(
                    transaction_dir,
                    lock,
                    &tx_id,
                    "构造监督者身份记录失败",
                    &err,
                );
                return 9;
            }
        };
    record.supervisor_id = supervisor_id.clone();
    if let Err(err) = record.validate() {
        fail_supervisor(transaction_dir, lock, &tx_id, "监督者身份记录无效", &err);
        return 9;
    }
    state.status = tx::SupervisorStatus::Running;
    state.supervisor = Some(record.clone());
    state.updated_at = timefmt::now_rfc3339();
    state.detail = format!("监督者已取得事务锁并驻留（PID {pid}）");
    if let Err(err) = tx::save_supervisor_state(transaction_dir, &state) {
        fail_supervisor(
            transaction_dir,
            lock,
            &tx_id,
            "保存监督者 running 状态失败",
            &err,
        );
        return 10;
    }
    if let Err(err) = tx::append_supervisor_log(
        transaction_dir,
        &format!(
            "监督者就绪：supervisorId={} pid={pid} executable={}",
            supervisor_id,
            copied_exe.display()
        ),
    ) {
        fail_supervisor(transaction_dir, lock, &tx_id, "写监督者就绪日志失败", &err);
        return 11;
    }
    // 持锁驻留：按事务阶段推进切换、首次启动健康检查与提交。
    let outcome = supervise_transaction(transaction_dir, &record, observer);
    match outcome {
        SuperviseOutcome::Committed => {
            let _ = tx::append_supervisor_log(
                transaction_dir,
                "监督者已完成首次启动健康提交并结束驻留",
            );
            let mut exited = state;
            exited.status = tx::SupervisorStatus::Exited;
            exited.supervisor = Some(record);
            exited.updated_at = timefmt::now_rfc3339();
            exited.detail = "监督者已完成首次启动健康提交".to_string();
            if let Err(err) = tx::save_supervisor_state(transaction_dir, &exited) {
                let _ = tx::append_supervisor_log(
                    transaction_dir,
                    &format!("保存监督者 exited 状态失败：{err}"),
                );
            }
            let _ = lock.release();
            0
        }
        SuperviseOutcome::Failed(detail) => {
            let sanitized = sanitize_supervisor_text(&detail);
            let _ = tx::append_supervisor_log(transaction_dir, &format!("监督者失败：{sanitized}"));
            let mut failed = state;
            failed.status = tx::SupervisorStatus::Failed;
            failed.supervisor = Some(record);
            failed.updated_at = timefmt::now_rfc3339();
            failed.detail = sanitized;
            if let Err(err) = tx::save_supervisor_state(transaction_dir, &failed) {
                let _ = tx::append_supervisor_log(
                    transaction_dir,
                    &format!("保存监督者 failed 状态失败：{err}"),
                );
            }
            let _ = lock.release();
            SUPERVISOR_COMMIT_FAILED_EXIT
        }
        SuperviseOutcome::Recovered(detail) => {
            let _ = tx::append_supervisor_log(transaction_dir, &format!("监督者已结束：{detail}"));
            let mut exited = state;
            exited.status = tx::SupervisorStatus::Exited;
            exited.supervisor = Some(record);
            exited.updated_at = timefmt::now_rfc3339();
            exited.detail = detail;
            if let Err(err) = tx::save_supervisor_state(transaction_dir, &exited) {
                let _ = tx::append_supervisor_log(
                    transaction_dir,
                    &format!("保存监督者 exited 状态失败：{err}"),
                );
            }
            let _ = lock.release();
            0
        }
        SuperviseOutcome::Shutdown | SuperviseOutcome::Gone => {
            let _ = tx::append_supervisor_log(transaction_dir, "监督者收到退出请求，释放事务锁");
            let mut exited = state;
            exited.status = tx::SupervisorStatus::Exited;
            exited.supervisor = Some(record);
            exited.updated_at = timefmt::now_rfc3339();
            exited.detail = "监督者已退出".to_string();
            if let Err(err) = tx::save_supervisor_state(transaction_dir, &exited) {
                let _ = tx::append_supervisor_log(
                    transaction_dir,
                    &format!("保存监督者 exited 状态失败：{err}"),
                );
            }
            let _ = lock.release();
            0
        }
    }
}

/// 监督者主循环的结果。
enum SuperviseOutcome {
    Committed,
    /// 首次启动失败后已恢复旧安装并启动旧版（或切换回滚已启动旧版）；不是更新成功。
    Recovered(String),
    Failed(String),
    Shutdown,
    Gone,
}

fn sanitize_supervisor_text(detail: &str) -> String {
    detail
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}

/// 判断旧启动器进程是否已真正退出；能观察到身份变化时说明 PID 已被复用。
fn old_launcher_exited(
    pid: u32,
    baseline: &mut Option<ProcessIdentity>,
    observer: &dyn ProcessObserver,
) -> bool {
    if pid == 0 {
        return true;
    }
    match observer.observe(pid) {
        Err(ProcessObserveError::NotFound) => true,
        Ok(identity) => match baseline {
            Some(base) if !base.matches(&identity) => true,
            Some(_) => false,
            None => {
                *baseline = Some(identity);
                false
            }
        },
        Err(ProcessObserveError::Inaccessible(_)) => false,
    }
}

fn absolute_config_path(raw: &str) -> Result<PathBuf, String> {
    std::path::absolute(Path::new(raw)).map_err(|err| format!("解析配置路径失败：{err}"))
}

#[cfg(unix)]
unsafe extern "C" {
    fn fcntl(fd: i32, cmd: i32, ...) -> i32;
}

#[cfg(unix)]
const F_SETFD: i32 = 2;

/// 只结束本监督者创建且 PID + OS 身份仍与创建时一致的实例。
/// macOS 允许同一进程在 exec 后仅可执行路径改变（启动标识不变）；其他平台要求完全一致。
/// 身份不可读、已改变或无法确认时绝不发送信号；确认失败让调用者停止回滚/启动旧版。
fn identity_matches_created(created: &ProcessIdentity, current: &ProcessIdentity) -> bool {
    if created.matches(current) {
        return true;
    }
    #[cfg(target_os = "macos")]
    {
        // 监督者仍持有创建时的 Child 句柄且未回收该子进程，PID 不会被复用；
        // exec 只替换同一进程的映像，启动标识与平台保持不变。
        created.matches_start_identity(current)
    }
    #[cfg(not(target_os = "macos"))]
    {
        false
    }
}

#[cfg(any(unix, windows))]
fn terminate_created_instance(
    child: &mut std::process::Child,
    created: &ProcessIdentity,
    observer: &dyn ProcessObserver,
) -> Result<(), String> {
    match child.try_wait() {
        Ok(Some(_)) => return Ok(()),
        Ok(None) => {}
        Err(err) => return Err(format!("查询本监督者创建的子进程状态失败：{err}")),
    }
    let pid = child.id();
    match observer.observe(pid) {
        Ok(current) if identity_matches_created(created, &current) => {}
        Ok(_) => {
            return Err(format!(
                "受监看新实例 PID {pid} 的 OS 身份已改变，拒绝发送终止信号"
            ));
        }
        Err(ProcessObserveError::NotFound) => {
            return match child.try_wait() {
                Ok(Some(_)) => Ok(()),
                Ok(None) => Err(format!(
                    "进程观察器报告 PID {pid} 已不存在，但已创建子进程句柄仍存活；拒绝发送信号"
                )),
                Err(err) => Err(format!("复核已创建子进程状态失败：{err}")),
            };
        }
        Err(err) => return Err(format!("无法核验受监看新实例 PID {pid} 的 OS 身份：{err}")),
    }
    #[cfg(unix)]
    {
        if let Err(err) = child.kill() {
            return match child.try_wait() {
                Ok(Some(_)) => Ok(()),
                _ => Err(format!(
                    "终止身份已核验的受监看子进程 PID {pid} 失败：{err}"
                )),
            };
        }
        match child.wait() {
            Ok(_) => Ok(()),
            Err(err) => Err(format!(
                "等待已终止的受监看子进程 PID {pid} 回收失败：{err}"
            )),
        }
    }
    #[cfg(windows)]
    {
        // 身份已复核：走 wintree 的受控终止入口（内部再次核对创世身份、持句柄终止整棵树并等待句柄 signaled），
        // 不再直接 child.kill()，避免身份变化时误杀未知进程。
        crate::wintree::terminate_verified(pid, created, "受监看新实例")
            .map_err(|err| format!("受控终止受监看新实例 PID {pid} 失败：{err}"))?;
        // 终止后还必须回收本监督者的子进程句柄，确认已真正退出后才允许回滚/重启旧版。
        let reap_deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match child.try_wait() {
                Ok(Some(_)) => return Ok(()),
                Ok(None) if Instant::now() < reap_deadline => {
                    std::thread::sleep(Duration::from_millis(20));
                }
                Ok(None) => {
                    return Err(format!("等待已受控终止的受监看子进程 PID {pid} 回收超时"));
                }
                Err(err) => {
                    return Err(format!(
                        "等待已受控终止的受监看子进程 PID {pid} 回收失败：{err}"
                    ));
                }
            }
        }
    }
}

/// 报告管道提前关闭时给子进程一个很短的退出观察窗口：若它其实是提前退出，
/// 应如实报告退出码而不是笼统的管道关闭错误。
#[cfg(any(unix, windows))]
fn wait_child_exit_grace(
    child: &mut std::process::Child,
    grace: Duration,
) -> Option<std::process::ExitStatus> {
    let deadline = Instant::now() + grace;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Some(status),
            Ok(None) => {}
            Err(_) => return None,
        }
        if Instant::now() >= deadline {
            return None;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// 切换器已完整回滚且持久记录 rolled-back-switch-failed 后，只启动一次恢复的旧版。
/// 绝不把该事务写成更新成功；启动失败保留原结果和诊断并结束监督者。
fn relaunch_recovered_old(
    config_path: &Path,
    transaction_dir: &Path,
    reason: &str,
) -> SuperviseOutcome {
    let _ = tx::append_supervisor_log(
        transaction_dir,
        &format!("{reason}；旧安装文件已由切换器完整恢复，准备启动恢复的旧版本"),
    );
    match recovery::launch_recovered_launcher(config_path, transaction_dir) {
        Ok(pid) => SuperviseOutcome::Recovered(format!(
            "{reason}；已恢复旧安装并启动旧版本 pid={pid}，由旧版按更新交接接管原 dsh（不是更新成功）"
        )),
        Err(err) => SuperviseOutcome::Failed(format!(
            "{reason}；旧安装已恢复，但启动恢复的旧版本失败（不循环重试、保留回滚结果与诊断）：{err}"
        )),
    }
}

fn rollback_and_relaunch_after_health_failure(
    config_path: &Path,
    transaction_dir: &Path,
    state: &tx::TransactionState,
    reason: &str,
    created_instance_stopped: bool,
) -> SuperviseOutcome {
    let phase = if created_instance_stopped {
        "监督者创建的新实例已确认结束"
    } else {
        "未创建受监看的新实例，无需终止或交接 dsh"
    };
    let _ = tx::append_supervisor_log(
        transaction_dir,
        &format!("{reason}；{phase}，开始从完整备份恢复旧版"),
    );
    match recovery::rollback_after_health_failure(config_path, transaction_dir) {
        Ok(receipt)
            if matches!(
                receipt.status,
                recovery::RecoveryStatus::RolledBack | recovery::RecoveryStatus::AlreadyTerminal
            ) =>
        {
            relaunch_recovered_old(config_path, transaction_dir, reason)
        }
        Ok(receipt) => SuperviseOutcome::Failed(format!(
            "{reason}；旧安装恢复未完成（status={:?}, phase={:?}）：{}；保留完整备份和诊断，不写成功也不启动旧版",
            receipt.status,
            receipt.phase.map(|phase| phase.as_str()),
            receipt.warnings.join("；")
        )),
        Err(err) => SuperviseOutcome::Failed(format!(
            "{reason}；事务 {} 的旧安装恢复失败（不写成功、不循环）：{err}",
            state.transaction_id
        )),
    }
}

/// 驱动事务从等待旧进程退出到切换、健康检查与提交。
fn supervise_transaction(
    transaction_dir: &Path,
    record: &tx::SupervisorRecord,
    observer: &dyn ProcessObserver,
) -> SuperviseOutcome {
    use tx::TransactionPhase;

    let mut baseline = tx::load_transaction(transaction_dir)
        .ok()
        .and_then(|view| view.state)
        .and_then(|state| observer.observe(state.launch_context.pid).ok());
    loop {
        if platform::supervisor_shutdown_requested() {
            return SuperviseOutcome::Shutdown;
        }
        if !transaction_dir.is_dir() {
            return SuperviseOutcome::Gone;
        }
        let view = match tx::load_transaction(transaction_dir) {
            Ok(view) => view,
            Err(err) => {
                let _ = tx::append_supervisor_log(
                    transaction_dir,
                    &format!("监督者读取事务状态失败：{err}"),
                );
                std::thread::sleep(IDLE_ROLL);
                continue;
            }
        };
        if view.is_unknown() {
            let _ = tx::append_supervisor_log(
                transaction_dir,
                "事务状态未知或日志损坏，监督者不推进切换或提交",
            );
            std::thread::sleep(IDLE_ROLL);
            continue;
        }
        let Some(state) = view.state else {
            std::thread::sleep(IDLE_ROLL);
            continue;
        };
        match state.phase {
            TransactionPhase::Created
            | TransactionPhase::Downloading
            | TransactionPhase::Verifying
            | TransactionPhase::Unpacked
            | TransactionPhase::HandoffPrepared => {
                std::thread::sleep(IDLE_ROLL);
            }
            TransactionPhase::CommitPending | TransactionPhase::Switching => {
                if !old_launcher_exited(state.launch_context.pid, &mut baseline, observer) {
                    std::thread::sleep(IDLE_ROLL);
                    continue;
                }
                let config_path = match absolute_config_path(&state.launch_context.config_path) {
                    Ok(path) => path,
                    Err(err) => return SuperviseOutcome::Failed(err),
                };
                match switch::switch_managed_install(&config_path, transaction_dir) {
                    Ok(outcome) => {
                        let _ = tx::append_supervisor_log(
                            transaction_dir,
                            &format!(
                                "受管文件切换完成：layout={:?} replaced={}",
                                outcome.layout,
                                outcome.replaced_targets.len()
                            ),
                        );
                    }
                    Err(err) if err.rolled_back() => {
                        let reason = format!(
                            "切换受管安装失败（stage={:?}）：{}；切换器已持久回滚旧安装",
                            err.stage, err.message
                        );
                        return relaunch_recovered_old(&config_path, transaction_dir, &reason);
                    }
                    Err(err) => {
                        return SuperviseOutcome::Failed(format!(
                            "切换受管安装失败（stage={:?} phase={:?}）：{}",
                            err.stage, err.phase, err.message
                        ));
                    }
                }
            }
            TransactionPhase::Switched => {
                match tx::advance_transaction_phase(
                    transaction_dir,
                    TransactionPhase::HealthChecking,
                    None,
                    None,
                    Some(record.clone()),
                ) {
                    Ok(_) => {
                        let _ = tx::append_supervisor_log(
                            transaction_dir,
                            "监督者进入首次启动健康检查阶段",
                        );
                    }
                    Err(err) => {
                        return SuperviseOutcome::Failed(format!(
                            "进入 health-checking 阶段失败：{err}"
                        ));
                    }
                }
            }
            TransactionPhase::HealthChecking => {
                return run_health_check_and_commit(transaction_dir, &state, record, observer);
            }
            TransactionPhase::Committed => {
                let _ = tx::append_supervisor_log(transaction_dir, "事务已提交成功，监督者结束");
                return SuperviseOutcome::Committed;
            }
            TransactionPhase::RollingBack => {
                std::thread::sleep(IDLE_ROLL);
            }
            TransactionPhase::Aborted | TransactionPhase::RollbackFailed => {
                return SuperviseOutcome::Failed(format!(
                    "事务已处于终态 {}",
                    state.phase.as_str()
                ));
            }
            TransactionPhase::RolledBackSwitchFailed | TransactionPhase::RolledBackHealthFailed => {
                // 正常路径在持久写回滚终态后、启动旧版前可能失去监督者。重启时
                // 检查唯一一次启动凭据：未尝试则补启动，已尝试则明确失败且不二启。
                let config_path = match absolute_config_path(&state.launch_context.config_path) {
                    Ok(path) => path,
                    Err(err) => return SuperviseOutcome::Failed(err),
                };
                let reason = format!("监督者重启时事务已完整回滚（{}）", state.phase.as_str());
                return relaunch_recovered_old(&config_path, transaction_dir, &reason);
            }
            TransactionPhase::Unknown => {
                std::thread::sleep(IDLE_ROLL);
            }
        }
    }
}

/// 健康检查到提交：启动受监看新实例、读取继承管道报告、固定预算轮询健康、先持久提交与备份索引，再通知新实例。
fn run_health_check_and_commit(
    transaction_dir: &Path,
    state: &tx::TransactionState,
    record: &tx::SupervisorRecord,
    observer: &dyn ProcessObserver,
) -> SuperviseOutcome {
    #[cfg(not(any(unix, windows)))]
    {
        // 尚未创建受监看的新实例，因此没有需要终止或交接的 dsh。不能把
        // "尚不支持健康报告" 留成新版已替换但事务停在 health-checking。
        // 由同一恢复路径逆序还原旧版并持久记录首启失败；Windows 的继承
        // 健康管道和 Job 生命周期联调仍由 CR-35 完成，这里不声称已支持。
        let _ = (record, observer);
        let reason = "当前平台尚未接入继承健康报告管道（Windows 由 CR-35 验证）";
        let config_path = match absolute_config_path(&state.launch_context.config_path) {
            Ok(path) => path,
            Err(err) => return SuperviseOutcome::Failed(err),
        };
        rollback_and_relaunch_after_health_failure(
            &config_path,
            transaction_dir,
            state,
            reason,
            false,
        )
    }
    #[cfg(any(unix, windows))]
    {
        use std::io::BufRead;
        use std::sync::mpsc;

        let _ = std::io::Write::flush(&mut std::io::stdout());
        let config_path = match absolute_config_path(&state.launch_context.config_path) {
            Ok(path) => path,
            Err(err) => return SuperviseOutcome::Failed(err),
        };
        let Some(relative_entrypoint) =
            delivery::entrypoint_for_platform(&state.launch_context.platform)
        else {
            return SuperviseOutcome::Failed(format!(
                "不支持的启动器平台：{}",
                state.launch_context.platform
            ));
        };
        let program = PathBuf::from(&state.install_root).join(relative_entrypoint);
        let deadline = Instant::now() + health::HEALTH_TIMEOUT;
        let (reader, writer) = match std::io::pipe() {
            Ok(pair) => pair,
            Err(err) => {
                return SuperviseOutcome::Failed(format!("创建继承健康报告管道失败：{err}"));
            }
        };
        #[cfg(unix)]
        let writer_handle = {
            use std::os::fd::AsRawFd;
            let writer_fd = writer.as_raw_fd();
            // SAFETY: 清除写端的 FD_CLOEXEC，让受监看子进程恰好继承这一个报告写端。
            let flags = unsafe { fcntl(writer_fd, F_SETFD, 0) };
            if flags < 0 {
                return SuperviseOutcome::Failed(format!(
                    "设置继承健康报告管道标志失败：{}",
                    std::io::Error::last_os_error()
                ));
            }
            writer_fd as health::HealthReportHandle
        };
        #[cfg(windows)]
        let writer_handle = {
            if let Err(err) = health::make_report_writer_inheritable(&writer) {
                return SuperviseOutcome::Failed(err);
            }
            use std::os::windows::io::AsRawHandle;
            writer.as_raw_handle() as usize as health::HealthReportHandle
        };
        let log = match tx::open_supervisor_log_append(transaction_dir) {
            Ok(file) => file,
            Err(err) => return SuperviseOutcome::Failed(err),
        };
        let log_err = match log.try_clone() {
            Ok(file) => file,
            Err(err) => return SuperviseOutcome::Failed(format!("克隆监督者日志句柄失败：{err}")),
        };
        let mut command = Command::new(&program);
        command
            .args(&state.launch_context.args)
            .env(health::INTERNAL_SUPERVISED_TX_ENV, &state.transaction_id)
            .env(health::INTERNAL_HEALTH_FD_ENV, writer_handle.to_string())
            .env_remove(INTERNAL_SUPERVISOR_ENV)
            .env_remove(INTERNAL_SUPERVISOR_ID_ENV)
            .env("DSH_LAUNCHER_CONFIG", &config_path)
            .stdin(Stdio::null())
            .stdout(Stdio::from(log))
            .stderr(Stdio::from(log_err));
        let mut child = match command.spawn() {
            Ok(child) => child,
            Err(err) => {
                let reason = format!("启动受监看新实例 {} 失败：{err}", program.display());
                // spawn 失败说明尚未创建任何受监看子进程：无需终止/交接 dsh，
                // 但必须走同一健康失败恢复路径回滚已切换的安装并启动旧版，不能停在半途。
                return rollback_and_relaunch_after_health_failure(
                    &config_path,
                    transaction_dir,
                    state,
                    &reason,
                    false,
                );
            }
        };
        let created_identity = match observer.observe(child.id()) {
            Ok(identity) => identity,
            Err(err) => {
                let detail = format!("无法读取受监看新实例 PID {} 的 OS 身份：{err}", child.id());
                if wait_child_exit_grace(&mut child, Duration::from_millis(200)).is_some() {
                    return rollback_and_relaunch_after_health_failure(
                        &config_path,
                        transaction_dir,
                        state,
                        &detail,
                        true,
                    );
                }
                return SuperviseOutcome::Failed(format!(
                    "{detail}；身份未确认，拒绝发送信号，也不回滚或启动旧版"
                ));
            }
        };
        drop(writer);
        let (report_tx, report_rx) = mpsc::channel::<Result<String, String>>();
        std::thread::spawn(move || {
            let mut reader = std::io::BufReader::new(reader);
            let mut line = String::new();
            let result = match reader.read_line(&mut line) {
                Ok(_) => Ok(line),
                Err(err) => Err(format!("读取受监看启动报告失败：{err}")),
            };
            let _ = report_tx.send(result);
        });
        let report_line = loop {
            if platform::supervisor_shutdown_requested() {
                if let Err(err) =
                    terminate_created_instance(&mut child, &created_identity, observer)
                {
                    return SuperviseOutcome::Failed(format!(
                        "收到退出请求，但无法确认结束新实例：{err}"
                    ));
                }
                return SuperviseOutcome::Shutdown;
            }
            match child.try_wait() {
                Ok(Some(status)) => {
                    let reason =
                        format!("新版首次启动在健康检查前退出（退出码 {:?}）", status.code());
                    return rollback_and_relaunch_after_health_failure(
                        &config_path,
                        transaction_dir,
                        state,
                        &reason,
                        true,
                    );
                }
                Ok(None) => {}
                Err(err) => {
                    let reason = format!("无法查询受管子进程状态：{err}");
                    if let Err(stop) =
                        terminate_created_instance(&mut child, &created_identity, observer)
                    {
                        return SuperviseOutcome::Failed(format!(
                            "{reason}；{stop}；不回滚或启动旧版"
                        ));
                    }
                    return rollback_and_relaunch_after_health_failure(
                        &config_path,
                        transaction_dir,
                        state,
                        &reason,
                        true,
                    );
                }
            }
            if Instant::now() >= deadline {
                let reason = "首次启动健康检查超时：等待受监看启动报告".to_string();
                if let Err(stop) =
                    terminate_created_instance(&mut child, &created_identity, observer)
                {
                    return SuperviseOutcome::Failed(format!("{reason}；{stop}；不回滚或启动旧版"));
                }
                return rollback_and_relaunch_after_health_failure(
                    &config_path,
                    transaction_dir,
                    state,
                    &reason,
                    true,
                );
            }
            match report_rx.recv_timeout(Duration::from_millis(50)) {
                Ok(Ok(line)) => {
                    if line.trim().is_empty()
                        && let Some(status) =
                            wait_child_exit_grace(&mut child, Duration::from_millis(200))
                    {
                        let reason =
                            format!("新版首次启动在健康检查前退出（退出码 {:?}）", status.code());
                        return rollback_and_relaunch_after_health_failure(
                            &config_path,
                            transaction_dir,
                            state,
                            &reason,
                            true,
                        );
                    }
                    break line;
                }
                Ok(Err(err)) => {
                    if let Err(stop) =
                        terminate_created_instance(&mut child, &created_identity, observer)
                    {
                        return SuperviseOutcome::Failed(format!(
                            "{err}；{stop}；不回滚或启动旧版"
                        ));
                    }
                    return rollback_and_relaunch_after_health_failure(
                        &config_path,
                        transaction_dir,
                        state,
                        &err,
                        true,
                    );
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    let reason = "受监看启动报告管道提前关闭".to_string();
                    if let Err(stop) =
                        terminate_created_instance(&mut child, &created_identity, observer)
                    {
                        return SuperviseOutcome::Failed(format!(
                            "{reason}；{stop}；不回滚或启动旧版"
                        ));
                    }
                    return rollback_and_relaunch_after_health_failure(
                        &config_path,
                        transaction_dir,
                        state,
                        &reason,
                        true,
                    );
                }
            }
        };
        let report = match health::SupervisedReport::parse_line(&report_line) {
            Ok(report) => report,
            Err(err) => {
                if let Err(stop) =
                    terminate_created_instance(&mut child, &created_identity, observer)
                {
                    return SuperviseOutcome::Failed(format!("{err}；{stop}；不回滚或启动旧版"));
                }
                return rollback_and_relaunch_after_health_failure(
                    &config_path,
                    transaction_dir,
                    state,
                    &err,
                    true,
                );
            }
        };
        let child_pid = child.id();
        if report.pid != child_pid {
            let reason = format!(
                "受监看启动报告 PID {} 与刚创建实例 PID {child_pid} 不符",
                report.pid
            );
            if let Err(stop) = terminate_created_instance(&mut child, &created_identity, observer) {
                return SuperviseOutcome::Failed(format!("{reason}；{stop}；不回滚或启动旧版"));
            }
            return rollback_and_relaunch_after_health_failure(
                &config_path,
                transaction_dir,
                state,
                &reason,
                true,
            );
        }
        if report.transaction_id != state.transaction_id {
            let reason = format!(
                "受监看启动报告事务编号 {} 与当前事务不符",
                report.transaction_id
            );
            if let Err(stop) = terminate_created_instance(&mut child, &created_identity, observer) {
                return SuperviseOutcome::Failed(format!("{reason}；{stop}；不回滚或启动旧版"));
            }
            return rollback_and_relaunch_after_health_failure(
                &config_path,
                transaction_dir,
                state,
                &reason,
                true,
            );
        }
        let _ = tx::append_supervisor_log(
            transaction_dir,
            &format!(
                "受监看新实例已启动：pid={child_pid} port={} instanceId={}",
                report.port, report.instance_id
            ),
        );
        let expected = health::HealthExpectation {
            target_version: state.version.clone(),
            transaction_id: state.transaction_id.clone(),
            pid: child_pid,
        };
        let verified = match health::wait_for_healthy(
            &mut child,
            &expected,
            &report.challenge,
            report.port,
            deadline,
            observer,
            health::HEALTH_POLL_INTERVAL,
        ) {
            Ok(verified) => verified,
            Err(err) => {
                let _ = tx::append_supervisor_log(transaction_dir, &format!("{err}"));
                if let Err(stop) =
                    terminate_created_instance(&mut child, &created_identity, observer)
                {
                    return SuperviseOutcome::Failed(format!("{err}；{stop}；不回滚或启动旧版"));
                }
                return rollback_and_relaunch_after_health_failure(
                    &config_path,
                    transaction_dir,
                    state,
                    &format!("{err}"),
                    true,
                );
            }
        };
        let _ = tx::append_supervisor_log(
            transaction_dir,
            &format!(
                "首次启动健康检查通过：version={} transactionId={} instanceId={} pid={}",
                verified.version, verified.transaction_id, verified.instance_id, verified.pid
            ),
        );
        let result = tx::TransactionResult {
            outcome: tx::TransactionOutcome::Success,
            message: "首次启动健康检查通过，更新已提交".to_string(),
            at: timefmt::now_rfc3339(),
        };
        if let Err(err) = tx::advance_transaction_phase(
            transaction_dir,
            tx::TransactionPhase::Committed,
            None,
            Some(result),
            Some(record.clone()),
        ) {
            let reason = format!("持久提交事务成功状态失败：{err}");
            match terminate_created_instance(&mut child, &created_identity, observer) {
                Ok(()) => {
                    return SuperviseOutcome::Failed(format!(
                        "{reason}；已确认结束受监看新实例；提交状态未确认，不执行回滚或启动旧版"
                    ));
                }
                Err(stop) => {
                    return SuperviseOutcome::Failed(format!("{reason}；{stop}；不回滚或启动旧版"));
                }
            }
        }
        let _ = tx::append_supervisor_log(transaction_dir, "事务已持久提交为 committed/success");
        match backup::promote_successful_backup(&config_path, transaction_dir) {
            Ok(outcome) => {
                let _ = tx::append_supervisor_log(
                    transaction_dir,
                    &format!(
                        "上一版备份索引轮换完成：transactionId={} alreadyPromoted={}",
                        outcome.record().source_transaction_id,
                        outcome.is_already_promoted()
                    ),
                );
            }
            Err(err) => {
                let _ = tx::append_supervisor_log(
                    transaction_dir,
                    &format!("提交成功后轮换上一版备份索引失败（旧备份保持不变）：{err}"),
                );
            }
        }
        match health::request_supervised_commit(report.port, &report.challenge) {
            Ok(()) => {
                let _ = tx::append_supervisor_log(transaction_dir, "已通知新实例结束受监看启动");
            }
            Err(err) => {
                let _ = tx::append_supervisor_log(
                    transaction_dir,
                    &format!("通知新实例结束受监看启动失败：{err}"),
                );
            }
        }
        SuperviseOutcome::Committed
    }
}

fn fail_supervisor(
    transaction_dir: &Path,
    lock: tx::TransactionLock,
    tx_id: &str,
    context: &str,
    detail: &str,
) {
    let _ = tx::append_supervisor_log(transaction_dir, &format!("{context}：{detail}"));
    let mut state = tx::SupervisorState::initial(tx_id, &timefmt::now_rfc3339());
    state.status = tx::SupervisorStatus::Failed;
    state.detail = format!("{context}：{detail}");
    if let Ok(Some(mut existing)) = tx::load_supervisor_state(transaction_dir) {
        existing.status = tx::SupervisorStatus::Failed;
        existing.updated_at = timefmt::now_rfc3339();
        existing.detail = format!("{context}：{detail}");
        // Failed 必须带监督者身份（validate 要求），若启动早期还没有身份则保持无身份的
        // Starting/Failed 由上层按 supervisor.json 缺失/Failed 判失败；此处若缺身份则
        // 只在日志留记录，状态写 Failed 会被 validate 拒绝，因此回退为仅写日志。
        if existing.supervisor.is_some() {
            let _ = tx::save_supervisor_state(transaction_dir, &existing);
        }
    }
    let _ = lock.release();
}

/// 把当前可执行文件复制到事务目录并核验 SHA-256 与 Unix 可执行权限。
/// 采用临时文件 + fsync + rename，目标已存在时覆盖。
pub fn copy_supervisor_executable(
    source: &Path,
    transaction_dir: &Path,
) -> Result<PathBuf, String> {
    let destination = transaction_dir.join(SUPERVISOR_EXECUTABLE_FILE);
    let bytes = fs::read(source)
        .map_err(|err| format!("读取当前可执行文件 {} 失败：{err}", source.display()))?;
    if bytes.is_empty() {
        return Err(format!("当前可执行文件 {} 为空", source.display()));
    }
    let digest = sha256_hex(&bytes);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let tmp = transaction_dir.join(format!(
        ".supervisor-bin.{}.{}.tmp",
        std::process::id(),
        nanos
    ));
    {
        use std::io::Write;
        let mut options = fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o700);
        }
        let mut file = options
            .open(&tmp)
            .map_err(|err| format!("创建监督者复制件临时文件 {} 失败：{err}", tmp.display()))?;
        file.write_all(&bytes)
            .map_err(|err| format!("写监督者复制件失败：{err}"))?;
        file.sync_all()
            .map_err(|err| format!("同步监督者复制件失败：{err}"))?;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&tmp, fs::Permissions::from_mode(0o755))
            .map_err(|err| format!("设置监督者复制件权限失败：{err}"))?;
    }
    if let Err(err) = fs::rename(&tmp, &destination) {
        let _ = fs::remove_file(&tmp);
        return Err(format!(
            "落盘监督者复制件 {} 失败：{err}",
            destination.display()
        ));
    }
    let copied = fs::read(&destination)
        .map_err(|err| format!("回读监督者复制件 {} 失败：{err}", destination.display()))?;
    if copied.len() != bytes.len() || sha256_hex(&copied) != digest {
        let _ = fs::remove_file(&destination);
        return Err("监督者复制件与源可执行文件字节/摘要不一致".to_string());
    }
    Ok(destination)
}

fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// 由旧启动器调用：复制当前可执行文件到事务目录（供监督者自核验），返回复制件路径。
pub fn prepare_supervisor_executable(transaction_dir: &Path) -> Result<PathBuf, String> {
    let current =
        std::env::current_exe().map_err(|err| format!("读取当前可执行文件路径失败：{err}"))?;
    copy_supervisor_executable(&current, transaction_dir)
}

/// 构造拉起监督者的命令（环境设置、参数、stdout/stderr 重定向到 supervisor.log）。
/// 供测试替换 `current_exe` 与解释器。
pub fn build_supervisor_command(
    program: &Path,
    transaction_dir: &Path,
    supervisor_id: &str,
) -> Result<Command, String> {
    if !transaction_dir.is_dir() {
        return Err(format!("事务目录不存在：{}", transaction_dir.display()));
    }
    let log = tx::open_supervisor_log_append(transaction_dir)?;
    let log_err = log
        .try_clone()
        .map_err(|err| format!("克隆监督者日志句柄失败：{err}"))?;
    let mut cmd = Command::new(program);
    cmd.env(INTERNAL_SUPERVISOR_ENV, transaction_dir.as_os_str());
    cmd.env(INTERNAL_SUPERVISOR_ID_ENV, supervisor_id);
    cmd.stdin(Stdio::null());
    cmd.stdout(Stdio::from(log));
    cmd.stderr(Stdio::from(log_err));
    Ok(cmd)
}

/// 由旧启动器调用：以脱离方式拉起监督者进程（不等待、不 join、不 kill）。
/// 返回 `{pid, supervisor_id}`；调用方随后用 `wait_for_supervisor_running` 确认就绪。
pub fn spawn_supervisor(transaction_dir: &Path) -> Result<SupervisorSpawn, String> {
    let current =
        std::env::current_exe().map_err(|err| format!("读取当前可执行文件路径失败：{err}"))?;
    spawn_supervisor_from(&current, transaction_dir)
}

/// 以指定可执行文件拉起监督者（测试注入路径）。
pub fn spawn_supervisor_from(
    program: &Path,
    transaction_dir: &Path,
) -> Result<SupervisorSpawn, String> {
    let supervisor_id = tx::new_supervisor_id();
    let mut cmd = build_supervisor_command(program, transaction_dir, &supervisor_id)?;
    let child = platform::spawn_detached_supervisor(&mut cmd)
        .map_err(|err| format!("启动监督者进程失败：{err}"))?;
    let pid = child.id();
    Ok(SupervisorSpawn {
        pid,
        supervisor_id,
        child,
    })
}

/// 轮询等待监督者取得锁并报告 running。
pub fn wait_for_supervisor_running(
    transaction_dir: &Path,
    timeout: Duration,
) -> Result<tx::SupervisorRecord, String> {
    let deadline = Instant::now() + timeout;
    let mut last = String::from("尚未观察到 supervisor.json");
    loop {
        match tx::load_supervisor_state(transaction_dir) {
            Ok(Some(state)) => {
                last = format!("status={} detail={}", state.status.as_str(), state.detail);
                if state.status == tx::SupervisorStatus::Running
                    && let Some(record) = state.supervisor
                {
                    return Ok(record);
                }
                if state.status == tx::SupervisorStatus::Failed {
                    return Err(format!("监督者报告失败：{}", state.detail));
                }
            }
            Ok(None) => {}
            Err(err) => {
                last = err;
            }
        }
        if Instant::now() >= deadline {
            return Err(format!("等待监督者就绪超时：{last}"));
        }
        std::thread::sleep(POLL_INTERVAL);
    }
}

/// 内部监督者角色是否由环境变量触发。
pub fn is_internal_supervisor_invocation() -> bool {
    internal_supervisor_dir_from_env().is_some()
}

/// CR-30：确认监督者已经持锁驻留（commit ack）。
/// 不只相信 `supervisor.json` 的 Running：必须同时独立核验进程身份，并且事务 OS 独占锁
/// 确由同一个 `supervisorId`/PID 持有且持有者记录核验为 Verified。任一时刻不满足即未确认，
/// 调用方不得据此发布不可取消的提交态。
pub fn wait_for_supervisor_commit_ack(
    transaction_dir: &Path,
    timeout: Duration,
) -> Result<tx::SupervisorRecord, String> {
    let deadline = Instant::now() + timeout;
    let mut last = String::from("尚未观察到监督者 running 记录");
    loop {
        match check_supervisor_commit_ack(transaction_dir) {
            Ok(Some(record)) => return Ok(record),
            Ok(None) => {}
            Err(err) => {
                // 已确认失败的终态立即返回；其余不一致保留为 last，在预算内继续观察，
                // 超时仍不满足则仍是失败（绝不把不完整证据当作 ack）。
                if err.starts_with("监督者在确认持锁前已结束") {
                    return Err(err);
                }
                last = err;
            }
        }
        if Instant::now() >= deadline {
            return Err(format!("等待监督者确认持锁超时：{last}"));
        }
        std::thread::sleep(POLL_INTERVAL);
    }
}

fn check_supervisor_commit_ack(
    transaction_dir: &Path,
) -> Result<Option<tx::SupervisorRecord>, String> {
    let Some(state) = tx::load_supervisor_state(transaction_dir)? else {
        return Ok(None);
    };
    match state.status {
        tx::SupervisorStatus::Running => {}
        tx::SupervisorStatus::Failed => {
            return Err(format!("监督者报告失败：{}", state.detail));
        }
        tx::SupervisorStatus::Exited => {
            return Err(format!("监督者在确认持锁前已结束：{}", state.detail));
        }
        tx::SupervisorStatus::NotStarted | tx::SupervisorStatus::Starting => return Ok(None),
    }
    let record = state
        .supervisor
        .as_ref()
        .ok_or_else(|| "监督者 running 记录缺少身份".to_string())?;
    record.validate()?;
    if record.transaction_id != state.transaction_id {
        return Err("supervisor.json 的监督者与事务归属不一致".to_string());
    }
    match tx::verify_supervisor_record(record, &SystemObserver) {
        tx::IdentityVerification::Verified => {}
        other => return Err(format!("监督者进程身份尚未核验通过：{other:?}")),
    }
    let lock = tx::inspect_transaction_lock(transaction_dir, &SystemObserver)?;
    if !lock.held {
        return Ok(None);
    }
    let holder = lock
        .record
        .as_ref()
        .ok_or_else(|| "事务锁被占用但没有可读的持有者记录".to_string())?;
    holder.validate()?;
    if holder.role != tx::TransactionLockRole::Supervisor {
        return Err(format!(
            "事务锁并非由监督者持有：role={}",
            holder.role.as_str()
        ));
    }
    if holder.supervisor_id.as_deref() != Some(record.supervisor_id.as_str())
        || holder.pid != record.pid
        || holder.transaction_id != record.transaction_id
    {
        return Err("事务锁持有者与已核验的监督者记录不一致".to_string());
    }
    if lock.verification != tx::LockHolderVerification::Verified {
        return Err(format!(
            "事务锁持有者身份尚未核验通过：{:?}",
            lock.verification
        ));
    }
    Ok(Some(record.clone()))
}

/// 读取原始环境变量值（可能不是合法路径；供诊断/测试）。
pub fn raw_supervisor_env() -> Option<OsString> {
    std::env::var_os(INTERNAL_SUPERVISOR_ENV)
}

/// 共享的进程观察器别名（便于测试注入）。
pub type SharedObserver = Arc<dyn ProcessObserver + Send + Sync>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha256_hex_is_lowercase_64_chars() {
        let digest = sha256_hex(b"abc");
        assert_eq!(
            digest,
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }
}
