//! Windows 进程身份、经核验的进程树终止与挂起进程恢复。
//!
//! 所有终止路径必须依据已打开的进程句柄和创建时间/路径身份核验，绝不把孤立 PID
//! 交给 taskkill。该模块只在 Windows 编译；其他平台保留原有 POSIX 进程组路径。

use crate::retention::{ProcessIdentity, ProcessObserveError};
use std::collections::HashMap;
use std::fmt;
use std::mem::size_of;
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_INVALID_PARAMETER, ERROR_NO_MORE_FILES, FILETIME, GetLastError, HANDLE,
    INVALID_HANDLE_VALUE, WAIT_OBJECT_0,
};
use windows_sys::Win32::System::Threading::{
    GetProcessTimes, OpenProcess, OpenThread, PROCESS_QUERY_LIMITED_INFORMATION,
    PROCESS_SYNCHRONIZE, PROCESS_TERMINATE, QueryFullProcessImageNameW, ResumeThread,
    THREAD_SUSPEND_RESUME, TerminateProcess, WaitForSingleObject,
};

const TH32CS_SNAPPROCESS: u32 = 2;
const TH32CS_SNAPTHREAD: u32 = 4;
/// CreateProcess 的挂起标志：先加入 Job / 核验句柄，再恢复线程。
pub const CREATE_SUSPENDED: u32 = 0x0000_0004;

#[repr(C)]
struct ProcessEntry32W {
    dw_size: u32,
    cnt_usage: u32,
    th32_process_id: u32,
    th32_default_heap_id: usize,
    th32_module_id: u32,
    cnt_threads: u32,
    th32_parent_process_id: u32,
    pc_pri_class_base: i32,
    dw_flags: u32,
    sz_exe_file: [u16; 260],
}

#[repr(C)]
struct ThreadEntry32 {
    dw_size: u32,
    cnt_usage: u32,
    th32_thread_id: u32,
    th32_owner_process_id: u32,
    tp_base_pri: i32,
    tp_delta_pri: i32,
    dw_flags: u32,
}

// windows-sys 当前启用的 feature 不包含 ToolHelp；只声明所需的 kernel32 符号，
// 不新增依赖也不改 Cargo feature 列表。
#[link(name = "kernel32")]
unsafe extern "system" {
    fn CreateToolhelp32Snapshot(dwflags: u32, th32processid: u32) -> HANDLE;
    fn Process32FirstW(hsnapshot: HANDLE, lppe: *mut ProcessEntry32W) -> i32;
    fn Process32NextW(hsnapshot: HANDLE, lppe: *mut ProcessEntry32W) -> i32;
    fn Thread32First(hsnapshot: HANDLE, lpte: *mut ThreadEntry32) -> i32;
    fn Thread32Next(hsnapshot: HANDLE, lpte: *mut ThreadEntry32) -> i32;
}

struct OwnedHandle(HANDLE);

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

fn last_error() -> u32 {
    unsafe { GetLastError() }
}

fn open_raw(pid: u32) -> Result<OwnedHandle, u32> {
    // 终止需要 PROCESS_TERMINATE，收尾等待需要 PROCESS_SYNCHRONIZE；
    // 某些系统进程只允许有限的查询权限，因 OPEN 失败而被跳过（见 terminate_tree）。
    let handle = unsafe {
        OpenProcess(
            PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_TERMINATE | PROCESS_SYNCHRONIZE,
            0,
            pid,
        )
    };
    if handle.is_null() {
        Err(last_error())
    } else {
        Ok(OwnedHandle(handle))
    }
}

// 打开一个候选后代被系统拒绝访问：系统仍保有该 PID，但当前进程无权打开它。
// 它无法按句柄核验身份，因此不操作它，也不让它中断对已验证子树的终止。
const ERROR_ACCESS_DENIED: u32 = 5;

fn creation_time(handle: HANDLE) -> Result<u64, String> {
    let mut creation = FILETIME {
        dwLowDateTime: 0,
        dwHighDateTime: 0,
    };
    let mut exit = FILETIME {
        dwLowDateTime: 0,
        dwHighDateTime: 0,
    };
    let mut kernel = FILETIME {
        dwLowDateTime: 0,
        dwHighDateTime: 0,
    };
    let mut user = FILETIME {
        dwLowDateTime: 0,
        dwHighDateTime: 0,
    };
    let ok = unsafe { GetProcessTimes(handle, &mut creation, &mut exit, &mut kernel, &mut user) };
    if ok == 0 {
        return Err(format!("读取进程创建时间失败：Win32 错误 {}", last_error()));
    }
    let value = ((creation.dwHighDateTime as u64) << 32) | creation.dwLowDateTime as u64;
    if value == 0 {
        return Err("读取进程创建时间得到空值".to_string());
    }
    Ok(value)
}

fn identity_from_handle(handle: HANDLE) -> Result<ProcessIdentity, String> {
    let start_token = creation_time(handle)?;
    let mut path = vec![0u16; 32768];
    let mut len = path.len() as u32;
    let ok = unsafe { QueryFullProcessImageNameW(handle, 0, path.as_mut_ptr(), &mut len) };
    if ok == 0 {
        return Err(format!(
            "读取进程可执行路径失败：Win32 错误 {}",
            last_error()
        ));
    }
    let len = usize::try_from(len).unwrap_or(0).min(path.len());
    if len == 0 {
        return Err("读取进程可执行路径得到空值".to_string());
    }
    Ok(ProcessIdentity {
        platform: "windows".to_string(),
        start_token: format!("{start_token:016x}"),
        executable: String::from_utf16_lossy(&path[..len]),
    })
}

fn snapshot_processes() -> Result<Vec<(u32, u32)>, String> {
    let raw = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
    if raw.is_null() || raw == INVALID_HANDLE_VALUE {
        return Err(format!("创建进程快照失败：Win32 错误 {}", last_error()));
    }
    let snapshot = OwnedHandle(raw);
    let mut entry: ProcessEntry32W = unsafe { std::mem::zeroed() };
    entry.dw_size = size_of::<ProcessEntry32W>() as u32;
    if unsafe { Process32FirstW(snapshot.0, &mut entry) } == 0 {
        let code = last_error();
        if code == ERROR_NO_MORE_FILES {
            return Ok(Vec::new());
        }
        return Err(format!("读取进程快照失败：Win32 错误 {code}"));
    }
    let mut entries = Vec::new();
    loop {
        entries.push((entry.th32_process_id, entry.th32_parent_process_id));
        entry.dw_size = size_of::<ProcessEntry32W>() as u32;
        if unsafe { Process32NextW(snapshot.0, &mut entry) } == 0 {
            let code = last_error();
            if code == ERROR_NO_MORE_FILES {
                break;
            }
            return Err(format!("读取进程快照失败：Win32 错误 {code}"));
        }
    }
    Ok(entries)
}

/// CREATE_SUSPENDED 启动后的进程：只恢复属于该 PID 的线程，失败如实返回错误。
/// 调用方必须在 assign 到 Job 之后调用；恢复失败必须终止该进程而不能让它半启动。
pub fn resume_suspended_process(pid: u32) -> Result<(), String> {
    let deadline = Instant::now() + Duration::from_secs(1);
    loop {
        let raw = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) };
        if raw.is_null() || raw == INVALID_HANDLE_VALUE {
            return Err(format!("创建线程快照失败：Win32 错误 {}", last_error()));
        }
        let snapshot = OwnedHandle(raw);
        let mut entry: ThreadEntry32 = unsafe { std::mem::zeroed() };
        entry.dw_size = size_of::<ThreadEntry32>() as u32;
        let mut found = false;
        let mut first = unsafe { Thread32First(snapshot.0, &mut entry) } != 0;
        if !first {
            let code = last_error();
            if code != ERROR_NO_MORE_FILES {
                return Err(format!("读取线程快照失败：Win32 错误 {code}"));
            }
        }
        while first {
            if entry.th32_owner_process_id == pid {
                found = true;
                let tid = entry.th32_thread_id;
                let raw_thread = unsafe { OpenThread(THREAD_SUSPEND_RESUME, 0, tid) };
                if raw_thread.is_null() {
                    return Err(format!(
                        "无法打开挂起进程（PID {pid}）线程 {tid} 的句柄：Win32 错误 {}",
                        last_error()
                    ));
                }
                let thread = OwnedHandle(raw_thread);
                let previous = unsafe { ResumeThread(thread.0) };
                if previous == u32::MAX {
                    return Err(format!(
                        "恢复挂起进程（PID {pid}）线程 {tid} 失败：Win32 错误 {}",
                        last_error()
                    ));
                }
            }
            entry.dw_size = size_of::<ThreadEntry32>() as u32;
            first = unsafe { Thread32Next(snapshot.0, &mut entry) } != 0;
            if !first {
                let code = last_error();
                if code != ERROR_NO_MORE_FILES {
                    return Err(format!("读取线程快照失败：Win32 错误 {code}"));
                }
            }
        }
        if found {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(format!(
                "挂起进程（PID {pid}）未出现在线程快照中，无法恢复运行"
            ));
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// 已打开并按 OS 身份核验的进程句柄（含创建时间与完整可执行路径身份）。
pub struct ProcessGuard {
    pid: u32,
    handle: OwnedHandle,
    creation: u64,
    identity: ProcessIdentity,
}

// HANDLE 是裸指针；该类型只封装 Win32 句柄和不可变身份数据，跨线程只调用原子 Win32 API。
unsafe impl Send for ProcessGuard {}
unsafe impl Sync for ProcessGuard {}

impl fmt::Debug for ProcessGuard {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProcessGuard")
            .field("pid", &self.pid)
            .field("identity", &self.identity)
            .finish()
    }
}

impl ProcessGuard {
    /// 打开进程并读取创世身份（创建时间 + 完整可执行路径）。打开失败如实返回错误。
    pub fn open(pid: u32) -> Result<Self, String> {
        let handle = open_raw(pid)
            .map_err(|code| format!("无法打开进程（PID {pid}）的句柄：Win32 错误 {code}"))?;
        let creation = creation_time(handle.0)?;
        let identity = identity_from_handle(handle.0)?;
        Ok(Self {
            pid,
            handle,
            creation,
            identity,
        })
    }

    pub fn pid(&self) -> u32 {
        self.pid
    }

    pub fn identity(&self) -> &ProcessIdentity {
        &self.identity
    }

    /// 终止一棵经创建时间/父 PID 链核验的树：先已确认的后代（新到旧），再根，
    /// 反复抓取快照直到全句柄 signaled 且连续两轮无新后代。全程持句柄防 PID 复用。
    pub fn terminate_tree(&self, subject: &str) -> Result<(), String> {
        struct Tracked {
            handle: HANDLE,
            _owned: Option<OwnedHandle>,
            creation: u64,
            terminated: bool,
        }
        let mut tracked: HashMap<u32, Tracked> = HashMap::new();
        tracked.insert(
            self.pid,
            Tracked {
                handle: self.handle.0,
                _owned: None,
                creation: self.creation,
                terminated: false,
            },
        );
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut quiet_rounds = 0u8;
        loop {
            let entries = snapshot_processes()?;
            let mut added = true;
            while added {
                added = false;
                for &(pid, parent) in &entries {
                    if pid == 0 || tracked.contains_key(&pid) {
                        continue;
                    }
                    let Some(parent_entry) = tracked.get(&parent) else {
                        continue;
                    };
                    let parent_creation = parent_entry.creation;
                    match open_raw(pid) {
                        Ok(handle) => {
                            let raw = handle.0;
                            let creation = creation_time(raw)?;
                            if creation < parent_creation {
                                continue; // 父子关系与创建时间不符：拒绝操作
                            }
                            tracked.insert(
                                pid,
                                Tracked {
                                    handle: raw,
                                    _owned: Some(handle),
                                    creation,
                                    terminated: false,
                                },
                            );
                            added = true;
                        }
                        Err(code) if code == ERROR_INVALID_PARAMETER => {
                            // 快照中的进程已退出；下一轮快照仍可发现仍存活的后代。
                        }
                        Err(code) if code == ERROR_ACCESS_DENIED => {
                            // 该 PID 属于系统/受保护进程或快照已过期，无法按完整访问权限打开，
                            // 因而不能通过句柄核验身份。它不是可确认的受管子进程：不尝试终止，
                            // 也不让它中断对已验证子树的终止（根进程仍会被终止并核验）。
                        }
                        Err(code) => {
                            return Err(format!(
                                "无法打开{subject}后代（PID {pid}）的进程句柄：Win32 错误 {code}"
                            ));
                        }
                    }
                }
            }

            let mut descendants: Vec<u32> = tracked
                .keys()
                .copied()
                .filter(|pid| *pid != self.pid)
                .collect();
            descendants.sort_by_key(|pid| std::cmp::Reverse(tracked[pid].creation));
            for pid in descendants {
                let entry = tracked.get_mut(&pid).unwrap();
                if !entry.terminated {
                    terminate_handle(entry.handle, pid, subject)?;
                    entry.terminated = true;
                }
            }
            let root_entry = tracked.get_mut(&self.pid).unwrap();
            if !root_entry.terminated {
                terminate_handle(root_entry.handle, self.pid, subject)?;
                root_entry.terminated = true;
            }

            let all_signaled = tracked
                .values()
                .all(|entry| (unsafe { WaitForSingleObject(entry.handle, 0) }) == WAIT_OBJECT_0);
            if all_signaled && !added {
                quiet_rounds += 1;
                if quiet_rounds >= 2 {
                    break;
                }
            } else {
                quiet_rounds = 0;
            }
            if Instant::now() >= deadline {
                return Err(format!("等待{subject}树结束超时（PID {}）", self.pid));
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        Ok(())
    }
}

fn terminate_handle(handle: HANDLE, pid: u32, subject: &str) -> Result<(), String> {
    if unsafe { TerminateProcess(handle, 1) } == 0 {
        let code = last_error();
        if unsafe { WaitForSingleObject(handle, 0) } == WAIT_OBJECT_0 {
            return Ok(());
        }
        if code == ERROR_ACCESS_DENIED {
            // Windows 在进程已进入退出流程时可能拒绝 TerminateProcess，但句柄随后
            // 会变为 signaled。给已开始的退出一个有界等待窗口，避免把正在自然退出
            // 的自建进程误判为终止失败；超过窗口仍存活则如实报错。
            let deadline = Instant::now() + Duration::from_secs(5);
            while Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(10));
                if unsafe { WaitForSingleObject(handle, 0) } == WAIT_OBJECT_0 {
                    return Ok(());
                }
            }
        }
        return Err(format!("终止{subject}（PID {pid}）失败：Win32 错误 {code}"));
    }
    Ok(())
}

fn live_identity(pid: u32, expected: &ProcessIdentity, subject: &str) -> Result<bool, String> {
    match crate::retention::read_process_identity(pid) {
        Ok(observed) => Ok(expected.matches(&observed)),
        Err(ProcessObserveError::NotFound) => Ok(false),
        Err(ProcessObserveError::Inaccessible(reason)) => Err(format!(
            "无法确认{subject}（PID {pid}）的进程身份：{reason}"
        )),
    }
}

/// 先核对预期 OS 身份，再持句柄终止整棵树，最后按身份确认旧进程已消失。
/// 身份不匹配/已死返回 Ok（不发信号）；打开/终止/确认失败返回 Err 并保留调用方记录。
pub fn terminate_verified(
    pid: u32,
    expected: &ProcessIdentity,
    subject: &str,
) -> Result<(), String> {
    if !live_identity(pid, expected, subject)? {
        return Ok(());
    }
    let guard = match ProcessGuard::open(pid) {
        Ok(guard) => guard,
        Err(error) => {
            if !live_identity(pid, expected, subject)? {
                return Ok(());
            }
            return Err(format!("无法打开{subject}（PID {pid}）的进程句柄：{error}"));
        }
    };
    if !expected.matches(&guard.identity) {
        return Err(format!(
            "{subject}（PID {pid}）的进程身份已变化，未终止任何进程"
        ));
    }
    let result = guard.terminate_tree(subject);
    let guard_handle = guard.identity.clone();
    drop(guard);
    result?;
    let _ = guard_handle;
    let wait_deadline = Instant::now() + Duration::from_secs(1);
    loop {
        match crate::retention::read_process_identity(pid) {
            Ok(observed) if expected.matches(&observed) => {
                if Instant::now() < wait_deadline {
                    std::thread::sleep(Duration::from_millis(25));
                } else {
                    return Err(format!(
                        "{subject}（PID {pid}）的句柄已 signaled 但仍能按身份读取到进程"
                    ));
                }
            }
            Ok(_) => return Ok(()),
            Err(ProcessObserveError::NotFound) => return Ok(()),
            Err(ProcessObserveError::Inaccessible(reason)) => {
                return Err(format!(
                    "无法确认{subject}（PID {pid}）的进程身份：{reason}"
                ));
            }
        }
    }
}
