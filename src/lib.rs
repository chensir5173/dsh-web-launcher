//! dsh-web-launcher 核心库：配置、参数、日志、进程、升级、打开窗口、HTTP API 与 CLI。

pub mod api;
pub mod args;
pub mod cli;
pub mod config;
pub mod http_client;
pub mod logbuf;
pub mod netinfo;
pub mod open;
pub mod plugins;
pub mod process;
pub mod runner;
pub mod timefmt;
pub mod upgrade;
pub mod webview;
