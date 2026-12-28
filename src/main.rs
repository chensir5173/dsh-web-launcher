//! dsh-web-launcher 可执行入口。

fn main() {
    // 内部监督者角色：任何窗口/托盘/运行时/CLI 逻辑之前识别；不进入公开帮助。
    if let Some(code) = dsh_web_launcher::update::supervisor::run_from_env() {
        std::process::exit(code);
    }
    // macOS 正常用户启动：在创建 Tokio 线程之前读取一次交互式 zsh 的导出环境，再为 GUI 补齐 PATH。
    // 内部监督者/受监看子进程由 startup_env 检测并跳过，不重复执行 zsh。
    #[cfg(target_os = "macos")]
    dsh_web_launcher::macos::load_zsh_environment_for_startup();
    #[cfg(target_os = "macos")]
    dsh_web_launcher::macos::augment_path_for_gui();

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("failed to build Tokio runtime");
    let code = runtime.block_on(dsh_web_launcher::cli::main_entry());
    std::process::exit(code);
}
