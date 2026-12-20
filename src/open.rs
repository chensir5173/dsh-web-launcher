//! 打开 DSH Web URL：Edge/Chrome --app 独立窗口，失败回退系统默认浏览器。

use crate::args::CREATE_NO_WINDOW;
use crate::config::window_profile_dir;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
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
            .filter_map(|k| std::env::var_os(k))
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
    if window_mode == "app" {
        if let Some(exe) = find_browser() {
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
