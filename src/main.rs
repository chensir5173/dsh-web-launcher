//! dsh-web-launcher 可执行入口。

fn main() {
    // .app 从 Finder 启动时不会读取 shell 的 PATH：在 Tokio 运行时创建线程之前补齐。
    #[cfg(target_os = "macos")]
    dsh_web_launcher::macos::augment_path_for_gui();

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("failed to build Tokio runtime");
    let code = runtime.block_on(dsh_web_launcher::cli::main_entry());
    std::process::exit(code);
}
