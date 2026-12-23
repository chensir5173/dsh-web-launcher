//! 进程管理、状态、日志广播与 URL 解析（核心运行时）。

use crate::args::{CREATE_NO_WINDOW, command_preview, launch_spec, parse_version_output};
use crate::config::{Config, normalize, save_config, validate};
use crate::logbuf::{LogBuffer, LogLine, strip_ansi};
use crate::timefmt::now_rfc3339;
use crate::upgrade::VersionsResponse;
use serde::{Deserialize, Serialize};
use std::io::{BufRead, BufReader, Read};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::broadcast;

#[cfg(windows)]
mod winjob {
    use std::ffi::c_void;
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
        SetInformationJobObject, TerminateJobObject,
    };
    use windows_sys::Win32::System::Threading::{
        OpenProcess, PROCESS_SET_QUOTA, PROCESS_TERMINATE,
    };

    /// 拥有所有权的 Job Object 句柄；Drop 时关闭句柄，因 KILL_ON_JOB_CLOSE 会杀掉作业内剩余进程。
    pub struct JobHandle(HANDLE);

    // HANDLE 是裸指针，这里明确保证跨线程共享安全（仅通过 Win32 原子 API 使用）。
    unsafe impl Send for JobHandle {}
    unsafe impl Sync for JobHandle {}

    impl Drop for JobHandle {
        fn drop(&mut self) {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }

    impl JobHandle {
        /// 终止 Job 内的全部进程（cmd 及其派生的 node 等）。
        pub fn kill(&self) {
            unsafe {
                let _ = TerminateJobObject(self.0, 1);
            }
        }
    }

    /// 新建 kill-on-close 的 Job Object。
    pub fn create_job() -> Option<JobHandle> {
        unsafe {
            let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
            if job.is_null() {
                return None;
            }
            let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
            info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            let ok = SetInformationJobObject(
                job,
                JobObjectExtendedLimitInformation,
                &info as *const _ as *const c_void,
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            );
            if ok == 0 {
                let _ = CloseHandle(job);
                return None;
            }
            Some(JobHandle(job))
        }
    }

    /// 把指定 pid 加入 Job；必须在 spawn 后尽快调用，之后由该进程派生的子进程会自动继承 Job。
    pub fn assign_pid(job: &JobHandle, pid: u32) -> bool {
        unsafe {
            let h = OpenProcess(PROCESS_SET_QUOTA | PROCESS_TERMINATE, 0, pid);
            if h.is_null() {
                return false;
            }
            let ok = AssignProcessToJobObject(job.0, h);
            let _ = CloseHandle(h);
            ok != 0
        }
    }
}

/// 运行状态（JSON 小写）。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RunState {
    Stopped,
    Starting,
    Running,
    Stopping,
    Error,
}

impl RunState {
    pub fn as_str(&self) -> &'static str {
        match self {
            RunState::Stopped => "stopped",
            RunState::Starting => "starting",
            RunState::Running => "running",
            RunState::Stopping => "stopping",
            RunState::Error => "error",
        }
    }
}

/// 升级状态。
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct UpgradeStatus {
    pub running: bool,
    pub target: Option<String>,
    pub phase: String,
    pub message: Option<String>,
    pub finished_at: Option<String>,
}

impl Default for UpgradeStatus {
    fn default() -> Self {
        Self {
            running: false,
            target: None,
            phase: "idle".to_string(),
            message: None,
            finished_at: None,
        }
    }
}

/// GET /api/status 的返回结构。
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Status {
    pub state: RunState,
    pub pid: Option<u32>,
    pub url: Option<String>,
    pub started_at: Option<String>,
    pub exit_code: Option<i32>,
    pub error: Option<String>,
    pub version: Option<String>,
    pub profile: String,
    pub config: Config,
    pub upgrading: bool,
    pub upgrade: UpgradeStatus,
    pub api_port: u16,
}

/// 广播事件（SSE 事件名：status / log / upgrade）。
#[derive(Clone, Debug)]
pub enum AppEvent {
    Status(Status),
    Log(LogLine),
    Upgrade(UpgradeStatus),
}

/// 业务错误（HTTP status code + 中文信息）。
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct StartError {
    pub code: u16,
    pub message: String,
}

impl StartError {
    pub fn new(code: u16, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

/// 进程内部状态。
#[derive(Clone, Debug)]
pub struct ProcessInfo {
    pub state: RunState,
    pub pid: Option<u32>,
    pub url: Option<String>,
    pub started_at: Option<String>,
    pub exit_code: Option<i32>,
    pub error: Option<String>,
    pub stop_requested: bool,
}

impl Default for ProcessInfo {
    fn default() -> Self {
        Self {
            state: RunState::Stopped,
            pid: None,
            url: None,
            started_at: None,
            exit_code: None,
            error: None,
            stop_requested: false,
        }
    }
}

/// 全局共享运行时（axum State 与后台线程共享）。
pub struct Inner {
    pub config_path: PathBuf,
    pub config: Mutex<Config>,
    pub logs: Mutex<LogBuffer>,
    pub events: broadcast::Sender<AppEvent>,
    pub proc_info: Mutex<ProcessInfo>,
    pub version: Mutex<Option<String>>,
    pub upgrade: Mutex<UpgradeStatus>,
    pub versions_cache: Mutex<Option<(u64, VersionsResponse)>>,
    pub api_port: u16,
    /// 外部 web/dist 覆盖目录；Some 且含 index.html 时优先于编译期内嵌前端。
    pub web_dist: Option<PathBuf>,
    /// 当前 dsh 进程树所在的 Windows Job Object（停止/退出时终止整棵树）。
    #[cfg(windows)]
    pub job: Mutex<Option<winjob::JobHandle>>,
}

impl Inner {
    pub fn new(
        config_path: PathBuf,
        config: Config,
        api_port: u16,
        web_dist: Option<PathBuf>,
    ) -> Arc<Self> {
        let (events, _) = broadcast::channel(2048);
        let capacity = config.log_buffer_size;
        Arc::new(Self {
            config_path,
            config: Mutex::new(config),
            logs: Mutex::new(LogBuffer::new(capacity)),
            events,
            proc_info: Mutex::new(ProcessInfo::default()),
            version: Mutex::new(None),
            upgrade: Mutex::new(UpgradeStatus::default()),
            versions_cache: Mutex::new(None),
            api_port,
            web_dist,
            #[cfg(windows)]
            job: Mutex::new(None),
        })
    }

    /// 当前配置快照。
    pub fn current_config(&self) -> Config {
        self.config.lock().unwrap().clone()
    }

    /// 当前状态快照（每次加锁单独获取，不嵌套加锁）。
    pub fn status(&self) -> Status {
        let info = self.proc_info.lock().unwrap().clone();
        let cfg = self.config.lock().unwrap().clone();
        let version = self.version.lock().unwrap().clone();
        let upgrade = self.upgrade.lock().unwrap().clone();
        Status {
            state: info.state,
            pid: info.pid,
            url: info.url,
            started_at: info.started_at,
            exit_code: info.exit_code,
            error: info.error,
            version,
            profile: cfg.profile.clone(),
            config: cfg,
            upgrading: upgrade.running,
            upgrade,
            api_port: self.api_port,
        }
    }

    /// 当前配置生成的命令预览。
    pub fn config_preview(&self) -> crate::args::CommandPreview {
        command_preview(&self.current_config())
    }

    /// 追加一条日志并广播 log 事件。
    pub fn add_log(&self, stream: &str, text: impl Into<String>) -> LogLine {
        let line = {
            let mut logs = self.logs.lock().unwrap();
            logs.push(now_rfc3339(), stream, text.into())
        };
        let _ = self.events.send(AppEvent::Log(line.clone()));
        line
    }

    /// 广播当前 status。
    pub fn broadcast_status(&self) {
        let status = self.status();
        let _ = self.events.send(AppEvent::Status(status));
    }

    /// 广播当前 upgrade 状态。
    pub fn broadcast_upgrade(&self) {
        let status = self.upgrade.lock().unwrap().clone();
        let _ = self.events.send(AppEvent::Upgrade(status));
    }

    pub fn upgrade_status(&self) -> UpgradeStatus {
        self.upgrade.lock().unwrap().clone()
    }

    /// PUT /api/config：规范化 → 校验 → 写盘 → 更新内存；运行中写系统日志提示需重启。
    pub fn update_config(&self, cfg: Config) -> Result<Config, StartError> {
        let cfg = normalize(cfg);
        validate(&cfg).map_err(|m| StartError::new(400, m))?;
        save_config(&self.config_path, &cfg).map_err(|m| StartError::new(500, m))?;
        let was_running = {
            let info = self.proc_info.lock().unwrap();
            matches!(
                info.state,
                RunState::Starting | RunState::Running | RunState::Stopping
            )
        };
        {
            let mut current = self.config.lock().unwrap();
            *current = cfg.clone();
        }
        {
            let mut logs = self.logs.lock().unwrap();
            logs.set_capacity(cfg.log_buffer_size);
        }
        if was_running {
            self.add_log(
                "system",
                "配置已更新；正在运行的 dsh 需要重启后才会应用新配置",
            );
        }
        self.broadcast_status();
        Ok(cfg)
    }

    /// 启动 dsh。冲突/升级中返回 409，配置无效返回 400；spawn 失败返回 200（state=error）Status。
    pub fn start_process(self: &Arc<Self>) -> Result<Status, StartError> {
        let upgrade_guard = {
            let upgrade = self.upgrade.lock().unwrap();
            if upgrade.running {
                return Err(StartError::new(
                    409,
                    "dsh 升级进行中，暂不能启动 dsh，请等待升级完成",
                ));
            }
            upgrade
        };
        self.start_process_with_guard(Some(upgrade_guard))
    }

    /// 仅供升级任务在停止旧 dsh 后自动恢复/重启时调用。升级状态此时仍为 running，
    /// 对外 API/CLI 的 start/restart 继续被拦截，直到升级任务完成。
    pub(crate) fn start_process_for_upgrade(self: &Arc<Self>) -> Result<Status, StartError> {
        self.start_process_with_guard(None)
    }

    /// 可选 upgrade 守卫：对外启动时持有到 spawn 与状态提交完成，
    /// 防止升级在检查状态后、真正 spawn 前插入；必须早于日志/广播释放。
    fn start_process_with_guard(
        self: &Arc<Self>,
        upgrade_guard: Option<std::sync::MutexGuard<'_, UpgradeStatus>>,
    ) -> Result<Status, StartError> {
        let cfg = normalize(self.current_config());
        validate(&cfg).map_err(|m| StartError::new(400, m))?;
        let preview = command_preview(&cfg);
        let spec = launch_spec(&preview.program, &preview.args);

        let mut cmd = Command::new(&spec.program);
        crate::args::apply_std_launch(&mut cmd, &spec);
        cmd.stdin(Stdio::null());
        cmd.stdout(Stdio::piped());
        cmd.stderr(Stdio::piped());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }

        let mut info = self.proc_info.lock().unwrap();
        match info.state {
            RunState::Starting | RunState::Running => {
                return Err(StartError::new(409, "dsh 已经在运行"));
            }
            RunState::Stopping => {
                return Err(StartError::new(409, "dsh 正在停止中，请稍后再试"));
            }
            RunState::Stopped | RunState::Error => {}
        }

        match cmd.spawn() {
            Ok(mut child) => {
                let pid = child.id();
                // spawn 后立刻把 cmd 进程加入 Job Object；其随后派生的 node 等子进程自动继承 Job，
                // 停止时 TerminateJobObject 可一次性终止整棵进程树（不依赖受限环境下可能被拒的 taskkill）。
                #[cfg(windows)]
                {
                    if let Some(job) = winjob::create_job() {
                        if winjob::assign_pid(&job, pid) {
                            let mut slot = self.job.lock().unwrap();
                            if let Some(old) = slot.take() {
                                old.kill();
                            }
                            *slot = Some(job);
                        }
                    }
                }
                let stdout = child.stdout.take();
                let stderr = child.stderr.take();
                info.state = RunState::Starting;
                info.pid = Some(pid);
                info.url = None;
                info.started_at = Some(now_rfc3339());
                info.exit_code = None;
                info.error = None;
                info.stop_requested = false;
                drop(info);
                drop(upgrade_guard);

                self.add_log(
                    "system",
                    format!("正在启动 dsh（PID {}）：{}", pid, preview.command_line),
                );
                self.broadcast_status();

                let (read_done_tx, read_done_rx) = std::sync::mpsc::channel::<()>();
                let out_handle = stdout.map(|s| {
                    let inner = Arc::clone(self);
                    let tx = read_done_tx.clone();
                    std::thread::spawn(move || {
                        read_stream(inner, pid, s, "stdout");
                        let _ = tx.send(());
                    })
                });
                let err_handle = stderr.map(|s| {
                    let inner = Arc::clone(self);
                    let tx = read_done_tx.clone();
                    std::thread::spawn(move || {
                        read_stream(inner, pid, s, "stderr");
                        let _ = tx.send(());
                    })
                });
                let reader_count =
                    usize::from(out_handle.is_some()) + usize::from(err_handle.is_some());
                drop(read_done_tx);
                let inner_wait = Arc::clone(self);
                std::thread::spawn(move || {
                    let status = child.wait();
                    // child.wait() 返回后只给读线程最多 500ms 把尾部输出/URL 送达；
                    // 绝不无限 join 读线程：子进程树仍持有管道时（如 cmd 已死但 node 未退出）
                    // 读线程不会 EOF，若 join 会阻塞状态收敛导致 stop 超时。
                    let deadline = std::time::Instant::now() + Duration::from_millis(500);
                    for _ in 0..reader_count {
                        let rem = deadline.saturating_duration_since(std::time::Instant::now());
                        if rem.is_zero() || read_done_rx.recv_timeout(rem).is_err() {
                            break;
                        }
                    }
                    finish_process(&inner_wait, pid, status);
                    // 读线程句柄在此 drop（分离）；管道关闭后它们自然结束。
                    drop(out_handle);
                    drop(err_handle);
                });
                Ok(self.status())
            }
            Err(e) => {
                let msg = format!("无法启动 dsh（{}）：{}", preview.program, e);
                info.state = RunState::Error;
                info.pid = None;
                info.url = None;
                info.started_at = None;
                info.exit_code = None;
                info.error = Some(msg.clone());
                info.stop_requested = false;
                drop(info);
                drop(upgrade_guard);
                self.add_log("system", format!("启动失败：{}", msg));
                self.broadcast_status();
                Ok(self.status())
            }
        }
    }

    /// 停止 dsh：taskkill /PID <pid> /T /F，等待退出（最多 5s）。
    pub async fn stop_process(self: &Arc<Self>) -> Status {
        let pid = {
            let mut info = self.proc_info.lock().unwrap();
            match info.state {
                RunState::Starting | RunState::Running => {
                    info.state = RunState::Stopping;
                    info.stop_requested = true;
                    info.pid
                }
                RunState::Stopping => info.pid,
                RunState::Stopped | RunState::Error => {
                    // 必须先释放 proc_info 锁再调用 self.status()，否则会重入死锁。
                    drop(info);
                    return self.status();
                }
            }
        };
        self.broadcast_status();

        match pid {
            Some(pid) => {
                self.add_log("system", format!("正在停止 dsh（PID {}）…", pid));
                // 非 Windows 没有 Job Object：立即发送 SIGTERM 中断（含启动中的进程），
                // 不必等待 1.2s 的 Job 收敛窗口后才进入兜底 kill。
                #[cfg(not(windows))]
                {
                    kill_process_tree(pid).await;
                }
                // 1) 优先通过 Job Object 终止整棵进程树（cmd + node 等）；关闭句柄后 KILL_ON_JOB_CLOSE 兜底。
                #[cfg(windows)]
                {
                    let job = self.job.lock().unwrap().take();
                    if let Some(job) = job {
                        job.kill();
                        drop(job);
                    }
                }
                let overall_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
                // 2) 等待 wait 线程收敛（finish_process 不被读线程 join 阻塞，正常在几十毫秒内完成）。
                let first_deadline = tokio::time::Instant::now() + Duration::from_millis(1200);
                loop {
                    {
                        let info = self.proc_info.lock().unwrap();
                        if info.pid != Some(pid) {
                            break;
                        }
                    }
                    if tokio::time::Instant::now() >= first_deadline {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                // 3) Job Object 未覆盖（分配失败或非 Windows）时退回 taskkill + 快速兜底（各自限时）。
                let still_alive = { self.proc_info.lock().unwrap().pid == Some(pid) };
                if still_alive {
                    kill_process_tree(pid).await;
                }
                loop {
                    {
                        let info = self.proc_info.lock().unwrap();
                        if info.pid != Some(pid) {
                            break;
                        }
                    }
                    if tokio::time::Instant::now() >= overall_deadline {
                        let mut info = self.proc_info.lock().unwrap();
                        if info.pid == Some(pid) {
                            info.pid = None;
                            info.url = None;
                            info.started_at = None;
                            info.state = RunState::Error;
                            info.error = Some("停止 dsh 超时（进程可能仍在运行）".to_string());
                            info.stop_requested = false;
                            drop(info);
                            #[cfg(windows)]
                            {
                                let _ = self.job.lock().unwrap().take();
                            }
                            self.add_log("system", "停止 dsh 超时（进程可能仍在运行）");
                            self.broadcast_status();
                        }
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(25)).await;
                }
            }
            None => {
                let mut info = self.proc_info.lock().unwrap();
                if info.state == RunState::Stopping {
                    info.state = RunState::Stopped;
                    info.stop_requested = false;
                }
                drop(info);
                self.broadcast_status();
            }
        }
        self.status()
    }

    /// 重启：先停后启；升级进行中直接拒绝，避免误停正在升级的 dsh。
    pub async fn restart_process(self: &Arc<Self>) -> Result<Status, StartError> {
        if self.upgrade.lock().unwrap().running {
            return Err(StartError::new(
                409,
                "dsh 升级进行中，暂不能重启 dsh，请等待升级完成",
            ));
        }
        let _ = self.stop_process().await;
        self.start_process()
    }

    /// 异步刷新 dsh 版本（dsh --version），失败置 null。
    pub async fn refresh_version(self: &Arc<Self>) {
        let cfg = normalize(self.current_config());
        let preview = command_preview(&cfg);
        let args = vec!["--version".to_string()];
        let version = match crate::runner::run_capture(
            &preview.program,
            &args,
            Duration::from_secs(10),
        )
        .await
        {
            Ok(out) if out.success => {
                parse_version_output(&out.stdout).or_else(|| parse_version_output(&out.stderr))
            }
            _ => None,
        };
        {
            let mut v = self.version.lock().unwrap();
            *v = version;
        }
        self.broadcast_status();
    }
}

/// 读取子进程输出流（按行），去 ANSI 后逐行处理。
fn read_stream(inner: Arc<Inner>, pid: u32, stream: impl Read, name: &'static str) {
    let mut reader = BufReader::new(stream);
    let mut buf: Vec<u8> = Vec::new();
    loop {
        buf.clear();
        match reader.read_until(b'\n', &mut buf) {
            Ok(0) => break,
            Ok(_) => {
                let raw = String::from_utf8_lossy(&buf);
                let no_eol = raw.trim_end_matches(['\r', '\n']);
                let cleaned = strip_ansi(no_eol);
                let text = cleaned.trim_end().to_string();
                if text.is_empty() {
                    continue;
                }
                inner.add_log(name, text.clone());
                if let Some(url) = extract_url(&text) {
                    update_url(&inner, pid, url);
                }
            }
            Err(_) => break,
        }
    }
}

/// 从一行输出中解析 DSH Web URL（`dsh web:\s*(https?://\S+)`，去尾随标点）。
pub fn extract_url(line: &str) -> Option<String> {
    let cleaned = strip_ansi(line);
    let marker = "dsh web:";
    let idx = cleaned.find(marker)?;
    let rest = cleaned[idx + marker.len()..].trim_start();
    if !(rest.starts_with("http://") || rest.starts_with("https://")) {
        return None;
    }
    let token: String = rest.chars().take_while(|c| !c.is_whitespace()).collect();
    let url = token.trim_end_matches(|c: char| {
        matches!(
            c,
            '.' | ','
                | ';'
                | ':'
                | '!'
                | '?'
                | ')'
                | ']'
                | '}'
                | '>'
                | '"'
                | '\''
                | '。'
                | '，'
                | '；'
                | '：'
                | '！'
                | '？'
                | '）'
                | '】'
                | '》'
                | '」'
                | '』'
        )
    });
    if url.starts_with("http://") && url.len() > "http://".len() {
        return Some(url.to_string());
    }
    if url.starts_with("https://") && url.len() > "https://".len() {
        return Some(url.to_string());
    }
    None
}

/// 检测到 URL 后更新状态为 running 并广播。
fn update_url(inner: &Arc<Inner>, pid: u32, url: String) {
    let changed = {
        let mut info = inner.proc_info.lock().unwrap();
        if info.pid != Some(pid) {
            return;
        }
        if info.state != RunState::Starting && info.state != RunState::Running {
            return;
        }
        let changed = info.state != RunState::Running || info.url.as_deref() != Some(url.as_str());
        info.url = Some(url.clone());
        info.state = RunState::Running;
        info.error = None;
        changed
    };
    if changed {
        inner.add_log("system", format!("dsh 已就绪：{}", url));
        inner.broadcast_status();
    }
}

/// 子进程退出后的状态收敛。
fn finish_process(
    inner: &Arc<Inner>,
    pid: u32,
    exit_status: std::io::Result<std::process::ExitStatus>,
) {
    let code = match &exit_status {
        Ok(s) => s.code(),
        Err(_) => None,
    };
    let message;
    {
        let mut info = inner.proc_info.lock().unwrap();
        if info.pid != Some(pid) {
            return;
        }
        let stopped_by_user = info.stop_requested;
        let had_url = info.url.is_some();
        info.pid = None;
        info.url = None;
        info.started_at = None;
        info.exit_code = code;
        info.stop_requested = false;
        if stopped_by_user {
            info.state = RunState::Stopped;
            info.error = None;
            message = format!(
                "dsh 已停止（退出码 {}）",
                code.map(|c| c.to_string())
                    .unwrap_or_else(|| "未知".to_string())
            );
        } else {
            info.state = RunState::Error;
            let msg = match (code, had_url) {
                (Some(c), true) => format!("dsh 进程已退出（退出码 {}）", c),
                (Some(c), false) => {
                    format!("dsh 进程意外退出（退出码 {}），未输出 DSH Web URL", c)
                }
                (None, true) => "dsh 进程被终止".to_string(),
                (None, false) => "dsh 进程意外终止，未输出 DSH Web URL".to_string(),
            };
            info.error = Some(msg.clone());
            message = msg;
        }
    }
    // 进程已退出：关闭并丢弃其 Job Object（KILL_ON_JOB_CLOSE 顺带清理可能遗留的子孙进程）。
    #[cfg(windows)]
    {
        let job = inner.job.lock().unwrap().take();
        if let Some(job) = job {
            job.kill();
            drop(job);
        }
    }
    inner.add_log("system", message);
    inner.broadcast_status();
}

/// Windows 下 taskkill /PID <pid> /T /F 结束进程树；非 Windows 用 kill。
async fn kill_process_tree(pid: u32) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let mut cmd = tokio::process::Command::new("taskkill");
        cmd.args(["/PID", &pid.to_string(), "/T", "/F"]);
        cmd.stdin(Stdio::null());
        cmd.stdout(Stdio::piped());
        cmd.stderr(Stdio::piped());
        cmd.as_std_mut().creation_flags(CREATE_NO_WINDOW);
        // 限时 1.2s：taskkill 在受限环境里可能 Access denied 且退出码仍为 0，需检查输出文本。
        let killed = match tokio::time::timeout(Duration::from_millis(1200), cmd.output()).await {
            Ok(Ok(out)) => {
                let text = format!(
                    "{}\n{}",
                    String::from_utf8_lossy(&out.stdout),
                    String::from_utf8_lossy(&out.stderr)
                );
                let upper = text.to_uppercase();
                out.status.success()
                    && !(upper.contains("ACCESS DENIED")
                        || upper.contains("ERROR:")
                        || text.contains("拒绝访问")
                        || text.contains("错误:"))
            }
            _ => false,
        };
        if !killed {
            // 快速兜底：PowerShell 结束根进程（限时 1.2s；常规进程树已由 Job Object 覆盖）。
            let mut ps = tokio::process::Command::new("powershell");
            ps.args([
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                &format!(
                    "Stop-Process -Id {} -Force -ErrorAction SilentlyContinue",
                    pid
                ),
            ]);
            ps.stdin(Stdio::null());
            ps.stdout(Stdio::null());
            ps.stderr(Stdio::null());
            ps.as_std_mut().creation_flags(CREATE_NO_WINDOW);
            let _ = tokio::time::timeout(Duration::from_millis(1200), ps.status()).await;
        }
    }
    #[cfg(not(windows))]
    {
        let mut cmd = tokio::process::Command::new("kill");
        cmd.args(["-TERM", &pid.to_string()]);
        cmd.stdin(Stdio::null());
        cmd.stdout(Stdio::null());
        cmd.stderr(Stdio::null());
        let _ = tokio::time::timeout(Duration::from_secs(5), cmd.status()).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extract_url_plain_and_with_ansi() {
        assert_eq!(
            extract_url("dsh web: http://127.0.0.1:54321/?token=abc"),
            Some("http://127.0.0.1:54321/?token=abc".to_string())
        );
        assert_eq!(
            extract_url("\x1b[32mdsh web:\x1b[0m https://example.com/x?y=1"),
            Some("https://example.com/x?y=1".to_string())
        );
        assert_eq!(
            extract_url("some prefix dsh web: https://a.b/c"),
            Some("https://a.b/c".to_string())
        );
    }

    #[test]
    fn extract_url_trims_trailing_punctuation() {
        assert_eq!(
            extract_url("dsh web: http://127.0.0.1:8080/."),
            Some("http://127.0.0.1:8080/".to_string())
        );
        assert_eq!(
            extract_url("dsh web: http://127.0.0.1:8080/,"),
            Some("http://127.0.0.1:8080/".to_string())
        );
        assert_eq!(
            extract_url("dsh web: http://127.0.0.1:8080/?token=abc）。"),
            Some("http://127.0.0.1:8080/?token=abc".to_string())
        );
        assert_eq!(
            extract_url("dsh web: http://127.0.0.1:8080/)"),
            Some("http://127.0.0.1:8080/".to_string())
        );
    }

    #[test]
    fn extract_url_rejects_non_urls() {
        assert_eq!(extract_url("dsh web: listening on 127.0.0.1"), None);
        assert_eq!(extract_url("hello world"), None);
        assert_eq!(extract_url("dsh web: ftp://x/y"), None);
        assert_eq!(extract_url("dsh web: http://"), None);
        assert_eq!(extract_url("dsh web:"), None);
    }

    #[test]
    fn run_state_serializes_lowercase() {
        assert_eq!(
            serde_json::to_string(&RunState::Stopped).unwrap(),
            "\"stopped\""
        );
        assert_eq!(
            serde_json::to_string(&RunState::Starting).unwrap(),
            "\"starting\""
        );
        assert_eq!(
            serde_json::to_string(&RunState::Running).unwrap(),
            "\"running\""
        );
        assert_eq!(
            serde_json::to_string(&RunState::Stopping).unwrap(),
            "\"stopping\""
        );
        assert_eq!(
            serde_json::to_string(&RunState::Error).unwrap(),
            "\"error\""
        );
        assert_eq!(RunState::Running.as_str(), "running");
    }

    #[test]
    fn status_serializes_contract_fields() {
        let inner = Inner::new(PathBuf::from("unused.json"), Config::default(), 17800, None);
        let st = inner.status();
        let v = serde_json::to_value(&st).unwrap();
        for k in [
            "state",
            "pid",
            "url",
            "startedAt",
            "exitCode",
            "error",
            "version",
            "profile",
            "config",
            "upgrading",
            "upgrade",
            "apiPort",
        ] {
            assert!(v.get(k).is_some(), "missing status key {k}");
        }
        assert_eq!(v["state"], "stopped");
        assert_eq!(v["profile"], "web");
        assert_eq!(v["apiPort"], 17800);
        assert_eq!(v["upgrading"], false);
        let up = &v["upgrade"];
        for k in ["running", "target", "phase", "message", "finishedAt"] {
            assert!(up.get(k).is_some(), "missing upgrade key {k}");
        }
        assert_eq!(up["phase"], "idle");
    }

    #[test]
    fn add_log_broadcasts_log_event() {
        let inner = Inner::new(PathBuf::from("unused.json"), Config::default(), 17800, None);
        let mut rx = inner.events.subscribe();
        inner.add_log("system", "hello");
        match rx.try_recv().unwrap() {
            AppEvent::Log(l) => {
                assert_eq!(l.seq, 1);
                assert_eq!(l.stream, "system");
                assert_eq!(l.text, "hello");
                assert!(l.ts.ends_with('Z'));
            }
            other => panic!("unexpected event: {other:?}"),
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn stop_during_starting_interrupts_process_and_converges_to_stopped() {
        use std::os::unix::fs::PermissionsExt;

        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join("test-tmp-process")
            .join(format!("stop-starting-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let script = dir.join("fake-dsh.sh");
        // 启动后长时间无输出：模拟仍处于 Starting 的 dsh。
        std::fs::write(&script, "#!/bin/sh\nexec /bin/sleep 30\n").unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut cfg = Config::default();
        cfg.dsh_path = Some(script.to_string_lossy().to_string());
        cfg.auto_start = false;
        let inner = Inner::new(dir.join("config.json"), cfg, 0, None);

        let started = inner.start_process().expect("start_process 应成功");
        assert_eq!(started.state, RunState::Starting);
        let pid = started.pid.expect("Starting 状态应有 PID");

        let begin = std::time::Instant::now();
        let stopped = tokio::time::timeout(Duration::from_secs(7), inner.stop_process())
            .await
            .expect("启动中调用停止应在超时内返回");
        assert_eq!(stopped.state, RunState::Stopped, "error={:?}", stopped.error);
        assert_eq!(stopped.pid, None);
        assert!(stopped.error.is_none());
        assert!(
            begin.elapsed() < Duration::from_secs(6),
            "启动中停止应及时完成，实际 {:?}",
            begin.elapsed()
        );

        // pid 已退出（未被杀死的进程 kill -0 会成功）。
        let probe = std::process::Command::new("kill")
            .args(["-0", &pid.to_string()])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .unwrap();
        assert!(!probe.success(), "进程 {pid} 应已被终止");
        let info = inner.proc_info.lock().unwrap().clone();
        assert!(!info.stop_requested);
        assert_ne!(info.state, RunState::Running);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
