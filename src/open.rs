//! 打开 DSH Web URL：Edge/Chrome --app 独立窗口，失败回退系统默认浏览器。

#[cfg(windows)]
use crate::args::CREATE_NO_WINDOW;
use crate::config::window_profile_dir;
use serde::{Deserialize, Serialize};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::path::{Path, PathBuf};
use std::process::Stdio;

/// POST /api/open 返回结构。
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct OpenResult {
    pub ok: bool,
    pub mode: String,
    pub url: String,
}

/// 枚举本机 Edge / Chrome 可执行文件（Program Files / Program Files (x86) / LocalAppData）。
pub fn find_browser() -> Option<PathBuf> {
    let mut candidates: Vec<PathBuf> = Vec::new();
    #[cfg(windows)]
    {
        let bases: Vec<PathBuf> = ["ProgramFiles", "ProgramFiles(x86)", "LocalAppData"]
            .iter()
            .filter_map(std::env::var_os)
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .collect();
        let relatives = [
            "Microsoft\\Edge\\Application\\msedge.exe",
            "Google\\Chrome\\Application\\chrome.exe",
        ];
        // 优先 Edge，其次 Chrome；每个品牌按 Program Files → Program Files (x86) → LocalAppData 顺序
        for rel in relatives {
            for base in &bases {
                let p = base.join(rel);
                if p.is_file() && !candidates.contains(&p) {
                    candidates.push(p);
                }
            }
        }
    }
    #[cfg(not(windows))]
    {
        for p in [
            "/usr/bin/microsoft-edge",
            "/usr/bin/google-chrome",
            "/usr/bin/chromium",
            "/usr/bin/chromium-browser",
            "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
            "/Applications/Microsoft Edge.app/Contents/MacOS/Microsoft Edge",
        ] {
            let pb = PathBuf::from(p);
            if pb.is_file() {
                candidates.push(pb);
            }
        }
    }
    candidates.into_iter().next()
}

/// 构造 Edge/Chrome --app 模式参数。
pub fn app_launch_args(url: &str, profile_dir: &str) -> Vec<String> {
    vec![
        format!("--app={}", url),
        format!("--user-data-dir={}", profile_dir),
        "--no-first-run".to_string(),
        "--no-default-browser-check".to_string(),
    ]
}

/// 执行打开；mode: app（Edge/Chrome --app，失败回退）| browser（默认浏览器）。
pub fn open_url(url: &str, window_mode: &str) -> OpenResult {
    if window_mode == "app"
        && let Some(exe) = find_browser()
    {
        let profile = window_profile_dir();
        let _ = std::fs::create_dir_all(&profile);
        let args = app_launch_args(url, &profile.to_string_lossy());
        let mut cmd = std::process::Command::new(&exe);
        cmd.args(&args);
        cmd.stdin(Stdio::null());
        cmd.stdout(Stdio::null());
        cmd.stderr(Stdio::null());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
        if cmd.spawn().is_ok() {
            return OpenResult {
                ok: true,
                mode: "app".to_string(),
                url: url.to_string(),
            };
        }
    }
    match open_default_browser(url) {
        Ok(()) => OpenResult {
            ok: true,
            mode: "browser".to_string(),
            url: url.to_string(),
        },
        Err(_) => OpenResult {
            ok: false,
            mode: "none".to_string(),
            url: url.to_string(),
        },
    }
}

/// 发布说明里的外链只允许走公网 HTTP(S) 目标。上限避免把任意大文本交给系统浏览器。
pub const MAX_EXTERNAL_URL_BYTES: usize = 2048;

/// 可注入的外部链接打开器。生产环境交给系统默认浏览器；测试注入假实现，绝不真的弹窗。
pub trait ExternalLinkOpener: Send + Sync {
    fn open_external(&self, url: &str) -> Result<(), String>;
}

/// 生产实现：始终交给系统默认浏览器，不采用启动器内嵌 WebView 或 --app 窗口。
pub struct SystemExternalLinkOpener;

impl ExternalLinkOpener for SystemExternalLinkOpener {
    fn open_external(&self, url: &str) -> Result<(), String> {
        // 再次校验，防止直接调用 trait 的实现绕过 handler 的边界。
        let normalized = validate_external_url(url)?;
        open_default_browser(&normalized)
    }
}

/// 校验并返回规范化后的公网 HTTP(S) URL。发布说明/markdown 的链接目标必须在服务端再次过此门，
/// 不信任前端或远端文字里的地址：只允许 http/https，拒绝凭据、回环、私网、链路本地和保留地址。
pub fn validate_external_url(raw: &str) -> Result<String, String> {
    if raw.is_empty() {
        return Err("外部链接不能为空".to_string());
    }
    if raw.len() > MAX_EXTERNAL_URL_BYTES {
        return Err("外部链接过长".to_string());
    }
    if raw.chars().any(|c| c.is_control() || c.is_whitespace()) || raw.contains('\\') {
        return Err("外部链接包含不允许的字符".to_string());
    }
    let parsed = reqwest::Url::parse(raw).map_err(|_| "外部链接格式无效".to_string())?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err("外部链接仅支持 HTTP(S)".to_string());
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("外部链接不能包含凭据".to_string());
    }
    let host = parsed
        .host_str()
        .ok_or_else(|| "外部链接缺少主机".to_string())?;
    if !is_public_external_host(host) {
        return Err("外部链接不能指向本机、私网或保留地址".to_string());
    }
    Ok(parsed.as_str().to_string())
}

/// 供 API handler 使用：先校验，再把规范化 URL 交给打开器。
pub fn open_external_link(opener: &dyn ExternalLinkOpener, raw: &str) -> Result<(), String> {
    let normalized = validate_external_url(raw)?;
    opener.open_external(&normalized)
}

/// 用户下载目录定位器：交付（不可写或非受管安装）把已校验包放到系统 Downloads 下专用子目录。
/// 生产环境读取当前用户的系统目录；测试注入固定临时目录，绝不写真实用户的 Downloads。
pub trait DownloadsLocator: Send + Sync {
    fn downloads_dir(&self) -> Result<PathBuf, String>;
}

/// 生产实现：按平台返回当前用户的系统下载目录，只读环境变量，不创建或写入任何目录。
pub struct SystemDownloadsLocator;

impl DownloadsLocator for SystemDownloadsLocator {
    fn downloads_dir(&self) -> Result<PathBuf, String> {
        default_downloads_dir()
    }
}

/// 由用户主目录推导系统下载目录（纯函数，不访问文件系统；便于测试与 Windows/Linux 兼容）。
pub fn downloads_dir_for_home(home: &Path) -> PathBuf {
    home.join("Downloads")
}

/// 当前用户的系统下载目录：macOS 为 `$HOME/Downloads`，Linux 优先 `XDG_DOWNLOAD_DIR`，
/// Windows 为 `%USERPROFILE%\Downloads`（退避 `%HOMEDRIVE%%HOMEPATH%`）。
pub fn default_downloads_dir() -> Result<PathBuf, String> {
    #[cfg(target_os = "windows")]
    {
        if let Ok(profile) = std::env::var("USERPROFILE")
            && !profile.trim().is_empty()
        {
            return Ok(downloads_dir_for_home(Path::new(&profile)));
        }
        if let (Ok(drive), Ok(path)) = (std::env::var("HOMEDRIVE"), std::env::var("HOMEPATH"))
            && !drive.trim().is_empty()
            && !path.trim().is_empty()
        {
            return Ok(downloads_dir_for_home(Path::new(&format!("{drive}{path}"))));
        }
        Err("无法定位用户下载目录：缺少 USERPROFILE 或 HOMEDRIVE/HOMEPATH".to_string())
    }
    #[cfg(not(target_os = "windows"))]
    {
        if cfg!(target_os = "linux") {
            if let Ok(xdg) = std::env::var("XDG_DOWNLOAD_DIR") {
                let trimmed = xdg.trim();
                if !trimmed.is_empty() && Path::new(trimmed).is_absolute() {
                    return Ok(PathBuf::from(trimmed));
                }
            }
        }
        match std::env::var("HOME") {
            Ok(home) if !home.trim().is_empty() => Ok(downloads_dir_for_home(Path::new(&home))),
            _ => Err("无法定位用户下载目录：缺少 HOME".to_string()),
        }
    }
}

/// 可注入的系统文件管理器打开器。测试注入假实现，绝不真的打开窗口或弹窗。
pub trait OpenFolder: Send + Sync {
    /// 在系统文件管理器中打开 `folder`，并在支持时选中 `highlight`（已交付的安装包路径）。
    fn open_folder(&self, folder: &Path, highlight: &Path) -> Result<(), String>;
}

/// 生产实现：macOS `open -R <package>` 在 Finder 中显现交付包；Linux `xdg-open <folder>`；
/// Windows `explorer <folder>`。只 spawn，不等待窗口。
pub struct SystemOpenFolder;

impl OpenFolder for SystemOpenFolder {
    fn open_folder(&self, folder: &Path, highlight: &Path) -> Result<(), String> {
        #[cfg(target_os = "windows")]
        {
            let _ = highlight;
            let mut cmd = std::process::Command::new("explorer");
            cmd.arg(folder);
            cmd.stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            cmd.spawn()
                .map(|_| ())
                .map_err(|e| format!("无法调用系统文件管理器：{e}"))
        }
        #[cfg(target_os = "macos")]
        {
            let mut cmd = std::process::Command::new("open");
            if highlight.exists() {
                cmd.arg("-R").arg(highlight);
            } else {
                cmd.arg(folder);
            }
            cmd.stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            cmd.spawn()
                .map(|_| ())
                .map_err(|e| format!("无法在 Finder 中显示下载文件夹：{e}"))
        }
        #[cfg(all(unix, not(target_os = "macos")))]
        {
            let _ = highlight;
            let mut cmd = std::process::Command::new("xdg-open");
            cmd.arg(folder);
            cmd.stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            cmd.spawn()
                .map(|_| ())
                .map_err(|e| format!("无法调用系统文件管理器：{e}"))
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = (folder, highlight);
            Err("当前平台不支持打开系统文件管理器".to_string())
        }
    }
}

/// 使用生产实现显现交付位置；供上层非测试代码调用，测试请注入假 `OpenFolder`。
pub fn reveal_in_file_manager(folder: &Path, highlight: &Path) -> Result<(), String> {
    SystemOpenFolder.open_folder(folder, highlight)
}

fn is_public_external_host(host: &str) -> bool {
    if let Some(inner) = host.strip_prefix('[').and_then(|h| h.strip_suffix(']')) {
        return inner
            .parse::<Ipv6Addr>()
            .map(is_public_ipv6)
            .unwrap_or(false);
    }
    if let Ok(ip) = host.parse::<Ipv4Addr>() {
        return is_public_ipv4(ip);
    }
    // 尾随点等价于没有尾随点的主机名；url crate 可能保留它，这里统一处理。
    let host = host.trim_end_matches('.');
    if host.is_empty() || host.len() > 253 || !host.is_ascii() {
        return false;
    }
    if let Ok(ip) = host.parse::<IpAddr>() {
        return match ip {
            IpAddr::V4(ip) => is_public_ipv4(ip),
            IpAddr::V6(ip) => is_public_ipv6(ip),
        };
    }
    // 单标签域名（含 localhost）无法是公网站点；只允许至少两个非空标签。
    let labels: Vec<&str> = host.split('.').collect();
    if labels.len() < 2
        || labels.iter().any(|label| {
            label.is_empty()
                || label.len() > 63
                || label.starts_with('-')
                || label.ends_with('-')
                || !label
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
    {
        return false;
    }
    let lower = host.to_ascii_lowercase();
    const INTERNAL_SUFFIXES: &[&str] = &[
        "localhost",
        ".localhost",
        ".local",
        ".localdomain",
        ".internal",
        ".lan",
        ".home",
        ".home.arpa",
        ".arpa",
    ];
    !INTERNAL_SUFFIXES.iter().any(|suffix| {
        if suffix.starts_with('.') {
            lower.ends_with(*suffix)
        } else {
            lower == *suffix
        }
    })
}

fn is_public_ipv4(ip: Ipv4Addr) -> bool {
    let [a, b, c, _] = ip.octets();
    if a == 0 || a == 10 || a == 127 || a >= 224 {
        return false;
    }
    if (a == 100 && (64..=127).contains(&b))
        || (a == 169 && b == 254)
        || (a == 172 && (16..=31).contains(&b))
        || (a == 192 && b == 168)
        // 192.0.0.0/24 IETF protocol assignments、192.0.2.0/24 TEST-NET-1、
        // 198.18.0.0/15 benchmarks、198.51.100.0/24 TEST-NET-2、203.0.113.0/24 TEST-NET-3
        || (a == 192 && b == 0 && (c == 0 || c == 2))
        || (a == 198 && (b == 18 || b == 19))
        || (a == 198 && b == 51 && c == 100)
        || (a == 203 && b == 0 && c == 113)
        // 192.88.99.0/24 (deprecated 6to4 relay anycast)
        || (a == 192 && b == 88 && c == 99)
    {
        return false;
    }
    true
}

fn ipv4_embedded(high: u16, low: u16) -> Ipv4Addr {
    Ipv4Addr::new((high >> 8) as u8, high as u8, (low >> 8) as u8, low as u8)
}

fn is_public_ipv6(ip: Ipv6Addr) -> bool {
    if ip.is_loopback() || ip.is_unspecified() || ip.is_multicast() {
        return false;
    }
    let s = ip.segments();
    if (s[0] & 0xfe00) == 0xfc00        // fc00::/7 unique-local
        || (s[0] & 0xffc0) == 0xfe80    // fe80::/10 link-local
        || (s[0] & 0xffc0) == 0xfec0    // fec0::/10 deprecated site-local
        || (s[0] == 0x2001 && s[1] == 0x0db8) // 2001:db8::/32 documentation
        || (s[0] == 0x2001 && s[1] <= 0x0003)
    // 2001::/32 Teredo / legacy special
    {
        return false;
    }
    // ::ffff:a.b.c.d（IPv4-mapped）和 ::a.b.c.d（IPv4-compatible）不能借壳访问私网。
    if s[..5] == [0, 0, 0, 0, 0] && (s[5] == 0xffff || s[5] == 0) {
        return s[5] == 0xffff && is_public_ipv4(ipv4_embedded(s[6], s[7]));
    }
    // 2002::/16 6to4 内嵌 IPv4 放在第二、三组。
    if s[0] == 0x2002 {
        return is_public_ipv4(ipv4_embedded(s[1], s[2]));
    }
    // 64:ff9b::/96 NAT64；若内嵌的是私网 IPv4 也拒绝。
    if s[0] == 0x0064 && s[1] == 0xff9b && s[2..6] == [0, 0, 0, 0] {
        return is_public_ipv4(ipv4_embedded(s[6], s[7]));
    }
    true
}

#[cfg(windows)]
fn open_default_browser(url: &str) -> Result<(), String> {
    use windows_sys::Win32::UI::Shell::ShellExecuteW;
    use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

    // 直接用 ShellExecuteW 交给 shell 打开 URL，避免 cmd start 经 Rust 标准参数转义后
    // 被 cmd.exe 按反斜杠误解析（曾触发「Windows 找不到 \\ 文件」错误框）。
    let to_wide = |s: &str| -> Vec<u16> { s.encode_utf16().chain(std::iter::once(0)).collect() };
    let operation = to_wide("open");
    let file = to_wide(url);
    let result = unsafe {
        ShellExecuteW(
            std::ptr::null_mut(),
            operation.as_ptr(),
            file.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            SW_SHOWNORMAL,
        )
    };
    if (result as isize) > 32 {
        Ok(())
    } else {
        Err(format!(
            "无法调用系统默认浏览器：ShellExecuteW 返回 {}",
            result as isize
        ))
    }
}

#[cfg(not(windows))]
fn open_default_browser(url: &str) -> Result<(), String> {
    let program = if cfg!(target_os = "macos") {
        "open"
    } else {
        "xdg-open"
    };
    let mut cmd = std::process::Command::new(program);
    cmd.arg(url);
    cmd.stdin(Stdio::null());
    cmd.stdout(Stdio::null());
    cmd.stderr(Stdio::null());
    cmd.spawn()
        .map(|_| ())
        .map_err(|e| format!("无法调用系统默认浏览器：{}", e))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn app_args_include_app_url_and_isolated_profile() {
        let args = app_launch_args(
            "http://127.0.0.1:54321/?token=abc",
            "C:\\Users\\x\\AppData\\Roaming\\dsh-web-launcher\\window-profile",
        );
        assert_eq!(args[0], "--app=http://127.0.0.1:54321/?token=abc");
        assert!(args[1].starts_with("--user-data-dir="));
        assert!(args[1].ends_with("window-profile"));
    }

    #[test]
    fn browser_candidates_are_absolute_or_empty() {
        if let Some(p) = find_browser() {
            assert!(p.is_absolute(), "{}", p.display());
            assert!(p.exists());
        }
    }
}
