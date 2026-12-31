//! 接管保留记录：可验证的运行中 dsh 实例身份与原子落盘。
//!
//! 记录固定放在生效配置文件同目录的 retained-dsh.json；只有完整、受支持
//! 版本、state=retained 且当前 OS 进程身份与记录精确匹配时才是候选。
//! PID 单独从不构成匹配依据。检查候选只读、无副作用。

use serde::{Deserialize, Serialize};
use std::fmt;
#[cfg(unix)]
use std::fs::File;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use crate::timefmt;

/// 保留记录文件名（与生效配置文件同目录）。
pub const RECORD_FILE_NAME: &str = "retained-dsh.json";
/// 当前支持的记录 schema 版本；未知版本永远不是接管候选。
pub const RECORD_VERSION: u32 = 1;
/// 唯一合法状态；其它值（草稿、半写、未来状态）都不是候选。
pub const RETAINED_STATE: &str = "retained";
/// 普通退出/接管使用的保留记录用途（缺省值）。
pub const RECORD_PURPOSE_LEGACY: &str = "legacy-retained";
/// 仅由自更新事务在替换前提交的保留交接用途。
pub const RECORD_PURPOSE_UPDATE: &str = "update";

static RECORD_IO_LOCK: Mutex<()> = Mutex::new(());

/// 保留记录的用途：旧记录缺字段时默认 legacy-retained，绝不能默认成 update。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RecordPurpose {
    #[default]
    LegacyRetained,
    Update,
}

impl RecordPurpose {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::LegacyRetained => RECORD_PURPOSE_LEGACY,
            Self::Update => RECORD_PURPOSE_UPDATE,
        }
    }
}

/// 记录的进程身份。platform/startToken/executable 必须全部精确匹配。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProcessIdentity {
    /// "macos" / "windows"（由读取方填入当前平台实际实现）。
    pub platform: String,
    /// 平台进程启动标识：macOS 为 start_tvsec.start_tvusec，Windows 为 FILETIME。
    pub start_token: String,
    /// 进程可执行文件绝对路径（由 OS 查询，不按 PID/端口猜测）。
    pub executable: String,
}

impl ProcessIdentity {
    /// 三个字段均实际存在时才可用于身份判定。
    pub fn is_complete(&self) -> bool {
        !self.platform.is_empty()
            && !self
                .platform
                .chars()
                .any(|c| c.is_whitespace() || c.is_control())
            && !self.start_token.is_empty()
            && !self
                .start_token
                .chars()
                .any(|c| c.is_whitespace() || c.is_control())
            && !self.executable.is_empty()
            && !self.executable.chars().any(|c| c.is_control())
    }

    /// 精确比较平台、启动标识与可执行文件；任一缺失或不同都不匹配。
    pub fn matches(&self, other: &Self) -> bool {
        self.is_complete()
            && other.is_complete()
            && self.platform == other.platform
            && self.start_token == other.start_token
            && self.executable == other.executable
    }

    /// 比较平台与启动标识，不比较可执行文件路径。
    ///
    /// macOS 上脚本经 shebang 交由系统解释器执行时，解释器包装程序可能在同一次
    /// 进程生命周期内 exec 成真实解释器镜像：PID 与启动标识不变，仅可执行路径变化。
    /// 该放宽只适用于调用方仍持有创建时子进程句柄、且 PID 未被回收复用的核验场景。
    pub fn matches_start_identity(&self, other: &Self) -> bool {
        self.is_complete()
            && other.is_complete()
            && self.platform == other.platform
            && self.start_token == other.start_token
    }
}

/// retained-dsh.json 的内容。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RetainedRecord {
    pub version: u32,
    pub state: String,
    pub run_id: String,
    pub pid: u32,
    pub identity: ProcessIdentity,
    pub url: String,
    pub started_at: String,
    pub retained_at: String,
    pub log_path: String,
    /// 记录用途；旧 v1 缺少该字段时按 legacy-retained 解释。
    #[serde(default)]
    pub purpose: RecordPurpose,
    /// 更新交接所属事务（仅 purpose=update 必须存在）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transaction_id: Option<String>,
    /// 更新交接的目标版本（仅 purpose=update 必须存在）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_version: Option<String>,
}

impl RetainedRecord {
    /// 从一次 dsh 启动构造待保存的记录（尚未落盘；URL 可稍后由日志提取回填）。
    pub fn new_retained(
        config_path: &Path,
        run_id: &str,
        pid: u32,
        identity: ProcessIdentity,
        url: impl Into<String>,
        started_at: impl Into<String>,
    ) -> Result<Self, String> {
        let log_path = crate::runlog::log_path(config_path, run_id)?;
        let record = Self {
            version: RECORD_VERSION,
            state: RETAINED_STATE.to_string(),
            run_id: run_id.to_string(),
            pid,
            identity,
            url: url.into(),
            started_at: started_at.into(),
            retained_at: timefmt::now_rfc3339(),
            log_path: log_path.to_string_lossy().into_owned(),
            purpose: RecordPurpose::LegacyRetained,
            transaction_id: None,
            target_version: None,
        };
        record.validate()?;
        Ok(record)
    }

    /// 构造一条只属于某次自更新事务的交接记录（尚未落盘）。
    #[allow(clippy::too_many_arguments)]
    pub fn new_update_handoff(
        config_path: &Path,
        run_id: &str,
        pid: u32,
        identity: ProcessIdentity,
        url: impl Into<String>,
        started_at: impl Into<String>,
        transaction_id: impl Into<String>,
        target_version: impl Into<String>,
    ) -> Result<Self, String> {
        let log_path = crate::runlog::log_path(config_path, run_id)?;
        let record = Self {
            version: RECORD_VERSION,
            state: RETAINED_STATE.to_string(),
            run_id: run_id.to_string(),
            pid,
            identity,
            url: url.into(),
            started_at: started_at.into(),
            retained_at: timefmt::now_rfc3339(),
            log_path: log_path.to_string_lossy().into_owned(),
            purpose: RecordPurpose::Update,
            transaction_id: Some(transaction_id.into()),
            target_version: Some(target_version.into()),
        };
        record.validate()?;
        Ok(record)
    }

    /// 是否普通 legacy 保留记录（含旧版无 purpose 字段）。
    pub fn is_legacy(&self) -> bool {
        self.purpose == RecordPurpose::LegacyRetained
    }

    /// 是否更新交接记录。
    pub fn is_update(&self) -> bool {
        self.purpose == RecordPurpose::Update
    }

    /// 与配置文件位置无关的结构、版本、状态、字段完整性校验。
    pub fn validate(&self) -> Result<(), String> {
        if self.version != RECORD_VERSION {
            return Err(format!(
                "不支持的保留记录版本 {}（仅支持 {}）",
                self.version, RECORD_VERSION
            ));
        }
        if self.state != RETAINED_STATE {
            return Err(format!(
                "保留记录状态不是 {}：{:?}",
                RETAINED_STATE, self.state
            ));
        }
        crate::runlog::validate_run_id(&self.run_id)?;
        if self.pid == 0 {
            return Err("保留记录 pid 必须大于 0".to_string());
        }
        if !self.identity.is_complete() {
            return Err("保留记录缺少完整的进程身份（platform/startToken/executable）".to_string());
        }
        if !is_http_url(&self.url) {
            return Err("保留记录 url 不是完整的 http(s) URL".to_string());
        }
        for (name, value) in [
            ("startedAt", self.started_at.as_str()),
            ("retainedAt", self.retained_at.as_str()),
        ] {
            if value.is_empty() || value.chars().any(|c| c.is_whitespace() || c.is_control()) {
                return Err(format!("保留记录缺少合法的 {name}"));
            }
        }
        if self.log_path.is_empty() || self.log_path.chars().any(|c| c.is_control()) {
            return Err("保留记录缺少合法的 logPath".to_string());
        }
        match self.purpose {
            RecordPurpose::LegacyRetained => {
                if self.transaction_id.is_some() || self.target_version.is_some() {
                    return Err(
                        "legacy-retained 保留记录不得携带 transactionId/targetVersion".to_string(),
                    );
                }
            }
            RecordPurpose::Update => {
                let transaction_id = self
                    .transaction_id
                    .as_deref()
                    .ok_or_else(|| "update 保留交接记录缺少 transactionId".to_string())?;
                crate::update::transaction::validate_transaction_id(transaction_id)
                    .map_err(|err| format!("update 保留交接记录 transactionId 无效：{err}"))?;
                let target_version = self
                    .target_version
                    .as_deref()
                    .ok_or_else(|| "update 保留交接记录缺少 targetVersion".to_string())?;
                validate_target_version(target_version)?;
            }
        }
        Ok(())
    }

    /// 校验结构，并要求 logPath 恰好是当前配置文件对应 runId 的预期绝对路径。
    pub fn validate_for_config(&self, config_path: &Path) -> Result<(), String> {
        self.validate()?;
        let expected = crate::runlog::log_path(config_path, &self.run_id)?;
        if Path::new(&self.log_path) != expected {
            return Err(format!(
                "保留记录 logPath 与当前配置目录不匹配：{}（预期 {}）",
                self.log_path,
                expected.display()
            ));
        }
        Ok(())
    }
}

fn validate_target_version(value: &str) -> Result<(), String> {
    if value.is_empty() || value.len() > 256 {
        return Err("update 保留交接记录 targetVersion 长度必须为 1..=256".to_string());
    }
    if value.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err("update 保留交接记录 targetVersion 不能包含空白或控制字符".to_string());
    }
    Ok(())
}

fn is_http_url(value: &str) -> bool {
    let rest = value
        .strip_prefix("http://")
        .or_else(|| value.strip_prefix("https://"));
    match rest {
        Some(rest) => {
            !rest.is_empty() && !rest.chars().any(|c| c.is_whitespace() || c.is_control())
        }
        None => false,
    }
}

/// 生效配置文件所在目录的绝对词法路径（解析符号链接前后保持一致，不要求目录已存在）。
pub fn config_dir(config_path: &Path) -> PathBuf {
    let absolute = std::path::absolute(config_path).unwrap_or_else(|_| {
        if config_path.is_absolute() {
            config_path.to_path_buf()
        } else {
            std::env::current_dir()
                .map(|cwd| cwd.join(config_path))
                .unwrap_or_else(|_| config_path.to_path_buf())
        }
    });
    match absolute.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.to_path_buf(),
        _ => PathBuf::from("."),
    }
}

/// 记录文件固定路径：<配置文件目录>/retained-dsh.json。
pub fn record_path(config_path: &Path) -> PathBuf {
    config_dir(config_path).join(RECORD_FILE_NAME)
}

// ---------------------------------------------------------------------------
// 操作系统进程身份探针
// ---------------------------------------------------------------------------

/// 进程身份读取失败：目标不存在（或已是僵尸） vs 存在但无法读取/校验。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProcessObserveError {
    /// 进程不存在或已退出（含已退出但尚未被回收的僵尸）。
    NotFound,
    /// 进程可能仍存在，但本进程无法确认其身份（权限/不支持等）。
    Inaccessible(String),
}

impl fmt::Display for ProcessObserveError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotFound => f.write_str("进程不存在或已是僵尸"),
            Self::Inaccessible(reason) => write!(f, "无法读取进程身份：{reason}"),
        }
    }
}

/// 可注入的进程观察器（单测用 fake 覆盖匹配/不匹配/已死/不可验证）。
pub trait ProcessObserver {
    fn observe(&self, pid: u32) -> Result<ProcessIdentity, ProcessObserveError>;
}

/// 当前编译目标实际支持的平台名称。
pub fn current_platform() -> &'static str {
    #[cfg(target_os = "macos")]
    {
        "macos"
    }
    #[cfg(windows)]
    {
        "windows"
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    {
        "unknown"
    }
}

/// 真实 OS 观察器。
#[derive(Clone, Copy, Debug, Default)]
pub struct SystemObserver;

impl ProcessObserver for SystemObserver {
    fn observe(&self, pid: u32) -> Result<ProcessIdentity, ProcessObserveError> {
        read_process_identity(pid)
    }
}

/// 读取指定 PID 的真实进程身份（macOS proc_pidinfo/proc_pidpath；Windows GetProcessTimes/QueryFullProcessImageNameW）。
pub fn read_process_identity(pid: u32) -> Result<ProcessIdentity, ProcessObserveError> {
    if pid == 0 {
        return Err(ProcessObserveError::NotFound);
    }
    platform::observe(pid)
}

#[cfg(target_os = "macos")]
mod platform {
    use super::{ProcessIdentity, ProcessObserveError};
    use core::ffi::{c_int, c_void};
    use std::io;
    use std::mem::{MaybeUninit, size_of};

    // 与 SDK <sys/proc_info.h> struct proc_bsdinfo 完全对应（136 字节）。
    #[repr(C)]
    struct ProcBsdInfo {
        pbi_flags: u32,
        pbi_status: u32,
        pbi_xstatus: u32,
        pbi_pid: u32,
        pbi_ppid: u32,
        pbi_uid: u32,
        pbi_gid: u32,
        pbi_ruid: u32,
        pbi_rgid: u32,
        pbi_svuid: u32,
        pbi_svgid: u32,
        rfu_1: u32,
        pbi_comm: [u8; 16],
        pbi_name: [u8; 32],
        pbi_nfiles: u32,
        pbi_pgid: u32,
        pbi_pjobc: u32,
        e_tdev: u32,
        e_tpgid: u32,
        pbi_nice: i32,
        pbi_start_tvsec: u64,
        pbi_start_tvusec: u64,
    }

    const PROC_PIDTBSDINFO: c_int = 3;
    const SZOMB: u32 = 5;
    const PROC_PIDPATHINFO_MAXSIZE: usize = 4096;

    #[link(name = "System")]
    unsafe extern "C" {
        fn proc_pidinfo(
            pid: c_int,
            flavor: c_int,
            arg: u64,
            buffer: *mut c_void,
            buffersize: c_int,
        ) -> c_int;
        fn proc_pidpath(pid: c_int, buffer: *mut c_void, buffersize: u32) -> c_int;
    }

    fn classify_os_error(err: &io::Error) -> ProcessObserveError {
        match err.raw_os_error() {
            // ESRCH / ENOENT：目标已消失。
            Some(3) | Some(2) => ProcessObserveError::NotFound,
            _ => ProcessObserveError::Inaccessible(err.to_string()),
        }
    }

    pub fn observe(pid: u32) -> Result<ProcessIdentity, ProcessObserveError> {
        let pid_i32 = c_int::try_from(pid).map_err(|_| ProcessObserveError::NotFound)?;
        debug_assert_eq!(size_of::<ProcBsdInfo>(), 136);

        let mut raw = MaybeUninit::<ProcBsdInfo>::zeroed();
        let size = size_of::<ProcBsdInfo>() as c_int;
        let ret = unsafe {
            proc_pidinfo(
                pid_i32,
                PROC_PIDTBSDINFO,
                0,
                raw.as_mut_ptr().cast::<c_void>(),
                size,
            )
        };
        if ret <= 0 {
            return Err(classify_os_error(&io::Error::last_os_error()));
        }
        if ret < size {
            return Err(ProcessObserveError::Inaccessible(format!(
                "proc_pidinfo 返回不足的字节数 {ret}/{size}"
            )));
        }
        // SAFETY: proc_pidinfo 成功且写满整个结构体。
        let info = unsafe { raw.assume_init() };
        if info.pbi_pid != pid || info.pbi_status == SZOMB {
            return Err(ProcessObserveError::NotFound);
        }

        let mut path_buf = [0u8; PROC_PIDPATHINFO_MAXSIZE];
        let path_len = unsafe {
            proc_pidpath(
                pid_i32,
                path_buf.as_mut_ptr().cast::<c_void>(),
                path_buf.len() as u32,
            )
        };
        if path_len <= 0 {
            return Err(classify_os_error(&io::Error::last_os_error()));
        }
        let path_len = usize::try_from(path_len)
            .map_err(|_| ProcessObserveError::Inaccessible("进程路径长度无效".to_string()))?;
        if path_len > path_buf.len() {
            return Err(ProcessObserveError::Inaccessible(format!(
                "proc_pidpath 返回越界长度 {path_len}"
            )));
        }
        let executable = String::from_utf8_lossy(&path_buf[..path_len]).into_owned();
        if executable.is_empty() {
            return Err(ProcessObserveError::Inaccessible(
                "proc_pidpath 返回空路径".to_string(),
            ));
        }

        Ok(ProcessIdentity {
            platform: "macos".to_string(),
            start_token: format!("{}.{:06}", info.pbi_start_tvsec, info.pbi_start_tvusec),
            executable,
        })
    }
}

#[cfg(windows)]
mod platform {
    use super::{ProcessIdentity, ProcessObserveError};

    use windows_sys::Win32::Foundation::{
        CloseHandle, ERROR_INVALID_PARAMETER, FILETIME, GetLastError,
    };
    use windows_sys::Win32::System::Threading::{
        GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
        QueryFullProcessImageNameW, WaitForSingleObject,
    };

    fn classify_os_error(code: u32) -> ProcessObserveError {
        if code == ERROR_INVALID_PARAMETER {
            ProcessObserveError::NotFound
        } else {
            ProcessObserveError::Inaccessible(format!("Win32 错误 {code}"))
        }
    }

    pub fn observe(pid: u32) -> Result<ProcessIdentity, ProcessObserveError> {
        // SAFETY: 只读查询进程，句柄在每条返回路径关闭。
        unsafe {
            // WaitForSingleObject 还需要 PROCESS_SYNCHRONIZE 权限。
            let handle = OpenProcess(
                PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
                0,
                pid,
            );
            if handle.is_null() {
                return Err(classify_os_error(GetLastError()));
            }
            // 已退出但句柄尚未关闭的进程仍可能被 OpenProcess 命中；用内核等待对象先
            // 判定是否已经终止，避免把已死亡的 PID 误报成不可确认（也就不会发信号）。
            // WAIT_OBJECT_0=0（已终止），WAIT_TIMEOUT=258（仍在运行）。
            let wait = WaitForSingleObject(handle, 0);
            if wait == 0 {
                CloseHandle(handle);
                return Err(ProcessObserveError::NotFound);
            }
            if wait != 258 {
                CloseHandle(handle);
                return Err(ProcessObserveError::Inaccessible(format!(
                    "WaitForSingleObject 查询进程存活失败：{wait}"
                )));
            }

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
            if GetProcessTimes(handle, &mut creation, &mut exit, &mut kernel, &mut user) == 0 {
                let code = GetLastError();
                CloseHandle(handle);
                return Err(classify_os_error(code));
            }

            let mut path_buf = vec![0u16; 32768];
            let mut path_len = path_buf.len() as u32;
            if QueryFullProcessImageNameW(handle, 0, path_buf.as_mut_ptr(), &mut path_len) == 0 {
                let code = GetLastError();
                CloseHandle(handle);
                return Err(classify_os_error(code));
            }
            CloseHandle(handle);

            let path_len = usize::try_from(path_len).unwrap_or(0).min(path_buf.len());
            let executable = String::from_utf16_lossy(&path_buf[..path_len]);
            if executable.is_empty() {
                return Err(ProcessObserveError::Inaccessible(
                    "QueryFullProcessImageNameW 返回空路径".to_string(),
                ));
            }
            let filetime = ((creation.dwHighDateTime as u64) << 32) | creation.dwLowDateTime as u64;
            if filetime == 0 {
                return Err(ProcessObserveError::Inaccessible(
                    "GetProcessTimes 返回空创建时间".to_string(),
                ));
            }
            Ok(ProcessIdentity {
                platform: "windows".to_string(),
                start_token: format!("{filetime:016x}"),
                executable,
            })
        }
    }
}

#[cfg(not(any(target_os = "macos", windows)))]
mod platform {
    use super::{ProcessIdentity, ProcessObserveError};

    pub fn observe(_pid: u32) -> Result<ProcessIdentity, ProcessObserveError> {
        Err(ProcessObserveError::Inaccessible(
            "当前平台不支持进程身份读取".to_string(),
        ))
    }
}

// ---------------------------------------------------------------------------
// 身份匹配与候选检查
// ---------------------------------------------------------------------------

/// 记录身份与当前 OS 实际进程的判定结果。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum IdentityCheck {
    /// 平台、启动标识、可执行文件全部精确匹配，且平台等于当前平台。
    Matched { observed: ProcessIdentity },
    /// 进程存在但身份字段有任一不符（含仅 PID 相同的情况）。
    Mismatched { observed: ProcessIdentity },
    /// 进程不存在或已是僵尸，不得当作匹配。
    Dead,
    /// 进程存在但身份不可读取/不可确认。
    Unverifiable { reason: String },
}

/// 以记录 PID 询问观察器，并要求完整身份精确匹配当前平台。仅 PID 相同绝不匹配。
pub fn verify_identity(record: &RetainedRecord, observer: &dyn ProcessObserver) -> IdentityCheck {
    if !record.identity.is_complete() {
        return IdentityCheck::Unverifiable {
            reason: "记录缺少完整进程身份".to_string(),
        };
    }
    match observer.observe(record.pid) {
        Ok(observed) => {
            let same_platform = record.identity.platform == current_platform()
                && observed.platform == current_platform();
            if same_platform && record.identity.matches(&observed) {
                IdentityCheck::Matched { observed }
            } else {
                IdentityCheck::Mismatched { observed }
            }
        }
        Err(ProcessObserveError::NotFound) => IdentityCheck::Dead,
        Err(ProcessObserveError::Inaccessible(reason)) => IdentityCheck::Unverifiable { reason },
    }
}

/// 只读检查保留记录的完整结果。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RetainedCandidate {
    /// 没有记录文件。
    Absent,
    /// 记录存在但不受支持/不完整/被篡改/不属于当前配置目录；不是候选。
    Invalid { reason: String },
    /// 唯一可接管候选：结构有效且当前 OS 进程身份精确匹配。
    Matched {
        record: RetainedRecord,
        observed: ProcessIdentity,
    },
    /// 进程仍在但身份不符（PID 复用/别的进程），不是候选。
    Mismatched {
        record: RetainedRecord,
        observed: ProcessIdentity,
    },
    /// 记录的进程已死，不是候选。
    Dead { record: RetainedRecord },
    /// 进程可能仍在但无法确认身份，不是候选。
    Unverifiable {
        record: RetainedRecord,
        reason: String,
    },
}

impl RetainedCandidate {
    /// 仅 Matched 返回记录；其它结果一律 None。
    pub fn matched_record(&self) -> Option<&RetainedRecord> {
        match self {
            Self::Matched { record, .. } => Some(record),
            _ => None,
        }
    }

    /// 若已读到结构有效的记录，返回其引用（含不匹配/已死等非候选）。
    pub fn record(&self) -> Option<&RetainedRecord> {
        match self {
            Self::Matched { record, .. }
            | Self::Mismatched { record, .. }
            | Self::Dead { record }
            | Self::Unverifiable { record, .. } => Some(record),
            Self::Absent | Self::Invalid { .. } => None,
        }
    }
}

/// 读取并校验记录；不存在返回 Ok(None)，读取/解析/完整性失败返回 Err（调用方视为 Invalid）。
pub fn load_record(config_path: &Path) -> Result<Option<RetainedRecord>, String> {
    let path = record_path(config_path);
    let raw = match fs::read_to_string(&path) {
        Ok(raw) => raw,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(format!("读取保留记录 {} 失败：{err}", path.display())),
    };
    let record: RetainedRecord = serde_json::from_str(&raw)
        .map_err(|err| format!("保留记录 {} 不是完整合法 JSON：{err}", path.display()))?;
    record
        .validate_for_config(config_path)
        .map_err(|reason| format!("保留记录 {} 无效：{reason}", path.display()))?;
    Ok(Some(record))
}

/// 只读检查当前配置目录的保留记录，不启动/停止或修改任何进程与文件。
pub fn inspect_retained(config_path: &Path, observer: &dyn ProcessObserver) -> RetainedCandidate {
    match load_record(config_path) {
        Ok(None) => RetainedCandidate::Absent,
        Err(reason) => RetainedCandidate::Invalid { reason },
        Ok(Some(record)) => match verify_identity(&record, observer) {
            IdentityCheck::Matched { observed } => RetainedCandidate::Matched { record, observed },
            IdentityCheck::Mismatched { observed } => {
                RetainedCandidate::Mismatched { record, observed }
            }
            IdentityCheck::Dead => RetainedCandidate::Dead { record },
            IdentityCheck::Unverifiable { reason } => {
                RetainedCandidate::Unverifiable { record, reason }
            }
        },
    }
}

/// 用真实 OS 阻止器检查保留记录。
pub fn inspect_retained_system(config_path: &Path) -> RetainedCandidate {
    inspect_retained(config_path, &SystemObserver)
}

// ---------------------------------------------------------------------------
// 原子写、删除与残留临时文件清理
// ---------------------------------------------------------------------------

fn lock_io() -> std::sync::MutexGuard<'static, ()> {
    RECORD_IO_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn temp_record_path(config_path: &Path) -> PathBuf {
    config_dir(config_path).join(format!("{RECORD_FILE_NAME}.{}.tmp", std::process::id()))
}

fn sync_dir(dir: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        File::open(dir)?.sync_all()
    }
    #[cfg(not(unix))]
    {
        let _ = dir;
        Ok(())
    }
}

fn remove_file_best_effort(path: &Path) {
    let _ = fs::remove_file(path);
}

/// 原子保存保留记录：同目录临时文件 + 0600 + fsync + rename + 父目录 fsync。
///
/// 任一失败都会清理临时文件（或撤回尚未同步目录项的新记录）并返回错误，
/// 调用方不得在 Err 后执行宿主动作（隐藏/退出）。
pub fn save_record(config_path: &Path, record: &RetainedRecord) -> Result<PathBuf, String> {
    record.validate_for_config(config_path)?;
    let _guard = lock_io();

    let destination = record_path(config_path);
    let parent = config_dir(config_path);
    fs::create_dir_all(&parent)
        .map_err(|err| format!("创建配置目录 {} 失败：{err}", parent.display()))?;

    let tmp = temp_record_path(config_path);
    let mut text =
        serde_json::to_string_pretty(record).map_err(|err| format!("序列化保留记录失败：{err}"))?;
    text.push('\n');

    let write_result = (|| -> Result<(), String> {
        let mut options = OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options
            .open(&tmp)
            .map_err(|err| format!("创建临时保留记录 {} 失败：{err}", tmp.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(fs::Permissions::from_mode(0o600))
                .map_err(|err| format!("设置临时保留记录权限失败：{err}"))?;
        }
        file.write_all(text.as_bytes())
            .map_err(|err| format!("写入临时保留记录失败：{err}"))?;
        file.sync_all()
            .map_err(|err| format!("同步临时保留记录失败：{err}"))?;
        drop(file);
        fs::rename(&tmp, &destination)
            .map_err(|err| format!("原子替换保留记录 {} 失败：{err}", destination.display()))?;
        if let Err(err) = sync_dir(&parent) {
            // 目录项尚未确认落盘：撤回刚 rename 的新记录，避免重启后被误当已提交候选。
            remove_file_best_effort(&destination);
            let _ = sync_dir(&parent);
            return Err(format!(
                "同步配置目录 {} 失败，已撤回新保留记录：{err}",
                parent.display()
            ));
        }
        Ok(())
    })();

    if let Err(err) = write_result {
        remove_file_best_effort(&tmp);
        return Err(err);
    }
    Ok(destination)
}

fn delete_record_unlocked(config_path: &Path) -> Result<(), String> {
    let path = record_path(config_path);
    let parent = config_dir(config_path);
    match fs::remove_file(&path) {
        Ok(()) => sync_dir(&parent)
            .map_err(|err| format!("同步配置目录 {} 失败：{err}", parent.display())),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(format!("删除保留记录 {} 失败：{err}", path.display())),
    }
}

/// 删除保留记录（不存在视为成功），并同步父目录。
pub fn delete_record(config_path: &Path) -> Result<(), String> {
    let _guard = lock_io();
    delete_record_unlocked(config_path)
}

/// 删除一条已校验记录的预期运行日志和保留记录（用于清理失效候选）。
///
/// 先重新校验记录与当前配置目录的绑定，绝不删除 logPath 指向的任意路径。
pub fn delete_record_and_log(config_path: &Path, record: &RetainedRecord) -> Result<(), String> {
    record.validate_for_config(config_path)?;
    let _guard = lock_io();
    let log_path = PathBuf::from(&record.log_path);
    match fs::remove_file(&log_path) {
        Ok(()) => {}
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => {
            return Err(format!("删除运行日志 {} 失败：{err}", log_path.display()));
        }
    }
    delete_record_unlocked(config_path)
}

/// 判断 PID 是否可能仍存活：身份可读或不可读均保守视为存活；仅明确 NotFound 为已死。
fn pid_may_be_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    match SystemObserver.observe(pid) {
        Ok(_) | Err(ProcessObserveError::Inaccessible(_)) => true,
        Err(ProcessObserveError::NotFound) => false,
    }
}

/// 清理本进程或已死进程遗留的 retained-dsh.<pid>.tmp；保留其它存活 PID 的临时文件和无关文件。
pub fn cleanup_stale_tmp(config_path: &Path) -> Result<Vec<PathBuf>, String> {
    let _guard = lock_io();
    let dir = config_dir(config_path);
    let entries = match fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(format!("读取配置目录 {} 失败：{err}", dir.display())),
    };

    let own_pid = std::process::id();
    let mut removed = Vec::new();
    let mut first_error: Option<String> = None;
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(err) => {
                if first_error.is_none() {
                    first_error = Some(format!("枚举配置目录 {} 失败：{err}", dir.display()));
                }
                continue;
            }
        };
        let file_name = entry.file_name();
        let Some(name) = file_name.to_str() else {
            continue;
        };
        let Some(middle) = name
            .strip_prefix(&format!("{RECORD_FILE_NAME}."))
            .and_then(|rest| rest.strip_suffix(".tmp"))
        else {
            continue;
        };
        if middle.is_empty() || !middle.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let Ok(pid) = middle.parse::<u32>() else {
            continue;
        };
        match entry.file_type() {
            Ok(file_type) if file_type.is_dir() => continue,
            Ok(_) => {}
            Err(err) => {
                if first_error.is_none() {
                    first_error = Some(format!("读取 {} 类型失败：{err}", entry.path().display()));
                }
                continue;
            }
        }
        if pid != own_pid && pid_may_be_alive(pid) {
            continue;
        }
        match fs::remove_file(entry.path()) {
            Ok(()) => removed.push(entry.path()),
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => {
                if first_error.is_none() {
                    first_error = Some(format!(
                        "删除残留临时文件 {} 失败：{err}",
                        entry.path().display()
                    ));
                }
            }
        }
    }
    if !removed.is_empty() {
        let _ = sync_dir(&dir);
    }
    if let Some(err) = first_error {
        return Err(err);
    }
    Ok(removed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::retention::ProcessObserveError::{Inaccessible, NotFound};
    use std::cell::Cell;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(tag: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "dsh-launcher-retention-{}-{}-{}",
                std::process::id(),
                tag,
                NEXT_TEMP.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).expect("create test temp dir");
            Self { path }
        }

        fn path(&self) -> &Path {
            &self.path
        }

        fn config(&self) -> PathBuf {
            self.path.join("config").join("config.json")
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    fn identity(platform: &str, token: &str, executable: &str) -> ProcessIdentity {
        ProcessIdentity {
            platform: platform.to_string(),
            start_token: token.to_string(),
            executable: executable.to_string(),
        }
    }

    fn sample_identity() -> ProcessIdentity {
        identity(current_platform(), "1700000000.123456", "/opt/dsh/bin/dsh")
    }

    fn record_with_identity(config: &Path, pid: u32, identity: ProcessIdentity) -> RetainedRecord {
        RetainedRecord::new_retained(
            config,
            "0123456789abcdef0123456789abcdef",
            pid,
            identity,
            "http://127.0.0.1:43127/",
            "2026-12-24T09:00:00Z",
        )
        .expect("valid sample record")
    }

    fn sample_record(config: &Path, pid: u32) -> RetainedRecord {
        record_with_identity(config, pid, sample_identity())
    }

    fn write_raw_record(config: &Path, raw: &str) {
        let dir = config_dir(config);
        fs::create_dir_all(&dir).unwrap();
        fs::write(record_path(config), raw).unwrap();
    }

    struct FakeObserver {
        response: Result<ProcessIdentity, ProcessObserveError>,
        seen_pid: Cell<u32>,
    }

    impl FakeObserver {
        fn new(response: Result<ProcessIdentity, ProcessObserveError>) -> Self {
            Self {
                response,
                seen_pid: Cell::new(0),
            }
        }

        fn dead() -> Self {
            Self::new(Err(NotFound))
        }
    }

    impl ProcessObserver for FakeObserver {
        fn observe(&self, pid: u32) -> Result<ProcessIdentity, ProcessObserveError> {
            self.seen_pid.set(pid);
            self.response.clone()
        }
    }

    #[test]
    fn schema_roundtrip_atomic_save_and_0600_permissions() {
        let temp = TempDir::new("schema");
        let config = temp.config();
        let identity = identity(current_platform(), "1700000000.123456", "/opt/dsh/bin/dsh");
        let record = RetainedRecord::new_retained(
            &config,
            "0123456789abcdef0123456789abcdef",
            4242,
            identity.clone(),
            "https://127.0.0.1:43127/?token=abc",
            "2026-12-24T09:00:00Z",
        )
        .unwrap();
        assert_eq!(record.version, RECORD_VERSION);
        assert_eq!(record.state, RETAINED_STATE);
        assert!(!record.retained_at.is_empty());

        let saved_path = save_record(&config, &record).unwrap();
        assert_eq!(saved_path, record_path(&config));
        assert_eq!(saved_path, config_dir(&config).join("retained-dsh.json"));

        let text = fs::read_to_string(&saved_path).unwrap();
        let value: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(value["version"].as_u64(), Some(1));
        assert_eq!(value["state"].as_str(), Some("retained"));
        assert_eq!(
            value["runId"].as_str(),
            Some("0123456789abcdef0123456789abcdef")
        );
        assert_eq!(value["pid"].as_u64(), Some(4242));
        assert_eq!(
            value["url"].as_str(),
            Some("https://127.0.0.1:43127/?token=abc")
        );
        assert_eq!(value["startedAt"].as_str(), Some("2026-12-24T09:00:00Z"));
        assert_eq!(
            value["retainedAt"].as_str(),
            Some(record.retained_at.as_str())
        );
        assert_eq!(
            value["identity"]["platform"].as_str(),
            Some(current_platform())
        );
        assert_eq!(
            value["identity"]["startToken"].as_str(),
            Some("1700000000.123456")
        );
        assert_eq!(
            value["identity"]["executable"].as_str(),
            Some("/opt/dsh/bin/dsh")
        );
        let expected_log = crate::runlog::log_path(&config, &record.run_id).unwrap();
        assert_eq!(
            value["logPath"].as_str(),
            Some(expected_log.to_string_lossy().as_ref())
        );
        assert!(Path::new(&record.log_path).is_absolute());
        assert!(value.get("run_id").is_none());
        assert!(value.get("started_at").is_none());
        assert!(value.get("log_path").is_none());
        assert!(value["identity"].get("start_token").is_none());

        let loaded = load_record(&config).unwrap().expect("record exists");
        assert_eq!(loaded, record);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&saved_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "retained-dsh.json must be 0600");
        }

        // 原子写完成且无临时文件残留（save 只创建配置目录与记录文件）。
        let names: Vec<String> = fs::read_dir(config_dir(&config))
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, vec![RECORD_FILE_NAME.to_string()]);
    }

    #[test]
    fn atomic_rewrite_replaces_record_and_failed_save_preserves_existing() {
        let temp = TempDir::new("rewrite");
        let config = temp.path().join("config.json");
        let mut record = sample_record(&config, 4242);
        save_record(&config, &record).unwrap();

        record.url = "http://127.0.0.1:55555/next".to_string();
        save_record(&config, &record).unwrap();
        let loaded = load_record(&config).unwrap().unwrap();
        assert_eq!(loaded.url, "http://127.0.0.1:55555/next");
        assert_eq!(loaded, record);
        let names: Vec<String> = fs::read_dir(config_dir(&config))
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, vec![RECORD_FILE_NAME.to_string()]);

        // 校验失败不触碰现有记录。
        let before = fs::read(record_path(&config)).unwrap();
        let mut invalid = record.clone();
        invalid.state = "draft".to_string();
        assert!(save_record(&config, &invalid).is_err());
        assert_eq!(fs::read(record_path(&config)).unwrap(), before);

        // 临时路径被目录占住时，真正落盘失败也不触碰旧记录。
        let blocked_tmp = temp_record_path(&config);
        fs::create_dir(&blocked_tmp).unwrap();
        let mut replacement = record.clone();
        replacement.url = "http://127.0.0.1:55556/blocked".to_string();
        let err = save_record(&config, &replacement).unwrap_err();
        assert!(err.contains("创建临时保留记录"), "unexpected error: {err}");
        assert_eq!(fs::read(record_path(&config)).unwrap(), before);
        assert!(blocked_tmp.is_dir());
        fs::remove_dir(&blocked_tmp).unwrap();

        // 配置目录路径本身是普通文件：失败且保留原文件，不落任何记录。
        let blocked = temp.path().join("blocked");
        fs::write(&blocked, b"keep me").unwrap();
        let blocked_config = blocked.join("config.json");
        let record = sample_record(&blocked_config, 4242);
        let err = save_record(&blocked_config, &record).unwrap_err();
        assert!(err.contains("创建配置目录"), "unexpected error: {err}");
        assert_eq!(fs::read(&blocked).unwrap(), b"keep me");
        assert!(!blocked.join(RECORD_FILE_NAME).exists());
    }

    #[test]
    fn unknown_version_draft_partial_and_incomplete_records_are_invalid_not_candidates() {
        let temp = TempDir::new("invalid");
        let config = temp.config();
        let valid_record = sample_record(&config, 4242);
        let valid_value = serde_json::to_value(&valid_record).unwrap();

        let cases: Vec<(&str, String)> = vec![
            ("empty file", String::new()),
            (
                "half written json",
                "{\"version\":1,\"state\":\"retained\",\"runId\":\"0123".to_string(),
            ),
            ("missing fields", String::new()), // placeholder replaced below
        ];
        for (label, raw) in cases {
            if label == "missing fields" {
                continue;
            }
            write_raw_record(&config, &raw);
            let observer = FakeObserver::dead();
            let candidate = inspect_retained(&config, &observer);
            assert!(
                matches!(candidate, RetainedCandidate::Invalid { .. }),
                "{label}: {candidate:?}"
            );
            assert!(load_record(&config).is_err(), "{label}");
            assert_eq!(
                observer.seen_pid.get(),
                0,
                "{label}: must not probe OS for invalid record"
            );
        }

        let mut missing_field = valid_value.clone();
        missing_field.as_object_mut().unwrap().remove("identity");
        let mut missing_token = valid_value.clone();
        missing_token["identity"]
            .as_object_mut()
            .unwrap()
            .remove("startToken");
        let mut unknown_version = valid_value.clone();
        unknown_version["version"] = serde_json::json!(2);
        let mut draft_state = valid_value.clone();
        draft_state["state"] = serde_json::json!("draft");
        let mut zero_pid = valid_value.clone();
        zero_pid["pid"] = serde_json::json!(0);
        let mut traversal_run_id = valid_value.clone();
        traversal_run_id["runId"] = serde_json::json!("../escape");
        let mut empty_token = valid_value.clone();
        empty_token["identity"]["startToken"] = serde_json::json!("");
        let mut bad_url = valid_value.clone();
        bad_url["url"] = serde_json::json!("ftp://127.0.0.1:43127/");
        let mut url_with_space = valid_value.clone();
        url_with_space["url"] = serde_json::json!("http://127.0.0.1:43127/a b");
        let mut rewritten_log_path = valid_value.clone();
        rewritten_log_path["logPath"] =
            serde_json::json!("runs/0123456789abcdef0123456789abcdef.log");
        let mut foreign_log_path = valid_value.clone();
        foreign_log_path["logPath"] = serde_json::json!("/tmp/foreign.log");
        let mut empty_started_at = valid_value.clone();
        empty_started_at["startedAt"] = serde_json::json!("");

        for (label, value) in [
            ("missing identity", missing_field),
            ("missing identity.startToken", missing_token),
            ("unknown record version", unknown_version),
            ("non-committed state", draft_state),
            ("zero pid", zero_pid),
            ("runId traversal", traversal_run_id),
            ("empty startToken", empty_token),
            ("non-http url", bad_url),
            ("url with whitespace", url_with_space),
            ("relative logPath", rewritten_log_path),
            ("logPath outside config dir", foreign_log_path),
            ("empty startedAt", empty_started_at),
        ] {
            write_raw_record(&config, &value.to_string());
            let observer = FakeObserver::dead();
            let candidate = inspect_retained(&config, &observer);
            assert!(
                matches!(candidate, RetainedCandidate::Invalid { .. }),
                "{label}: expected Invalid, got {candidate:?}"
            );
            assert!(load_record(&config).is_err(), "{label}");
            assert_eq!(observer.seen_pid.get(), 0, "{label}");
        }

        // 同样结构但在另一个配置目录下保存的记录不属于当前配置，是 Invalid。
        let other_temp = TempDir::new("invalid-other");
        let other_config = other_temp.config();
        let other_record = sample_record(&other_config, 4242);
        write_raw_record(
            &other_config,
            &serde_json::to_string(&other_record).unwrap(),
        );
        let observer = FakeObserver::new(Ok(sample_identity()));
        let candidate = inspect_retained(&config, &observer);
        assert!(
            matches!(candidate, RetainedCandidate::Invalid { .. }),
            "{candidate:?}"
        );
        assert_eq!(observer.seen_pid.get(), 0);
    }

    #[test]
    fn identity_check_requires_exact_platform_token_and_executable_not_only_pid() {
        let temp = TempDir::new("identity");
        let config = temp.config();
        let recorded_identity = sample_identity();
        let record = record_with_identity(&config, 4242, recorded_identity.clone());
        save_record(&config, &record).unwrap();

        let observer = FakeObserver::new(Ok(recorded_identity.clone()));
        match inspect_retained(&config, &observer) {
            RetainedCandidate::Matched {
                record: got,
                observed,
            } => {
                assert_eq!(got, record);
                assert_eq!(observed, recorded_identity);
            }
            other => panic!("expected Matched, got {other:?}"),
        }
        assert_eq!(observer.seen_pid.get(), 4242);

        // 同一个 PID（4242）但任一身份字段有变化，都不得匹配。
        let variants = [
            identity(current_platform(), "1700000000.123457", "/opt/dsh/bin/dsh"),
            identity(current_platform(), "1700000099.123456", "/opt/dsh/bin/dsh"),
            identity(current_platform(), "1700000000.123456", "/opt/other/dsh"),
            identity(
                current_platform(),
                "1700000000.123456",
                "/opt/dsh/bin/dsh-2",
            ),
            identity("another-platform", "1700000000.123456", "/opt/dsh/bin/dsh"),
            ProcessIdentity {
                platform: current_platform().to_string(),
                start_token: String::new(),
                executable: "/opt/dsh/bin/dsh".to_string(),
            },
        ];
        for observed in variants {
            let observer = FakeObserver::new(Ok(observed.clone()));
            match inspect_retained(&config, &observer) {
                RetainedCandidate::Mismatched {
                    record: got,
                    observed: got_observed,
                } => {
                    assert_eq!(got, record);
                    assert_eq!(got_observed, observed);
                }
                other => panic!("expected Mismatched for {observed:?}, got {other:?}"),
            }
            assert_eq!(observer.seen_pid.get(), 4242);
            assert!(
                inspect_retained(&config, &FakeObserver::new(Ok(observed)))
                    .matched_record()
                    .is_none()
            );
        }

        let dead_observer = FakeObserver::dead();
        match inspect_retained(&config, &dead_observer) {
            RetainedCandidate::Dead { record: got } => assert_eq!(got, record),
            other => panic!("expected Dead, got {other:?}"),
        }
        assert_eq!(dead_observer.seen_pid.get(), 4242);

        let inaccessible = FakeObserver::new(Err(Inaccessible("EPERM".to_string())));
        match inspect_retained(&config, &inaccessible) {
            RetainedCandidate::Unverifiable {
                record: got,
                reason,
            } => {
                assert_eq!(got, record);
                assert_eq!(reason, "EPERM");
            }
            other => panic!("expected Unverifiable, got {other:?}"),
        }
        assert_eq!(inaccessible.seen_pid.get(), 4242);
        assert!(
            inspect_retained(&config, &inaccessible)
                .matched_record()
                .is_none()
        );

        // 即使注入的观察器返回了与记录一致的别平台身份，也不得在当前平台匹配。
        let foreign_platform = if current_platform() == "windows" {
            "macos"
        } else {
            "windows"
        };
        let foreign_identity = identity(foreign_platform, "1700000000.123456", "/opt/dsh/bin/dsh");
        let mut foreign_record = record.clone();
        foreign_record.identity = foreign_identity.clone();
        save_record(&config, &foreign_record).unwrap();
        let observer = FakeObserver::new(Ok(foreign_identity));
        match inspect_retained(&config, &observer) {
            RetainedCandidate::Mismatched { record: got, .. } => assert_eq!(got, foreign_record),
            other => panic!("expected Mismatched for foreign platform record, got {other:?}"),
        }
        assert_eq!(observer.seen_pid.get(), 4242);
    }

    #[test]
    fn absent_record_and_deletions_are_safe() {
        let temp = TempDir::new("absent");
        let config = temp.config();
        assert!(load_record(&config).unwrap().is_none());
        let observer = FakeObserver::dead();
        assert_eq!(
            inspect_retained(&config, &observer),
            RetainedCandidate::Absent
        );
        assert_eq!(observer.seen_pid.get(), 0);
        delete_record(&config).unwrap();
        assert!(cleanup_stale_tmp(&config).unwrap().is_empty());

        let record = sample_record(&config, 4242);
        save_record(&config, &record).unwrap();
        let log = crate::runlog::log_path(&config, &record.run_id).unwrap();
        fs::create_dir_all(log.parent().unwrap()).unwrap();
        fs::write(&log, b"log bytes").unwrap();
        let victim = temp.path().join("victim.log");
        fs::write(&victim, b"do not delete").unwrap();

        // 配置目录不一致或记录被篡改时，拒绝删除日志和目标。
        let wrong_config = temp.path().join("other").join("config.json");
        assert!(delete_record_and_log(&wrong_config, &record).is_err());
        let mut tampered = record.clone();
        tampered.log_path = victim.to_string_lossy().into_owned();
        assert!(delete_record_and_log(&config, &tampered).is_err());
        assert!(record_path(&config).exists());
        assert!(log.exists());
        assert!(victim.exists());

        delete_record(&config).unwrap();
        assert!(!record_path(&config).exists());
        assert!(log.exists());
        delete_record(&config).unwrap();

        save_record(&config, &record).unwrap();
        delete_record_and_log(&config, &record).unwrap();
        assert!(!record_path(&config).exists());
        assert!(!log.exists());
        assert!(victim.exists());
        delete_record_and_log(&config, &record).unwrap();
    }

    #[cfg(any(target_os = "macos", windows))]
    #[test]
    fn system_observer_reads_real_current_process_identity_and_dead_process() {
        let pid = std::process::id();
        let observed = SystemObserver
            .observe(pid)
            .expect("OS must expose current process identity");
        assert_eq!(observed.platform, current_platform());
        assert!(observed.is_complete(), "{observed:?}");
        assert_eq!(SystemObserver.observe(pid).unwrap(), observed);
        #[cfg(target_os = "macos")]
        {
            assert!(
                Path::new(&observed.executable).is_absolute(),
                "{observed:?}"
            );
            let (seconds, micros) = observed
                .start_token
                .split_once('.')
                .expect("macOS token is tvsec.tvusec");
            let seconds: u64 = seconds.parse().unwrap();
            let micros: u64 = micros.parse().unwrap();
            assert!(micros < 1_000_000);
            let now = timefmt::now_unix();
            assert!(
                seconds <= now + 60,
                "start time {seconds} is in the future (now {now})"
            );
            assert!(
                seconds.saturating_add(7 * 86_400) >= now,
                "start time {seconds} implausibly old (now {now})"
            );
        }

        let temp = TempDir::new("system-real");
        let config = temp.config();
        let record = record_with_identity(&config, pid, observed.clone());
        save_record(&config, &record).unwrap();
        match inspect_retained_system(&config) {
            RetainedCandidate::Matched {
                record: got,
                observed: got_observed,
            } => {
                assert_eq!(got, record);
                assert_eq!(got_observed, observed);
            }
            other => panic!("real current process should match, got {other:?}"),
        }

        #[cfg(unix)]
        {
            use std::process::Command;
            let mut child = Command::new("sleep").arg("30").spawn().unwrap();
            let child_pid = child.id();
            let live_identity = SystemObserver
                .observe(child_pid)
                .expect("child process identity readable");
            assert_eq!(live_identity.platform, current_platform());
            assert!(live_identity.is_complete(), "{live_identity:?}");
            assert_ne!(live_identity.start_token, observed.start_token);
            assert_ne!(live_identity.executable, observed.executable);

            // 同一 PID 4242 的 fake 记录不能套到真实其他进程：用子进程 PID 配当前进程身份来验证不匹配。
            let reused_pid_record = record_with_identity(&config, child_pid, observed.clone());
            save_record(&config, &reused_pid_record).unwrap();
            let candidate = inspect_retained_system(&config);
            assert!(
                matches!(candidate, RetainedCandidate::Mismatched { .. }),
                "reused PID must be Mismatched, got {candidate:?}"
            );

            let _ = child.kill();
            let _ = child.wait();
            assert!(
                matches!(SystemObserver.observe(child_pid), Err(NotFound)),
                "reaped child must be NotFound: {:?}",
                SystemObserver.observe(child_pid)
            );
            let dead_record = record_with_identity(&config, child_pid, live_identity);
            save_record(&config, &dead_record).unwrap();
            assert!(matches!(
                inspect_retained_system(&config),
                RetainedCandidate::Dead { .. }
            ));
        }
    }

    #[cfg(unix)]
    #[test]
    fn cleanup_stale_tmp_removes_own_and_dead_pid_files_only() {
        use std::process::Command;

        let temp = TempDir::new("cleanup");
        let config = temp.config();
        let dir = config_dir(&config);
        fs::create_dir_all(&dir).unwrap();

        let mut dead_child = Command::new("sleep").arg("30").spawn().unwrap();
        let dead_pid = dead_child.id();
        let mut live_child = Command::new("sleep").arg("30").spawn().unwrap();
        let live_pid = live_child.id();
        dead_child.kill().unwrap();
        dead_child.wait().unwrap();

        let own = dir.join(format!("{RECORD_FILE_NAME}.{}.tmp", std::process::id()));
        let dead = dir.join(format!("{RECORD_FILE_NAME}.{dead_pid}.tmp"));
        let live = dir.join(format!("{RECORD_FILE_NAME}.{live_pid}.tmp"));
        for path in [&own, &dead, &live] {
            fs::write(path, b"partial record").unwrap();
        }
        // 目录即便命名符合模式也不能被 remove_file 清理掉。
        let fake_dir = dir.join(format!("{RECORD_FILE_NAME}.0.tmp"));
        fs::create_dir(&fake_dir).unwrap();
        let unrelated = [
            dir.join("config.json"),
            dir.join(RECORD_FILE_NAME),
            dir.join(format!("{RECORD_FILE_NAME}.{dead_pid}.tmp.bak")),
            dir.join(format!("{RECORD_FILE_NAME}.notdigits.tmp")),
            dir.join(format!("other.{dead_pid}.tmp")),
        ];
        for path in &unrelated {
            fs::write(path, b"keep").unwrap();
        }

        let removed = cleanup_stale_tmp(&config).unwrap();
        assert_eq!(removed.len(), 2, "removed={removed:?}");
        assert!(removed.contains(&own));
        assert!(removed.contains(&dead));
        assert!(!own.exists());
        assert!(!dead.exists());
        assert!(live.exists(), "live other PID temp must be preserved");
        assert!(fake_dir.is_dir());
        for path in &unrelated {
            assert!(path.exists(), "unrelated file removed: {}", path.display());
        }

        let _ = live_child.kill();
        let _ = live_child.wait();
        let removed_after_exit = cleanup_stale_tmp(&config).unwrap();
        assert_eq!(removed_after_exit, vec![live.clone()]);
        assert!(!live.exists());
        assert!(fake_dir.is_dir());
        for path in &unrelated {
            assert!(path.exists());
        }
    }
}
