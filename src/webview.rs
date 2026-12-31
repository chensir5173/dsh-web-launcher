//! 内嵌窗口宿主：Windows 是 WebView2 原生 COM（无第三方 crate），macOS 是 WKWebView（见 `macos.rs`）。
//!
//! WebView2Loader.dll 与 WebView2 用户数据目录优先放在 `%LOCALAPPDATA%\dsh-web-launcher`；
//! 该目录不可写（受限沙箱/策略）时依次回退到 `%TEMP%\dsh-web-launcher` 与 `<exe 目录>\dsh-web-launcher-data`。
//!
//! 其它非 Windows 平台提供可编译 stub：open_window / open_window_blocking 返回 Err。

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

#[cfg(any(windows, target_os = "macos", test))]
use crate::config::CloseWindowAction;
use crate::hosttoken::HostToken;
#[cfg(any(windows, target_os = "macos", test))]
use crate::lifecycle::{LifecyclePhase, MainCloseAction, MainCloseOutcome};
#[cfg(any(windows, target_os = "macos"))]
use crate::process::AppEvent;
use crate::process::Inner;
#[cfg(any(windows, target_os = "macos", test))]
use crate::process::{WindowState, WindowVisibility};

/// 窗口角色：只有启动器主窗口允许注入宿主凭据。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WindowRole {
    Main,
    DshWebUi,
}

/// 返回本窗口文档开始时需要注入的脚本；DSH Web UI 永远没有初始化脚本。
#[cfg(any(windows, target_os = "macos", test))]
pub(crate) fn window_initialization_script(
    role: WindowRole,
    host_token: Option<&HostToken>,
) -> Option<String> {
    match role {
        WindowRole::Main => host_token.map(HostToken::initialization_script),
        WindowRole::DshWebUi => None,
    }
}

static GUI_ENABLED: AtomicBool = AtomicBool::new(false);
type LogHook = Arc<dyn Fn(&str, String) + Send + Sync>;
static LOG_HOOK: OnceLock<Mutex<Option<LogHook>>> = OnceLock::new();

/// 原生宿主对主窗口可见性的目标动作。宿主线程只执行本枚举，不直接改协调器状态。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HostWindowAction {
    Show,
    Hide,
    Unavailable,
}

/// 由协调器/窗口状态推导宿主应执行的动作。
///
/// - `Unavailable` 永远优先：无主窗口能力时不伪造显示/隐藏。
/// - 关闭弹框与退出守卫必须有可见主窗口承载，即使可见性字段一时仍为 HiddenToTray，
///   也必须先恢复显示，不能借普通关闭策略隐藏。
/// - 其余情况严格跟随有效可见性状态。
#[cfg(any(windows, target_os = "macos", test))]
pub(crate) fn host_window_action(state: &WindowState) -> HostWindowAction {
    if state.visibility == WindowVisibility::Unavailable {
        return HostWindowAction::Unavailable;
    }
    if state.close_prompt.is_some() || state.exit_guard.is_some() {
        return HostWindowAction::Show;
    }
    match state.visibility {
        WindowVisibility::Visible => HostWindowAction::Show,
        WindowVisibility::HiddenToTray => HostWindowAction::Hide,
        WindowVisibility::Unavailable => HostWindowAction::Unavailable,
    }
}

/// 主窗口普通关闭只有在策略结果**严格**为最小化、协调器仍在 Normal，且宿主当前
/// 确实处于可见语义时才允许隐藏到托盘；守卫/弹框/收尾或无效状态不得隐藏。
#[cfg(any(windows, target_os = "macos", test))]
pub(crate) fn should_hide_after_main_close(
    outcome: &MainCloseOutcome,
    phase: LifecyclePhase,
    visibility: WindowVisibility,
) -> bool {
    matches!(outcome, MainCloseOutcome::Minimize)
        && phase == LifecyclePhase::Normal
        && visibility == WindowVisibility::Visible
}

/// 将配置的有效关闭策略映射为协调器的主窗口关闭动作。
#[cfg(any(windows, target_os = "macos", test))]
pub(crate) fn main_close_action(action: CloseWindowAction) -> MainCloseAction {
    match action {
        CloseWindowAction::Ask => MainCloseAction::Ask,
        CloseWindowAction::Minimize => MainCloseAction::Minimize,
        CloseWindowAction::Quit => MainCloseAction::Quit,
    }
}

/// 原生窗口关闭入口：读取当前有效配置并交给统一协调器；不在宿主线程写配置/杀进程。
#[cfg(any(windows, target_os = "macos"))]
pub(crate) fn request_main_close_for_policy(inner: &Inner) -> MainCloseOutcome {
    let action = main_close_action(inner.current_config().close_window_action);
    inner.request_main_close(action)
}

/// 可见性同步线程的 RAII 句柄。Drop 时先置停止标志再 join，避免事件循环退出后残留线程。
#[cfg(any(windows, target_os = "macos"))]
pub(crate) struct HostVisibilityWatcher {
    stop: Arc<AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

#[cfg(any(windows, target_os = "macos"))]
impl Drop for HostVisibilityWatcher {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

/// 订阅协调器广播的 `WindowState`，把目标动作投递给原生宿主投递器。
/// 弹框或守卫出现时即使动作仍是 Show 也必须再投递（窗口可能被系统任务栏最小化）；
/// 显式 `HostShowRequested` 照旧逐次投递。
/// `send` 必须在宿主 UI 线程执行实际 Win32/AppKit 操作；它本身只允许投递（幂等、非阻塞）。
#[cfg(any(windows, target_os = "macos"))]
pub(crate) fn spawn_host_visibility_watcher<F>(
    inner: Arc<Inner>,
    mut send: F,
) -> HostVisibilityWatcher
where
    F: FnMut(HostWindowAction) -> bool + Send + 'static,
{
    let stop = Arc::new(AtomicBool::new(false));
    let stop_thread = Arc::clone(&stop);
    let handle = std::thread::Builder::new()
        .name("host-visibility-watcher".to_string())
        .spawn(move || {
            let mut events = inner.events.subscribe();
            let initial = host_window_action(&inner.window_state());
            if !send(initial) {
                return;
            }
            let mut last_sent = Some(initial);
            while !stop_thread.load(Ordering::SeqCst) {
                match events.try_recv() {
                    Ok(AppEvent::HostShowRequested) => {
                        // 显式显示请求必须逐次投递（即便上次就是 Show、状态已 Visible），
                        // 才能恢复被系统最小化或被其它窗口遮挡的既有主窗口。
                        if !send(HostWindowAction::Show) {
                            break;
                        }
                        last_sent = Some(HostWindowAction::Show);
                    }
                    Ok(AppEvent::WindowState(state)) => {
                        let action = host_window_action(&state);
                        let prompt_or_guard =
                            state.close_prompt.is_some() || state.exit_guard.is_some();
                        let must_show = prompt_or_guard && action == HostWindowAction::Show;
                        if must_show || Some(action) != last_sent {
                            if !send(action) {
                                break;
                            }
                            last_sent = Some(action);
                        }
                    }
                    Ok(_) => continue,
                    Err(tokio::sync::broadcast::error::TryRecvError::Lagged(_)) => {
                        // 事件被覆盖时以最新状态对账，避免漏掉关键显隐迁移。
                        let state = inner.window_state();
                        let action = host_window_action(&state);
                        let prompt_or_guard =
                            state.close_prompt.is_some() || state.exit_guard.is_some();
                        let must_show = prompt_or_guard && action == HostWindowAction::Show;
                        if must_show || Some(action) != last_sent {
                            if !send(action) {
                                break;
                            }
                            last_sent = Some(action);
                        }
                    }
                    Err(tokio::sync::broadcast::error::TryRecvError::Empty) => {
                        std::thread::sleep(std::time::Duration::from_millis(50));
                    }
                    Err(tokio::sync::broadcast::error::TryRecvError::Closed) => break,
                }
            }
        })
        .ok();
    if handle.is_none() {
        emit_log("system", "无法启动宿主可见性同步线程");
    }
    HostVisibilityWatcher { stop, handle }
}

/// 安装日志钩子，把窗口线程内部的失败原因写入启动器日志（stream 通常为 "system"）。
pub fn install_log_hook(hook: LogHook) {
    let cell = LOG_HOOK.get_or_init(|| Mutex::new(None));
    let mut g = cell.lock().unwrap_or_else(|e| e.into_inner());
    *g = Some(hook);
}

/// 窗口线程统一错误出口：stderr 始终打印，若已安装日志钩子则同时写入启动器日志。
#[cfg(any(windows, target_os = "macos", test))]
pub(crate) fn emit_log(stream: &str, msg: impl Into<String>) {
    let msg = msg.into();
    eprintln!("[webview] {}", msg);
    if let Some(cell) = LOG_HOOK.get() {
        let hook = cell.lock().unwrap_or_else(|e| e.into_inner()).clone();
        if let Some(h) = hook {
            h(stream, msg);
        }
    }
}

/// 由 serve 在非 --no-window 启动时打开；供 /api/open 判断是否使用内嵌 WebView2。
pub fn set_gui_enabled(enabled: bool) {
    GUI_ENABLED.store(enabled, Ordering::SeqCst);
}

/// 当前进程是否启用了内嵌 WebView2 窗口。
pub fn gui_enabled() -> bool {
    GUI_ENABLED.load(Ordering::SeqCst)
}

/// 低完整性（Low/Untrusted）环境下 Windows WebView2 浏览器进程会崩溃（msedge.dll 0x80000003），
/// 因此启动器在低完整性下不再尝试创建内嵌窗口，改由调用方回退浏览器并提示用户正常启动。
pub const LOW_INTEGRITY_WINDOW_ERROR: &str = "当前进程处于低完整性级别（Low Integrity），Windows 无法创建内嵌 WebView2 窗口；请在资源管理器中正常启动 dsh-web-launcher";

/// 判断完整性 RID 是否低于 Medium（0x2000）。Low=0x1000，Untrusted=0x0000。
pub fn integrity_rid_is_low(rid: u32) -> bool {
    rid < 0x2000
}

/// 查询当前进程的完整性级别 RID（失败或非 Windows 返回 None）。
#[cfg(windows)]
pub fn current_integrity_rid() -> Option<u32> {
    imp::current_integrity_rid()
}

/// 查询当前进程的完整性级别 RID（失败或非 Windows 返回 None）。
#[cfg(not(windows))]
pub fn current_integrity_rid() -> Option<u32> {
    None
}

/// 当前进程是否处于低完整性级别（Low Mandatory Level 或更低）。
/// 查询失败时返回 false（按正常处理，由后续 WebView2 创建失败兜底）。
pub fn is_low_integrity() -> bool {
    current_integrity_rid()
        .map(integrity_rid_is_low)
        .unwrap_or(false)
}

/// 当前 LOCALAPPDATA 目录（可用 DSH_LAUNCHER_LOCALAPPDATA 覆盖，主要供测试隔离）。
pub fn local_appdata_dir() -> PathBuf {
    for key in ["DSH_LAUNCHER_LOCALAPPDATA", "LOCALAPPDATA"] {
        if let Some(v) = std::env::var_os(key)
            && !v.is_empty()
        {
            return PathBuf::from(v);
        }
    }
    if let Some(profile) = std::env::var_os("USERPROFILE")
        && !profile.is_empty()
    {
        return PathBuf::from(profile).join("AppData").join("Local");
    }
    PathBuf::from(".")
}

/// WebView2 主用户数据目录：%LOCALAPPDATA%\dsh-web-launcher\webview2（实际运行可能回退到备用目录）。
pub fn webview_user_data_dir() -> PathBuf {
    local_appdata_dir()
        .join("dsh-web-launcher")
        .join("webview2")
}

/// 释放 WebView2Loader.dll 的主目标路径：%LOCALAPPDATA%\dsh-web-launcher\WebView2Loader.dll（实际运行可能回退到备用目录）。
pub fn loader_cache_path() -> PathBuf {
    local_appdata_dir()
        .join("dsh-web-launcher")
        .join("WebView2Loader.dll")
}

/// 内嵌的 x64 WebView2Loader.dll（来自 VS 安装目录，已校验 PE machine=0x8664）。
pub fn embedded_loader_bytes() -> &'static [u8] {
    include_bytes!("../assets/WebView2Loader.dll")
}

/// 仅在目标不存在或字节不同时写入 WebView2Loader.dll，返回最终路径。
pub fn release_loader_to(dir: &Path, bytes: &[u8]) -> std::io::Result<PathBuf> {
    let target = dir.join("WebView2Loader.dll");
    let same = std::fs::read(&target)
        .map(|cur| cur.as_slice() == bytes)
        .unwrap_or(false);
    if same {
        return Ok(target);
    }
    std::fs::create_dir_all(dir)?;
    let tmp = dir.join(format!("WebView2Loader.dll.tmp-{}", std::process::id()));
    std::fs::write(&tmp, bytes)?;
    match std::fs::rename(&tmp, &target) {
        Ok(()) => Ok(target),
        Err(_) => {
            let _ = std::fs::remove_file(&tmp);
            std::fs::write(&target, bytes)?;
            Ok(target)
        }
    }
}

/// 打开一个 DSH Web UI 窗口（非阻塞：在线程内运行消息循环）。
/// 该入口不注入宿主凭据；主窗口必须走 [`open_main_window`]。
pub fn open_window(url: &str, title: &str) -> Result<(), String> {
    open_window_for_role(url, title, WindowRole::DshWebUi, None)
}

/// 打开启动器主窗口：宿主凭据只通过文档开始初始化脚本注入这个 WebView。
pub fn open_main_window(url: &str, title: &str, host_token: &HostToken) -> Result<(), String> {
    open_window_for_role(url, title, WindowRole::Main, Some(host_token))
}

fn open_window_for_role(
    url: &str,
    title: &str,
    role: WindowRole,
    host_token: Option<&HostToken>,
) -> Result<(), String> {
    open_window_with_host(url, title, role, host_token, None)
}

/// Windows 启动器主窗（由宿主协调器管理）的入口。
/// 主窗线程持有同一个 `Inner`：关闭请求必须走协调器，可见性命令回到该窗线程执行。
#[cfg(windows)]
pub fn open_hosted_main_window(url: &str, title: &str, inner: &Arc<Inner>) -> Result<(), String> {
    open_window_with_host(
        url,
        title,
        WindowRole::Main,
        Some(inner.host_token()),
        Some(Arc::clone(inner)),
    )
}

fn open_window_with_host(
    url: &str,
    title: &str,
    role: WindowRole,
    host_token: Option<&HostToken>,
    host: Option<Arc<Inner>>,
) -> Result<(), String> {
    let _ = &host;
    #[cfg(windows)]
    {
        if is_low_integrity() {
            return Err(LOW_INTEGRITY_WINDOW_ERROR.to_string());
        }
        let url = url.to_string();
        let title = title.to_string();
        let initialization_script = window_initialization_script(role, host_token);
        let host_for_thread = host.clone();
        let host_for_failure = host;
        let spawned = std::thread::Builder::new()
            .name("webview-window".to_string())
            .spawn(move || {
                if let Err(e) = imp::window_thread(
                    url,
                    title,
                    initialization_script,
                    role,
                    host_for_thread.clone(),
                ) {
                    eprintln!("[webview] {}", e);
                    if role == WindowRole::Main
                        && let Some(inner) = host_for_thread
                    {
                        inner.set_window_visibility(WindowVisibility::Unavailable);
                    }
                }
            });
        match spawned {
            Ok(_join) => Ok(()),
            Err(e) => {
                if role == WindowRole::Main
                    && let Some(inner) = host_for_failure
                {
                    inner.set_window_visibility(WindowVisibility::Unavailable);
                }
                Err(format!("无法创建 WebView2 窗口线程：{}", e))
            }
        }
    }
    #[cfg(target_os = "macos")]
    {
        match (role, host_token) {
            (WindowRole::Main, Some(token)) => crate::macos::open_main_window(url, title, token),
            _ => crate::macos::open_window(url, title),
        }
    }
    #[cfg(all(not(windows), not(target_os = "macos")))]
    {
        let _ = (url, title, role, host_token, host);
        Err("当前平台不支持内嵌 WebView2 窗口（仅 Windows 可用）".to_string())
    }
}

/// 阻塞打开一个内嵌 WebView2 窗口，直到窗口关闭才返回；供单实例第二进程使用。
pub fn open_window_blocking(url: &str, title: &str) -> Result<(), String> {
    #[cfg(windows)]
    {
        if is_low_integrity() {
            return Err(LOW_INTEGRITY_WINDOW_ERROR.to_string());
        }
        let url = url.to_string();
        let title = title.to_string();
        let spawned = std::thread::Builder::new()
            .name("webview-window".to_string())
            .spawn(move || imp::window_thread(url, title, None, WindowRole::DshWebUi, None));
        match spawned {
            Ok(handle) => match handle.join() {
                Ok(result) => result,
                Err(_) => Err("WebView2 窗口线程异常退出".to_string()),
            },
            Err(e) => Err(format!("无法创建 WebView2 窗口线程：{}", e)),
        }
    }
    #[cfg(target_os = "macos")]
    {
        // 需在主线程、tokio 运行时内调用：直接进入 macOS 事件循环，窗口关闭时返回。
        let _ = title;
        crate::macos::run(url, true).map(|_| ())
    }
    #[cfg(all(not(windows), not(target_os = "macos")))]
    {
        let _ = (url, title);
        Err("当前平台不支持内嵌 WebView2 窗口（仅 Windows 可用）".to_string())
    }
}

/// 独占控制台（双击启动）时隐藏并脱离控制台，避免出现黑窗；共享终端不处理。
pub fn hide_console_if_exclusive() {
    #[cfg(windows)]
    imp::hide_console_if_exclusive();
}

/// 显示一个警告对话框（用于低完整性回退失败等需要用户知晓的场景）。
pub fn show_warning_message(title: &str, msg: &str) {
    #[cfg(windows)]
    imp::show_warning(title, msg);
    #[cfg(not(windows))]
    {
        let _ = (title, msg);
    }
}

/// Windows 托盘菜单的固定项（顺序即菜单顺序）；非 Windows 的单元测试也校验这份文案。
#[cfg(any(windows, test))]
pub(crate) const TRAY_MENU_LABELS: [&str; 3] = ["显示启动器", "打开 Web UI", "退出"];

#[cfg(windows)]
mod imp {
    use super::*;
    use std::ffi::c_void;
    use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU32};
    use std::sync::{Arc, Mutex};
    use windows_sys::Win32::Foundation::{
        CloseHandle, GetLastError, HANDLE, HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM,
    };
    use windows_sys::Win32::Graphics::Gdi::{COLOR_WINDOW, GetSysColorBrush, UpdateWindow};
    use windows_sys::Win32::Security::{
        GetSidSubAuthority, GetSidSubAuthorityCount, GetTokenInformation, TOKEN_MANDATORY_LABEL,
        TOKEN_QUERY, TokenIntegrityLevel,
    };
    use windows_sys::Win32::System::Com::{
        COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize,
    };
    use windows_sys::Win32::System::Console::{
        FreeConsole, GetConsoleProcessList, GetConsoleWindow,
    };
    use windows_sys::Win32::System::LibraryLoader::{
        GetModuleHandleW, GetProcAddress, LoadLibraryW,
    };
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
    use windows_sys::Win32::UI::Shell::{
        NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NOTIFYICONDATAW, Shell_NotifyIconW,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        AdjustWindowRectEx, AppendMenuW, CREATESTRUCTW, CS_HREDRAW, CS_VREDRAW, CreatePopupMenu,
        CreateWindowExW, DefWindowProcW, DestroyMenu, DestroyWindow, DispatchMessageW,
        GWLP_USERDATA, GetClientRect, GetCursorPos, GetMessageW, GetSystemMetrics,
        GetWindowLongPtrW, HICON, IDC_ARROW, IMAGE_ICON, IsIconic, LR_DEFAULTSIZE, LR_SHARED,
        LoadCursorW, LoadImageW, MB_ICONERROR, MB_ICONWARNING, MB_OK, MB_SETFOREGROUND, MB_TOPMOST,
        MF_STRING, MINMAXINFO, MSG, MessageBoxW, PostMessageW, PostQuitMessage, RegisterClassExW,
        SM_CXSCREEN, SM_CYSCREEN, SMTO_ABORTIFHUNG, SMTO_BLOCK, SW_HIDE, SW_RESTORE, SW_SHOW,
        SendMessageTimeoutW, SetForegroundWindow, SetWindowLongPtrW, ShowWindow, TPM_LEFTALIGN,
        TPM_RETURNCMD, TPM_RIGHTBUTTON, TrackPopupMenuEx, TranslateMessage, WM_CLOSE,
        WM_CONTEXTMENU, WM_DESTROY, WM_GETMINMAXINFO, WM_LBUTTONUP, WM_NCCREATE, WM_NCDESTROY,
        WM_NULL, WM_RBUTTONUP, WM_SIZE, WNDCLASSEXW, WS_OVERLAPPEDWINDOW, WS_VISIBLE,
    };
    use windows_sys::core::{BOOL, HRESULT};

    const S_OK: HRESULT = 0;
    const E_NOINTERFACE: HRESULT = 0x8000_4002u32 as i32;
    const E_POINTER: HRESULT = 0x8000_4003u32 as i32;

    // ---------- GUIDs（与 WebView2.h 对齐） ----------
    #[repr(C)]
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct Guid {
        pub data1: u32,
        pub data2: u16,
        pub data3: u16,
        pub data4: [u8; 8],
    }

    const fn guid(data1: u32, data2: u16, data3: u16, data4: [u8; 8]) -> Guid {
        Guid {
            data1,
            data2,
            data3,
            data4,
        }
    }

    pub const IID_IUNKNOWN: Guid = guid(0, 0, 0, [0xC0, 0, 0, 0, 0, 0, 0, 0x46]);
    pub const IID_ENV_HANDLER: Guid = guid(
        0x4E8A3389,
        0xC9D8,
        0x4BD2,
        [0xB6, 0xB5, 0x12, 0x4F, 0xEE, 0x6C, 0xC1, 0x4D],
    );
    pub const IID_CONTROLLER_HANDLER: Guid = guid(
        0x6C4819F3,
        0xC9B7,
        0x4260,
        [0x81, 0x27, 0xC9, 0xF5, 0xBD, 0xE7, 0xF6, 0x8C],
    );
    #[allow(dead_code)]
    pub const IID_ENVIRONMENT: Guid = guid(
        0xB96D755E,
        0x0319,
        0x4E92,
        [0xA2, 0x96, 0x23, 0x43, 0x6F, 0x46, 0xA1, 0xFC],
    );
    #[allow(dead_code)]
    pub const IID_CONTROLLER: Guid = guid(
        0x4D00C0D1,
        0x9434,
        0x4EB6,
        [0x80, 0x78, 0x86, 0x97, 0xA5, 0x60, 0x33, 0x4F],
    );
    #[allow(dead_code)]
    pub const IID_CORE_WEBVIEW2: Guid = guid(
        0x76ECEACB,
        0x0462,
        0x4D94,
        [0xAC, 0x83, 0x42, 0x3A, 0x67, 0x93, 0x77, 0x5E],
    );
    #[allow(dead_code)]
    pub const IID_SETTINGS: Guid = guid(
        0xE562E4F0,
        0xD7FA,
        0x43AC,
        [0x8D, 0x71, 0xC0, 0x51, 0x50, 0x49, 0x9F, 0x00],
    );
    pub const IID_ADD_SCRIPT_HANDLER: Guid = guid(
        0xB99369F3,
        0x9B11,
        0x47B5,
        [0xBC, 0x6F, 0x8E, 0x78, 0x95, 0xFC, 0xEA, 0x17],
    );

    // vtable 槽位（已按 WebView2.h 核对）
    pub const SLOT_RELEASE: usize = 2;
    pub const SLOT_ENV_CREATE_CONTROLLER: usize = 3;
    pub const SLOT_CONTROLLER_PUT_VISIBLE: usize = 4;
    pub const SLOT_CONTROLLER_PUT_BOUNDS: usize = 6;
    pub const SLOT_CONTROLLER_CLOSE: usize = 24;
    pub const SLOT_CONTROLLER_GET_CORE: usize = 25;
    pub const SLOT_CORE_GET_SETTINGS: usize = 3;
    pub const SLOT_CORE_NAVIGATE: usize = 5;
    pub const SLOT_CORE_ADD_SCRIPT_TO_EXECUTE_ON_DOCUMENT_CREATED: usize = 27;
    pub const SLOT_SETTINGS_PUT_STATUS_BAR: usize = 10;

    type CreateEnvFn =
        unsafe extern "system" fn(*const u16, *const u16, *mut c_void, *mut c_void) -> HRESULT;

    pub(super) fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    // ---------- 手写 COM 完成回调 handler ----------
    type HandlerFn = Box<dyn FnOnce(HRESULT, *mut c_void) + Send>;

    #[repr(C)]
    struct HandlerVtbl {
        query_interface:
            unsafe extern "system" fn(*mut Handler, *const Guid, *mut *mut c_void) -> HRESULT,
        add_ref: unsafe extern "system" fn(*mut Handler) -> u32,
        release: unsafe extern "system" fn(*mut Handler) -> u32,
        invoke: unsafe extern "system" fn(*mut Handler, HRESULT, *mut c_void) -> HRESULT,
    }

    #[repr(C)]
    struct Handler {
        vtbl: *const HandlerVtbl,
        refs: AtomicU32,
        iid: Guid,
        func: Mutex<Option<HandlerFn>>,
    }

    static HANDLER_VTBL: HandlerVtbl = HandlerVtbl {
        query_interface: handler_query_interface,
        add_ref: handler_add_ref,
        release: handler_release,
        invoke: handler_invoke,
    };

    unsafe extern "system" fn handler_query_interface(
        this: *mut Handler,
        riid: *const Guid,
        ppv: *mut *mut c_void,
    ) -> HRESULT {
        unsafe {
            if this.is_null() || riid.is_null() || ppv.is_null() {
                return E_POINTER;
            }
            *ppv = std::ptr::null_mut();
            let h = &*this;
            let iid = &*riid;
            if *iid == IID_IUNKNOWN || *iid == h.iid {
                h.refs.fetch_add(1, Ordering::Relaxed);
                *ppv = this as *mut c_void;
                S_OK
            } else {
                E_NOINTERFACE
            }
        }
    }

    unsafe extern "system" fn handler_add_ref(this: *mut Handler) -> u32 {
        unsafe {
            if this.is_null() {
                return 0;
            }
            (*this).refs.fetch_add(1, Ordering::Relaxed) + 1
        }
    }

    unsafe extern "system" fn handler_release(this: *mut Handler) -> u32 {
        unsafe {
            if this.is_null() {
                return 0;
            }
            let old = (*this).refs.fetch_sub(1, Ordering::Relaxed);
            if old == 1 {
                drop(Box::from_raw(this));
                0
            } else {
                old - 1
            }
        }
    }

    unsafe extern "system" fn handler_invoke(
        this: *mut Handler,
        hr: HRESULT,
        ptr: *mut c_void,
    ) -> HRESULT {
        unsafe {
            if this.is_null() {
                return E_POINTER;
            }
            let func = {
                let h = &*this;
                let mut g = h.func.lock().unwrap_or_else(|e| e.into_inner());
                g.take()
            };
            if let Some(f) = func {
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| f(hr, ptr)));
            }
            S_OK
        }
    }

    fn make_handler(
        iid: Guid,
        func: impl FnOnce(HRESULT, *mut c_void) + Send + 'static,
    ) -> *mut Handler {
        let boxed = Box::new(Handler {
            vtbl: &HANDLER_VTBL,
            refs: AtomicU32::new(1),
            iid,
            func: Mutex::new(Some(Box::new(func))),
        });
        Box::into_raw(boxed)
    }

    unsafe fn release_handler(h: *mut Handler) {
        unsafe {
            if h.is_null() {
                return;
            }
            let f = (*h).vtbl.as_ref().map(|vt| vt.release);
            if let Some(f) = f {
                f(h);
            }
        }
    }

    // ---------- COM 接口调用辅助 ----------
    unsafe fn vtbl_slot(obj: *mut c_void, slot: usize) -> *const c_void {
        unsafe {
            let vtbl = *(obj as *const *const *const c_void);
            *vtbl.add(slot)
        }
    }

    unsafe fn com_add_ref(obj: *mut c_void) {
        unsafe {
            let f: unsafe extern "system" fn(*mut c_void) -> u32 =
                std::mem::transmute(vtbl_slot(obj, 1));
            f(obj);
        }
    }

    unsafe fn com_release(obj: *mut c_void) {
        unsafe {
            if obj.is_null() {
                return;
            }
            let f: unsafe extern "system" fn(*mut c_void) -> u32 =
                std::mem::transmute(vtbl_slot(obj, SLOT_RELEASE));
            f(obj);
        }
    }

    unsafe fn env_create_controller(env: *mut c_void, hwnd: HWND, handler: *mut c_void) -> HRESULT {
        unsafe {
            let f: unsafe extern "system" fn(*mut c_void, HWND, *mut c_void) -> HRESULT =
                std::mem::transmute(vtbl_slot(env, SLOT_ENV_CREATE_CONTROLLER));
            f(env, hwnd, handler)
        }
    }

    unsafe fn controller_put_visible(controller: *mut c_void, visible: BOOL) -> HRESULT {
        unsafe {
            let f: unsafe extern "system" fn(*mut c_void, BOOL) -> HRESULT =
                std::mem::transmute(vtbl_slot(controller, SLOT_CONTROLLER_PUT_VISIBLE));
            f(controller, visible)
        }
    }

    unsafe fn controller_put_bounds(controller: *mut c_void, bounds: RECT) -> HRESULT {
        unsafe {
            let f: unsafe extern "system" fn(*mut c_void, RECT) -> HRESULT =
                std::mem::transmute(vtbl_slot(controller, SLOT_CONTROLLER_PUT_BOUNDS));
            f(controller, bounds)
        }
    }

    unsafe fn controller_close(controller: *mut c_void) -> HRESULT {
        unsafe {
            let f: unsafe extern "system" fn(*mut c_void) -> HRESULT =
                std::mem::transmute(vtbl_slot(controller, SLOT_CONTROLLER_CLOSE));
            f(controller)
        }
    }

    unsafe fn controller_get_core(controller: *mut c_void, out: *mut *mut c_void) -> HRESULT {
        unsafe {
            let f: unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> HRESULT =
                std::mem::transmute(vtbl_slot(controller, SLOT_CONTROLLER_GET_CORE));
            f(controller, out)
        }
    }

    unsafe fn core_get_settings(core: *mut c_void, out: *mut *mut c_void) -> HRESULT {
        unsafe {
            let f: unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> HRESULT =
                std::mem::transmute(vtbl_slot(core, SLOT_CORE_GET_SETTINGS));
            f(core, out)
        }
    }

    unsafe fn core_navigate(core: *mut c_void, url: *const u16) -> HRESULT {
        unsafe {
            let f: unsafe extern "system" fn(*mut c_void, *const u16) -> HRESULT =
                std::mem::transmute(vtbl_slot(core, SLOT_CORE_NAVIGATE));
            f(core, url)
        }
    }

    unsafe fn core_add_script_to_execute_on_document_created(
        core: *mut c_void,
        script: *const u16,
        handler: *mut c_void,
    ) -> HRESULT {
        unsafe {
            let f: unsafe extern "system" fn(*mut c_void, *const u16, *mut c_void) -> HRESULT =
                std::mem::transmute(vtbl_slot(
                    core,
                    SLOT_CORE_ADD_SCRIPT_TO_EXECUTE_ON_DOCUMENT_CREATED,
                ));
            f(core, script, handler)
        }
    }

    unsafe fn settings_put_status_bar(settings: *mut c_void, enabled: BOOL) -> HRESULT {
        unsafe {
            let f: unsafe extern "system" fn(*mut c_void, BOOL) -> HRESULT =
                std::mem::transmute(vtbl_slot(settings, SLOT_SETTINGS_PUT_STATUS_BAR));
            f(settings, enabled)
        }
    }

    // ---------- 窗口状态（由 UI 线程操作，Arc 保证回调期间存活） ----------
    struct UiState {
        hwnd: AtomicIsize,
        env: Mutex<usize>,
        controller: Mutex<usize>,
        core: Mutex<usize>,
        closed: AtomicBool,
        failed: AtomicBool,
        error: Mutex<Option<String>>,
        role: WindowRole,
        host: Option<Arc<Inner>>,
        tray_added: AtomicBool,
        tray_icon: AtomicIsize,
    }

    impl UiState {
        fn new(role: WindowRole, host: Option<Arc<Inner>>) -> Self {
            Self {
                hwnd: AtomicIsize::new(0),
                env: Mutex::new(0),
                controller: Mutex::new(0),
                core: Mutex::new(0),
                closed: AtomicBool::new(false),
                failed: AtomicBool::new(false),
                error: Mutex::new(None),
                role,
                host,
                tray_added: AtomicBool::new(false),
                tray_icon: AtomicIsize::new(0),
            }
        }

        fn hwnd(&self) -> HWND {
            self.hwnd.load(Ordering::SeqCst) as HWND
        }

        fn set_error(&self, msg: String) {
            if !self.failed.swap(true, Ordering::SeqCst) {
                let mut g = self.error.lock().unwrap_or_else(|e| e.into_inner());
                *g = Some(msg);
            } else {
                eprintln!("[webview] {}", msg);
            }
        }

        fn error_message(&self) -> Option<String> {
            let g = self.error.lock().unwrap_or_else(|e| e.into_inner());
            g.clone()
        }
    }

    fn take_slot(slot: &Mutex<usize>) -> *mut c_void {
        let mut g = slot.lock().unwrap_or_else(|e| e.into_inner());
        std::mem::replace(&mut *g, 0) as *mut c_void
    }

    fn failure_hint() -> &'static str {
        if is_low_integrity() {
            " 当前进程处于低完整性级别（Low Integrity），常见于沙箱或受限终端；请在资源管理器中正常启动 dsh-web-launcher，或改用浏览器打开 Web UI。"
        } else {
            " 如果本程序运行在受限沙箱或低完整性终端中，请在资源管理器中正常启动 dsh-web-launcher。"
        }
    }

    pub(super) fn show_warning(title: &str, msg: &str) {
        unsafe {
            let t = wide(title);
            let m = wide(msg);
            let _ = MessageBoxW(
                std::ptr::null_mut(),
                m.as_ptr(),
                t.as_ptr(),
                MB_OK | MB_ICONWARNING | MB_TOPMOST | MB_SETFOREGROUND,
            );
        }
    }

    pub(super) fn current_integrity_rid() -> Option<u32> {
        unsafe {
            let mut token: HANDLE = std::ptr::null_mut();
            if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
                return None;
            }
            let mut needed: u32 = 0;
            let _ = GetTokenInformation(
                token,
                TokenIntegrityLevel,
                std::ptr::null_mut(),
                0,
                &mut needed,
            );
            if needed == 0 {
                let _ = CloseHandle(token);
                return None;
            }
            let mut buf = vec![0u8; needed as usize];
            let ok = GetTokenInformation(
                token,
                TokenIntegrityLevel,
                buf.as_mut_ptr() as *mut c_void,
                needed,
                &mut needed,
            );
            let _ = CloseHandle(token);
            if ok == 0 {
                return None;
            }
            let label = &*(buf.as_ptr() as *const TOKEN_MANDATORY_LABEL);
            let sid = label.Label.Sid;
            if sid.is_null() {
                return None;
            }
            let count_ptr = GetSidSubAuthorityCount(sid);
            if count_ptr.is_null() || *count_ptr == 0 {
                return None;
            }
            let rid_ptr = GetSidSubAuthority(sid, (*count_ptr - 1) as u32);
            if rid_ptr.is_null() {
                return None;
            }
            Some(*rid_ptr)
        }
    }

    unsafe fn show_error(hwnd: HWND, title: &str, msg: &str) {
        unsafe {
            emit_log("system", format!("WebView2 错误（{}）：{}", title, msg));
            let t = wide(title);
            let m = wide(msg);
            let _ = MessageBoxW(
                hwnd,
                m.as_ptr(),
                t.as_ptr(),
                MB_OK | MB_ICONERROR | MB_TOPMOST | MB_SETFOREGROUND,
            );
        }
    }

    unsafe fn fail_window(state: &UiState, title: &str, msg: String) {
        unsafe {
            state.set_error(msg.clone());
            if state.role == WindowRole::Main
                && let Some(inner) = state.host.as_ref()
            {
                inner.set_window_visibility(WindowVisibility::Unavailable);
            }
            tray_remove(state.hwnd(), state);
            show_error(state.hwnd(), title, &msg);
            let hwnd = state.hwnd();
            if !hwnd.is_null() {
                PostMessageW(hwnd, WM_CLOSE, 0, 0);
            }
        }
    }

    unsafe fn close_webview(state: &UiState) {
        unsafe {
            if state.closed.swap(true, Ordering::SeqCst) {
                return;
            }
            let controller =
                *state.controller.lock().unwrap_or_else(|e| e.into_inner()) as *mut c_void;
            if !controller.is_null() {
                let _ = controller_close(controller);
            }
        }
    }

    unsafe fn cleanup_com(state: &UiState) {
        unsafe {
            let controller = take_slot(&state.controller);
            let core = take_slot(&state.core);
            if !controller.is_null() {
                if !state.closed.swap(true, Ordering::SeqCst) {
                    let _ = controller_close(controller);
                }
                com_release(controller);
            } else {
                state.closed.store(true, Ordering::SeqCst);
            }
            if !core.is_null() {
                com_release(core);
            }
            let env = take_slot(&state.env);
            if !env.is_null() {
                com_release(env);
            }
        }
    }

    unsafe fn apply_bounds(hwnd: HWND, controller: *mut c_void) {
        unsafe {
            let mut rc: RECT = std::mem::zeroed();
            if GetClientRect(hwnd, &mut rc) != 0 {
                let _ = controller_put_bounds(controller, rc);
            }
        }
    }

    /// 宿主可见性同步使用窗口线程私有消息；wparam 编码目标动作。
    const WM_HOST_VISIBILITY: u32 = 0x8000 + 1;

    fn host_action_from_wparam(wparam: WPARAM) -> Option<HostWindowAction> {
        match wparam {
            1 => Some(HostWindowAction::Show),
            2 => Some(HostWindowAction::Hide),
            3 => Some(HostWindowAction::Unavailable),
            _ => None,
        }
    }

    /// 仅在主窗口线程内调用：显示/恢复并前置，保留 HWND 与 WebView。
    unsafe fn host_show_main_window(hwnd: HWND) {
        unsafe {
            ShowWindow(hwnd, SW_SHOW);
            if IsIconic(hwnd) != 0 {
                ShowWindow(hwnd, SW_RESTORE);
            }
            let _ = SetForegroundWindow(hwnd);
        }
    }

    unsafe fn host_hide_main_window(hwnd: HWND) {
        unsafe {
            let _ = ShowWindow(hwnd, SW_HIDE);
        }
    }

    /// 托盘图标回调消息（窗口线程私有，紧邻可见性消息）。
    const WM_HOST_TRAY_CALLBACK: u32 = 0x8000 + 2;
    /// CR-31：旧实例退出收尾请求，由 `set_exit_host_cleanup` 同步投回窗口线程。
    /// 只允许主窗处理：走专用退出清理（移除托盘、关闭 WebView、销毁窗口并结束消息循环），
    /// 绝不进入普通 WM_CLOSE / `route_main_close` 策略，也不读写 closeWindowAction。
    const WM_HOST_UPDATE_RESTART_EXIT: u32 = 0x8000 + 3;
    const TRAY_ICON_ID: u32 = 1;
    const TRAY_ICON_TIP: &str = "DSH Web Launcher";
    const TRAY_MENU_SHOW: usize = 1;
    const TRAY_MENU_OPEN_WEB_UI: usize = 2;
    const TRAY_MENU_EXIT: usize = 3;

    fn tray_notify_data(hwnd: HWND, state: &UiState) -> NOTIFYICONDATAW {
        let mut nid = NOTIFYICONDATAW {
            cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: hwnd,
            uID: TRAY_ICON_ID,
            uFlags: NIF_ICON | NIF_MESSAGE | NIF_TIP,
            uCallbackMessage: WM_HOST_TRAY_CALLBACK,
            hIcon: state.tray_icon.load(Ordering::SeqCst) as HICON,
            ..Default::default()
        };
        for (slot, unit) in nid.szTip.iter_mut().zip(wide(TRAY_ICON_TIP)) {
            *slot = unit;
        }
        nid
    }

    /// 仅在主窗确实处于 HiddenToTray 时添加托盘图标；重复调用是幂等的。
    unsafe fn tray_add(hwnd: HWND, state: &UiState) {
        unsafe {
            let Some(inner) = state.host.as_ref() else {
                return;
            };
            if state.role != WindowRole::Main
                || state.closed.load(Ordering::SeqCst)
                || state.failed.load(Ordering::SeqCst)
                || inner.window_visibility() != WindowVisibility::HiddenToTray
                || state.tray_added.load(Ordering::SeqCst)
            {
                return;
            }
            let nid = tray_notify_data(hwnd, state);
            if Shell_NotifyIconW(NIM_ADD, &nid) == 0 {
                emit_log(
                    "system",
                    format!("Windows 托盘图标添加失败（Win32 错误 {}）", GetLastError()),
                );
                return;
            }
            state.tray_added.store(true, Ordering::SeqCst);
        }
    }

    unsafe fn tray_remove(hwnd: HWND, state: &UiState) {
        unsafe {
            if !state.tray_added.swap(false, Ordering::SeqCst) {
                return;
            }
            let nid = NOTIFYICONDATAW {
                cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
                hWnd: hwnd,
                uID: TRAY_ICON_ID,
                ..Default::default()
            };
            if Shell_NotifyIconW(NIM_DELETE, &nid) == 0 {
                emit_log(
                    "system",
                    format!("Windows 托盘图标移除失败（Win32 错误 {}）", GetLastError()),
                );
            }
        }
    }

    /// 托盘左键/“显示启动器”：直接恢复原主窗，不新建窗口，也不暂停/重启 dsh。
    unsafe fn tray_restore_main_window(hwnd: HWND, state: &UiState) {
        unsafe {
            if state.role != WindowRole::Main
                || state.host.is_none()
                || state.failed.load(Ordering::SeqCst)
            {
                return;
            }
            host_show_main_window(hwnd);
            if let Some(inner) = state.host.as_ref()
                && inner.window_visibility() != WindowVisibility::Visible
            {
                inner.set_window_visibility(WindowVisibility::Visible);
            }
            tray_remove(hwnd, state);
        }
    }

    /// “打开 Web UI”：复用 API 的打开策略；主窗保持隐藏，托盘也保持存在。
    fn tray_open_web_ui(state: &UiState) {
        let Some(inner) = state.host.as_ref() else {
            return;
        };
        let Some(url) = inner.status().url else {
            emit_log("system", "Windows 托盘：Web UI 地址尚未就绪，无法打开");
            return;
        };
        let cfg = inner.current_config();
        if cfg.window_mode == "app" && gui_enabled() {
            if let Err(err) = open_window(&url, &crate::window_title()) {
                emit_log(
                    "system",
                    format!("Windows 托盘打开 Web UI 窗口失败：{}", err),
                );
            }
            return;
        }
        let mode = cfg.window_mode;
        let spawned = std::thread::Builder::new()
            .name("tray-open-web-ui".to_string())
            .spawn(move || {
                let _ = crate::open::open_url(&url, &mode);
            });
        if let Err(err) = spawned {
            emit_log("system", format!("Windows 托盘启动浏览器线程失败：{}", err));
        }
    }

    /// “退出”：只进入协调器，不直接退出、不先停 dsh、不走关闭询问。
    fn tray_request_exit(state: &UiState) {
        if let Some(inner) = state.host.as_ref() {
            let _ = inner.try_admit_exit(crate::lifecycle::ExitSource::Tray);
        }
    }

    unsafe fn tray_show_menu(hwnd: HWND, state: &UiState) {
        unsafe {
            let _ = SetForegroundWindow(hwnd);
            let menu = CreatePopupMenu();
            if menu.is_null() {
                return;
            }
            let labels = [
                wide(TRAY_MENU_LABELS[0]),
                wide(TRAY_MENU_LABELS[1]),
                wide(TRAY_MENU_LABELS[2]),
            ];
            let ids = [TRAY_MENU_SHOW, TRAY_MENU_OPEN_WEB_UI, TRAY_MENU_EXIT];
            for (label, id) in labels.iter().zip(ids) {
                if AppendMenuW(menu, MF_STRING, id, label.as_ptr()) == 0 {
                    let _ = DestroyMenu(menu);
                    return;
                }
            }
            let mut pt: POINT = std::mem::zeroed();
            if GetCursorPos(&mut pt) == 0 {
                let _ = DestroyMenu(menu);
                return;
            }
            let command = TrackPopupMenuEx(
                menu,
                TPM_LEFTALIGN | TPM_RIGHTBUTTON | TPM_RETURNCMD,
                pt.x,
                pt.y,
                hwnd,
                std::ptr::null(),
            );
            let _ = DestroyMenu(menu);
            let _ = PostMessageW(hwnd, WM_NULL, 0, 0);
            match command as usize {
                TRAY_MENU_SHOW => tray_restore_main_window(hwnd, state),
                TRAY_MENU_OPEN_WEB_UI => tray_open_web_ui(state),
                TRAY_MENU_EXIT => tray_request_exit(state),
                _ => {}
            }
        }
    }

    /// 由窗口线程执行 watcher 推导的可见性动作。
    unsafe fn apply_host_visibility(hwnd: HWND, state: &UiState, action: HostWindowAction) {
        unsafe {
            match action {
                HostWindowAction::Show => {
                    host_show_main_window(hwnd);
                    if let Some(inner) = state.host.as_ref()
                        && inner.window_visibility() == WindowVisibility::HiddenToTray
                    {
                        inner.set_window_visibility(WindowVisibility::Visible);
                    }
                    tray_remove(hwnd, state);
                }
                HostWindowAction::Hide => {
                    host_hide_main_window(hwnd);
                    let hidden = state.host.as_ref().is_some_and(|inner| {
                        inner.window_visibility() == WindowVisibility::HiddenToTray
                    });
                    if hidden {
                        tray_add(hwnd, state);
                    } else {
                        tray_remove(hwnd, state);
                    }
                }
                HostWindowAction::Unavailable => tray_remove(hwnd, state),
            }
        }
    }

    /// 主窗 WM_CLOSE 不销毁窗口：读取有效策略交给协调器，再严格按结果显隐。
    unsafe fn route_main_close(hwnd: HWND, state: &UiState) {
        unsafe {
            let Some(inner) = state.host.as_ref() else {
                return;
            };
            let outcome = request_main_close_for_policy(inner);
            if should_hide_after_main_close(
                &outcome,
                inner.lifecycle.phase(),
                inner.window_visibility(),
            ) {
                host_hide_main_window(hwnd);
                // 宿主隐藏成功后才公布 HiddenToTray；其它结果均保持/恢复可见。
                inner.set_window_visibility(WindowVisibility::HiddenToTray);
                tray_add(hwnd, state);
            } else {
                let action = host_window_action(&inner.window_state());
                apply_host_visibility(hwnd, state, action);
            }
        }
    }

    /// CR-31：已提交更新/普通退出确认后的旧宿主专用清理入口（窗口线程内执行）。
    /// 不调用 `route_main_close` / `request_main_close_for_policy` / `try_admit_exit`，
    /// 不读关闭对话框/退出守卫状态，不改配置、不碰 dsh；只释放本窗口的托盘、
    /// WebView2 控制器与窗口本身，`WM_DESTROY` 发出 WM_QUIT 让消息循环自然结束。
    /// 旧界面随控制器销毁，避免旧结果遮罩继续存活；新实例只由监督者提交后启动。
    unsafe fn exit_host_window(hwnd: HWND, state: &UiState) {
        unsafe {
            tray_remove(hwnd, state);
            close_webview(state);
            DestroyWindow(hwnd);
        }
    }

    unsafe extern "system" fn wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        unsafe {
            if msg == WM_NCCREATE {
                let cs = lparam as *const CREATESTRUCTW;
                if !cs.is_null() {
                    SetWindowLongPtrW(hwnd, GWLP_USERDATA, (*cs).lpCreateParams as isize);
                }
                return DefWindowProcW(hwnd, msg, wparam, lparam);
            }
            if msg == WM_GETMINMAXINFO {
                let mmi = lparam as *mut MINMAXINFO;
                if !mmi.is_null() {
                    (*mmi).ptMinTrackSize.x = 1024;
                    (*mmi).ptMinTrackSize.y = 720;
                }
                return 0;
            }
            if msg == WM_NCDESTROY {
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                return DefWindowProcW(hwnd, msg, wparam, lparam);
            }
            let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const UiState;
            if !ptr.is_null() {
                let state = &*ptr;
                let closed = state.closed.load(Ordering::SeqCst);
                match msg {
                    WM_SIZE => {
                        if !closed {
                            let controller =
                                *state.controller.lock().unwrap_or_else(|e| e.into_inner())
                                    as *mut c_void;
                            if !controller.is_null() {
                                apply_bounds(hwnd, controller);
                            }
                        }
                        return 0;
                    }
                    WM_CLOSE => {
                        // 主窗普通关闭由协调器裁决，绝不 DestroyWindow；失败路径仍允许正常销毁。
                        if state.role == WindowRole::Main
                            && state.host.is_some()
                            && !state.failed.load(Ordering::SeqCst)
                        {
                            route_main_close(hwnd, state);
                            return 0;
                        }
                        if !closed {
                            close_webview(state);
                        }
                        DestroyWindow(hwnd);
                        return 0;
                    }
                    WM_HOST_VISIBILITY => {
                        if !closed
                            && state.role == WindowRole::Main
                            && !state.failed.load(Ordering::SeqCst)
                            && let Some(action) = host_action_from_wparam(wparam)
                        {
                            apply_host_visibility(hwnd, state, action);
                        }
                        return 0;
                    }
                    WM_HOST_TRAY_CALLBACK => {
                        if !closed && state.role == WindowRole::Main && state.host.is_some() {
                            match lparam as u32 {
                                WM_LBUTTONUP => tray_restore_main_window(hwnd, state),
                                WM_RBUTTONUP | WM_CONTEXTMENU => tray_show_menu(hwnd, state),
                                _ => {}
                            }
                        }
                        return 0;
                    }
                    WM_HOST_UPDATE_RESTART_EXIT => {
                        if state.role == WindowRole::Main {
                            exit_host_window(hwnd, state);
                        }
                        return 0;
                    }
                    WM_DESTROY => {
                        tray_remove(hwnd, state);
                        PostQuitMessage(0);
                        return 0;
                    }
                    _ => {}
                }
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
    }

    struct ComGuard;
    impl Drop for ComGuard {
        fn drop(&mut self) {
            unsafe {
                CoUninitialize();
            }
        }
    }

    struct PreparedWebView {
        create_env: CreateEnvFn,
        data_dir: PathBuf,
    }

    /// 路径比较键：Windows 下大小写与正/反斜杠不敏感。
    fn storage_key(p: &Path) -> String {
        p.to_string_lossy().to_lowercase().replace('/', "\\")
    }

    /// 候选存储根：主目录 → 临时目录 → exe 同目录；去重（Windows 路径大小写不敏感）。
    pub(super) fn storage_roots_for(
        primary: PathBuf,
        temp: PathBuf,
        exe_dir: Option<PathBuf>,
    ) -> Vec<PathBuf> {
        let mut roots: Vec<PathBuf> = Vec::new();
        let mut push = |p: PathBuf| {
            if p.as_os_str().is_empty() {
                return;
            }
            let key = storage_key(&p);
            if !roots.iter().any(|q| storage_key(q) == key) {
                roots.push(p);
            }
        };
        push(primary);
        push(temp.join("dsh-web-launcher"));
        if let Some(dir) = exe_dir {
            push(dir.join("dsh-web-launcher-data"));
        }
        roots
    }

    pub(super) fn storage_roots() -> Vec<PathBuf> {
        let exe_dir = std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(|d| d.to_path_buf()));
        storage_roots_for(
            local_appdata_dir().join("dsh-web-launcher"),
            std::env::temp_dir(),
            exe_dir,
        )
    }

    /// 在一个存储根内释放 WebView2Loader.dll 并确保 webview2 用户数据目录存在。
    pub(super) fn prepare_loader_root(
        root: &Path,
        bytes: &[u8],
    ) -> Result<(PathBuf, PathBuf), String> {
        let loader = release_loader_to(root, bytes)
            .map_err(|e| format!("无法释放 WebView2Loader.dll：{}", e))?;
        let data_dir = root.join("webview2");
        std::fs::create_dir_all(&data_dir).map_err(|e| {
            format!(
                "无法创建 WebView2 用户数据目录 {}：{}",
                data_dir.display(),
                e
            )
        })?;
        Ok((loader, data_dir))
    }

    fn load_loader() -> Result<PreparedWebView, String> {
        let bytes = embedded_loader_bytes();
        let proc_name = b"CreateCoreWebView2EnvironmentWithOptions\0";
        let roots = storage_roots();
        let primary_key = roots.first().map(|p| storage_key(p));
        let mut attempts: Vec<String> = Vec::new();
        for root in roots {
            let (loader_path, data_dir) = match prepare_loader_root(&root, bytes) {
                Ok(v) => v,
                Err(e) => {
                    let msg = format!("{}：{}", root.display(), e);
                    eprintln!("[webview] {}", msg);
                    attempts.push(msg);
                    continue;
                }
            };
            let w = wide(&loader_path.to_string_lossy());
            let h = unsafe { LoadLibraryW(w.as_ptr()) };
            if h.is_null() {
                let err = unsafe { GetLastError() };
                let msg = format!(
                    "{}：LoadLibraryW 失败（Win32 错误 {}）",
                    root.display(),
                    err
                );
                eprintln!("[webview] {}", msg);
                attempts.push(msg);
                continue;
            }
            let proc = unsafe { GetProcAddress(h, proc_name.as_ptr()) };
            let Some(f) = proc else {
                let err = unsafe { GetLastError() };
                let msg = format!(
                    "{}：缺少导出函数 CreateCoreWebView2EnvironmentWithOptions（Win32 错误 {}）",
                    root.display(),
                    err
                );
                eprintln!("[webview] {}", msg);
                attempts.push(msg);
                continue;
            };
            let create_env: CreateEnvFn = unsafe { std::mem::transmute(f) };
            let root_key = storage_key(&root);
            if primary_key.as_deref() != Some(root_key.as_str()) {
                emit_log(
                    "system",
                    format!(
                        "WebView2 主目录不可用，已改用备用目录：{}（Loader：{}）",
                        root.display(),
                        loader_path.display()
                    ),
                );
            }
            return Ok(PreparedWebView {
                create_env,
                data_dir,
            });
        }
        Err(format!(
            "无法准备 WebView2Loader.dll，已尝试：{}。请确认启动器可写入用户目录或临时目录，且未被安全软件拦截。",
            if attempts.is_empty() {
                "（无可用目录）".to_string()
            } else {
                attempts.join("；")
            }
        ))
    }

    pub(super) fn hide_console_if_exclusive() {
        unsafe {
            let mut pids = [0u32; 4];
            let count = GetConsoleProcessList(pids.as_mut_ptr(), pids.len() as u32);
            if count <= 1 {
                let hwnd = GetConsoleWindow();
                if !hwnd.is_null() {
                    ShowWindow(hwnd, SW_HIDE);
                }
                FreeConsole();
            }
        }
    }

    /// 在控制器就绪后导航到目标页。带初始化脚本的窗口先等脚本注册完成再导航。
    unsafe fn begin_navigation(core: *mut c_void, state: &Arc<UiState>, title: &str, url: &str) {
        unsafe {
            if state.closed.load(Ordering::SeqCst) {
                return;
            }
            let url_w = wide(url);
            let hr_nav = core_navigate(core, url_w.as_ptr());
            if hr_nav < 0 {
                let msg = format!("WebView2 导航失败（HRESULT 0x{:08X}）", hr_nav as u32);
                fail_window(state, title, msg);
            } else {
                emit_log(
                    "system",
                    format!("WebView2 控制器已创建并请求导航：{}", url),
                );
            }
        }
    }

    #[allow(unused_unsafe)]
    pub(super) fn window_thread(
        url: String,
        title: String,
        initialization_script: Option<String>,
        role: WindowRole,
        host: Option<Arc<Inner>>,
    ) -> Result<(), String> {
        if is_low_integrity() {
            return Err(LOW_INTEGRITY_WINDOW_ERROR.to_string());
        }
        let mut host_watcher: Option<HostVisibilityWatcher> = None;
        unsafe {
            let co_hr = CoInitializeEx(std::ptr::null(), COINIT_APARTMENTTHREADED as u32);
            if co_hr < 0 {
                let msg = format!("COM 初始化失败（HRESULT 0x{:08X}）", co_hr as u32);
                show_error(std::ptr::null_mut(), &title, &msg);
                return Err(msg);
            }
            let _com_guard = ComGuard;

            let PreparedWebView {
                create_env,
                data_dir,
            } = match load_loader() {
                Ok(p) => p,
                Err(e) => {
                    let msg = format!("无法初始化内嵌 WebView2：{}", e);
                    show_error(std::ptr::null_mut(), &title, &msg);
                    return Err(msg);
                }
            };

            let hinstance: HINSTANCE = GetModuleHandleW(std::ptr::null());
            let class_w = wide("DshWebLauncherWebView2Window");
            let icon: HANDLE = LoadImageW(
                hinstance,
                std::ptr::dangling::<u16>(),
                IMAGE_ICON,
                0,
                0,
                LR_DEFAULTSIZE | LR_SHARED,
            );
            let cursor = LoadCursorW(hinstance, IDC_ARROW);
            let wc = WNDCLASSEXW {
                cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
                style: CS_HREDRAW | CS_VREDRAW,
                lpfnWndProc: Some(wnd_proc),
                cbClsExtra: 0,
                cbWndExtra: 0,
                hInstance: hinstance,
                hIcon: icon,
                hCursor: cursor,
                hbrBackground: GetSysColorBrush(COLOR_WINDOW),
                lpszMenuName: std::ptr::null(),
                lpszClassName: class_w.as_ptr(),
                hIconSm: std::ptr::null_mut(),
            };
            let atom = RegisterClassExW(&wc);
            if atom == 0 {
                let err = GetLastError();
                // ERROR_CLASS_ALREADY_EXISTS：多窗口场景下其他线程已注册同名窗口类
                if err != 1410 {
                    let msg = format!("注册窗口类失败（GetLastError={}）", err);
                    show_error(std::ptr::null_mut(), &title, &msg);
                    return Err(msg);
                }
            }

            let state = Arc::new(UiState::new(role, host.clone()));
            state.tray_icon.store(icon as isize, Ordering::SeqCst);
            let style = WS_OVERLAPPEDWINDOW | WS_VISIBLE;
            let mut rc = RECT {
                left: 0,
                top: 0,
                right: 1280,
                bottom: 800,
            };
            AdjustWindowRectEx(&mut rc, style, 0, 0);
            let w = rc.right - rc.left;
            let h = rc.bottom - rc.top;
            let sw = GetSystemMetrics(SM_CXSCREEN);
            let sh = GetSystemMetrics(SM_CYSCREEN);
            let x = ((sw - w) / 2).max(0);
            let y = ((sh - h) / 2).max(0);
            let title_w = wide(&title);
            let hwnd = CreateWindowExW(
                0,
                class_w.as_ptr(),
                title_w.as_ptr(),
                style,
                x,
                y,
                w,
                h,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                hinstance,
                Arc::as_ptr(&state) as *const c_void,
            );
            if hwnd.is_null() {
                let err = GetLastError();
                let msg = format!("创建窗口失败（GetLastError={}）", err);
                show_error(std::ptr::null_mut(), &title, &msg);
                return Err(msg);
            }
            state.hwnd.store(hwnd as isize, Ordering::SeqCst);
            ShowWindow(hwnd, SW_SHOW);
            UpdateWindow(hwnd);
            // 仅由带协调器的启动器主窗创建可见性 watcher；命令通过窗口消息回到本线程。
            if role == WindowRole::Main
                && let Some(inner) = host.as_ref()
            {
                if inner.window_visibility() != WindowVisibility::Visible {
                    inner.set_window_visibility(WindowVisibility::Visible);
                }
                let hwnd_bits = hwnd as isize;
                host_watcher = Some(spawn_host_visibility_watcher(
                    Arc::clone(inner),
                    move |action| {
                        let code: WPARAM = match action {
                            HostWindowAction::Show => 1,
                            HostWindowAction::Hide => 2,
                            HostWindowAction::Unavailable => 3,
                        };
                        unsafe { PostMessageW(hwnd_bits as HWND, WM_HOST_VISIBILITY, code, 0) != 0 }
                    },
                ));
                // CR-31：退出收尾在窗口线程执行专用清理（托盘、WebView、销毁窗口）。
                // 用有界超时的消息等待，窗口线程在模态循环/异常回调中无响应时
                // 不能无限阻塞最终化；超时/失败返回 Err，由调用方决定语义：
                // 普通退出记诊断后继续，专用 UpdateRestart 如实报告失败、不标记完成。
                inner.set_exit_host_cleanup(move || unsafe {
                    let mut result: usize = 0;
                    let delivered = SendMessageTimeoutW(
                        hwnd_bits as HWND,
                        WM_HOST_UPDATE_RESTART_EXIT,
                        0,
                        0,
                        SMTO_ABORTIFHUNG | SMTO_BLOCK,
                        2000,
                        &mut result,
                    );
                    if delivered == 0 {
                        let code = GetLastError();
                        return Err(format!(
                            "等待窗口线程退出清理超时或失败（Win32 错误 {code}）"
                        ));
                    }
                    Ok(())
                });
            }

            if let Err(e) = std::fs::create_dir_all(&data_dir) {
                let msg = format!(
                    "创建 WebView2 用户数据目录失败（{}）：{}",
                    data_dir.display(),
                    e
                );
                fail_window(&state, &title, msg);
            } else {
                let data_w = wide(&data_dir.to_string_lossy());
                let data_dir_display = data_dir.display().to_string();
                let state_env = Arc::clone(&state);
                let title_env = title.clone();
                let url_env = url.clone();
                let env_handler = make_handler(
                    IID_ENV_HANDLER,
                    move |hr: HRESULT, env: *mut c_void| unsafe {
                        if state_env.closed.load(Ordering::SeqCst) {
                            return;
                        }
                        if hr < 0 || env.is_null() {
                            let msg = format!(
                                "创建 WebView2 环境失败（HRESULT 0x{:08X}）。请确认已安装 Microsoft Edge WebView2 Runtime。{}",
                                hr as u32,
                                failure_hint()
                            );
                            fail_window(&state_env, &title_env, msg);
                            return;
                        }
                        emit_log(
                            "system",
                            format!(
                                "WebView2 环境已创建（HRESULT 0x{:08X}，用户数据目录：{}），正在创建 WebView2 控制器…",
                                hr as u32, data_dir_display
                            ),
                        );
                        com_add_ref(env);
                        {
                            let mut g = state_env.env.lock().unwrap_or_else(|e| e.into_inner());
                            *g = env as usize;
                        }
                        let state_ctl = Arc::clone(&state_env);
                        let title_ctl = title_env.clone();
                        let url_ctl = url_env.clone();
                        let controller_handler = make_handler(
                            IID_CONTROLLER_HANDLER,
                            move |hr2: HRESULT, controller: *mut c_void| unsafe {
                                if state_ctl.closed.load(Ordering::SeqCst) {
                                    return;
                                }
                                if hr2 < 0 || controller.is_null() {
                                    let msg = format!(
                                        "创建 WebView2 控制器失败（HRESULT 0x{:08X}）。{}",
                                        hr2 as u32,
                                        failure_hint()
                                    );
                                    fail_window(&state_ctl, &title_ctl, msg);
                                    return;
                                }
                                com_add_ref(controller);
                                let mut core: *mut c_void = std::ptr::null_mut();
                                let hr_core = controller_get_core(controller, &mut core);
                                if hr_core < 0 || core.is_null() {
                                    com_release(controller);
                                    let msg = format!(
                                        "获取 ICoreWebView2 失败（HRESULT 0x{:08X}）",
                                        hr_core as u32
                                    );
                                    fail_window(&state_ctl, &title_ctl, msg);
                                    return;
                                }
                                {
                                    let mut g = state_ctl
                                        .controller
                                        .lock()
                                        .unwrap_or_else(|e| e.into_inner());
                                    *g = controller as usize;
                                }
                                {
                                    let mut g =
                                        state_ctl.core.lock().unwrap_or_else(|e| e.into_inner());
                                    *g = core as usize;
                                }
                                let hwnd = state_ctl.hwnd();
                                if !hwnd.is_null() {
                                    apply_bounds(hwnd, controller);
                                }
                                let _ = controller_put_visible(controller, 1);
                                let mut settings: *mut c_void = std::ptr::null_mut();
                                if core_get_settings(core, &mut settings) >= 0
                                    && !settings.is_null()
                                {
                                    let _ = settings_put_status_bar(settings, 0);
                                    com_release(settings);
                                }
                                if let Some(script) = initialization_script {
                                    let state_script = Arc::clone(&state_ctl);
                                    let title_script = title_ctl.clone();
                                    let url_script = url_ctl.clone();
                                    let core_addr = core as usize;
                                    let script_handler = make_handler(
                                        IID_ADD_SCRIPT_HANDLER,
                                        move |hr_add: HRESULT, _id: *mut c_void| unsafe {
                                            if state_script.closed.load(Ordering::SeqCst) {
                                                return;
                                            }
                                            if hr_add < 0 {
                                                let msg = format!(
                                                    "注册 WebView2 初始化脚本失败（HRESULT 0x{:08X}）",
                                                    hr_add as u32
                                                );
                                                fail_window(&state_script, &title_script, msg);
                                                return;
                                            }
                                            begin_navigation(
                                                core_addr as *mut c_void,
                                                &state_script,
                                                &title_script,
                                                &url_script,
                                            );
                                        },
                                    );
                                    let script_w = wide(&script);
                                    let hr_add = core_add_script_to_execute_on_document_created(
                                        core,
                                        script_w.as_ptr(),
                                        script_handler as *mut c_void,
                                    );
                                    release_handler(script_handler);
                                    if hr_add < 0 {
                                        let msg = format!(
                                            "注册 WebView2 初始化脚本失败（HRESULT 0x{:08X}）",
                                            hr_add as u32
                                        );
                                        fail_window(&state_ctl, &title_ctl, msg);
                                    }
                                } else {
                                    begin_navigation(core, &state_ctl, &title_ctl, &url_ctl);
                                }
                            },
                        );
                        let hr_ctrl = env_create_controller(
                            env,
                            state_env.hwnd(),
                            controller_handler as *mut c_void,
                        );
                        release_handler(controller_handler);
                        if hr_ctrl < 0 {
                            let msg = format!(
                                "CreateCoreWebView2Controller 调用失败（HRESULT 0x{:08X}）",
                                hr_ctrl as u32
                            );
                            fail_window(&state_env, &title_env, msg);
                        }
                    },
                );
                let hr_env = create_env(
                    std::ptr::null(),
                    data_w.as_ptr(),
                    std::ptr::null_mut(),
                    env_handler as *mut c_void,
                );
                release_handler(env_handler);
                if hr_env < 0 {
                    let msg = format!(
                        "CreateCoreWebView2EnvironmentWithOptions 调用失败（HRESULT 0x{:08X}）",
                        hr_env as u32
                    );
                    fail_window(&state, &title, msg);
                }
            }

            let mut msg: MSG = std::mem::zeroed();
            loop {
                let r = GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0);
                if r == 0 {
                    break;
                }
                if r == -1 {
                    eprintln!(
                        "[webview] GetMessageW 失败（GetLastError={}）",
                        GetLastError()
                    );
                    break;
                }
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            drop(host_watcher.take());
            tray_remove(state.hwnd(), &state);
            cleanup_com(&state);
            if let Some(err) = state.error_message() {
                Err(err)
            } else {
                Ok(())
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn guids_match_webview2_header() {
            assert_eq!(
                IID_ENV_HANDLER,
                guid(
                    0x4E8A3389,
                    0xC9D8,
                    0x4BD2,
                    [0xB6, 0xB5, 0x12, 0x4F, 0xEE, 0x6C, 0xC1, 0x4D]
                )
            );
            assert_eq!(
                IID_CONTROLLER_HANDLER,
                guid(
                    0x6C4819F3,
                    0xC9B7,
                    0x4260,
                    [0x81, 0x27, 0xC9, 0xF5, 0xBD, 0xE7, 0xF6, 0x8C]
                )
            );
            assert_eq!(
                IID_CORE_WEBVIEW2,
                guid(
                    0x76ECEACB,
                    0x0462,
                    0x4D94,
                    [0xAC, 0x83, 0x42, 0x3A, 0x67, 0x93, 0x77, 0x5E]
                )
            );
            assert_eq!(
                IID_SETTINGS,
                guid(
                    0xE562E4F0,
                    0xD7FA,
                    0x43AC,
                    [0x8D, 0x71, 0xC0, 0x51, 0x50, 0x49, 0x9F, 0x00]
                )
            );
            assert_eq!(
                IID_ADD_SCRIPT_HANDLER,
                guid(
                    0xB99369F3,
                    0x9B11,
                    0x47B5,
                    [0xBC, 0x6F, 0x8E, 0x78, 0x95, 0xFC, 0xEA, 0x17]
                )
            );
        }

        #[test]
        fn vtable_slots_match_contract() {
            assert_eq!(SLOT_RELEASE, 2);
            assert_eq!(SLOT_ENV_CREATE_CONTROLLER, 3);
            assert_eq!(SLOT_CONTROLLER_PUT_VISIBLE, 4);
            assert_eq!(SLOT_CONTROLLER_PUT_BOUNDS, 6);
            assert_eq!(SLOT_CONTROLLER_CLOSE, 24);
            assert_eq!(SLOT_CONTROLLER_GET_CORE, 25);
            assert_eq!(SLOT_CORE_GET_SETTINGS, 3);
            assert_eq!(SLOT_CORE_NAVIGATE, 5);
            assert_eq!(SLOT_CORE_ADD_SCRIPT_TO_EXECUTE_ON_DOCUMENT_CREATED, 27);
            assert_eq!(SLOT_SETTINGS_PUT_STATUS_BAR, 10);
        }

        #[test]
        fn handler_qeury_interface_addref_release_and_invoke_once() {
            use std::sync::atomic::AtomicUsize;
            unsafe {
                let hits = Arc::new(AtomicUsize::new(0));
                let hits2 = Arc::clone(&hits);
                let h = make_handler(IID_ENV_HANDLER, move |_hr, _ptr| {
                    hits2.fetch_add(1, Ordering::SeqCst);
                });
                let mut out: *mut c_void = std::ptr::null_mut();
                assert_eq!(handler_query_interface(h, &IID_IUNKNOWN, &mut out), S_OK);
                assert_eq!(out as *mut Handler, h);
                assert_eq!((*h).refs.load(Ordering::SeqCst), 2);
                assert_eq!(handler_query_interface(h, &IID_ENV_HANDLER, &mut out), S_OK);
                assert_eq!((*h).refs.load(Ordering::SeqCst), 3);
                assert_eq!(
                    handler_query_interface(h, &IID_CONTROLLER_HANDLER, &mut out),
                    E_NOINTERFACE
                );
                assert!(out.is_null());
                assert_eq!(handler_add_ref(h), 4);
                assert_eq!(handler_release(h), 3);
                assert_eq!(handler_release(h), 2);
                assert_eq!(handler_release(h), 1);
                assert_eq!(handler_invoke(h, 0, std::ptr::null_mut()), S_OK);
                assert_eq!(hits.load(Ordering::SeqCst), 1);
                // 第二次 invoke 不应再次调用回调
                assert_eq!(handler_invoke(h, 0, std::ptr::null_mut()), S_OK);
                assert_eq!(hits.load(Ordering::SeqCst), 1);
                assert_eq!(handler_release(h), 0);
            }
        }

        #[test]
        fn embedded_loader_is_x64_pe() {
            let b = embedded_loader_bytes();
            assert!(b.len() > 0x100);
            assert_eq!(&b[0..2], b"MZ");
            let e_lfanew = u32::from_le_bytes([b[0x3C], b[0x3D], b[0x3E], b[0x3F]]) as usize;
            assert_eq!(&b[e_lfanew..e_lfanew + 4], b"PE\0\0");
            let machine = u16::from_le_bytes([b[e_lfanew + 4], b[e_lfanew + 5]]);
            assert_eq!(machine, 0x8664, "WebView2Loader.dll 必须是 x64");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_token_script_is_only_selected_for_main_role_with_a_token() {
        let token = HostToken::from_bytes([0x5a; 16]);
        let script = window_initialization_script(WindowRole::Main, Some(&token))
            .expect("主窗口应有初始化脚本");
        assert_eq!(script, token.initialization_script());
        assert!(script.contains("window.__LAUNCHER_HOST_TOKEN__"));
        assert!(script.contains(token.as_str()));
        assert_eq!(window_initialization_script(WindowRole::Main, None), None);
        assert_eq!(
            window_initialization_script(WindowRole::DshWebUi, Some(&token)),
            None,
            "DSH Web UI 窗口不得注入宿主凭据"
        );
        assert_eq!(
            window_initialization_script(WindowRole::DshWebUi, None),
            None
        );
    }

    #[test]
    fn release_loader_writes_only_when_missing_or_different() {
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join("test-tmp")
            .join(format!("webview-loader-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let bytes = b"fake-loader-bytes-v1".to_vec();
        let p = release_loader_to(&dir, &bytes).expect("release");
        assert_eq!(std::fs::read(&p).unwrap(), bytes);
        // 相同内容：不重写（mtime 不变）
        let m1 = std::fs::metadata(&p).unwrap().modified().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        let p2 = release_loader_to(&dir, &bytes).expect("release again");
        assert_eq!(p, p2);
        let m2 = std::fs::metadata(&p).unwrap().modified().unwrap();
        assert_eq!(m1, m2, "相同字节不应重复写盘");
        // 内容不同：覆盖
        let bytes2 = b"fake-loader-bytes-v2".to_vec();
        release_loader_to(&dir, &bytes2).expect("replace");
        assert_eq!(std::fs::read(&p).unwrap(), bytes2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn webview_user_data_dir_ends_with_webview2() {
        let d = webview_user_data_dir();
        assert_eq!(d.file_name().and_then(|s| s.to_str()), Some("webview2"));
        let parent = d.parent().unwrap();
        assert_eq!(
            parent.file_name().and_then(|s| s.to_str()),
            Some("dsh-web-launcher")
        );
        let cache = loader_cache_path();
        assert_eq!(
            cache.file_name().and_then(|s| s.to_str()),
            Some("WebView2Loader.dll")
        );
    }

    // WebView2 userDataFolder 的绝对路径/宽字符串约束仅适用于 Windows；其它平台
    // local_appdata_dir() 没有 LOCALAPPDATA 时会回落到 "."（该路径不参与非 Windows 运行）。
    #[cfg(windows)]
    #[test]
    fn webview_user_data_dir_is_absolute_and_wide_no_quotes() {
        let d = webview_user_data_dir();
        let text = d.to_string_lossy().to_string();
        assert!(d.is_absolute(), "userDataFolder 必须是绝对路径: {}", text);
        assert!(!text.contains('"'), "userDataFolder 不应包含引号: {}", text);
        #[cfg(windows)]
        {
            let w = imp::wide(&text);
            assert!(
                w.len() > 1 && *w.last().unwrap() == 0,
                "应为 NUL 结尾 UTF-16"
            );
            assert!(
                w[..w.len() - 1].iter().all(|&c| c != 0),
                "宽字符串中间不应出现 NUL"
            );
        }
    }

    #[cfg(windows)]
    #[test]
    fn storage_roots_order_and_dedupe() {
        let roots = imp::storage_roots_for(
            PathBuf::from("C:/A/dsh-web-launcher"),
            PathBuf::from("C:/TMP"),
            Some(PathBuf::from("C:/APP")),
        );
        assert_eq!(roots.len(), 3);
        assert_eq!(roots[0], PathBuf::from("C:/A/dsh-web-launcher"));
        assert_eq!(roots[1], PathBuf::from("C:/TMP/dsh-web-launcher"));
        assert_eq!(roots[2], PathBuf::from("C:/APP/dsh-web-launcher-data"));
        // 主目录与临时目录重复（大小写不敏感）时只保留一个
        let dup = imp::storage_roots_for(
            PathBuf::from("C:/TMP/dsh-web-launcher"),
            PathBuf::from("c:/tmp"),
            None,
        );
        assert_eq!(dup.len(), 1);
        assert!(imp::storage_roots().len() >= 2);
    }

    #[cfg(windows)]
    #[test]
    fn prepare_loader_root_falls_back_when_primary_is_blocked() {
        let base = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join("test-tmp")
            .join(format!("webview-fallback-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let blocked = base.join("not-a-directory");
        std::fs::write(&blocked, b"occupied").unwrap();
        let good = base.join("fallback");
        let bytes = b"fake-loader-fallback-bytes".to_vec();
        let err = imp::prepare_loader_root(&blocked, &bytes).expect_err("blocked root must fail");
        assert!(
            err.contains("WebView2Loader.dll"),
            "unexpected error: {}",
            err
        );
        let (loader, data) = imp::prepare_loader_root(&good, &bytes).expect("fallback root");
        assert_eq!(std::fs::read(&loader).unwrap(), bytes);
        assert_eq!(loader, good.join("WebView2Loader.dll"));
        assert_eq!(data, good.join("webview2"));
        assert!(data.is_dir());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn open_window_stub_behavior() {
        #[cfg(all(not(windows), not(target_os = "macos")))]
        {
            assert!(open_window("http://127.0.0.1:1/", "x").is_err());
            assert!(open_window_blocking("http://127.0.0.1:1/", "x").is_err());
        }
        #[cfg(target_os = "macos")]
        {
            // 事件循环尚未启动时，open_window 应返回错误而不是 panic
            assert!(open_window("http://127.0.0.1:1/", "x").is_err());
        }
        // Windows 上不在此处真正开窗（避免弹 GUI）；仅验证 GUI 开关存取
        set_gui_enabled(true);
        assert!(gui_enabled());
        set_gui_enabled(false);
        assert!(!gui_enabled());
    }

    #[test]
    fn integrity_rid_low_threshold_matches_windows_levels() {
        assert!(integrity_rid_is_low(0x0000));
        assert!(integrity_rid_is_low(0x1000));
        assert!(!integrity_rid_is_low(0x2000));
        assert!(!integrity_rid_is_low(0x3000));
        assert!(!integrity_rid_is_low(0x4000));
        #[cfg(windows)]
        {
            let rid = current_integrity_rid()
                .expect("GetTokenInformation(TokenIntegrityLevel) 应能在 Windows 上成功");
            assert_eq!(is_low_integrity(), integrity_rid_is_low(rid));
            eprintln!("current integrity RID = 0x{:04X}", rid);
        }
    }

    #[test]
    fn log_hook_receives_window_failure_messages() {
        let captured = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
        let sink = Arc::clone(&captured);
        install_log_hook(Arc::new(move |stream, msg| {
            sink.lock().unwrap().push((stream.to_string(), msg));
        }));
        emit_log("system", "WebView2 测试失败信息");
        let got = captured.lock().unwrap();
        assert!(
            got.iter()
                .any(|(s, m)| s == "system" && m.contains("WebView2 测试失败信息")),
            "日志钩子应收到窗口错误: {:?}",
            *got
        );
    }

    fn window_state_for(visibility: WindowVisibility) -> WindowState {
        WindowState {
            visibility,
            close_prompt: None,
            exit_guard: None,
            effective_config: crate::config::Config::default(),
            dsh: crate::process::WindowDshState {
                state: crate::process::RunState::Stopped,
                url: None,
            },
        }
    }

    #[test]
    fn host_window_action_prefers_capability_and_prompt_guards_over_hidden() {
        use crate::lifecycle::{ClosePromptView, ExitGuardView};

        for visibility in [WindowVisibility::Visible, WindowVisibility::HiddenToTray] {
            let mut state = window_state_for(visibility);
            let normal = if visibility == WindowVisibility::Visible {
                HostWindowAction::Show
            } else {
                HostWindowAction::Hide
            };
            assert_eq!(host_window_action(&state), normal);
            state.close_prompt = Some(ClosePromptView {
                id: "prompt-1".into(),
            });
            assert_eq!(host_window_action(&state), HostWindowAction::Show);
            state.close_prompt = None;
            state.exit_guard = Some(ExitGuardView {
                id: "guard-1".into(),
                operations: Vec::new(),
                blocked_reason: None,
                update_will_abort: None,
                reason: None,
            });
            assert_eq!(host_window_action(&state), HostWindowAction::Show);
            state.close_prompt = Some(ClosePromptView {
                id: "prompt-1".into(),
            });
            assert_eq!(host_window_action(&state), HostWindowAction::Show);
        }
        let mut unavailable = window_state_for(WindowVisibility::Unavailable);
        assert_eq!(
            host_window_action(&unavailable),
            HostWindowAction::Unavailable
        );
        unavailable.close_prompt = Some(ClosePromptView {
            id: "prompt-1".into(),
        });
        unavailable.exit_guard = Some(ExitGuardView {
            id: "guard-1".into(),
            operations: Vec::new(),
            blocked_reason: None,
            update_will_abort: None,
            reason: None,
        });
        assert_eq!(
            host_window_action(&unavailable),
            HostWindowAction::Unavailable
        );
    }

    #[test]
    fn main_close_hides_only_for_strict_minimize_in_normal_visible_state() {
        use crate::lifecycle::ExitAdmission;

        let minimize = MainCloseOutcome::Minimize;
        assert!(should_hide_after_main_close(
            &minimize,
            LifecyclePhase::Normal,
            WindowVisibility::Visible
        ));
        assert!(!should_hide_after_main_close(
            &minimize,
            LifecyclePhase::Normal,
            WindowVisibility::HiddenToTray
        ));
        assert!(!should_hide_after_main_close(
            &minimize,
            LifecyclePhase::Normal,
            WindowVisibility::Unavailable
        ));
        for phase in [
            LifecyclePhase::ClosePrompt,
            LifecyclePhase::GuardPending,
            LifecyclePhase::Finalizing,
            LifecyclePhase::Exited,
        ] {
            assert!(!should_hide_after_main_close(
                &minimize,
                phase,
                WindowVisibility::Visible
            ));
        }
        let other_outcomes = [
            MainCloseOutcome::Prompt {
                prompt_id: "prompt-1".into(),
                created: true,
            },
            MainCloseOutcome::Exit(ExitAdmission::GuardPending {
                guard_id: "guard-1".into(),
                created: true,
            }),
            MainCloseOutcome::Exit(ExitAdmission::Finalizing),
            MainCloseOutcome::AlreadyExiting,
        ];
        for outcome in other_outcomes {
            assert!(!should_hide_after_main_close(
                &outcome,
                LifecyclePhase::Normal,
                WindowVisibility::Visible
            ));
        }
    }

    #[test]
    fn main_close_action_maps_all_three_configured_policies() {
        assert_eq!(
            main_close_action(CloseWindowAction::Ask),
            MainCloseAction::Ask
        );
        assert_eq!(
            main_close_action(CloseWindowAction::Minimize),
            MainCloseAction::Minimize
        );
        assert_eq!(
            main_close_action(CloseWindowAction::Quit),
            MainCloseAction::Quit
        );
    }

    #[cfg(any(windows, target_os = "macos"))]
    #[test]
    fn hosted_policy_uses_coordinator_without_side_effecting_persistence() {
        let path = std::env::temp_dir().join("dsh-host-visibility-policy-never-written.json");
        let ask = Inner::new(path.clone(), crate::config::Config::default(), 0, None);
        assert_eq!(
            request_main_close_for_policy(&ask),
            MainCloseOutcome::Prompt {
                prompt_id: "prompt-1".into(),
                created: true,
            }
        );
        assert_eq!(ask.lifecycle.phase(), LifecyclePhase::ClosePrompt);
        assert_eq!(
            request_main_close_for_policy(&ask),
            MainCloseOutcome::Prompt {
                prompt_id: "prompt-1".into(),
                created: false,
            }
        );

        let minimize = Inner::new(
            path.clone(),
            crate::config::Config {
                close_window_action: CloseWindowAction::Minimize,
                ..Default::default()
            },
            0,
            None,
        );
        let outcome = request_main_close_for_policy(&minimize);
        assert_eq!(outcome, MainCloseOutcome::Minimize);
        assert!(should_hide_after_main_close(
            &outcome,
            minimize.lifecycle.phase(),
            minimize.window_visibility()
        ));

        let quit = Inner::new(
            path.clone(),
            crate::config::Config {
                close_window_action: CloseWindowAction::Quit,
                ..Default::default()
            },
            0,
            None,
        );
        let outcome = request_main_close_for_policy(&quit);
        assert_eq!(
            outcome,
            MainCloseOutcome::Exit(crate::lifecycle::ExitAdmission::Finalizing)
        );
        assert!(!should_hide_after_main_close(
            &outcome,
            quit.lifecycle.phase(),
            quit.window_visibility()
        ));
        assert!(!path.exists(), "请求关闭策略本身不得写配置文件");
    }

    #[cfg(any(windows, target_os = "macos"))]
    #[test]
    fn visibility_watcher_tracks_changes_and_shows_for_prompt_on_hidden_state() {
        let path = std::env::temp_dir().join("dsh-host-visibility-watcher-never-written.json");
        let inner = Inner::new(path.clone(), crate::config::Config::default(), 0, None);
        let (tx, rx) = std::sync::mpsc::channel();
        let watcher = spawn_host_visibility_watcher(Arc::clone(&inner), move |action| {
            tx.send(action).is_ok()
        });
        let wait = || rx.recv_timeout(std::time::Duration::from_secs(2));

        assert_eq!(wait().unwrap(), HostWindowAction::Show);
        // 状态已 Visible 且上次动作也是 Show 时，显式请求仍不得被去重。
        assert!(inner.request_host_show());
        assert_eq!(wait().unwrap(), HostWindowAction::Show);
        assert!(inner.request_host_show());
        assert_eq!(wait().unwrap(), HostWindowAction::Show);
        inner.set_window_visibility(WindowVisibility::HiddenToTray);
        assert_eq!(wait().unwrap(), HostWindowAction::Hide);
        assert!(matches!(
            inner.request_main_close(MainCloseAction::Ask),
            MainCloseOutcome::Prompt { .. }
        ));
        assert_eq!(wait().unwrap(), HostWindowAction::Show);
        // 已发送同一意图时不重复做宿主操作。
        assert!(
            rx.recv_timeout(std::time::Duration::from_millis(150))
                .is_err()
        );
        drop(watcher);
        assert!(!path.exists());
    }

    #[cfg(any(windows, target_os = "macos"))]
    #[test]
    fn visibility_watcher_reshows_close_prompt_while_window_still_visible() {
        let path = std::env::temp_dir().join(format!(
            "dsh-host-visibility-close-prompt-{}.json",
            std::process::id()
        ));
        let inner = Inner::new(path.clone(), crate::config::Config::default(), 0, None);
        let (tx, rx) = std::sync::mpsc::channel();
        let watcher = spawn_host_visibility_watcher(Arc::clone(&inner), move |action| {
            tx.send(action).is_ok()
        });
        let wait = || rx.recv_timeout(std::time::Duration::from_secs(2));

        assert_eq!(wait().unwrap(), HostWindowAction::Show);
        // 即使窗口字段仍为 Visible（被任务栏最小化），新弹框也必须再次 Show。
        let prompt_id = match inner.request_main_close(MainCloseAction::Ask) {
            MainCloseOutcome::Prompt { prompt_id, created } => {
                assert!(created);
                prompt_id
            }
            other => panic!("expected close prompt, got {other:?}"),
        };
        assert_eq!(wait().unwrap(), HostWindowAction::Show);
        // 重复关闭复用同一弹框、无状态广播，也必须重新显示/聚焦该弹框。
        match inner.request_main_close(MainCloseAction::Ask) {
            MainCloseOutcome::Prompt {
                prompt_id: same,
                created,
            } => {
                assert!(!created);
                assert_eq!(same, prompt_id);
            }
            other => panic!("expected re-used close prompt, got {other:?}"),
        }
        assert_eq!(wait().unwrap(), HostWindowAction::Show);
        assert!(matches!(
            inner.close_response(&prompt_id, crate::lifecycle::CloseAction::Cancel, false),
            Ok(crate::lifecycle::CloseOutcome::Cancelled)
        ));
        drop(watcher);
        assert!(!path.exists());
    }

    #[cfg(any(windows, target_os = "macos"))]
    #[test]
    fn visibility_watcher_reshows_operation_guard_while_window_still_visible() {
        use crate::lifecycle::{ExitAdmission, ExitSource};
        use crate::operations::NewOperation;

        let path = std::env::temp_dir().join(format!(
            "dsh-host-visibility-guard-{}.json",
            std::process::id()
        ));
        let inner = Inner::new(path.clone(), crate::config::Config::default(), 0, None);
        let (tx, rx) = std::sync::mpsc::channel();
        let watcher = spawn_host_visibility_watcher(Arc::clone(&inner), move |action| {
            tx.send(action).is_ok()
        });
        let wait = || rx.recv_timeout(std::time::Duration::from_secs(2));

        assert_eq!(wait().unwrap(), HostWindowAction::Show);
        let operation = inner
            .begin_operation(NewOperation::upgrade("测试升级", "升级进行中"))
            .unwrap();
        let guard_id = match inner.try_admit_exit(ExitSource::Signal) {
            ExitAdmission::GuardPending { guard_id, created } => {
                assert!(created);
                guard_id
            }
            other => panic!("expected exit guard, got {other:?}"),
        };
        // 即使上次动作已是 Show（窗口字段仍可见），进入守卫也必须再显示。
        assert_eq!(wait().unwrap(), HostWindowAction::Show);
        // 重复显式退出只合并到既有守卫，不广播 WindowState，仍须聚焦已有守卫。
        match inner.try_admit_exit(ExitSource::Signal) {
            ExitAdmission::GuardPending {
                guard_id: same,
                created,
            } => {
                assert!(!created);
                assert_eq!(same, guard_id);
            }
            other => panic!("expected re-used exit guard, got {other:?}"),
        }
        assert_eq!(wait().unwrap(), HostWindowAction::Show);
        assert!(inner.cancel_guard(&guard_id).is_ok());
        drop(operation);
        drop(watcher);
        assert!(!path.exists());
    }

    #[test]
    fn tray_menu_has_exact_required_labels_in_order() {
        assert_eq!(TRAY_MENU_LABELS, ["显示启动器", "打开 Web UI", "退出"]);
    }
}
