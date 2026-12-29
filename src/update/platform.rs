//! 监督者分离启动与平台辅助。
//!
//! - Unix：子进程通过 `pre_exec` 调用 `setsid` 进入独立 session/process group，
//!   不随旧启动器退出、被杀或旧进程组信号一起结束（macOS 本机实测）。
//! - Windows：使用 `CREATE_NEW_PROCESS_GROUP | DETACHED_PROCESS`，依据当前进程的 Job 限额决定是否
//!   附加 `CREATE_BREAKAWAY_FROM_JOB`：只有明确允许 BREAKAWAY 且不允许 silent 自动分离时才显式请求。
//!   已不在 Job 时不能附加；Job 不允许 breakaway 时子进程继承该 Job（例如外层测试/宿主 Job），
//!   此时仍可启动，其存活由 Job 所有者决定；不伪称已脱离该 Job。Windows 真机全生命周期仍由 CR-35 覆盖。

use std::process::{Child, Command};

/// 配置监督者命令为脱离父进程的启动方式（设置平台分离标志；标准流由调用方决定）。
///
/// 只修改 `Command` 的启动参数，不运行进程；调用方随后 `spawn`。
#[cfg(unix)]
pub fn configure_detached_supervisor_command(command: &mut Command) {
    use std::os::unix::process::CommandExt;

    // SAFETY: pre_exec 在 fork 之后、exec 之前运行；闭包只调用 async-signal-safe 的 setsid(2)，
    // 不分配内存、不持有锁。setsid 成功后子进程成为新 session leader 和 process group leader。
    unsafe {
        command.pre_exec(|| {
            if unix_sys::new_session() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
}

/// 配置启动方式的 Windows 分离参数：新进程组、无控制台，并在当前 Job 允许时请求 breakaway。
///
/// `IsProcessInJob` 本身不足以决定是否附加 `CREATE_BREAKAWAY_FROM_JOB`：Windows 实跑中，
/// Job 仅允许 BREAKAWAY 时显式请求能离开该 Job；其外层受限（只有 KILL_ON_JOB_CLOSE）Job 仍可能保留，
/// 再次显式请求会被拒绝（os error 5）。不许可 BREAKAWAY 的 Job 继承启动；silent 权限下系统自动分离。
/// 这些标志只在 `cfg(windows)` 编译。
#[cfg(windows)]
pub fn configure_detached_supervisor_command(command: &mut Command) {
    use std::os::windows::process::CommandExt;
    use windows_sys::Win32::System::JobObjects::{
        IsProcessInJob, JOB_OBJECT_LIMIT_BREAKAWAY_OK, JOB_OBJECT_LIMIT_SILENT_BREAKAWAY_OK,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
        QueryInformationJobObject,
    };
    use windows_sys::Win32::System::Threading::{
        CREATE_BREAKAWAY_FROM_JOB, CREATE_NEW_PROCESS_GROUP, DETACHED_PROCESS, GetCurrentProcess,
    };

    let mut flags = CREATE_NEW_PROCESS_GROUP | DETACHED_PROCESS;
    // 多次 Windows 实跑：测试进程位于可显式 breakaway 的内层 Job，监督者离开内层后仍留在只有
    // KILL_ON_JOB_CLOSE 的外层 Job；此时 IsProcessInJob=true 且再次请求 BREAKAWAY 被拒绝。
    // 只有 BREAKAWAY_OK 才显式请求；SILENT_BREAKAWAY_OK 由系统分离；其余继承。查询失败时
    // 保留显式请求，让 CreateProcess 决定能否分离，而不是假定已在 Job 外。
    let mut in_job = 0;
    let queried = unsafe { IsProcessInJob(GetCurrentProcess(), std::ptr::null_mut(), &mut in_job) };
    let mut needs_breakaway = queried == 0;
    if queried != 0 && in_job != 0 {
        let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
        let mut returned = 0u32;
        let got_limits = unsafe {
            QueryInformationJobObject(
                std::ptr::null_mut(),
                JobObjectExtendedLimitInformation,
                &mut info as *mut _ as *mut std::ffi::c_void,
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
                &mut returned,
            )
        };
        if got_limits != 0 {
            let limits = info.BasicLimitInformation.LimitFlags;
            needs_breakaway = limits & JOB_OBJECT_LIMIT_BREAKAWAY_OK != 0
                && limits & JOB_OBJECT_LIMIT_SILENT_BREAKAWAY_OK == 0;
        } else {
            needs_breakaway = true;
        }
    }
    if needs_breakaway {
        flags |= CREATE_BREAKAWAY_FROM_JOB;
    }
    command.creation_flags(flags);
}

/// 配置监督者命令为脱离父进程的启动方式（其它平台兜底：无平台标志）。
#[cfg(not(any(unix, windows)))]
pub fn configure_detached_supervisor_command(_command: &mut Command) {}

/// 应用分离启动配置并启动命令，返回子进程句柄；不等待、不 join、不 kill。
///
/// 参数：`command` 需为已设置程序与参数的 `Command`。
/// 返回：`std::io::Result<Child>`，调用方在监督者流程中不得等待或杀死它（旧启动器随即退出）。
/// 样例：`spawn_detached_supervisor(&mut Command::new("/path/supervisor-bin"))`
pub fn spawn_detached_supervisor(command: &mut Command) -> std::io::Result<Child> {
    configure_detached_supervisor_command(command);
    command.spawn()
}

/// 安装监督者退出信号处理器（Unix 捕获 SIGTERM/SIGINT 设置退出标记；其它平台无操作）。
#[cfg(unix)]
pub fn install_supervisor_shutdown_handlers() {
    unix_sys::install_shutdown_handlers();
}

/// 安装监督者退出信号处理器（非 Unix 无操作，进程由外部信号/终止结束）。
#[cfg(not(unix))]
pub fn install_supervisor_shutdown_handlers() {}

/// 是否已收到外部优雅退出请求（Unix 信号处理器标记；其它平台恒 false）。
#[cfg(unix)]
pub fn supervisor_shutdown_requested() -> bool {
    unix_sys::shutdown_requested()
}

/// 是否已收到外部优雅退出请求（非 Unix 恒 false）。
#[cfg(not(unix))]
pub fn supervisor_shutdown_requested() -> bool {
    false
}

/// 请求监督者优雅退出：Unix 向 pid 发送 SIGTERM 并返回是否投递成功。
///
/// 仅用于测试清理或显式终止；正常旧启动器交权流程不得调用它。
#[cfg(unix)]
pub fn request_supervisor_exit(pid: u32) -> bool {
    unix_sys::send_sigterm(pid)
}

/// 请求监督者退出（Windows：OpenProcess + TerminateProcess；仅 `cfg(windows)` 编译，未在 Windows 验证）。
#[cfg(windows)]
pub fn request_supervisor_exit(pid: u32) -> bool {
    // SAFETY: 打开指定 pid 的进程句柄执行终止，句柄在返回前关闭。
    unsafe {
        use windows_sys::Win32::Foundation::CloseHandle;
        use windows_sys::Win32::System::Threading::{
            OpenProcess, PROCESS_TERMINATE, TerminateProcess,
        };

        let handle = OpenProcess(PROCESS_TERMINATE, 0, pid);
        if handle.is_null() {
            return false;
        }
        let ok = TerminateProcess(handle, 1) != 0;
        CloseHandle(handle);
        ok
    }
}

/// 请求监督者退出（其它平台不支持：返回 false）。
#[cfg(not(any(unix, windows)))]
pub fn request_supervisor_exit(_pid: u32) -> bool {
    false
}

/// 读取进程的 session id（Unix `getsid(2)`）；非 Unix 或失败返回 None。
#[cfg(unix)]
pub fn process_session_id(pid: u32) -> Option<u32> {
    unix_sys::session_id(pid)
}

/// 读取进程的 session id（非 Unix 返回 None）。
#[cfg(not(unix))]
pub fn process_session_id(_pid: u32) -> Option<u32> {
    None
}

/// 读取进程的 process group id（Unix `getpgid(2)`）；非 Unix 或失败返回 None。
#[cfg(unix)]
pub fn process_group_id(pid: u32) -> Option<u32> {
    unix_sys::group_id(pid)
}

/// 读取进程的 process group id（非 Unix 返回 None）。
#[cfg(not(unix))]
pub fn process_group_id(_pid: u32) -> Option<u32> {
    None
}

#[cfg(unix)]
mod unix_sys {
    use std::sync::atomic::{AtomicBool, Ordering};

    const SIGINT: i32 = 2;
    const SIGTERM: i32 = 15;

    static SHUTDOWN_REQUESTED: AtomicBool = AtomicBool::new(false);

    unsafe extern "C" {
        fn setsid() -> i32;
        fn signal(signum: i32, handler: usize) -> usize;
        fn kill(pid: i32, sig: i32) -> i32;
        fn getsid(pid: i32) -> i32;
        fn getpgid(pid: i32) -> i32;
    }

    /// 信号处理器：仅做无锁原子标记（async-signal-safe）。
    extern "C" fn handle_shutdown_signal(_signum: i32) {
        SHUTDOWN_REQUESTED.store(true, Ordering::SeqCst);
    }

    /// 启动新会话（供 pre_exec 闭包调用）。
    pub fn new_session() -> i32 {
        // SAFETY: 仅在 fork 后 exec 前的子进程中调用 setsid(2)；syscall 失败返回 -1。
        unsafe { setsid() }
    }

    /// 注册 SIGTERM/SIGINT 处理器并重置退出标记。
    pub fn install_shutdown_handlers() {
        SHUTDOWN_REQUESTED.store(false, Ordering::SeqCst);
        // SAFETY: handler 是 async-signal-safe 的 extern "C" 函数。
        unsafe {
            signal(SIGTERM, handle_shutdown_signal as *const () as usize);
            signal(SIGINT, handle_shutdown_signal as *const () as usize);
        }
    }

    /// 是否已收到退出信号。
    pub fn shutdown_requested() -> bool {
        SHUTDOWN_REQUESTED.load(Ordering::SeqCst)
    }

    /// 向指定 pid 发送 SIGTERM。
    pub fn send_sigterm(pid: u32) -> bool {
        let Ok(raw) = i32::try_from(pid) else {
            return false;
        };
        if raw <= 0 {
            return false;
        }
        // SAFETY: kill(2) 只向指定 pid 发送信号。
        unsafe { kill(raw, SIGTERM) == 0 }
    }

    /// 读取进程 session id。
    pub fn session_id(pid: u32) -> Option<u32> {
        let raw = i32::try_from(pid).ok()?;
        // SAFETY: getsid(2) 只读查询。
        let sid = unsafe { getsid(raw) };
        u32::try_from(sid).ok().filter(|value| *value > 0)
    }

    /// 读取进程 process group id。
    pub fn group_id(pid: u32) -> Option<u32> {
        let raw = i32::try_from(pid).ok()?;
        // SAFETY: getpgid(2) 只读查询。
        let pgid = unsafe { getpgid(raw) };
        u32::try_from(pgid).ok().filter(|value| *value > 0)
    }
}
