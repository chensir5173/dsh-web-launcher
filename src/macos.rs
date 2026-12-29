//! macOS 原生窗口宿主：tao 事件循环 + wry（WKWebView）+ muda 菜单。
//!
//! 启动器主线程运行 tao 事件循环；窗口创建与退出请求经 `EventLoopProxy` 投递到主线程，
//! 因此 `/api/open` 的 `open_webview_window`（在阻塞线程池里调用 `webview::open_window`）
//! 不需要在调用线程创建窗口。
//!
//! 仅在 macOS 编译；Windows 走 `webview.rs` 自带的 WebView2 宿主，其它平台是 stub。

use std::ffi::{c_char, c_void};
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use muda::{ContextMenu, Menu, MenuEvent, MenuItem, PredefinedMenuItem, Submenu};
use tao::dpi::{LogicalSize, PhysicalPosition};
use tao::event::{Event, WindowEvent};
use tao::event_loop::{
    ControlFlow, EventLoop, EventLoopBuilder, EventLoopProxy, EventLoopWindowTarget,
};
use tao::platform::macos::{
    ActivationPolicy, EventLoopExtMacOS, WindowBuilderExtMacOS, WindowExtMacOS,
};
use tao::platform::run_return::EventLoopExtRunReturn;
use tao::window::{Window, WindowBuilder, WindowId};
use tokio::runtime::Handle;
use wry::{WebView, WebViewBuilder};

use crate::hosttoken::HostToken;
use crate::lifecycle::{ExitAdmission, ExitBlockReason, LifecyclePhase};
use crate::process::{ExitCompletion, ExitReport, Inner, WindowVisibility};
use crate::update::restart::UpdateRestartReport;
use crate::webview::{
    HostVisibilityWatcher, HostWindowAction, WindowRole, request_main_close_for_policy,
    should_hide_after_main_close, spawn_host_visibility_watcher, window_initialization_script,
};

/// 托盘菜单只投递动作到事件循环，不在菜单回调里直接改窗口或结束进程。
/// 作为公开 `WindowCommand` 的载荷必须同为公开；实际处理仍只在主线程事件循环内。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayAction {
    ShowLauncher,
    OpenWebUi,
    Quit,
}

/// 托盘菜单的稳定顺序与文案；macOS 点击状态项时按此顺序弹出。
const TRAY_MENU_ITEMS: [(&str, &str, TrayAction); 3] = [
    (
        "dsh-launcher-tray-show",
        "显示启动器",
        TrayAction::ShowLauncher,
    ),
    (
        "dsh-launcher-tray-open-web-ui",
        "打开 Web UI",
        TrayAction::OpenWebUi,
    ),
    ("dsh-launcher-tray-quit", "退出", TrayAction::Quit),
];

fn tray_action_for_menu_id(id: &str) -> Option<TrayAction> {
    TRAY_MENU_ITEMS
        .iter()
        .find(|(menu_id, _, _)| *menu_id == id)
        .map(|(_, _, action)| *action)
}

/// 只有主窗口按策略隐藏且生命周期正常时才显示托盘入口；
/// 关闭提示、退出守卫、收尾和已退出阶段不占菜单栏，恢复可见后立即移除。
fn tray_should_be_present(visibility: WindowVisibility, phase: LifecyclePhase) -> bool {
    visibility == WindowVisibility::HiddenToTray && phase == LifecyclePhase::Normal
}

/// 托盘「打开 Web UI」沿用 `/api/open` 的默认 windowMode 分支。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TrayWebUiOpenMode {
    Embedded,
    External,
}

fn tray_web_ui_open_mode(window_mode: &str, gui_enabled: bool) -> TrayWebUiOpenMode {
    if window_mode == "app" && gui_enabled {
        TrayWebUiOpenMode::Embedded
    } else {
        TrayWebUiOpenMode::External
    }
}

/// 投递到 macOS 主线程事件循环的指令。
#[derive(Debug)]
pub enum WindowCommand {
    Open {
        url: String,
        title: String,
        role: WindowRole,
        host_token: Option<HostToken>,
    },
    Quit,
    /// 可见性同步线程投递回主线程的宿主动作。
    ApplyHostVisibility(HostWindowAction),
    /// AppKit 的终止请求已获协调器允许，最终化已结束（成功携带清理结果，失败为 None）。
    ExitFinalizationFinished(Option<ExitReport>),
    /// 更新提交后的专用 UpdateRestart 完成（只做宿主清理并标记旧退出）。
    UpdateRestartFinished(Option<UpdateRestartReport>),
    /// 本次 Cmd+Q/系统终止已被协调器取消，只回复 AppKit 一次“不允许终止”。
    CancelPendingTermination,
    /// 菜单栏状态项的菜单动作（主线程处理）。
    Tray(TrayAction),
}

static PROXY: OnceLock<Mutex<Option<EventLoopProxy<WindowCommand>>>> = OnceLock::new();

fn proxy_slot() -> &'static Mutex<Option<EventLoopProxy<WindowCommand>>> {
    PROXY.get_or_init(|| Mutex::new(None))
}

fn send_window_command(command: WindowCommand) -> Result<(), String> {
    let guard = proxy_slot().lock().unwrap_or_else(|e| e.into_inner());
    let Some(proxy) = guard.as_ref() else {
        return Err("macOS 事件循环尚未启动，无法打开窗口".to_string());
    };
    proxy
        .send_event(command)
        .map_err(|_| "macOS 事件循环已退出，无法打开窗口".to_string())
}

// ---------------------------------------------------------------------------
// AppKit 终止请求：Cmd+Q、菜单退出、系统终止都先经过 applicationShouldTerminate。
// tao 的 delegate 未实现该方法，AppKit 默认直接终止进程，会绕过协调器与收尾；
// 这里在运行时给 delegate 的 isa 换入本模块实现，不修改 tao 或增加 objc 依赖。
// ---------------------------------------------------------------------------

unsafe extern "C" {
    #[link_name = "objc_getClass"]
    fn objc_get_class(name: *const c_char) -> *mut c_void;
    #[link_name = "sel_registerName"]
    fn objc_sel_register_name(name: *const c_char) -> *mut c_void;
    #[link_name = "objc_msgSend"]
    fn objc_msg_send();
    #[link_name = "object_getClass"]
    fn objc_object_get_class(obj: *mut c_void) -> *mut c_void;
    #[link_name = "class_getInstanceMethod"]
    fn objc_class_get_instance_method(class: *mut c_void, sel: *mut c_void) -> *mut c_void;
    #[link_name = "class_addMethod"]
    fn objc_class_add_method(
        class: *mut c_void,
        sel: *mut c_void,
        imp: *mut c_void,
        types: *const c_char,
    ) -> i8;
    #[link_name = "method_setImplementation"]
    fn objc_method_set_implementation(method: *mut c_void, imp: *mut c_void) -> *mut c_void;
    #[link_name = "objc_retain"]
    fn objc_retain(obj: *mut c_void) -> *mut c_void;
    #[link_name = "objc_release"]
    fn objc_release(obj: *mut c_void);
    // libdispatch 把主队列作为导出对象 `_dispatch_main_q` 提供（头文件的
    // dispatch_get_main_queue() 只是取其地址的内联宏）；对象类型对我们是不透明字节。
    #[link_name = "_dispatch_main_q"]
    static DISPATCH_MAIN_QUEUE: u8;
    #[link_name = "dispatch_async_f"]
    fn dispatch_async_f(
        queue: *mut c_void,
        context: *mut c_void,
        work: unsafe extern "C" fn(*mut c_void),
    );
}

fn selector(name: &str) -> *mut c_void {
    let c_name = std::ffi::CString::new(name).expect("Objective-C selector 不允许含 NUL");
    // SAFETY: 传入以 NUL 结尾的合法 C 字符串；runtime 注册的 selector 在进程内保持有效。
    unsafe { objc_sel_register_name(c_name.as_ptr()) }
}

/// 调用无参数、返回对象指针的 Objective-C 方法（如 sharedApplication/delegate）。
unsafe fn objc_msg_ptr_0(obj: *mut c_void, sel: *mut c_void) -> *mut c_void {
    // SAFETY: obj/sel 由 AppKit 或 selector() 提供；这些 selector 均无参数。
    let send: unsafe extern "C" fn(*mut c_void, *mut c_void) -> *mut c_void =
        unsafe { std::mem::transmute(objc_msg_send as *const ()) };
    unsafe { send(obj, sel) }
}

/// 调用单对象参数、无返回值的 Objective-C 方法；sender 可以是 nil。
unsafe fn objc_msg_void_arg(obj: *mut c_void, sel: *mut c_void, arg: *mut c_void) {
    // SAFETY: orderOut:/makeKeyAndOrderFront:/deminiaturize:/unhide:/terminate: 均只带一个对象参数。
    let send: unsafe extern "C" fn(*mut c_void, *mut c_void, *mut c_void) =
        unsafe { std::mem::transmute(objc_msg_send as *const ()) };
    unsafe { send(obj, sel, arg) }
}

/// 调用单个 BOOL 参数、无返回值的 Objective-C 方法。
unsafe fn objc_msg_void_bool(obj: *mut c_void, sel: *mut c_void, value: bool) {
    // SAFETY: activateIgnoringOtherApps:/replyToApplicationShouldTerminate: 接收一个 BOOL（char）。
    let send: unsafe extern "C" fn(*mut c_void, *mut c_void, i8) =
        unsafe { std::mem::transmute(objc_msg_send as *const ()) };
    unsafe { send(obj, sel, if value { 1 } else { 0 }) }
}

/// 调用单个 CGFloat 参数、返回对象指针的 Objective-C 方法（statusItemWithLength:）。
unsafe fn objc_msg_ptr_cgfloat(obj: *mut c_void, sel: *mut c_void, value: f64) -> *mut c_void {
    // SAFETY: NSStatusBar 的 statusItemWithLength: 接收 CGFloat（64 位平台为 double）。
    let send: unsafe extern "C" fn(*mut c_void, *mut c_void, f64) -> *mut c_void =
        unsafe { std::mem::transmute(objc_msg_send as *const ()) };
    unsafe { send(obj, sel, value) }
}

/// 调用单个指针参数、返回对象指针的 Objective-C 方法。
unsafe fn objc_msg_ptr_arg(obj: *mut c_void, sel: *mut c_void, arg: *mut c_void) -> *mut c_void {
    // SAFETY: imageNamed:/initWithUTF8String: 只带一个指针参数并返回对象。
    let send: unsafe extern "C" fn(*mut c_void, *mut c_void, *mut c_void) -> *mut c_void =
        unsafe { std::mem::transmute(objc_msg_send as *const ()) };
    unsafe { send(obj, sel, arg) }
}

unsafe fn objc_class(name: &str) -> *mut c_void {
    let c_name = std::ffi::CString::new(name).expect("Objective-C 类名不允许含 NUL");
    // SAFETY: 传入以 NUL 结尾的合法 C 字符串；类对象在进程内保持有效。
    unsafe { objc_get_class(c_name.as_ptr()) }
}

/// 创建 +1 所有权的 NSString（调用方负责 objc_release）；失败返回空指针。
unsafe fn ns_string(text: &str) -> *mut c_void {
    let text = std::ffi::CString::new(text).expect("NSString 文本不允许含 NUL");
    let class = unsafe { objc_class("NSString") };
    if class.is_null() {
        return ptr::null_mut();
    }
    let allocated = unsafe { objc_msg_ptr_0(class, selector("alloc")) };
    if allocated.is_null() {
        return ptr::null_mut();
    }
    // SAFETY: initWithUTF8String: 消费 alloc 返回的对象并返回 +1 的 NSString。
    unsafe {
        objc_msg_ptr_arg(
            allocated,
            selector("initWithUTF8String:"),
            text.as_ptr() as *mut c_void,
        )
    }
}

unsafe fn shared_application() -> *mut c_void {
    let cls = std::ffi::CStr::from_bytes_with_nul(b"NSApplication\0")
        .expect("NSApplication 类名合法")
        .as_ptr();
    // SAFETY: objc_getClass 读取合法类名；sharedApplication 无参数。
    let ns_app = unsafe { objc_get_class(cls) };
    if ns_app.is_null() {
        return ptr::null_mut();
    }
    unsafe { objc_msg_ptr_0(ns_app, selector("sharedApplication")) }
}

/// 向 AppKit 回复正在等待的 applicationShouldTerminate 结果；每个 NSTerminateLater 只能回复一次。
unsafe fn reply_to_application_should_terminate(allow: bool) {
    // SAFETY: 只在主线程且存在 pending AppKit 回复时调用。
    let app = unsafe { shared_application() };
    if !app.is_null() {
        unsafe { objc_msg_void_bool(app, selector("replyToApplicationShouldTerminate:"), allow) }
    }
}

/// 在已完成的收尾之后请求 AppKit 正常结束进程（不再经过退出守卫）。
unsafe fn terminate_application() {
    // SAFETY: 主线程调用；NSApp terminate: 的参数为 nil sender。
    let app = unsafe { shared_application() };
    if !app.is_null() {
        unsafe { objc_msg_void_arg(app, selector("terminate:"), ptr::null_mut()) }
    }
}

/// 在本次 tao 事件回调返回、回调锁释放后再执行 AppKit 终止操作。
///
/// `NSApplication terminate:` 与其后的 `replyToApplicationShouldTerminate:true` 会同步触发
/// `applicationWillTerminate:`；tao 的该回调会再次进入 EventLoop 回调并锁住正由当前事件回调
/// 持有的 callback 锁（同线程 mutex 重入死锁）。因此不能在事件回调里同步调用，必须排到
/// 主队列的下一轮执行。
unsafe fn schedule_on_main_queue(work: unsafe extern "C" fn(*mut c_void)) {
    // SAFETY: 主线程调用；_dispatch_main_q 的地址在当前进程生命周期内始终有效，
    // context 不使用故为 null；函数指针具有 'static 生命周期。
    unsafe {
        let main_queue = std::ptr::addr_of!(DISPATCH_MAIN_QUEUE) as *mut c_void;
        dispatch_async_f(main_queue, ptr::null_mut(), work);
    };
}

unsafe extern "C" fn finish_termination_on_main_queue(_context: *mut c_void) {
    // SAFETY: 此函数由主队列在主线程执行，且 tao 事件回调已经返回并释放 callback 锁。
    unsafe { terminate_application() };
}

unsafe extern "C" fn reply_allow_termination_on_main_queue(_context: *mut c_void) {
    // SAFETY: 同上；apply_application_terminate 已在原回调内返回 NSTerminateLater，
    // 且 take_pending_reply 已原子确认本次是唯一的 NSTerminateNow 回复。
    unsafe { reply_to_application_should_terminate(true) };
}

/// NSApplication 的 applicationShouldTerminate 纯决策结果（不执行副作用）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NativeTerminationPlan {
    /// 已在收尾中或已退出：直接允许本次终止。
    ReplyNow,
    /// 无界面守卫阻止：直接不允许。
    ReplyCancel,
    /// 先记下待回复，等待异步收尾/守卫确认后回复一次。
    WaitLater,
    /// 上一次待回复请求已被协调器取消：先回复不允许，再按新请求重新进入协调器。
    RetryAfterCancellingPrevious,
    /// 进入协调器，按其退出准入结果决定回复方式。
    AdmitFresh,
}

fn plan_application_terminate(phase: LifecyclePhase, pending_reply: bool) -> NativeTerminationPlan {
    if pending_reply {
        return match phase {
            LifecyclePhase::Normal | LifecyclePhase::ClosePrompt => {
                NativeTerminationPlan::RetryAfterCancellingPrevious
            }
            // 已有一个未决的 AppKit 请求（收尾中或被守卫拦住）时重复 Cmd+Q
            // （包括 Exited 但唯一 YES 回复尚未发出的极短窗口）只能继续等待同一个回复，
            // 不能再登记、不能提前返回 Now、也不能绕过守卫。
            _ => NativeTerminationPlan::WaitLater,
        };
    }
    if phase == LifecyclePhase::Exited {
        return NativeTerminationPlan::ReplyNow;
    }
    NativeTerminationPlan::AdmitFresh
}

fn plan_after_exit_admission(
    previous_phase: LifecyclePhase,
    pending_reply: bool,
    admission: ExitAdmission,
    blocked_no_ui: bool,
) -> NativeTerminationPlan {
    if pending_reply
        && matches!(
            previous_phase,
            LifecyclePhase::Normal | LifecyclePhase::ClosePrompt
        )
    {
        // 守卫取消后，旧请求必须先得到 NO，绝不能与新的退出尝试共用一次回复。
        return NativeTerminationPlan::RetryAfterCancellingPrevious;
    }
    match admission {
        ExitAdmission::GuardPending { .. } if blocked_no_ui => NativeTerminationPlan::ReplyCancel,
        ExitAdmission::Finalizing
        | ExitAdmission::GuardPending { .. }
        | ExitAdmission::UpdateRestart { .. } => NativeTerminationPlan::WaitLater,
    }
}

/// 主线程 AppKit 回调与后台监视任务共享的宿主退出桥。
struct AppTerminationBridge {
    inner: Arc<Inner>,
    proxy: EventLoopProxy<WindowCommand>,
    runtime_handle: Handle,
    pending_reply: AtomicBool,
    driver_running: AtomicBool,
    /// 后台观察到的“旧终止请求已由守卫取消”，等待主线程决定并回复 NO。
    cancel_requested: AtomicBool,
    /// 事件循环异常返回时通知监视任务停止，避免后台任务无限存活。
    shutdown: AtomicBool,
}

impl AppTerminationBridge {
    fn pending_reply(&self) -> bool {
        self.pending_reply.load(Ordering::SeqCst)
    }

    fn remember_pending_reply(&self) {
        self.pending_reply.store(true, Ordering::SeqCst);
    }

    /// 原子取走唯一的回复权；返回 true 的调用者才可向 AppKit 回复。
    fn take_pending_reply(&self) -> bool {
        self.pending_reply.swap(false, Ordering::SeqCst)
    }
}

static TERMINATION_BRIDGE: OnceLock<Mutex<Option<Arc<AppTerminationBridge>>>> = OnceLock::new();

fn termination_bridge_slot() -> &'static Mutex<Option<Arc<AppTerminationBridge>>> {
    TERMINATION_BRIDGE.get_or_init(|| Mutex::new(None))
}

fn current_termination_bridge() -> Option<Arc<AppTerminationBridge>> {
    termination_bridge_slot()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}

fn terminate_reply_code(allow: bool) -> usize {
    // NSTerminateCancel = 0, NSTerminateNow = 1；NSTerminateLater 只由 WaitLater 分支使用。
    if allow { 1 } else { 0 }
}

fn guard_blocked_reason(inner: &Inner) -> Option<ExitBlockReason> {
    inner
        .lifecycle
        .snapshot()
        .exit_guard
        .and_then(|guard| guard.blocked_reason)
}

/// 信号只投递新的显式退出意图。若此前留下的是无界面且操作已空的阻断守卫，
/// 只在这次新信号到达时撤下它并按当前无操作重新评估；操作结束本身绝不自动确认或重试退出。
fn admit_signal_exit(inner: &Arc<Inner>) -> ExitAdmission {
    let empty_blocked_guard = inner.window_state().exit_guard.and_then(|guard| {
        (guard.blocked_reason.is_some() && guard.operations.is_empty()).then_some(guard.id)
    });
    if let Some(guard_id) = empty_blocked_guard {
        let _ = inner.cancel_guard(&guard_id);
    }
    inner.try_admit_exit(crate::lifecycle::ExitSource::Signal)
}

/// 在任意线程（实际由 AppKit 主线程调用）决定本次 applicationShouldTerminate 的返回值。
fn apply_application_terminate() -> usize {
    let Some(bridge) = current_termination_bridge() else {
        // 非 hosted 的独立查看器没有协调器/收尾任务，保持系统默认行为。
        return terminate_reply_code(true);
    };
    let plan = plan_application_terminate(bridge.inner.lifecycle.phase(), bridge.pending_reply());
    execute_termination_plan(&bridge, plan)
}

fn execute_termination_plan(
    bridge: &Arc<AppTerminationBridge>,
    plan: NativeTerminationPlan,
) -> usize {
    match plan {
        NativeTerminationPlan::ReplyNow => terminate_reply_code(true),
        NativeTerminationPlan::ReplyCancel => terminate_reply_code(false),
        NativeTerminationPlan::WaitLater => {
            bridge.remember_pending_reply();
            2 // NSTerminateLater
        }
        NativeTerminationPlan::RetryAfterCancellingPrevious => {
            // SAFETY: 当前仍有待回复的 AppKit 请求，且调用发生在主线程。
            if bridge.take_pending_reply() {
                bridge.cancel_requested.store(false, Ordering::SeqCst);
                unsafe { reply_to_application_should_terminate(false) };
            }
            execute_termination_plan(bridge, NativeTerminationPlan::AdmitFresh)
        }
        NativeTerminationPlan::AdmitFresh => {
            let phase = bridge.inner.lifecycle.phase();
            let pending = bridge.pending_reply();
            let admission = bridge
                .inner
                .try_admit_exit(crate::lifecycle::ExitSource::Shortcut);
            let blocked_reason = guard_blocked_reason(&bridge.inner);
            let next_plan =
                plan_after_exit_admission(phase, pending, admission, blocked_reason.is_some());
            if next_plan == NativeTerminationPlan::ReplyCancel {
                if let Some(reason) = blocked_reason {
                    host_log(
                        &bridge.inner,
                        format!(
                            "退出请求被活动操作守卫拦截，但当前无法呈现主窗口确认退出（{}）；已取消本次退出请求。",
                            reason.message
                        ),
                    );
                }
            }
            execute_termination_plan(bridge, next_plan)
        }
    }
}

fn host_log(inner: &Inner, message: impl Into<String>) {
    let message = message.into();
    eprintln!("{}", message);
    inner.add_log("system", message);
}

/// AppKit 通过 objc_msgSend 调用的 C ABI 入口：返回 NSTerminateCancel / Now / Later。
unsafe extern "C" fn application_should_terminate_hook(
    _this: *mut c_void,
    _cmd: *mut c_void,
    _sender: *mut c_void,
) -> usize {
    // 回调内只做协调器状态迁移与事件投递，绝不阻塞主线程等待收尾。
    apply_application_terminate()
}

/// 给 NSApp.delegate 的实际类安装/替换 `applicationShouldTerminate:`；成功返回 true。
fn install_application_terminate_hook() -> bool {
    // SAFETY: 在 tao 创建事件循环后的主线程调用；AppKit runtime 方法与 encoding 均有效。
    unsafe {
        let app = shared_application();
        if app.is_null() {
            return false;
        }
        let delegate = objc_msg_ptr_0(app, selector("delegate"));
        if delegate.is_null() {
            return false;
        }
        let class = objc_object_get_class(delegate);
        let sel = selector("applicationShouldTerminate:");
        let imp = application_should_terminate_hook as *const () as *mut c_void;
        let method = objc_class_get_instance_method(class, sel);
        if method.is_null() {
            let encoding = std::ffi::CStr::from_bytes_with_nul(b"Q@:@\0")
                .expect("applicationShouldTerminate: 的 Objective-C 方法编码")
                .as_ptr();
            objc_class_add_method(class, sel, imp, encoding) != 0
        } else {
            objc_method_set_implementation(method, imp);
            true
        }
    }
}

/// 后台监视 Finalizing 并启动恰好一个收尾任务，同时处理守卫取消后的 AppKit 回复。
fn spawn_exit_finalization_monitor(bridge: Arc<AppTerminationBridge>) {
    let runtime_handle = bridge.runtime_handle.clone();
    runtime_handle.spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_millis(25)).await;
            if bridge.shutdown.load(Ordering::SeqCst) {
                break;
            }
            // 提交成功后不得把旧退出当作普通收尾或“守卫取消”。
            // RestartRequested 时只认领唯一一次专用 UpdateRestart；完成后由主线程
            // 回复 AppKit 或结束旧宿主，让监督者观察到旧 launcher 退出并推进切换。
            let committed_restart = bridge
                .inner
                .lifecycle
                .update_commit_view()
                .filter(|view| view.is_committed());
            if let Some(view) = &committed_restart {
                if view.stage == crate::lifecycle::UpdateCommitStage::RestartRequested
                    && bridge
                        .driver_running
                        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
                        .is_ok()
                {
                    let inner = Arc::clone(&bridge.inner);
                    let proxy = bridge.proxy.clone();
                    bridge.runtime_handle.spawn(async move {
                        let report = match inner.start_update_restart() {
                            Some(mut receiver) => {
                                let _ = receiver.changed().await;
                                receiver.borrow().clone()
                            }
                            None => None,
                        };
                        let _ = proxy.send_event(WindowCommand::UpdateRestartFinished(report));
                    });
                }
                continue;
            }
            let phase = bridge.inner.lifecycle.phase();
            match phase {
                LifecyclePhase::Finalizing => {
                    // driver_running 覆盖从 Finalizing 观察到报告被主线程处理完的整个区间，
                    // 防止失败恢复为 Normal 时重复启动收尾，也避免失败恢复与取消事件竞态。
                    if bridge
                        .driver_running
                        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
                        .is_err()
                    {
                        continue;
                    }
                    if phase != LifecyclePhase::Finalizing {
                        bridge.driver_running.store(false, Ordering::SeqCst);
                        continue;
                    }
                    // 无论收尾是否成功都只启动一次；成功主线程回复 YES，失败恢复主窗并回复 NO。
                    let inner = Arc::clone(&bridge.inner);
                    let proxy = bridge.proxy.clone();
                    bridge.runtime_handle.spawn(async move {
                        let report = match inner.start_exit_finalization() {
                            Some(mut receiver) => {
                                // 等待收尾任务的最终报告；通道关闭（None）也回主线程恢复并取消退出。
                                let _ = receiver.changed().await;
                                receiver.borrow().clone()
                            }
                            None => None,
                        };
                        let _ = proxy.send_event(WindowCommand::ExitFinalizationFinished(report));
                    });
                }
                LifecyclePhase::Normal => {
                    if bridge.pending_reply()
                        && !bridge.driver_running.load(Ordering::SeqCst)
                        && !bridge.cancel_requested.swap(true, Ordering::SeqCst)
                    {
                        let _ = bridge
                            .proxy
                            .send_event(WindowCommand::CancelPendingTermination);
                    }
                }
                _ => {}
            }
        }
    });
}

/// 从任意线程请求在主线程的 macOS 事件循环里打开一个 DSH Web UI 窗口。
/// 该入口不注入宿主凭据；启动器主窗口必须走 [`open_main_window`]。
pub fn open_window(url: &str, title: &str) -> Result<(), String> {
    send_window_command(WindowCommand::Open {
        url: url.to_string(),
        title: title.to_string(),
        role: WindowRole::DshWebUi,
        host_token: None,
    })
}

/// 从任意线程请求打开启动器主窗口。宿主凭据只随该窗口交给初始化脚本。
pub fn open_main_window(url: &str, title: &str, host_token: &HostToken) -> Result<(), String> {
    send_window_command(WindowCommand::Open {
        url: url.to_string(),
        title: title.to_string(),
        role: WindowRole::Main,
        host_token: Some(host_token.clone()),
    })
}

/// 一个窗口及其 WKWebView。字段顺序保证先释放 WebView，再释放 Window。
struct WindowState {
    /// 只用于保活 WebView（drop 窗口前先释放它），不会被直接读取。
    _webview: WebView,
    window: Window,
    id: WindowId,
    role: WindowRole,
}

impl WindowState {
    fn new(
        event_loop: &EventLoopWindowTarget<WindowCommand>,
        url: &str,
        title: &str,
        role: WindowRole,
        host_token: Option<&HostToken>,
    ) -> Result<Self, String> {
        let window = WindowBuilder::new()
            .with_title(title)
            .with_inner_size(LogicalSize::new(1120.0, 760.0))
            .with_min_inner_size(LogicalSize::new(480.0, 360.0))
            .with_automatic_window_tabbing(false)
            .build(event_loop)
            .map_err(|e| format!("创建窗口失败：{}", e))?;
        let id = window.id();
        // 仅主窗口拿到脚本；DSH Web UI 窗口即使误传 token 也不会注入。
        let mut builder = WebViewBuilder::new();
        if let Some(script) = window_initialization_script(role, host_token) {
            builder = builder.with_initialization_script(script);
        }
        let webview = builder
            .with_url(url)
            .build(&window)
            .map_err(|e| format!("创建 WKWebView 失败：{}", e))?;
        center_window(&window);
        Ok(Self {
            _webview: webview,
            window,
            id,
            role,
        })
    }

    /// 主窗显示/恢复前置：orderOut 只隐藏，保留窗口与 WKWebView；不销毁重建。
    fn show_main(&self) {
        let ns_window = self.window.ns_window();
        if ns_window.is_null() {
            return;
        }
        // SAFETY: 主线程持有 NSWindow；先解除应用隐藏与窗口最小化，再前置并激活应用。
        // orderOut 隐藏的窗口没有被释放，makeKeyAndOrderFront 会复用原窗口与 WKWebView。
        unsafe {
            let app = shared_application();
            if !app.is_null() {
                objc_msg_void_arg(app, selector("unhide:"), ptr::null_mut());
            }
            objc_msg_void_arg(ns_window, selector("deminiaturize:"), ptr::null_mut());
            objc_msg_void_arg(
                ns_window,
                selector("makeKeyAndOrderFront:"),
                ptr::null_mut(),
            );
            if !app.is_null() {
                objc_msg_void_bool(app, selector("activateIgnoringOtherApps:"), true);
            }
        }
    }

    /// 仅主窗策略最小化/隐藏成功后调用；orderOut 保留原 WebView 和页面状态。
    fn hide_to_tray(&self) {
        let ns_window = self.window.ns_window();
        if ns_window.is_null() {
            return;
        }
        // SAFETY: 主线程调用；orderOut 只把窗口移出屏幕，不销毁原生窗口或页面。
        unsafe {
            objc_msg_void_arg(ns_window, selector("orderOut:"), ptr::null_mut());
        }
    }
}

fn center_window(window: &Window) {
    let Some(monitor) = window.current_monitor() else {
        return;
    };
    let size = monitor.size();
    let outer = window.outer_size();
    if size.width > outer.width && size.height > outer.height {
        let pos = monitor.position();
        window.set_outer_position(PhysicalPosition::new(
            pos.x + ((size.width - outer.width) / 2) as i32,
            pos.y + ((size.height - outer.height) / 2) as i32,
        ));
    }
}

/// 应用菜单栏：没有主菜单时 macOS 上的 Cmd+Q、Cmd+C/V 等快捷键都不可用。
fn build_menu() -> Menu {
    let menu = Menu::new();

    let app_menu = Submenu::new("DSH Web Launcher", true);
    let _ = app_menu.append_items(&[
        &PredefinedMenuItem::about(Some("关于 DSH Web Launcher"), None),
        &PredefinedMenuItem::separator(),
        &PredefinedMenuItem::hide(Some("隐藏 DSH Web Launcher")),
        &PredefinedMenuItem::hide_others(Some("隐藏其他")),
        &PredefinedMenuItem::show_all(Some("显示全部")),
        &PredefinedMenuItem::separator(),
        &PredefinedMenuItem::quit(Some("退出 DSH Web Launcher")),
    ]);

    let edit_menu = Submenu::new("编辑", true);
    let _ = edit_menu.append_items(&[
        &PredefinedMenuItem::undo(Some("撤销")),
        &PredefinedMenuItem::redo(Some("重做")),
        &PredefinedMenuItem::separator(),
        &PredefinedMenuItem::cut(Some("剪切")),
        &PredefinedMenuItem::copy(Some("拷贝")),
        &PredefinedMenuItem::paste(Some("粘贴")),
        &PredefinedMenuItem::select_all(Some("全选")),
    ]);

    let window_menu = Submenu::new("窗口", true);
    let _ = window_menu.append_items(&[
        &PredefinedMenuItem::minimize(Some("最小化")),
        &PredefinedMenuItem::zoom(Some("缩放")),
        &PredefinedMenuItem::separator(),
        &PredefinedMenuItem::close_window(Some("关闭窗口")),
        &PredefinedMenuItem::separator(),
        &PredefinedMenuItem::bring_all_to_front(Some("前置全部窗口")),
    ]);

    let _ = menu.append_items(&[&app_menu, &edit_menu, &window_menu]);
    menu
}

/// macOS 菜单栏状态项：只在主窗口 HiddenToTray 期间存在，移除它不会退出应用。
/// 字段顺序保证 Drop 先移除状态项，再释放 NSMenu/MenuItem 包装对象。
struct TrayState {
    status_item: *mut c_void,
    _menu: Menu,
}

impl TrayState {
    fn new() -> Result<Self, String> {
        let menu = Menu::new();
        let show = MenuItem::with_id(TRAY_MENU_ITEMS[0].0, TRAY_MENU_ITEMS[0].1, true, None);
        let open = MenuItem::with_id(TRAY_MENU_ITEMS[1].0, TRAY_MENU_ITEMS[1].1, true, None);
        let quit = MenuItem::with_id(TRAY_MENU_ITEMS[2].0, TRAY_MENU_ITEMS[2].1, true, None);
        menu.append_items(&[&show, &open, &quit])
            .map_err(|e| format!("创建托盘菜单失败：{e}"))?;
        let ns_menu = menu.ns_menu();
        if ns_menu.is_null() {
            return Err("创建托盘菜单失败：NSMenu 不可用".to_string());
        }

        // SAFETY: 只在 tao 主线程事件循环里调用；NSStatusBar、NSStatusItem、NSImage 都是 AppKit 主线程对象。
        unsafe {
            let bar_class = objc_class("NSStatusBar");
            if bar_class.is_null() {
                return Err("创建托盘入口失败：NSStatusBar 不可用".to_string());
            }
            let bar = objc_msg_ptr_0(bar_class, selector("systemStatusBar"));
            if bar.is_null() {
                return Err("创建托盘入口失败：NSStatusBar 不可用".to_string());
            }
            // 可变宽度（NSVariableStatusItemLength = -1.0）让模板图标按原尺寸显示。
            let raw_item = objc_msg_ptr_cgfloat(bar, selector("statusItemWithLength:"), -1.0);
            if raw_item.is_null() {
                return Err("创建托盘入口失败：NSStatusItem 不可用".to_string());
            }
            // statusItemWithLength: 返回 autoreleased 对象；保留一份所有权，Drop 时配对 release。
            let status_item = objc_retain(raw_item);
            let button = objc_msg_ptr_0(status_item, selector("button"));
            if button.is_null() {
                objc_msg_void_arg(bar, selector("removeStatusItem:"), status_item);
                objc_release(status_item);
                return Err("创建托盘入口失败：NSStatusBarButton 不可用".to_string());
            }
            let image_name = ns_string("NSActionTemplate");
            let image_class = objc_class("NSImage");
            let image = if image_name.is_null() || image_class.is_null() {
                ptr::null_mut()
            } else {
                objc_msg_ptr_arg(image_class, selector("imageNamed:"), image_name)
            };
            if !image_name.is_null() {
                objc_release(image_name);
            }
            if image.is_null() {
                objc_msg_void_arg(bar, selector("removeStatusItem:"), status_item);
                objc_release(status_item);
                return Err("创建托盘入口失败：找不到模板图标 NSActionTemplate".to_string());
            }
            objc_msg_void_bool(image, selector("setTemplate:"), true);
            objc_msg_void_arg(button, selector("setImage:"), image);
            let tooltip = ns_string("DSH Web Launcher");
            if !tooltip.is_null() {
                objc_msg_void_arg(button, selector("setToolTip:"), tooltip);
                objc_release(tooltip);
            }
            objc_msg_void_arg(status_item, selector("setMenu:"), ns_menu);
            Ok(Self {
                status_item,
                _menu: menu,
            })
        }
    }
}

impl Drop for TrayState {
    fn drop(&mut self) {
        // SAFETY: 只在主线程事件循环中 drop；先由状态栏移除，再释放自己 retain 的状态项。
        unsafe {
            let bar_class = objc_class("NSStatusBar");
            if !bar_class.is_null() {
                let bar = objc_msg_ptr_0(bar_class, selector("systemStatusBar"));
                if !bar.is_null() {
                    objc_msg_void_arg(bar, selector("removeStatusItem:"), self.status_item);
                }
            }
            objc_release(self.status_item);
        }
    }
}

/// 托盘「打开 Web UI」：严格沿用 `/api/open` 默认分支（windowMode=app 且 GUI 可用时内嵌，
/// 否则调用系统浏览器/应用窗口）；绝不触碰主窗可见性或生命周期。
fn open_web_ui_from_tray(inner: &Arc<Inner>) {
    let st = inner.status();
    let Some(url) = st.url.clone() else {
        host_log(
            inner,
            "从托盘打开 Web UI 失败：dsh 尚未运行或尚未输出 URL。",
        );
        return;
    };
    if crate::webview::is_low_integrity() {
        host_log(
            inner,
            format!(
                "从托盘打开 Web UI 失败：当前进程处于低完整性级别，请在浏览器中手动打开：{}",
                url
            ),
        );
        return;
    }
    match tray_web_ui_open_mode(&st.config.window_mode, crate::webview::gui_enabled()) {
        TrayWebUiOpenMode::Embedded => {
            if let Err(error) = crate::webview::open_window(&url, &crate::window_title()) {
                host_log(inner, format!("从托盘打开 Web UI 失败：{}", error));
            }
        }
        TrayWebUiOpenMode::External => {
            let mode = st.config.window_mode.clone();
            let inner = Arc::clone(inner);
            tokio::spawn(async move {
                let result =
                    tokio::task::spawn_blocking(move || crate::open::open_url(&url, &mode)).await;
                match result {
                    Ok(result) if result.ok => {}
                    Ok(result) => {
                        host_log(&inner, format!("从托盘打开 Web UI 失败：{}", result.url))
                    }
                    Err(error) => host_log(
                        &inner,
                        format!("从托盘打开 Web UI 失败：后台任务异常：{}", error),
                    ),
                }
            });
        }
    }
}

/// 运行独立查看器（第二进程或旧调用点）的 macOS 窗口事件循环，直到其窗口全部关闭。
/// 独立查看器不持有 dsh/配置协调器，也不代替宿主收尾或操作子进程。
pub fn run(launcher_url: &str, open_initial: bool) -> Result<&'static str, String> {
    run_inner(launcher_url, open_initial, None, None)
}

/// 托管窗口模式在暴露 HTTP 服务之前安装的 SIGINT/SIGTERM 监听器。
/// 先注册、后启动服务，早到的显式退出信号会排队由事件循环处理，不会被系统默认动作杀死。
pub struct HostedExitSignals {
    interrupt: tokio::signal::unix::Signal,
    terminate: tokio::signal::unix::Signal,
}

impl HostedExitSignals {
    pub fn install() -> std::io::Result<Self> {
        use tokio::signal::unix::{SignalKind, signal};
        Ok(Self {
            interrupt: signal(SignalKind::interrupt())?,
            terminate: signal(SignalKind::terminate())?,
        })
    }

    async fn recv(&mut self) -> &'static str {
        tokio::select! {
            _ = self.interrupt.recv() => "SIGINT",
            _ = self.terminate.recv() => "SIGTERM",
        }
    }
}

/// 启动器宿主主入口：原生主窗与 DSH Web UI 窗按角色区分，主窗关闭交给协调器；
/// Cmd+Q/系统终止经 applicationShouldTerminate 进入同一协调器，收尾成功后由本宿主回复 AppKit。
/// 正常退出时进程由 AppKit 结束，本函数不返回；返回 `Ok` 只表示事件循环意外停止，
/// 调用方不得把正常返回当作已完成退出收尾，也不得直接强杀子进程来替代收尾。
pub fn run_hosted(
    launcher_url: &str,
    open_initial: bool,
    inner: &Arc<Inner>,
    hosted_exit_signals: HostedExitSignals,
) -> Result<&'static str, String> {
    run_inner(
        launcher_url,
        open_initial,
        Some(Arc::clone(inner)),
        Some(hosted_exit_signals),
    )
}

fn run_inner(
    launcher_url: &str,
    open_initial: bool,
    host_inner: Option<Arc<Inner>>,
    hosted_exit_signals: Option<HostedExitSignals>,
) -> Result<&'static str, String> {
    let mut event_loop: EventLoop<WindowCommand> = EventLoopBuilder::with_user_event().build();
    // Dock 常驻的常规应用：隐藏到托盘/orderOut 不改变激活策略，也不隐藏 Dock 图标。
    event_loop.set_activation_policy(ActivationPolicy::Regular);
    event_loop.set_dock_visibility(true);
    *proxy_slot().lock().unwrap_or_else(|e| e.into_inner()) = Some(event_loop.create_proxy());

    let mut windows: Vec<WindowState> = Vec::new();
    let exit_reason = std::cell::Cell::new("事件循环已退出");
    let exit_reason_view = &exit_reason;
    let launcher_url = launcher_url.to_string();
    let window_title = crate::window_title();
    let main_host_token = host_inner.as_ref().map(|inner| inner.host_token().clone());
    let hosted = host_inner.is_some();

    // 只有 hosted 模式安装 AppKit 终止钩子；必须在 run_return 前、真实 NSApplication 建立后完成。
    let termination_bridge: Option<Arc<AppTerminationBridge>> = match host_inner.as_ref() {
        Some(inner) => {
            let bridge = Arc::new(AppTerminationBridge {
                inner: Arc::clone(inner),
                proxy: event_loop.create_proxy(),
                runtime_handle: Handle::current(),
                pending_reply: AtomicBool::new(false),
                driver_running: AtomicBool::new(false),
                cancel_requested: AtomicBool::new(false),
                shutdown: AtomicBool::new(false),
            });
            *termination_bridge_slot()
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = Some(Arc::clone(&bridge));
            if !install_application_terminate_hook() {
                *termination_bridge_slot()
                    .lock()
                    .unwrap_or_else(|e| e.into_inner()) = None;
                *proxy_slot().lock().unwrap_or_else(|e| e.into_inner()) = None;
                return Err(
                    "安装 macOS 终止请求钩子失败（NSApplication.delegate 不可用）".to_string(),
                );
            }
            spawn_exit_finalization_monitor(Arc::clone(&bridge));
            Some(bridge)
        }
        None => None,
    };

    if let Some(inner) = host_inner.as_ref() {
        if !open_initial {
            inner.set_window_visibility(WindowVisibility::Unavailable);
        }
    }

    if open_initial {
        match WindowState::new(
            &event_loop,
            &launcher_url,
            &window_title,
            WindowRole::Main,
            main_host_token.as_ref(),
        ) {
            Ok(w) => {
                windows.push(w);
                if let Some(inner) = host_inner.as_ref() {
                    inner.set_window_visibility(WindowVisibility::Visible);
                }
            }
            Err(e) => {
                *proxy_slot().lock().unwrap_or_else(|e| e.into_inner()) = None;
                if let Some(bridge) = termination_bridge.as_ref() {
                    bridge.shutdown.store(true, Ordering::SeqCst);
                    *termination_bridge_slot()
                        .lock()
                        .unwrap_or_else(|e| e.into_inner()) = None;
                }
                return Err(e);
            }
        }
    }

    let menu = build_menu();
    menu.init_for_nsapp();

    // SIGINT/SIGTERM（终端 Ctrl+C、kill）：只把显式退出意图投递回主线程协调器，
    // 不在信号处理里直接退出或终止 dsh；宿主窗口与守卫仍由主线程驱动。
    // 托管模式的监听器已在 HTTP 服务暴露前由调用方注册，并随信号排队，避免启动竞态。
    {
        let proxy = event_loop.create_proxy();
        tokio::spawn(async move {
            let mut signals = match hosted_exit_signals {
                Some(signals) => signals,
                None => match HostedExitSignals::install() {
                    Ok(signals) => signals,
                    Err(_) => {
                        // 仅独立查看器会走到这个回退：无法注册原生信号时沿用 Tokio Ctrl+C。
                        let _ = tokio::signal::ctrl_c().await;
                        let _ = proxy.send_event(WindowCommand::Quit);
                        return;
                    }
                },
            };
            let _ = signals.recv().await;
            let _ = proxy.send_event(WindowCommand::Quit);
        });
    }

    // 只订阅协调器状态并把意图投递回本事件循环；实际显隐全部在主线程执行。
    let host_watcher: Option<HostVisibilityWatcher> = host_inner.as_ref().map(|inner| {
        let proxy = event_loop.create_proxy();
        spawn_host_visibility_watcher(Arc::clone(inner), move |action| {
            proxy
                .send_event(WindowCommand::ApplyHostVisibility(action))
                .is_ok()
        })
    });

    // muda 的菜单事件是全局分发：只接管托盘菜单 id，其余菜单仍交给原处理器。
    let previous_menu_handler = MenuEvent::set_event_handler(None);
    let forwarded_menu_handler = previous_menu_handler.clone();
    let menu_proxy = event_loop.create_proxy();
    MenuEvent::set_event_handler(Some(Arc::new(move |event| {
        if let Some(action) = tray_action_for_menu_id(event.id.as_ref()) {
            let _ = menu_proxy.send_event(WindowCommand::Tray(action));
        } else if let Some(previous) = forwarded_menu_handler.as_ref() {
            previous(event);
        }
    })));
    let mut tray: Option<TrayState> = None;
    let mut tray_creation_failed = false;

    event_loop.run_return(move |event, event_loop, control_flow| {
        *control_flow = ControlFlow::Wait;

        match event {
            Event::UserEvent(WindowCommand::Open {
                url,
                title,
                role,
                host_token,
            }) => match role {
                WindowRole::Main => {
                    if let Some(main) = windows.iter().find(|w| w.role == WindowRole::Main) {
                        // 主窗只创建一个；再次请求打开只恢复/前置已有窗口。
                        main.show_main();
                        if let Some(inner) = host_inner.as_ref() {
                            if inner.window_visibility() != WindowVisibility::Visible {
                                inner.set_window_visibility(WindowVisibility::Visible);
                            }
                        }
                    } else {
                        let token = if host_inner.is_some() {
                            main_host_token.as_ref()
                        } else {
                            host_token.as_ref()
                        };
                        match WindowState::new(event_loop, &url, &title, role, token) {
                            Ok(w) => {
                                windows.push(w);
                                if let Some(inner) = host_inner.as_ref() {
                                    inner.set_window_visibility(WindowVisibility::Visible);
                                }
                            }
                            Err(e) => {
                                eprintln!("打开启动器窗口失败：{}", e);
                                crate::webview::emit_log(
                                    "system",
                                    format!("打开启动器窗口失败：{}", e),
                                );
                            }
                        }
                    }
                }
                WindowRole::DshWebUi => {
                    // DSH Web UI 窗口不携带主窗凭据，可多个并存、独立关闭。
                    match WindowState::new(event_loop, &url, &title, role, None) {
                        Ok(w) => windows.push(w),
                        Err(e) => {
                            eprintln!("打开窗口失败：{}", e);
                            crate::webview::emit_log("system", format!("打开窗口失败：{}", e));
                        }
                    }
                }
            },
            Event::UserEvent(WindowCommand::ApplyHostVisibility(action)) => {
                if let Some(inner) = host_inner.as_ref() {
                    match action {
                        HostWindowAction::Show => {
                            if let Some(main) =
                                windows.iter().find(|w| w.role == WindowRole::Main)
                            {
                                main.show_main();
                                // 弹框/守卫要求显示时，以宿主事实纠正仍为 HiddenToTray 的状态。
                                if inner.window_visibility() == WindowVisibility::HiddenToTray {
                                    inner.set_window_visibility(WindowVisibility::Visible);
                                }
                            }
                        }
                        HostWindowAction::Hide => {
                            if let Some(main) =
                                windows.iter().find(|w| w.role == WindowRole::Main)
                            {
                                main.hide_to_tray();
                            }
                        }
                        HostWindowAction::Unavailable => {}
                    }
                }
            }
            Event::UserEvent(WindowCommand::Quit) => {
                exit_reason_view.set("收到退出信号");
                if let Some(inner) = host_inner.as_ref() {
                    // 信号/菜单退出与 Cmd+Q 走同一个协调器；Finalizing 由后台监视线程启动收尾。
                    let admission = admit_signal_exit(inner);
                    if matches!(admission, ExitAdmission::GuardPending { .. }) {
                        if let Some(reason) = guard_blocked_reason(inner) {
                            host_log(
                                inner,
                                format!(
                                    "收到退出信号，但活动操作守卫需要主窗口确认且当前无法显示（{}）；已忽略本次退出请求，守卫保持待确认。",
                                    reason.message
                                ),
                            );
                        }
                    }
                } else {
                    *control_flow = ControlFlow::ExitWithCode(0);
                }
            }
            Event::UserEvent(WindowCommand::Tray(action)) => match action {
                TrayAction::ShowLauncher => {
                    if let Some(main) = windows.iter().find(|w| w.role == WindowRole::Main) {
                        main.show_main();
                        if let Some(inner) = host_inner.as_ref() {
                            if inner.window_visibility() != WindowVisibility::Visible {
                                inner.set_window_visibility(WindowVisibility::Visible);
                            }
                        }
                    }
                }
                TrayAction::OpenWebUi => {
                    if let Some(inner) = host_inner.as_ref() {
                        // 只打开/聚焦 Web UI；不改主窗可见性，托盘由下面的状态同步保持。
                        open_web_ui_from_tray(inner);
                    }
                }
                TrayAction::Quit => {
                    exit_reason_view.set("托盘菜单请求退出");
                    if let Some(inner) = host_inner.as_ref() {
                        // 与信号/菜单/Cmd+Q 共用协调器；不直接结束进程或停 dsh。
                        let admission = inner.try_admit_exit(crate::lifecycle::ExitSource::Tray);
                        if matches!(admission, ExitAdmission::GuardPending { .. }) {
                            if let Some(reason) = guard_blocked_reason(inner) {
                                host_log(
                                    inner,
                                    format!(
                                        "托盘退出请求被活动操作守卫拦截，但当前无法呈现主窗口确认退出（{}）；守卫保持待确认。",
                                        reason.message
                                    ),
                                );
                            }
                        }
                    } else {
                        *control_flow = ControlFlow::ExitWithCode(0);
                    }
                }
            },
            Event::UserEvent(WindowCommand::ExitFinalizationFinished(report)) => {
                // 成功路径可能在 finish_exit_finalization 内直接回复 YES/终止应用；先收起托盘。
                drop(tray.take());
                tray_creation_failed = false;
                finish_exit_finalization(
                    &windows,
                    host_inner.as_ref(),
                    termination_bridge.as_ref(),
                    report,
                );
            }
            Event::UserEvent(WindowCommand::UpdateRestartFinished(report)) => {
                drop(tray.take());
                tray_creation_failed = false;
                finish_update_restart(
                    &windows,
                    host_inner.as_ref(),
                    termination_bridge.as_ref(),
                    report,
                );
            }
            Event::UserEvent(WindowCommand::CancelPendingTermination) => {
                if let Some(bridge) = termination_bridge.as_ref() {
                    bridge.cancel_requested.store(false, Ordering::SeqCst);
                    let should_cancel = bridge.inner.lifecycle.phase() == LifecyclePhase::Normal
                        && !bridge.inner.lifecycle.update_commit_view().is_some_and(|view| view.is_committed())
                        && !bridge.driver_running.load(Ordering::SeqCst)
                        && bridge.pending_reply()
                        && bridge.take_pending_reply();
                    if should_cancel {
                        // SAFETY: 主线程消费自己登记的 pending AppKit 请求，只回复一次 NO。
                        unsafe { reply_to_application_should_terminate(false) };
                        host_log(&bridge.inner, "退出请求已取消，启动器继续运行。");
                    }
                }
            }
            Event::WindowEvent {
                window_id,
                event: WindowEvent::CloseRequested,
                ..
            } => {
                let Some(position) = windows.iter().position(|w| w.id == window_id) else {
                    return;
                };
                let role = windows[position].role;
                if role == WindowRole::Main {
                    if let Some(inner) = host_inner.as_ref() {
                        // 主窗只路由，不销毁/不移出 Vec；等待协调器裁决可见性。
                        let outcome = request_main_close_for_policy(inner);
                        let hide = should_hide_after_main_close(
                            &outcome,
                            inner.lifecycle.phase(),
                            inner.window_visibility(),
                        );
                        if let Some(main) = windows.get(position) {
                            if hide {
                                main.hide_to_tray();
                                // 隐藏动作已交宿主执行，再公布 HiddenToTray，避免弹框期间误隐藏。
                                inner.set_window_visibility(WindowVisibility::HiddenToTray);
                            } else {
                                // ask/guard/收尾/歧义结果绝不当成最小化；主窗保持打开并前置。
                                main.show_main();
                                if inner.window_visibility() == WindowVisibility::HiddenToTray {
                                    inner.set_window_visibility(WindowVisibility::Visible);
                                }
                            }
                        }
                    } else {
                        // 独立第二进程查看器兼容路径（CB-25 替换为单实例唤醒）。
                        windows.remove(position);
                        if windows.is_empty() {
                            exit_reason_view.set("查看器窗口已关闭");
                            *control_flow = ControlFlow::ExitWithCode(0);
                        }
                    }
                } else {
                    // DSH Web UI 窗口正常关闭：只释放该窗口，不影响主窗/进程/可见性。
                    windows.remove(position);
                }
            }
            Event::WindowEvent {
                window_id,
                event: WindowEvent::Destroyed,
                ..
            } => {
                if let Some(position) = windows.iter().position(|w| w.id == window_id) {
                    let role = windows[position].role;
                    windows.remove(position);
                    if role == WindowRole::Main {
                        if let Some(inner) = host_inner.as_ref() {
                            inner.set_window_visibility(WindowVisibility::Unavailable);
                        }
                    }
                }
            }
            Event::Reopen { .. } => {
                if let Some(main) = windows.iter().find(|w| w.role == WindowRole::Main) {
                    main.show_main();
                    if let Some(inner) = host_inner.as_ref() {
                        if inner.window_visibility() == WindowVisibility::HiddenToTray {
                            inner.set_window_visibility(WindowVisibility::Visible);
                        }
                    }
                } else if host_inner.is_none() {
                    // 仅独立查看器保留旧重建行为；宿主模式不因 Reopen 新建无主窗实例。
                    match WindowState::new(
                        event_loop,
                        &launcher_url,
                        &window_title,
                        WindowRole::Main,
                        main_host_token.as_ref(),
                    ) {
                        Ok(w) => windows.push(w),
                        Err(e) => eprintln!("打开启动器窗口失败：{}", e),
                    }
                }
            }
            _ => {}
        }

        // 托盘入口完全由主线程按“策略隐藏 + 生命周期正常”同步；恢复、守卫、收尾时立即移除。
        if let Some(inner) = host_inner.as_ref() {
            if tray_should_be_present(inner.window_visibility(), inner.lifecycle.phase()) {
                if tray.is_none() && !tray_creation_failed {
                    match TrayState::new() {
                        Ok(state) => tray = Some(state),
                        Err(error) => {
                            tray_creation_failed = true;
                            host_log(inner, format!("创建托盘入口失败：{}", error));
                        }
                    }
                }
            } else {
                drop(tray.take());
                tray_creation_failed = false;
            }
        }
    });

    drop(host_watcher);
    let _ = MenuEvent::set_event_handler(previous_menu_handler);
    *proxy_slot().lock().unwrap_or_else(|e| e.into_inner()) = None;
    if hosted {
        if let Some(bridge) = current_termination_bridge() {
            bridge.shutdown.store(true, Ordering::SeqCst);
        }
        *termination_bridge_slot()
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = None;
    }
    drop(menu);
    Ok(exit_reason_view.get())
}

/// 主线程处理收尾结果：成功时先隐藏所有窗口再回复 AppKit；失败时恢复主窗、不回复 YES。
fn finish_exit_finalization(
    windows: &[WindowState],
    host_inner: Option<&Arc<Inner>>,
    bridge: Option<&Arc<AppTerminationBridge>>,
    report: Option<ExitReport>,
) {
    match report {
        Some(ExitReport {
            outcome: Ok(completion),
            warnings,
        }) => {
            // 回复允许终止前，主窗与 DSH Web UI 窗都已从屏幕移除（orderOut，不销毁 WebView）。
            for window in windows {
                window.hide_to_tray();
            }
            let summary = format!(
                "退出收尾完成（{}），正在结束启动器。",
                exit_completion_summary(&completion)
            );
            match host_inner {
                Some(inner) => host_log(inner, summary),
                None => eprintln!("{}", summary),
            }
            for warning in warnings {
                let message = format!("退出收尾提示：{}", warning);
                match host_inner {
                    Some(inner) => {
                        host_log(inner, message.clone());
                    }
                    None => eprintln!("{}", message),
                }
            }
            match bridge {
                Some(bridge) if bridge.take_pending_reply() => {
                    // 刚刚消费了唯一的 NSTerminateLater 待回复权。回复 YES 会促成 AppKit
                    // 终止应用并回调 tao 的 applicationWillTerminate，必须等本次事件回调返回。
                    unsafe { schedule_on_main_queue(reply_allow_termination_on_main_queue) };
                }
                _ => {
                    // 由信号/菜单触发的显式退出没有 AppKit 待回复请求：收尾完成后直接结束应用。
                    // 收尾成功且所有窗口已隐藏；异步到主队列让本次事件回调先返回，
                    // 否则 NSApp terminate: 会重入 tao 回调锁而死锁。
                    unsafe { schedule_on_main_queue(finish_termination_on_main_queue) };
                }
            }
        }
        Some(ExitReport {
            outcome: Err(error),
            warnings,
        }) => {
            restore_after_failed_exit(windows, host_inner, bridge, &error, &warnings);
        }
        None => {
            restore_after_failed_exit(windows, host_inner, bridge, "退出收尾没有返回结果", &[]);
        }
    }
    if let Some(bridge) = bridge {
        bridge.driver_running.store(false, Ordering::SeqCst);
    }
}

/// 主线程处理提交后的专用 UpdateRestart 结果。成功只代表旧宿主已清理并标记退出，
/// 可以允许旧进程结束；安装切换/重启仍由监督者负责。失败不得伪报退出或转为普通收尾。
fn finish_update_restart(
    windows: &[WindowState],
    host_inner: Option<&Arc<Inner>>,
    bridge: Option<&Arc<AppTerminationBridge>>,
    report: Option<UpdateRestartReport>,
) {
    match report {
        Some(UpdateRestartReport {
            transaction_id,
            outcome: Ok(_),
        }) => {
            for window in windows {
                window.hide_to_tray();
            }
            let message = format!(
                "更新已提交：专用旧退出收尾完成（{}），只完成宿主清理并标记旧退出；安装切换与重启由监督者负责。",
                transaction_id
            );
            match host_inner {
                Some(inner) => host_log(inner, message),
                None => eprintln!("{}", message),
            }
            match bridge {
                Some(bridge) if bridge.take_pending_reply() => {
                    // SAFETY: 主线程已隐藏窗口，并消费了唯一的 AppKit pending reply。
                    unsafe { schedule_on_main_queue(reply_allow_termination_on_main_queue) };
                }
                _ => {
                    // SAFETY: 回到主队列结束旧宿主，避免在本次事件回调里重入终止。
                    unsafe { schedule_on_main_queue(finish_termination_on_main_queue) };
                }
            }
        }
        Some(UpdateRestartReport {
            transaction_id,
            outcome: Err(error),
        }) => {
            let message = format!("专用 UpdateRestart 失败（{}）：{}", transaction_id, error);
            restore_after_failed_exit(windows, host_inner, bridge, &message, &[]);
        }
        None => {
            restore_after_failed_exit(
                windows,
                host_inner,
                bridge,
                "专用 UpdateRestart 没有返回结果",
                &[],
            );
        }
    }
    if let Some(bridge) = bridge {
        bridge.driver_running.store(false, Ordering::SeqCst);
    }
}

fn exit_completion_summary(completion: &ExitCompletion) -> String {
    match completion {
        ExitCompletion::Retained { record_path, .. } => {
            format!(
                "keepDshOnExit=true，已保留 dsh 并保存运行记录 {}",
                record_path.display()
            )
        }
        ExitCompletion::Stopped { pid, state } => match pid {
            Some(pid) => format!("已停止 dsh（PID {}），dsh 状态 {}", pid, state.as_str()),
            None => format!("没有需要停止的 dsh 进程，dsh 状态 {}", state.as_str()),
        },
    }
}

fn restore_after_failed_exit(
    windows: &[WindowState],
    host_inner: Option<&Arc<Inner>>,
    bridge: Option<&Arc<AppTerminationBridge>>,
    error: &str,
    warnings: &[String],
) {
    let mut message = format!("退出收尾失败：{}", error);
    for warning in warnings {
        message.push_str("；");
        message.push_str(warning);
    }
    match host_inner {
        Some(inner) => host_log(inner, message),
        None => eprintln!("{}", message),
    }

    if let Some(main) = windows.iter().find(|w| w.role == WindowRole::Main) {
        main.show_main();
        if let Some(inner) = host_inner {
            if inner.window_visibility() != WindowVisibility::Unavailable {
                inner.set_window_visibility(WindowVisibility::Visible);
            }
        }
    } else if let Some(inner) = host_inner {
        host_log(inner, "退出收尾失败：主窗口不存在，无法恢复界面。");
    }

    if let Some(bridge) = bridge {
        if bridge.take_pending_reply() {
            // SAFETY: 主线程、已先恢复可用界面；失败只能回复不允许终止，避免 AppKit 直接杀进程。
            unsafe { reply_to_application_should_terminate(false) };
            host_log(
                &bridge.inner,
                "已取消本次退出，启动器继续运行；修正失败原因后可重新退出。",
            );
        }
    }
}

/// nvm 安装的 node 目录名（如 `v26.5.1`）转成可比较的数字版本号，用于把最新版本排在前面。
fn node_version_key(name: &str) -> (u32, u32, u32) {
    let mut parts = name.trim_start_matches('v').split('.');
    let mut next = || {
        parts
            .next()
            .and_then(|s| s.parse::<u32>().ok())
            .unwrap_or(0)
    };
    (next(), next(), next())
}

/// 从 Finder / Dock 启动的 macOS app 不会加载 shell 的启动脚本，PATH 往往只有
/// `/usr/bin:/bin:/usr/sbin:/sbin`，因此找不到 nvm、Homebrew 或 volta 安装的 node/npm/dsh。
/// 这里列出这些常见安装位置（只保留真实存在的目录），由启动时追加到 PATH 末尾。
fn gui_extra_path_dirs() -> Vec<std::path::PathBuf> {
    let mut dirs: Vec<std::path::PathBuf> = Vec::new();
    for fixed in [
        "/opt/homebrew/bin",
        "/opt/homebrew/sbin",
        "/usr/local/bin",
        "/opt/local/bin",
    ] {
        let p = std::path::PathBuf::from(fixed);
        if p.is_dir() {
            dirs.push(p);
        }
    }
    if let Some(home) = std::env::var_os("HOME").filter(|v| !v.is_empty()) {
        let home = std::path::PathBuf::from(home);
        for rel in [
            ".volta/bin",
            ".local/bin",
            ".npm-global/bin",
            ".asdf/shims",
            ".local/share/mise/shims",
            ".local/share/fnm/aliases/default/bin",
            "Library/pnpm",
        ] {
            let p = home.join(rel);
            if p.is_dir() {
                dirs.push(p);
            }
        }
        let nvm = home.join(".nvm").join("versions").join("node");
        if let Ok(entries) = std::fs::read_dir(&nvm) {
            let mut versions: Vec<std::path::PathBuf> = entries
                .flatten()
                .map(|e| e.path().join("bin"))
                .filter(|p| p.is_dir())
                .collect();
            versions.sort_by_key(|p| {
                let name = p
                    .parent()
                    .and_then(|d| d.file_name())
                    .map(|s| s.to_string_lossy().into_owned())
                    .unwrap_or_default();
                std::cmp::Reverse(node_version_key(&name))
            });
            dirs.extend(versions);
        }
    }
    dirs
}

/// 读取一次交互式 `/bin/zsh` 导出的环境并合并到当前启动器进程。
///
/// 仅应在此处 `main` 开头、创建 Tokio/窗口线程之前调用；受监看子进程与内部角色会跳过。
/// 读取失败不阻止启动，后续 `augment_path_for_gui` 仍按现有环境补齐 PATH。
pub fn load_zsh_environment_for_startup() {
    crate::startup_env::load_startup_environment_for_macos();
}

/// 把 npm/node 的常见安装位置追加到 PATH。必须在 spawn 线程/运行时之前（`main` 开头）调用。
pub fn augment_path_for_gui() {
    let current = std::env::var_os("PATH").unwrap_or_default();
    let mut parts: Vec<std::path::PathBuf> = std::env::split_paths(&current).collect();
    let before = parts.len();
    for dir in gui_extra_path_dirs() {
        if !parts.contains(&dir) {
            parts.push(dir);
        }
    }
    if parts.len() == before {
        return;
    }
    if let Ok(joined) = std::env::join_paths(parts) {
        // SAFETY: 只在 `main` 开头、Tokio 运行时的线程创建之前调用，此时进程仍是单线程。
        unsafe { std::env::set_var("PATH", joined) };
    }
}

#[cfg(test)]
mod tests {
    use super::{
        NativeTerminationPlan, TRAY_MENU_ITEMS, TrayAction, TrayWebUiOpenMode, node_version_key,
        plan_after_exit_admission, plan_application_terminate, terminate_reply_code,
        tray_action_for_menu_id, tray_should_be_present, tray_web_ui_open_mode,
    };
    use crate::lifecycle::{ExitAdmission, LifecyclePhase};
    use crate::process::WindowVisibility;

    #[test]
    fn node_versions_compare_numerically() {
        assert!(node_version_key("v26.5.1") > node_version_key("v24.9.0"));
        assert!(node_version_key("v24.9.0") > node_version_key("v9.11.0"));
        assert_eq!(node_version_key("v22"), (22, 0, 0));
    }

    #[test]
    fn application_terminate_plan_never_duplicates_or_bypasses_pending_request() {
        use NativeTerminationPlan::*;
        // 无 pending 时才允许进入协调器；已退出则幂等允许 AppKit 完成终止。
        assert_eq!(
            plan_application_terminate(LifecyclePhase::Normal, false),
            AdmitFresh
        );
        assert_eq!(
            plan_application_terminate(LifecyclePhase::ClosePrompt, false),
            AdmitFresh
        );
        assert_eq!(
            plan_application_terminate(LifecyclePhase::GuardPending, false),
            AdmitFresh
        );
        assert_eq!(
            plan_application_terminate(LifecyclePhase::Finalizing, false),
            AdmitFresh
        );
        assert_eq!(
            plan_application_terminate(LifecyclePhase::Exited, false),
            ReplyNow
        );
        // 已退出但唯一 YES 尚未发出的窗口里，新请求也只能等待，不能抢先 Now 造成重复回复。
        assert_eq!(
            plan_application_terminate(LifecyclePhase::Exited, true),
            WaitLater
        );

        // 守卫取消后尚未回复旧请求：只能先 NO 再重新准入。
        assert_eq!(
            plan_application_terminate(LifecyclePhase::Normal, true),
            RetryAfterCancellingPrevious
        );
        assert_eq!(
            plan_application_terminate(LifecyclePhase::ClosePrompt, true),
            RetryAfterCancellingPrevious
        );

        // 重复 Cmd+Q：收尾中/待确认中不绕过守卫、不登记第二次回复。
        assert_eq!(
            plan_application_terminate(LifecyclePhase::GuardPending, true),
            WaitLater
        );
        assert_eq!(
            plan_application_terminate(LifecyclePhase::Finalizing, true),
            WaitLater
        );
        assert_eq!(terminate_reply_code(true), 1);
        assert_eq!(terminate_reply_code(false), 0);
    }

    #[test]
    fn exit_admission_waits_for_finalization_or_ui_but_cancels_guard_without_ui() {
        use NativeTerminationPlan::*;
        let guard = ExitAdmission::GuardPending {
            guard_id: "g-guard".to_string(),
            created: true,
        };
        assert_eq!(
            plan_after_exit_admission(
                LifecyclePhase::Normal,
                false,
                ExitAdmission::Finalizing,
                false
            ),
            WaitLater
        );
        assert_eq!(
            plan_after_exit_admission(LifecyclePhase::GuardPending, false, guard.clone(), false),
            WaitLater
        );
        assert_eq!(
            plan_after_exit_admission(LifecyclePhase::GuardPending, false, guard.clone(), true),
            ReplyCancel
        );
        // 只有旧请求仍 pending 且上一阶段可重新准入时才走先 NO 再重试。
        assert_eq!(
            plan_after_exit_admission(
                LifecyclePhase::Normal,
                true,
                ExitAdmission::Finalizing,
                false
            ),
            RetryAfterCancellingPrevious
        );
        assert_eq!(
            plan_after_exit_admission(LifecyclePhase::GuardPending, true, guard, true),
            ReplyCancel
        );
    }

    #[test]
    fn tray_is_present_only_for_policy_hidden_main_window_in_normal_phase() {
        use LifecyclePhase::*;
        let phases = [Normal, ClosePrompt, GuardPending, Finalizing, Exited];
        for visibility in [
            WindowVisibility::Visible,
            WindowVisibility::HiddenToTray,
            WindowVisibility::Unavailable,
        ] {
            for phase in phases {
                assert_eq!(
                    tray_should_be_present(visibility, phase),
                    visibility == WindowVisibility::HiddenToTray && phase == Normal,
                    "visibility={visibility:?}, phase={phase:?}"
                );
            }
        }
        assert!(tray_should_be_present(
            WindowVisibility::HiddenToTray,
            Normal
        ));
        assert!(!tray_should_be_present(WindowVisibility::Visible, Normal));
        assert!(!tray_should_be_present(
            WindowVisibility::HiddenToTray,
            GuardPending
        ));
    }

    #[test]
    fn tray_menu_has_exact_three_labels_in_order_and_unique_ids() {
        let labels: Vec<_> = TRAY_MENU_ITEMS.iter().map(|(_, label, _)| *label).collect();
        assert_eq!(labels, ["显示启动器", "打开 Web UI", "退出"]);
        let actions: Vec<_> = TRAY_MENU_ITEMS
            .iter()
            .map(|(_, _, action)| *action)
            .collect();
        assert_eq!(
            actions,
            [
                TrayAction::ShowLauncher,
                TrayAction::OpenWebUi,
                TrayAction::Quit
            ]
        );
        for (index, (id, _, action)) in TRAY_MENU_ITEMS.iter().enumerate() {
            assert!(!id.is_empty());
            assert_eq!(tray_action_for_menu_id(id), Some(*action));
            assert!(
                TRAY_MENU_ITEMS
                    .iter()
                    .skip(index + 1)
                    .all(|(other, _, _)| other != id)
            );
        }
        assert_eq!(tray_action_for_menu_id("not-a-tray-menu-id"), None);
    }

    #[test]
    fn tray_web_ui_open_mode_matches_api_window_mode_and_gui_gate() {
        use TrayWebUiOpenMode::*;
        assert_eq!(tray_web_ui_open_mode("app", true), Embedded);
        assert_eq!(tray_web_ui_open_mode("app", false), External);
        assert_eq!(tray_web_ui_open_mode("browser", true), External);
        assert_eq!(tray_web_ui_open_mode("webview", true), External);
        assert_eq!(tray_web_ui_open_mode("", true), External);
    }
}
