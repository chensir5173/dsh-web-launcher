//! 受管安装布局识别与可切换目标路径。
//!
//! 本模块校验发行 zip 内属于当前平台的受管启动器标准布局、受管安装标识（`launcher-install.json`）
//! 的版本/平台/架构/入口一致性、macOS `Info.plist` 版本（若可解析）以及 macOS ad-hoc 签名的自洽性。
//!
//! 范围与信任边界：
//! - 本模块不负责下载大小/清单 SHA-256；调用方必须传入已按清单摘要校验过的本地包路径。
//! - 校验只针对受管包结构与元数据，不执行包内任何程序、不写安装树；解包由 `archive` 模块在指定空目录完成。
//! - macOS 的 codesign 校验只证明现有 ad-hoc 签名结构自洽，**不宣称来源身份可信**；
//!   Windows 包未签名可接受，完整性来自上层已验证的清单摘要。
//! - Windows 可执行文件（PE）版本/架构布局属于后续发布/CR-35 真机校验范围，本模块不解析 PE。
//! - 平台默认取 `release::host_platform()`；测试/后续任务可显式传入平台参数来校验其他平台包。

use crate::update::archive::{ArchiveEntry, ArchiveEntryKind};
use crate::update::delivery::{
    arch_for_platform, marker_rel_path_for_platform, InstallExpectation, MACOS_APP_BUNDLE_NAME,
    MACOS_INFO_PLIST, WINDOWS_INSTALL_MARKER_REL_PATH, WINDOWS_README_FILE,
};
use crate::update::release;
use std::path::Path;
use std::process::Command;

/// Windows 发行包根入口（相对安装根）。
pub const WINDOWS_ENTRYPOINT_ARCHIVE_PATH: &str = "dsh-web-launcher.exe";
/// Windows 发行包根 README。
pub const WINDOWS_README_ARCHIVE_PATH: &str = WINDOWS_README_FILE;
/// Windows 受管安装标识（相对安装根、也相对 zip 根）。
pub const WINDOWS_MARKER_ARCHIVE_PATH: &str = WINDOWS_INSTALL_MARKER_REL_PATH;
/// macOS 应用包在 zip 根的目录名（规范化为不带结尾 `/`）。
pub const MACOS_APP_BUNDLE_DIR_ENTRY: &str = MACOS_APP_BUNDLE_NAME;
/// macOS 发行包顶层 README（位于 zip 根，不在 `.app` 内）。
pub const MACOS_README_PATH: &str = WINDOWS_README_FILE;
/// macOS 入口在 zip 内的完整路径。
pub const MACOS_ENTRYPOINT_ARCHIVE_PATH: &str =
    "DSH Web Launcher.app/Contents/MacOS/dsh-web-launcher";
/// macOS `Info.plist` 在 zip 内的完整路径。
pub const MACOS_INFO_PLIST_ARCHIVE_PATH: &str = "DSH Web Launcher.app/Contents/Info.plist";
/// macOS `PkgInfo` 在 zip 内的完整路径。
pub const MACOS_PKGINFO_ARCHIVE_PATH: &str = "DSH Web Launcher.app/Contents/PkgInfo";
/// macOS 资源图标在 zip 内的完整路径。
pub const MACOS_APPICON_ARCHIVE_PATH: &str =
    "DSH Web Launcher.app/Contents/Resources/AppIcon.icns";
/// macOS 受管安装标识在 zip 内的完整路径（与 delivery CR-17 对齐：位于 `Contents/Resources`）。
pub const MACOS_MARKER_ARCHIVE_PATH: &str =
    "DSH Web Launcher.app/Contents/Resources/launcher-install.json";
/// macOS `_CodeSignature` 目录在 zip 内的路径（可选目录条目）。
pub const MACOS_CODE_SIGNATURE_DIR_ARCHIVE_PATH: &str =
    "DSH Web Launcher.app/Contents/_CodeSignature";
/// macOS `_CodeSignature/CodeResources` 在 zip 内的路径（可选条目）。
pub const MACOS_CODE_RESOURCES_ARCHIVE_PATH: &str =
    "DSH Web Launcher.app/Contents/_CodeSignature/CodeResources";
/// macOS `codesign` 生成的标准 `_CodeSignature` 辅助文件（ad-hoc 签名同样会生成）。
pub const MACOS_CODE_DIRECTORY_ARCHIVE_PATH: &str =
    "DSH Web Launcher.app/Contents/_CodeSignature/CodeDirectory";
pub const MACOS_CODE_REQUIREMENTS_ARCHIVE_PATH: &str =
    "DSH Web Launcher.app/Contents/_CodeSignature/CodeRequirements";
pub const MACOS_CODE_REQUIREMENTS_1_ARCHIVE_PATH: &str =
    "DSH Web Launcher.app/Contents/_CodeSignature/CodeRequirements-1";
pub const MACOS_CODE_SIGNATURE_ARCHIVE_PATH: &str =
    "DSH Web Launcher.app/Contents/_CodeSignature/CodeSignature";
/// macOS `Info.plist` 大小上限。
pub const MAX_INFO_PLIST_BYTES: u64 = 256 * 1024;
/// 内部符号链接目标文本的大小上限。
pub const MAX_SYMLINK_TARGET_BYTES: u64 = 4096;

/// Windows 包允许的普通文件条目（规范化为不带结尾 `/` 的路径）。
pub const WINDOWS_ALLOWED_FILES: [&str; 3] = [
    WINDOWS_ENTRYPOINT_ARCHIVE_PATH,
    WINDOWS_README_ARCHIVE_PATH,
    WINDOWS_MARKER_ARCHIVE_PATH,
];
/// Windows 包允许的目录条目（标准布局根不含目录条目）。
pub const WINDOWS_ALLOWED_DIRS: [&str; 0] = [];
/// Windows 包必需文件条目。
pub const WINDOWS_REQUIRED_FILES: [&str; 3] = WINDOWS_ALLOWED_FILES;
/// macOS 包允许的普通文件条目。
pub const MACOS_ALLOWED_FILES: [&str; 11] = [
    MACOS_ENTRYPOINT_ARCHIVE_PATH,
    MACOS_INFO_PLIST_ARCHIVE_PATH,
    MACOS_PKGINFO_ARCHIVE_PATH,
    MACOS_APPICON_ARCHIVE_PATH,
    MACOS_MARKER_ARCHIVE_PATH,
    MACOS_CODE_RESOURCES_ARCHIVE_PATH,
    MACOS_CODE_DIRECTORY_ARCHIVE_PATH,
    MACOS_CODE_REQUIREMENTS_ARCHIVE_PATH,
    MACOS_CODE_REQUIREMENTS_1_ARCHIVE_PATH,
    MACOS_CODE_SIGNATURE_ARCHIVE_PATH,
    MACOS_README_PATH,
];
/// macOS 包允许的目录条目（目录条目可以省略，由包内文件路径隐含）。
pub const MACOS_ALLOWED_DIRS: [&str; 5] = [
    MACOS_APP_BUNDLE_DIR_ENTRY,
    "DSH Web Launcher.app/Contents",
    "DSH Web Launcher.app/Contents/MacOS",
    "DSH Web Launcher.app/Contents/Resources",
    "DSH Web Launcher.app/Contents/_CodeSignature",
];
/// macOS 包必需文件条目。
pub const MACOS_REQUIRED_FILES: [&str; 6] = [
    MACOS_ENTRYPOINT_ARCHIVE_PATH,
    MACOS_INFO_PLIST_ARCHIVE_PATH,
    MACOS_PKGINFO_ARCHIVE_PATH,
    MACOS_APPICON_ARCHIVE_PATH,
    MACOS_MARKER_ARCHIVE_PATH,
    MACOS_README_PATH,
];
/// macOS 包必需目录条目（可由包内文件路径隐含）。
pub const MACOS_REQUIRED_DIRS: [&str; 1] = ["DSH Web Launcher.app/Contents/Resources"];

/// 支持的平台标识判定。
pub fn platform_supported(platform: &str) -> bool {
    matches!(platform, "windows-x64" | "macos-x64" | "macos-arm64")
}

/// 平台放行的普通文件条目集合。
pub fn allowed_files_for_platform(platform: &str) -> Option<&'static [&'static str]> {
    match platform {
        "windows-x64" => Some(&WINDOWS_ALLOWED_FILES),
        "macos-x64" | "macos-arm64" => Some(&MACOS_ALLOWED_FILES),
        _ => None,
    }
}

/// 平台放行的目录条目集合（仅显式声明的目录条目；隐含目录另行按必需/子路径判断）。
pub fn allowed_dirs_for_platform(platform: &str) -> Option<&'static [&'static str]> {
    match platform {
        "windows-x64" => Some(&WINDOWS_ALLOWED_DIRS),
        "macos-x64" | "macos-arm64" => Some(&MACOS_ALLOWED_DIRS),
        _ => None,
    }
}

/// 平台必需文件条目集合。
pub fn required_files_for_platform(platform: &str) -> Option<&'static [&'static str]> {
    match platform {
        "windows-x64" => Some(&WINDOWS_REQUIRED_FILES),
        "macos-x64" | "macos-arm64" => Some(&MACOS_REQUIRED_FILES),
        _ => None,
    }
}

/// 平台必需目录条目集合。
pub fn required_dirs_for_platform(platform: &str) -> Option<&'static [&'static str]> {
    match platform {
        "windows-x64" => Some(&WINDOWS_ALLOWED_DIRS),
        "macos-x64" | "macos-arm64" => Some(&MACOS_REQUIRED_DIRS),
        _ => None,
    }
}

/// 受管安装标识在发行 zip 内的完整路径。
pub fn marker_archive_path(platform: &str) -> Option<&'static str> {
    match platform {
        "windows-x64" => Some(WINDOWS_MARKER_ARCHIVE_PATH),
        "macos-x64" | "macos-arm64" => Some(MACOS_MARKER_ARCHIVE_PATH),
        _ => None,
    }
}

/// 入口在发行 zip 内的完整路径。
pub fn entrypoint_archive_path(platform: &str) -> Option<&'static str> {
    match platform {
        "windows-x64" => Some(WINDOWS_ENTRYPOINT_ARCHIVE_PATH),
        "macos-x64" | "macos-arm64" => Some(MACOS_ENTRYPOINT_ARCHIVE_PATH),
        _ => None,
    }
}

/// 顶层 README 在发行 zip 内的路径（两平台都在 zip 根）。
pub fn readme_archive_path(platform: &str) -> Option<&'static str> {
    match platform {
        "windows-x64" => Some(WINDOWS_README_ARCHIVE_PATH),
        "macos-x64" | "macos-arm64" => Some(MACOS_README_PATH),
        _ => None,
    }
}

/// macOS `.app` 目录的 zip 根名称；Windows 返回 None。
pub fn app_bundle_archive_dir(platform: &str) -> Option<&'static str> {
    match platform {
        "macos-x64" | "macos-arm64" => Some(MACOS_APP_BUNDLE_DIR_ENTRY),
        _ => None,
    }
}

/// 主机架构映射为发行包使用的 `x64` / `arm64`。
pub fn host_arch() -> Option<&'static str> {
    match std::env::consts::ARCH {
        "x86_64" => Some("x64"),
        "aarch64" => Some("arm64"),
        _ => None,
    }
}

/// 按显式平台与版本构造期望值；当平台等于当前主机平台时，额外核对主机架构与平台规范一致。
pub fn expectation_for_platform(
    platform: &str,
    version: &str,
) -> Result<InstallExpectation, String> {
    if !platform_supported(platform) {
        return Err(format!("不支持的更新平台标识：{platform}"));
    }
    if let Ok(host) = release::host_platform() {
        if host == platform {
            let host_arch = host_arch()
                .ok_or_else(|| format!("无法识别主机架构 {}", std::env::consts::ARCH))?;
            let expected_arch = arch_for_platform(platform)
                .ok_or_else(|| format!("不支持的更新平台标识：{platform}"))?;
            if expected_arch != host_arch {
                return Err(format!(
                    "主机架构 {host_arch} 与平台 {platform} 的规范架构 {expected_arch} 不一致"
                ));
            }
        }
    }
    InstallExpectation::for_platform(platform, version)
}

/// 当前主机平台与 Cargo 版本对应的期望值（主机架构经 `std::env::consts::ARCH` 映射核对）。
pub fn expectation_for_host(version: &str) -> Result<InstallExpectation, String> {
    let platform = release::host_platform()?;
    expectation_for_platform(platform, version)
}

/// 纯布局校验：顶层、白名单、必需要素、必需文件类型与符号链接限制。
///
/// 只依据已通过 archive 安全解析的条目元数据（路径已规范化、不含结尾 `/`）；
/// 不读取文件内容、不访问磁盘。
pub fn validate_packaged_entries(
    expectation: &InstallExpectation,
    entries: &[ArchiveEntry],
) -> Result<(), String> {
    expectation
        .validate()
        .map_err(|error| format!("安装期望无效：{error}"))?;
    let platform = expectation.platform.as_str();
    let allowed_files = allowed_files_for_platform(platform)
        .ok_or_else(|| format!("不支持的更新平台标识：{platform}"))?;
    let allowed_dirs = allowed_dirs_for_platform(platform)
        .ok_or_else(|| format!("不支持的更新平台标识：{platform}"))?;
    let required_files = required_files_for_platform(platform)
        .ok_or_else(|| format!("不支持的更新平台标识：{platform}"))?;
    let required_dirs = required_dirs_for_platform(platform)
        .ok_or_else(|| format!("不支持的更新平台标识：{platform}"))?;
    for entry in entries {
        let top = entry.path.split('/').next().unwrap_or("");
        match platform {
            "windows-x64" => {
                if !allowed_files.contains(&entry.path.as_str())
                    || entry.kind != ArchiveEntryKind::File
                {
                    return Err(format!(
                        "Windows 发行包含不允许的条目：{}",
                        entry.path
                    ));
                }
            }
            "macos-x64" | "macos-arm64" => {
                if top == MACOS_APP_BUNDLE_DIR_ENTRY {
                    if entry.path == MACOS_APP_BUNDLE_DIR_ENTRY
                        && entry.kind != ArchiveEntryKind::Directory
                    {
                        return Err(format!(
                            "意外顶层条目：{} 必须是目录",
                            entry.path
                        ));
                    }
                } else if entry.path == MACOS_README_PATH {
                    if entry.kind != ArchiveEntryKind::File {
                        return Err(format!(
                            "必需条目 {MACOS_README_PATH} 必须是普通文件"
                        ));
                    }
                } else {
                    return Err(format!("意外顶层条目：{}", entry.path));
                }
            }
            _ => return Err(format!("不支持的更新平台标识：{platform}")),
        }
        match entry.kind {
            ArchiveEntryKind::File | ArchiveEntryKind::Symlink => {
                if !allowed_files.contains(&entry.path.as_str()) {
                    return Err(format!("发行包包含未允许的条目：{}", entry.path));
                }
                if entry.kind == ArchiveEntryKind::Symlink
                    && required_files.contains(&entry.path.as_str())
                {
                    return Err(format!(
                        "必需条目 {} 必须是普通文件，不能是符号链接",
                        entry.path
                    ));
                }
            }
            ArchiveEntryKind::Directory => {
                if !allowed_dirs.contains(&entry.path.as_str()) {
                    return Err(format!(
                        "发行包包含未允许的目录条目：{}",
                        entry.path
                    ));
                }
            }
        }
    }
    for required in required_files {
        let Some(entry) = entries.iter().find(|entry| entry.path == *required) else {
            return Err(format!("发行包缺少必需条目：{required}"));
        };
        if entry.kind != ArchiveEntryKind::File {
            return Err(format!("必需条目 {required} 必须是普通文件"));
        }
    }
    for required_dir in required_dirs {
        let explicit = entries
            .iter()
            .any(|entry| entry.kind == ArchiveEntryKind::Directory && entry.path == *required_dir);
        let prefix = format!("{required_dir}/");
        let implied = entries.iter().any(|entry| entry.path.starts_with(&prefix));
        if !explicit && !implied {
            return Err(format!("标准布局缺少目录：{required_dir}"));
        }
    }
    Ok(())
}

/// 校验 macOS `Info.plist` 文本中的版本键（若可解析则必须与期望版本严格一致）。
/// 返回解析到的版本值（找不到这两个可识别键时返回 `None`）。
pub fn validate_macos_info_plist_version(
    plist_text: &str,
    expected_version: &str,
) -> Result<Option<String>, String> {
    let short = plist_key_string_value(plist_text, "CFBundleShortVersionString");
    let bundle = plist_key_string_value(plist_text, "CFBundleVersion");
    let mut found = None;
    for (key, value) in [
        ("CFBundleShortVersionString", short),
        ("CFBundleVersion", bundle),
    ] {
        if let Some(value) = value {
            let trimmed = value.trim();
            if trimmed.is_empty() {
                return Err(format!("{MACOS_INFO_PLIST} 的 {key} 为空"));
            }
            if trimmed != expected_version {
                return Err(format!(
                    "{MACOS_INFO_PLIST} 的 {key} {trimmed} 与期望版本 {expected_version} 不一致"
                ));
            }
            found = Some(trimmed.to_string());
        }
    }
    Ok(found)
}

fn plist_key_string_value(text: &str, key: &str) -> Option<String> {
    let key_tag = format!("<key>{key}</key>");
    let position = text.find(&key_tag)?;
    let rest = text[position + key_tag.len()..].trim_start();
    let rest = rest.strip_prefix("<string>")?;
    let end = rest.find("</string>")?;
    Some(rest[..end].to_string())
}

/// codesign 校验器是否可用；不可用时按规则跳过自洽验证而不是假装通过。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CodesignAvailability {
    Available,
    NotMacOs,
    BinaryMissing,
}

/// 本次校验对 macOS codesign 的结论。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CodesignCheck {
    NotApplicable,
    VerifiedSelfConsistent,
    SkippedNotMacOs,
    SkippedUnavailable,
}

/// 可注入的 macOS codesign 验证器；测试可注入假实现，生产使用 [`SystemCodesign`]。
pub trait MacosCodesignVerifier: Send + Sync {
    /// 默认可用；系统实现按运行平台与 `/usr/bin/codesign` 是否存在返回。
    fn availability(&self) -> CodesignAvailability {
        CodesignAvailability::Available
    }
    /// 校验 `.app` 内已有签名的自洽性；失败返回原因，不宣称身份可信。
    fn verify_app_bundle(&self, app_bundle: &Path) -> Result<(), String>;
}

/// 系统 `/usr/bin/codesign --verify --deep --strict` 实现（仅在 macOS 且二进制存在时可用）。
#[derive(Clone, Copy, Debug, Default)]
pub struct SystemCodesign;

impl MacosCodesignVerifier for SystemCodesign {
    fn availability(&self) -> CodesignAvailability {
        if !cfg!(target_os = "macos") {
            return CodesignAvailability::NotMacOs;
        }
        if !Path::new("/usr/bin/codesign").is_file() {
            return CodesignAvailability::BinaryMissing;
        }
        CodesignAvailability::Available
    }

    fn verify_app_bundle(&self, app_bundle: &Path) -> Result<(), String> {
        match self.availability() {
            CodesignAvailability::Available => {}
            CodesignAvailability::NotMacOs => {
                return Err("当前运行平台不是 macOS，无法执行 codesign 校验".to_string());
            }
            CodesignAvailability::BinaryMissing => {
                return Err("未找到 /usr/bin/codesign".to_string());
            }
        }
        let output = Command::new("/usr/bin/codesign")
            .args(["--verify", "--deep", "--strict"])
            .arg(app_bundle)
            .output()
            .map_err(|error| format!("执行 codesign 失败：{error}"))?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let stdout = String::from_utf8_lossy(&output.stdout);
            let detail = [stderr.trim(), stdout.trim()]
                .into_iter()
                .filter(|part| !part.is_empty())
                .collect::<Vec<_>>()
                .join(" ");
            let detail: String = detail.chars().take(500).collect();
            return Err(if detail.is_empty() {
                format!("codesign 验证失败（退出状态 {}）", output.status)
            } else {
                format!("codesign 验证失败：{detail}")
            });
        }
        Ok(())
    }
}

/// 对已解出的 macOS `.app` 目录执行 codesign 自洽验证（可用则验证，否则跳过并返回原因）。
pub fn verify_macos_app_bundle(
    app_bundle: &Path,
    verifier: &dyn MacosCodesignVerifier,
) -> Result<CodesignCheck, String> {
    if !app_bundle.is_dir() {
        return Err(format!(
            "macOS 应用包目录不存在：{}",
            app_bundle.display()
        ));
    }
    match verifier.availability() {
        CodesignAvailability::NotMacOs => Ok(CodesignCheck::SkippedNotMacOs),
        CodesignAvailability::BinaryMissing => Ok(CodesignCheck::SkippedUnavailable),
        CodesignAvailability::Available => {
            verifier.verify_app_bundle(app_bundle)?;
            Ok(CodesignCheck::VerifiedSelfConsistent)
        }
    }
}

/// 平台规范中的受管安装标识相对安装根路径（供调用方对齐 delivery 常量）。
pub fn marker_rel_path(platform: &str) -> Option<&'static str> {
    marker_rel_path_for_platform(platform)
}
