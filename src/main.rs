//! dsh-web-launcher 可执行入口。

#[tokio::main]
async fn main() {
    let code = dsh_web_launcher::cli::main_entry().await;
    std::process::exit(code);
}
