//! dsh-web-launcher 核心库：配置、参数、日志、进程、升级、打开窗口、HTTP API 与 CLI。

/// 桌面窗口标题：产品名后跟当前启动器版本，与网页标题栏显示保持一致。
pub fn window_title() -> String {
    format!("DSH Web Launcher v{}", env!("CARGO_PKG_VERSION"))
}

pub mod api;
pub mod args;
pub mod cli;
pub mod config;
pub mod hosttoken;
pub mod http_client;
pub mod lifecycle;
pub mod logbuf;
#[cfg(target_os = "macos")]
pub mod macos;
pub mod netinfo;
pub mod open;
pub mod operations;
pub mod plugins;
pub mod process;
pub mod retention;
pub mod runlog;
pub mod runner;
mod startup_env;
pub mod timefmt;
pub mod update;
pub mod upgrade;
pub mod webview;
#[cfg(windows)]
pub mod wintree;
