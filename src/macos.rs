//! macOS 原生窗口宿主：tao 事件循环 + wry（WKWebView）+ muda 菜单。
//!
//! 启动器主线程运行 tao 事件循环；窗口创建与退出请求经 `EventLoopProxy` 投递到主线程，
//! 因此 `/api/open` 的 `open_webview_window`（在阻塞线程池里调用 `webview::open_window`）
//! 不需要在调用线程创建窗口。
//!
//! 仅在 macOS 编译；Windows 走 `webview.rs` 自带的 WebView2 宿主，其它平台是 stub。

use std::sync::{Mutex, OnceLock};

use muda::{Menu, PredefinedMenuItem, Submenu};
use tao::dpi::{LogicalSize, PhysicalPosition};
use tao::event::{Event, WindowEvent};
use tao::event_loop::{
    ControlFlow, EventLoop, EventLoopBuilder, EventLoopProxy, EventLoopWindowTarget,
};
use tao::platform::macos::WindowBuilderExtMacOS;
use tao::platform::run_return::EventLoopExtRunReturn;
use tao::window::{Window, WindowBuilder, WindowId};
use wry::{WebView, WebViewBuilder};

/// 投递到 macOS 主线程事件循环的指令。
#[derive(Debug)]
pub enum WindowCommand {
    Open { url: String, title: String },
    Quit,
}

static PROXY: OnceLock<Mutex<Option<EventLoopProxy<WindowCommand>>>> = OnceLock::new();

fn proxy_slot() -> &'static Mutex<Option<EventLoopProxy<WindowCommand>>> {
    PROXY.get_or_init(|| Mutex::new(None))
}

/// 从任意线程请求在主线程的 macOS 事件循环里打开一个原生窗口。
/// 供 `webview::open_window` 的 macOS 分支调用。
pub fn open_window(url: &str, title: &str) -> Result<(), String> {
    let guard = proxy_slot().lock().unwrap_or_else(|e| e.into_inner());
    let Some(proxy) = guard.as_ref() else {
        return Err("macOS 事件循环尚未启动，无法打开窗口".to_string());
    };
    proxy
        .send_event(WindowCommand::Open {
            url: url.to_string(),
            title: title.to_string(),
        })
        .map_err(|_| "macOS 事件循环已退出，无法打开窗口".to_string())
}

/// 一个窗口及其 WKWebView。字段顺序保证先释放 WebView，再释放 Window。
struct WindowState {
    /// 只用于保活 WebView（drop 窗口前先释放它），不会被直接读取。
    _webview: WebView,
    window: Window,
    id: WindowId,
}

impl WindowState {
    fn new(
        event_loop: &EventLoopWindowTarget<WindowCommand>,
        url: &str,
        title: &str,
    ) -> Result<Self, String> {
        let window = WindowBuilder::new()
            .with_title(title)
            .with_inner_size(LogicalSize::new(1120.0, 760.0))
            .with_min_inner_size(LogicalSize::new(480.0, 360.0))
            .with_automatic_window_tabbing(false)
            .build(event_loop)
            .map_err(|e| format!("创建窗口失败：{}", e))?;
        let id = window.id();
        let webview = WebViewBuilder::new()
            .with_url(url)
            .build(&window)
            .map_err(|e| format!("创建 WKWebView 失败：{}", e))?;
        center_window(&window);
        Ok(Self {
            _webview: webview,
            window,
            id,
        })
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

/// 运行 macOS 主线程事件循环，直到最后一个窗口关闭 / Ctrl+C / 收到 Quit 指令。
/// 返回退出原因，供 `cmd_serve` 的日志使用。
///
/// `emergency_cleanup` 只在非计划内退出（例如 Cmd+Q 触发 `applicationWillTerminate`，
/// 事件循环不会返回）时同步调用，用来尽力终止 dsh 子进程。
pub fn run(
    launcher_url: &str,
    open_initial: bool,
    emergency_cleanup: impl FnOnce() + 'static,
) -> Result<&'static str, String> {
    let mut event_loop: EventLoop<WindowCommand> = EventLoopBuilder::with_user_event().build();
    *proxy_slot().lock().unwrap_or_else(|e| e.into_inner()) = Some(event_loop.create_proxy());

    let mut windows: Vec<WindowState> = Vec::new();
    let exit_reason = std::cell::Cell::new("所有窗口已关闭");
    let exit_reason_view = &exit_reason;
    let mut planned_exit = false;
    let mut cleanup: Option<Box<dyn FnOnce()>> = Some(Box::new(emergency_cleanup));
    let launcher_url = launcher_url.to_string();
    let window_title = crate::window_title();

    if open_initial {
        match WindowState::new(&event_loop, &launcher_url, &window_title) {
            Ok(w) => windows.push(w),
            Err(e) => {
                *proxy_slot().lock().unwrap_or_else(|e| e.into_inner()) = None;
                return Err(e);
            }
        }
    }

    let menu = build_menu();
    menu.init_for_nsapp();

    // Ctrl+C：在 tokio 线程里等待信号，再把 Quit 投递回主线程事件循环。
    {
        let proxy = event_loop.create_proxy();
        tokio::spawn(async move {
            if tokio::signal::ctrl_c().await.is_ok() {
                let _ = proxy.send_event(WindowCommand::Quit);
            }
        });
    }

    event_loop.run_return(move |event, event_loop, control_flow| {
        *control_flow = ControlFlow::Wait;

        match event {
            Event::UserEvent(WindowCommand::Open { url, title }) => {
                match WindowState::new(event_loop, &url, &title) {
                    Ok(w) => windows.push(w),
                    Err(e) => {
                        eprintln!("打开窗口失败：{}", e);
                        crate::webview::emit_log("system", format!("打开窗口失败：{}", e));
                    }
                }
            }
            Event::UserEvent(WindowCommand::Quit) => {
                exit_reason_view.set("收到退出信号");
                planned_exit = true;
                *control_flow = ControlFlow::ExitWithCode(0);
            }
            Event::WindowEvent {
                window_id,
                event: WindowEvent::CloseRequested,
                ..
            } => {
                windows.retain(|w| w.id != window_id);
                if windows.is_empty() {
                    exit_reason_view.set("所有窗口已关闭");
                    planned_exit = true;
                    *control_flow = ControlFlow::ExitWithCode(0);
                }
            }
            Event::WindowEvent {
                window_id,
                event: WindowEvent::Destroyed,
                ..
            } => {
                windows.retain(|w| w.id != window_id);
            }
            Event::Reopen { .. } => {
                if windows.is_empty() {
                    match WindowState::new(event_loop, &launcher_url, &window_title) {
                        Ok(w) => windows.push(w),
                        Err(e) => {
                            eprintln!("打开启动器窗口失败：{}", e);
                        }
                    }
                } else if let Some(w) = windows.first() {
                    w.window.set_minimized(false);
                    w.window.set_visible(true);
                    w.window.set_focus();
                }
            }
            Event::LoopDestroyed => {
                // 计划内退出由 cmd_serve 正常 stop_process 收尾；
                // 走到这里且不是计划内退出，说明是 Cmd+Q / 系统终止：同步发送 SIGTERM。
                if !planned_exit {
                    if let Some(cleanup) = cleanup.take() {
                        cleanup();
                    }
                }
            }
            _ => {}
        }
    });

    *proxy_slot().lock().unwrap_or_else(|e| e.into_inner()) = None;
    drop(menu);
    Ok(exit_reason_view.get())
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
    use super::node_version_key;

    #[test]
    fn node_versions_compare_numerically() {
        assert!(node_version_key("v26.5.1") > node_version_key("v24.9.0"));
        assert!(node_version_key("v24.9.0") > node_version_key("v9.11.0"));
        assert_eq!(node_version_key("v22"), (22, 0, 0));
    }
}
