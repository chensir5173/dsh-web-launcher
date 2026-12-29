//! 受管安装判定、不可写降级与“只交付”到用户下载目录。
//!
//! 本模块只做三件不越权的事：
//! 1. 识别当前安装是否为带合法 `launcher-install.json`（Windows 在安装根、macOS 在
//!    `Contents/Resources/`）的受管发行布局；
//! 2. 对受管安装根做不提权、不覆写已有文件的写权限探测，不可写只降级交付；
//! 3. 仅把已经过完整字节 + SHA-256 校验的包复制到用户 Downloads 下的
//!    `dsh-web-launcher-update/<version>/<platform>/` 专用目录（同目录临时文件 → 同步 → rename），
//!    同时写 `launcher-delivery.json` 清单/摘要，全部落盘并同步后再调用文件管理器并返回真实路径。
//!
//! 交付从不修改旧版安装、共享配置、dsh 数据或用户已有的其他文件；失败会清理本次创建的半成品，
//! 并以 `retryable: true` 报告可重试错误。ZIP 内容与平台结构校验由 CR-16 在此之前完成。

use crate::open::{DownloadsLocator, OpenFolder};
use crate::update::model::UpdatePackage;
use crate::update::release::{self, SUPPORTED_PLATFORMS};
use crate::update::semver::SemVer;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fmt;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// 受管安装标识文件名（`launcher-install.json`）。
pub const INSTALL_MARKER_FILE: &str = "launcher-install.json";
/// Windows 受管安装标识相对安装根的路径（位于安装根目录根）。
pub const WINDOWS_INSTALL_MARKER_REL_PATH: &str = "launcher-install.json";
/// macOS 受管安装标识相对 `.app` 安装根的路径。
/// 放在 `Contents/Resources` 内以满足 codesign 对 `.app` 内容与资源的要求。
pub const MACOS_INSTALL_MARKER_REL_PATH: &str = "Contents/Resources/launcher-install.json";
/// 受管安装标识的 schema 版本。
pub const INSTALL_MARKER_SCHEMA_VERSION: u32 = 1;
/// 受管安装标识的大小上限，避免对异常大文件做无界读取。
pub const MAX_INSTALL_MARKER_BYTES: u64 = 64 * 1024;
/// 用户 Downloads 下的专用交付根目录。
pub const DELIVERY_ROOT_DIR: &str = "dsh-web-launcher-update";
/// 交付目录中的清单/摘要文件名；与发布资产 `launcher-update-manifest.json` 区分。
pub const DELIVERY_MANIFEST_FILE: &str = "launcher-delivery.json";
/// 交付清单 schema 版本。
pub const DELIVERY_MANIFEST_SCHEMA_VERSION: u32 = 1;
/// macOS 受管标准布局的 `.app` 目录名。
pub const MACOS_APP_BUNDLE_NAME: &str = "DSH Web Launcher.app";
/// macOS 发行包的入口相对路径（相对于 `.app` 根）。
pub const MACOS_ENTRYPOINT: &str = "Contents/MacOS/dsh-web-launcher";
/// Windows 发行包的入口相对路径（相对于安装根）。
pub const WINDOWS_ENTRYPOINT: &str = "dsh-web-launcher.exe";
/// Windows 发行包根还要求随附 README.md。
pub const WINDOWS_README_FILE: &str = "README.md";
/// macOS 应用包的 Info.plist 相对路径。
pub const MACOS_INFO_PLIST: &str = "Contents/Info.plist";
/// macOS 应用包的 Resources 目录相对路径。
pub const MACOS_RESOURCES_DIR: &str = "Contents/Resources";

/// 平台标识对应的发行架构值。当前采用 `release::SUPPORTED_PLATFORMS` 的规范标识。
pub fn arch_for_platform(platform: &str) -> Option<&'static str> {
    match platform {
        "windows-x64" | "macos-x64" => Some("x64"),
        "macos-arm64" => Some("arm64"),
        _ => None,
    }
}

/// 平台标识对应的受管入口相对路径。
pub fn entrypoint_for_platform(platform: &str) -> Option<&'static str> {
    match platform {
        "windows-x64" => Some(WINDOWS_ENTRYPOINT),
        "macos-x64" | "macos-arm64" => Some(MACOS_ENTRYPOINT),
        _ => None,
    }
}

/// 平台标识对应的受管安装标识相对安装根的路径。
/// Windows 在安装根根目录；macOS 在 `DSH Web Launcher.app/Contents/Resources/`。
pub fn marker_rel_path_for_platform(platform: &str) -> Option<&'static str> {
    match platform {
        "windows-x64" => Some(WINDOWS_INSTALL_MARKER_REL_PATH),
        "macos-x64" | "macos-arm64" => Some(MACOS_INSTALL_MARKER_REL_PATH),
        _ => None,
    }
}

/// 判定受管安装时使用的期望值（当前安装的版本、平台、架构与入口）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InstallExpectation {
    pub version: String,
    pub platform: String,
    pub arch: String,
    pub entrypoint: String,
}

impl InstallExpectation {
    /// 由显式平台与版本构造；平台必须是受支持平台，版本必须是严格稳定 SemVer。
    pub fn for_platform(platform: &str, version: &str) -> Result<Self, String> {
        let arch = arch_for_platform(platform)
            .ok_or_else(|| format!("不支持的更新平台标识：{platform}"))?;
        let entrypoint = entrypoint_for_platform(platform)
            .ok_or_else(|| format!("不支持的更新平台标识：{platform}"))?;
        SemVer::parse_strict_stable(version).map_err(|e| format!("安装版本无效：{e}"))?;
        Ok(Self {
            version: version.to_string(),
            platform: platform.to_string(),
            arch: arch.to_string(),
            entrypoint: entrypoint.to_string(),
        })
    }

    /// 当前编译目标与 Cargo.toml 版本对应的期望值。
    pub fn for_host() -> Result<Self, String> {
        let platform = release::host_platform()?;
        Self::for_platform(platform, env!("CARGO_PKG_VERSION"))
    }

    /// 校验期望值内部一致：平台受支持、arch/entrypoint 与平台规范一致、版本严格稳定。
    pub fn validate(&self) -> Result<(), String> {
        if !SUPPORTED_PLATFORMS.contains(&self.platform.as_str()) {
            return Err(format!("不支持的更新平台标识：{}", self.platform));
        }
        if arch_for_platform(&self.platform) != Some(self.arch.as_str()) {
            return Err(format!(
                "平台 {} 的架构期望无效：{}",
                self.platform, self.arch
            ));
        }
        if entrypoint_for_platform(&self.platform) != Some(self.entrypoint.as_str()) {
            return Err(format!(
                "平台 {} 的入口期望无效：{}",
                self.platform, self.entrypoint
            ));
        }
        SemVer::parse_strict_stable(&self.version).map_err(|e| format!("安装版本无效：{e}"))?;
        Ok(())
    }
}

/// 平台受管安装标识 `launcher-install.json` 内容（不可信输入，必须逐字段校验）。
/// Windows 位于安装根根目录；macOS 位于 `DSH Web Launcher.app/Contents/Resources/`。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InstallMarker {
    pub schema_version: u32,
    pub version: String,
    pub platform: String,
    pub arch: String,
    pub entrypoint: String,
    pub managed: bool,
}

/// 解析并校验受管安装标识；任何字段缺失、类型不符、不一致或 managed != true 都拒绝。
pub fn validate_install_marker_json(
    raw: &str,
    expected: &InstallExpectation,
) -> Result<InstallMarker, String> {
    if raw.len() as u64 > MAX_INSTALL_MARKER_BYTES {
        return Err(format!("{INSTALL_MARKER_FILE} 超过大小上限"));
    }
    expected.validate()?;
    let marker: InstallMarker = serde_json::from_str(raw)
        .map_err(|e| format!("{INSTALL_MARKER_FILE} 不是合法 JSON 或字段不符：{e}"))?;
    if marker.schema_version != INSTALL_MARKER_SCHEMA_VERSION {
        return Err(format!(
            "{INSTALL_MARKER_FILE} schemaVersion {} 不受支持（仅支持 {}）",
            marker.schema_version, INSTALL_MARKER_SCHEMA_VERSION
        ));
    }
    if !marker.managed {
        return Err(format!("{INSTALL_MARKER_FILE} 的 managed 必须为 true"));
    }
    SemVer::parse_strict_stable(&marker.version)
        .map_err(|e| format!("{INSTALL_MARKER_FILE} 的 version 无效：{e}"))?;
    if marker.version != expected.version {
        return Err(format!(
            "{INSTALL_MARKER_FILE} version {} 与当前安装版本 {} 不一致",
            marker.version, expected.version
        ));
    }
    if marker.platform != expected.platform {
        return Err(format!(
            "{INSTALL_MARKER_FILE} platform {} 与当前平台 {} 不一致",
            marker.platform, expected.platform
        ));
    }
    if marker.arch != expected.arch {
        return Err(format!(
            "{INSTALL_MARKER_FILE} arch {} 与当前架构 {} 不一致",
            marker.arch, expected.arch
        ));
    }
    if marker.entrypoint != expected.entrypoint {
        return Err(format!(
            "{INSTALL_MARKER_FILE} entrypoint {} 与标准布局入口 {} 不一致",
            marker.entrypoint, expected.entrypoint
        ));
    }
    Ok(marker)
}

/// 受管判定结果；只有 `Managed` 才允许走可写时的原地事务，其余全部只交付。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InstallClassification {
    Managed { marker: InstallMarker },
    Unmanaged { reason: String },
}

impl InstallClassification {
    pub fn is_managed(&self) -> bool {
        matches!(self, Self::Managed { .. })
    }

    pub fn managed_marker(&self) -> Option<&InstallMarker> {
        match self {
            Self::Managed { marker } => Some(marker),
            Self::Unmanaged { .. } => None,
        }
    }

    pub fn reason(&self) -> Option<&str> {
        match self {
            Self::Managed { .. } => None,
            Self::Unmanaged { reason } => Some(reason),
        }
    }
}

/// 纯布局事实；供无文件系统依赖的纯判定函数和测试注入使用。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct InstallLayoutFacts {
    pub root_is_dir: bool,
    /// macOS 要求安装根目录名恰为 `DSH Web Launcher.app`；Windows 不使用该字段。
    pub app_bundle_name_ok: bool,
    pub marker_is_file: bool,
    pub entrypoint_is_file: bool,
    /// Windows 发行目录根要求 README.md；macOS 不要求 app 内带 README。
    pub readme_is_file: bool,
    pub info_plist_is_file: bool,
    pub resources_is_dir: bool,
}

/// 纯判定：布局事实 + 可选标识原文 + 期望值 → managed/unmanaged，不访问文件系统。
pub fn classify_install_from_facts(
    expected: &InstallExpectation,
    marker_raw: Option<&str>,
    facts: &InstallLayoutFacts,
) -> InstallClassification {
    if let Err(reason) = expected.validate() {
        return InstallClassification::Unmanaged {
            reason: format!("安装期望无效：{reason}"),
        };
    }
    let unmanaged = |reason: String| InstallClassification::Unmanaged { reason };
    if !facts.root_is_dir {
        return unmanaged("安装根不是目录".to_string());
    }
    match expected.platform.as_str() {
        "windows-x64" => {
            if !facts.marker_is_file {
                return unmanaged(format!("缺少 {INSTALL_MARKER_FILE} 受管安装标识"));
            }
            if !facts.entrypoint_is_file {
                return unmanaged(format!("标准布局缺少入口 {}", expected.entrypoint));
            }
            if !facts.readme_is_file {
                return unmanaged(format!("标准布局缺少 {WINDOWS_README_FILE}"));
            }
        }
        "macos-x64" | "macos-arm64" => {
            if !facts.app_bundle_name_ok {
                return unmanaged(format!("安装根不是标准 {MACOS_APP_BUNDLE_NAME} 应用包"));
            }
            if !facts.marker_is_file {
                return unmanaged(format!("缺少 {INSTALL_MARKER_FILE} 受管安装标识"));
            }
            if !facts.entrypoint_is_file {
                return unmanaged(format!("标准布局缺少入口 {}", expected.entrypoint));
            }
            if !facts.info_plist_is_file {
                return unmanaged(format!("标准布局缺少 {MACOS_INFO_PLIST}"));
            }
            if !facts.resources_is_dir {
                return unmanaged(format!("标准布局缺少 {MACOS_RESOURCES_DIR} 目录"));
            }
        }
        other => return unmanaged(format!("不支持的更新平台标识：{other}")),
    }
    let Some(raw) = marker_raw else {
        return unmanaged(format!("缺少或无法读取 {INSTALL_MARKER_FILE}"));
    };
    match validate_install_marker_json(raw, expected) {
        Ok(marker) => InstallClassification::Managed { marker },
        Err(reason) => unmanaged(reason),
    }
}

fn path_is_file(path: &Path) -> bool {
    fs::metadata(path).map(|m| m.is_file()).unwrap_or(false)
}

fn path_is_dir(path: &Path) -> bool {
    fs::metadata(path).map(|m| m.is_dir()).unwrap_or(false)
}

/// 读取安装根的实际布局与平台对应的 `launcher-install.json` 后做受管判定。
/// Windows 读取 `<root>/launcher-install.json`；macOS 读取
/// `<app>/Contents/Resources/launcher-install.json`。
/// 开发构建、无标识、未知布局与任何字段不一致都归 unmanaged。
pub fn classify_install_root(root: &Path, expected: &InstallExpectation) -> InstallClassification {
    if let Err(reason) = expected.validate() {
        return InstallClassification::Unmanaged {
            reason: format!("安装期望无效：{reason}"),
        };
    }
    let root_is_dir = path_is_dir(root);
    let app_bundle_name_ok =
        root.file_name().and_then(|n| n.to_str()) == Some(MACOS_APP_BUNDLE_NAME);
    let marker_rel = match marker_rel_path_for_platform(&expected.platform) {
        Some(rel) => rel,
        None => {
            return InstallClassification::Unmanaged {
                reason: format!("不支持的更新平台标识：{}", expected.platform),
            };
        }
    };
    let marker_path = root.join(marker_rel);
    let marker_meta = fs::metadata(&marker_path).ok();
    let marker_is_file = marker_meta.as_ref().map(|m| m.is_file()).unwrap_or(false);
    let mut marker_raw: Option<String> = None;
    if marker_is_file {
        let meta = marker_meta.expect("marker_is_file 已检查");
        if meta.len() > MAX_INSTALL_MARKER_BYTES {
            return InstallClassification::Unmanaged {
                reason: format!("{INSTALL_MARKER_FILE} 超过大小上限"),
            };
        }
        match fs::read_to_string(&marker_path) {
            Ok(raw) => marker_raw = Some(raw),
            Err(e) => {
                return InstallClassification::Unmanaged {
                    reason: format!("无法读取 {INSTALL_MARKER_FILE}：{e}"),
                };
            }
        }
    }
    let facts = InstallLayoutFacts {
        root_is_dir,
        app_bundle_name_ok,
        marker_is_file,
        entrypoint_is_file: path_is_file(&root.join(&expected.entrypoint)),
        readme_is_file: path_is_file(&root.join(WINDOWS_README_FILE)),
        info_plist_is_file: path_is_file(&root.join(MACOS_INFO_PLIST)),
        resources_is_dir: path_is_dir(&root.join(MACOS_RESOURCES_DIR)),
    };
    classify_install_from_facts(expected, marker_raw.as_deref(), &facts)
}

/// 由当前可执行文件路径推导受管安装根：Windows 为其所在目录；macOS 为
/// `.../DSH Web Launcher.app/Contents/MacOS/dsh-web-launcher` 所属的 `.app` 根。
pub fn install_root_from_exe(exe: &Path, platform: &str) -> Result<PathBuf, String> {
    match platform {
        "windows-x64" => exe
            .parent()
            .map(Path::to_path_buf)
            .ok_or_else(|| "可执行文件没有父目录".to_string()),
        "macos-x64" | "macos-arm64" => {
            let macos_dir = exe
                .parent()
                .ok_or_else(|| "可执行文件没有父目录".to_string())?;
            if macos_dir.file_name().and_then(|n| n.to_str()) != Some("MacOS") {
                return Err(format!(
                    "可执行文件不在 {MACOS_APP_BUNDLE_NAME}/Contents/MacOS 标准布局：{}",
                    exe.display()
                ));
            }
            let contents = macos_dir
                .parent()
                .ok_or_else(|| "可执行文件没有 Contents 目录".to_string())?;
            if contents.file_name().and_then(|n| n.to_str()) != Some("Contents")
                || exe.file_name().and_then(|n| n.to_str()) != Some("dsh-web-launcher")
            {
                return Err(format!(
                    "可执行文件不在 {MACOS_APP_BUNDLE_NAME}/Contents/MacOS 标准布局：{}",
                    exe.display()
                ));
            }
            contents
                .parent()
                .map(Path::to_path_buf)
                .ok_or_else(|| "应用包没有根目录".to_string())
        }
        other => Err(format!("不支持的更新平台标识：{other}")),
    }
}

/// 当前进程可执行文件对应的安装根；失败表示无法识别，调用方应降级交付。
pub fn current_install_root() -> Result<PathBuf, String> {
    let platform = release::host_platform()?;
    let exe = std::env::current_exe().map_err(|e| format!("无法读取当前可执行文件路径：{e}"))?;
    install_root_from_exe(&exe, platform)
}

/// 可注入的写权限探测器。测试注入假实现；生产实现只以当前用户权限创建并删除唯一探针文件。
pub trait WritePermissionProbe: Send + Sync {
    fn probe_writable(&self, root: &Path) -> Result<(), String>;
}

/// 生产写权限探测器：不请求提权、不覆写已有文件。
pub struct SystemWriteProbe;

impl WritePermissionProbe for SystemWriteProbe {
    fn probe_writable(&self, root: &Path) -> Result<(), String> {
        probe_install_root_writable(root)
    }
}

/// 对安装根做不提权、不覆写已有文件的写权限探测：在同目录 create_new 唯一探针，
/// 写入并同步后删除；任何创建/写入/删除失败都视为不可写。
pub fn probe_install_root_writable(root: &Path) -> Result<(), String> {
    let meta = fs::metadata(root).map_err(|e| format!("安装根不可访问：{e}"))?;
    if !meta.is_dir() {
        return Err("安装根不是目录".to_string());
    }
    static PROBE_SEQ: AtomicU64 = AtomicU64::new(0);
    for _ in 0..64 {
        let seq = PROBE_SEQ.fetch_add(1, Ordering::Relaxed);
        let probe = root.join(format!(
            ".dsh-launcher-write-probe-{}-{}.tmp",
            std::process::id(),
            seq
        ));
        match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&probe)
        {
            Ok(mut file) => {
                if let Err(e) = file.write_all(b"probe").and_then(|_| file.sync_all()) {
                    drop(file);
                    let _ = fs::remove_file(&probe);
                    return Err(format!("安装位置不可写：{e}"));
                }
                drop(file);
                if let Err(e) = fs::remove_file(&probe) {
                    return Err(format!("安装位置写入探测无法清理探针文件：{e}"));
                }
                return Ok(());
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(format!("安装位置不可写：{e}")),
        }
    }
    Err("安装位置不可写：无法创建唯一的写入探测文件".to_string())
}

/// 更新路径决策：仅 managed 且写探测成功才进入原地事务，其余只交付。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UpdateRoute {
    InPlaceTransaction,
    Delivery,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UpdateRouteDecision {
    pub classification: InstallClassification,
    /// 仅 managed 时才做写探测：Some(true) 可写，Some(false) 不可写，None 未探测。
    pub writable: Option<bool>,
    pub route: UpdateRoute,
    pub reason: String,
}

/// 判定更新路径。unmanaged 不探测安装根（避免在开发构建树里创建探针），直接交付；
/// managed 先探测写权限，失败只降级为交付，不提权、不改安装树、不退出启动器。
pub fn decide_update_route(
    root: &Path,
    expected: &InstallExpectation,
    probe: &dyn WritePermissionProbe,
) -> UpdateRouteDecision {
    let classification = classify_install_root(root, expected);
    let decision_classification = classification.clone();
    match &classification {
        InstallClassification::Managed { .. } => match probe.probe_writable(root) {
            Ok(()) => UpdateRouteDecision {
                classification: decision_classification,
                writable: Some(true),
                route: UpdateRoute::InPlaceTransaction,
                reason: "受管安装且安装位置可写，进入原地更新路径".to_string(),
            },
            Err(reason) => UpdateRouteDecision {
                classification: decision_classification,
                writable: Some(false),
                route: UpdateRoute::Delivery,
                reason: format!("安装位置不可写，只交付到下载目录：{reason}"),
            },
        },
        InstallClassification::Unmanaged { reason } => UpdateRouteDecision {
            classification: decision_classification,
            writable: None,
            route: UpdateRoute::Delivery,
            reason: format!("非受管安装，只交付到下载目录：{reason}"),
        },
    }
}

/// 交付目标：用户 Downloads 下按版本与平台区分的专用子目录。
pub fn delivery_destination_dir(
    downloads_dir: &Path,
    version: &str,
    platform: &str,
) -> Result<PathBuf, String> {
    SemVer::parse_strict_stable(version).map_err(|e| format!("交付版本无效：{e}"))?;
    if !SUPPORTED_PLATFORMS.contains(&platform) {
        return Err(format!("不支持的交付平台标识：{platform}"));
    }
    Ok(downloads_dir
        .join(DELIVERY_ROOT_DIR)
        .join(version)
        .join(platform))
}

/// 交付错误类型。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeliveryErrorKind {
    InvalidSpec,
    PackageUnavailable,
    PackageMismatch,
    DownloadsUnavailable,
    WriteFailed,
    SyncFailed,
    RenameFailed,
    Manifest,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeliveryError {
    pub kind: DeliveryErrorKind,
    pub message: String,
    /// 下载目录不可写、写入/同步/rename 中途失败等 IO 失败为 true，可按原参数重试。
    pub retryable: bool,
}

impl DeliveryError {
    fn new(kind: DeliveryErrorKind, retryable: bool, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
            retryable,
        }
    }
}

impl fmt::Display for DeliveryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.message)
    }
}

impl std::error::Error for DeliveryError {}

/// 交付输入：已通过上层结构校验的完整包声明；文件内容仍由交付函数重新核验。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeliverySpec {
    pub version: String,
    pub platform: String,
    pub file: String,
    pub size: u64,
    pub sha256: String,
}

impl DeliverySpec {
    /// 构造固定命名规则的包声明。
    pub fn new(
        version: impl Into<String>,
        platform: impl Into<String>,
        size: u64,
        sha256: impl Into<String>,
    ) -> Self {
        let version = version.into();
        let platform = platform.into();
        let file = format!("dsh-web-launcher-{version}-{platform}.zip");
        Self {
            version,
            platform,
            file,
            size,
            sha256: sha256.into(),
        }
    }

    /// 严格校验平台、版本、固定资产名、大小与 64 位小写十六进制摘要。
    pub fn validate(&self) -> Result<(), String> {
        SemVer::parse_strict_stable(&self.version).map_err(|e| format!("交付版本无效：{e}"))?;
        if !SUPPORTED_PLATFORMS.contains(&self.platform.as_str()) {
            return Err(format!("不支持的交付平台标识：{}", self.platform));
        }
        let expected_file = format!("dsh-web-launcher-{}-{}.zip", self.version, self.platform);
        if self.file != expected_file {
            return Err(format!(
                "交付包文件名 {} 不符合固定发行资产名 {expected_file}",
                self.file
            ));
        }
        if self.size == 0 {
            return Err("交付包大小必须大于 0".to_string());
        }
        if self.sha256.len() != 64
            || !self
                .sha256
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        {
            return Err("交付包 sha256 必须是 64 位小写十六进制字符串".to_string());
        }
        Ok(())
    }
}

/// 写入交付目录的核对清单；记录版本、平台、包名、字节数与 SHA-256。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeliveryManifest {
    pub schema_version: u32,
    pub version: String,
    pub platform: String,
    pub package: UpdatePackage,
}

impl DeliveryManifest {
    pub fn from_spec(spec: &DeliverySpec) -> Self {
        Self {
            schema_version: DELIVERY_MANIFEST_SCHEMA_VERSION,
            version: spec.version.clone(),
            platform: spec.platform.clone(),
            package: UpdatePackage {
                file: spec.file.clone(),
                size: spec.size,
                sha256: spec.sha256.clone(),
            },
        }
    }

    pub fn validate(&self) -> Result<(), String> {
        if self.schema_version != DELIVERY_MANIFEST_SCHEMA_VERSION {
            return Err(format!(
                "交付清单 schemaVersion {} 不受支持",
                self.schema_version
            ));
        }
        if !SUPPORTED_PLATFORMS.contains(&self.platform.as_str()) {
            return Err(format!("交付清单平台标识无效：{}", self.platform));
        }
        SemVer::parse_strict_stable(&self.version).map_err(|e| format!("交付清单版本无效：{e}"))?;
        self.package.validate(&self.platform)?;
        let expected_file = format!("dsh-web-launcher-{}-{}.zip", self.version, self.platform);
        if self.package.file != expected_file {
            return Err(format!(
                "交付清单包文件名 {} 与固定资产名 {expected_file} 不一致",
                self.package.file
            ));
        }
        Ok(())
    }
}

/// 成功交付结果：只在包与清单均已完整落盘并同步后返回。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeliveryReceipt {
    pub package_path: PathBuf,
    pub manifest_path: PathBuf,
    pub folder: PathBuf,
    pub manifest: DeliveryManifest,
    /// 文件管理器是否成功启动。
    pub opened: bool,
    /// 文件管理器打开失败原因；文件交付本身仍已完成。
    pub open_error: Option<String>,
}

/// 文件系统条目类型；`Other` 包含符号链接与特殊文件，交付路径上遇到一律拒绝。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FsEntryKind {
    Missing,
    Dir,
    File,
    Other,
}

/// 可注入的交付文件写入句柄；生产实现为同目录临时文件。
pub trait DeliveryWriter: Write + Send {
    fn sync_all(&mut self) -> io::Result<()>;
}

/// 可注入的交付文件系统操作；测试包装 `StdDeliveryFs` 注入写入/rename/同步失败。
pub trait DeliveryFs: Send + Sync {
    fn entry_kind(&self, path: &Path) -> io::Result<FsEntryKind>;
    fn create_dir(&self, path: &Path) -> io::Result<()>;
    fn create_new(&self, path: &Path) -> io::Result<Box<dyn DeliveryWriter>>;
    fn rename(&self, from: &Path, to: &Path) -> io::Result<()>;
    fn remove_file(&self, path: &Path) -> io::Result<()>;
    fn remove_dir(&self, path: &Path) -> io::Result<()>;
    fn sync_dir(&self, dir: &Path) -> io::Result<()>;
}

/// 生产交付文件系统实现。
pub struct StdDeliveryFs;

struct StdDeliveryWriter(File);

impl Write for StdDeliveryWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }
}

impl DeliveryWriter for StdDeliveryWriter {
    fn sync_all(&mut self) -> io::Result<()> {
        self.0.sync_all()
    }
}

impl DeliveryFs for StdDeliveryFs {
    fn entry_kind(&self, path: &Path) -> io::Result<FsEntryKind> {
        match fs::symlink_metadata(path) {
            Ok(meta) => {
                let ft = meta.file_type();
                if ft.is_dir() {
                    Ok(FsEntryKind::Dir)
                } else if ft.is_file() {
                    Ok(FsEntryKind::File)
                } else {
                    Ok(FsEntryKind::Other)
                }
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(FsEntryKind::Missing),
            Err(e) => Err(e),
        }
    }

    fn create_dir(&self, path: &Path) -> io::Result<()> {
        fs::create_dir(path)
    }

    fn create_new(&self, path: &Path) -> io::Result<Box<dyn DeliveryWriter>> {
        let file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)?;
        Ok(Box::new(StdDeliveryWriter(file)))
    }

    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        fs::rename(from, to)
    }

    fn remove_file(&self, path: &Path) -> io::Result<()> {
        fs::remove_file(path)
    }

    fn remove_dir(&self, path: &Path) -> io::Result<()> {
        fs::remove_dir(path)
    }

    fn sync_dir(&self, dir: &Path) -> io::Result<()> {
        #[cfg(unix)]
        {
            File::open(dir)?.sync_all()
        }
        #[cfg(not(unix))]
        {
            let _ = dir;
            Ok(())
        }
    }
}

const COPY_BUFFER_BYTES: usize = 64 * 1024;

/// 校验源包存在、大小与 SHA-256 与声明完全一致；任何不符都拒绝交付。
pub fn verify_source_package(source: &Path, spec: &DeliverySpec) -> Result<(), DeliveryError> {
    let meta = match fs::metadata(source) {
        Ok(meta) => meta,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            return Err(DeliveryError::new(
                DeliveryErrorKind::PackageUnavailable,
                false,
                format!("待交付安装包不存在：{}", source.display()),
            ));
        }
        Err(e) => {
            return Err(DeliveryError::new(
                DeliveryErrorKind::PackageUnavailable,
                true,
                format!("无法读取待交付安装包元数据 {}：{e}", source.display()),
            ));
        }
    };
    if !meta.is_file() {
        return Err(DeliveryError::new(
            DeliveryErrorKind::PackageUnavailable,
            false,
            format!("待交付安装包不是普通文件：{}", source.display()),
        ));
    }
    if meta.len() != spec.size {
        return Err(DeliveryError::new(
            DeliveryErrorKind::PackageMismatch,
            false,
            format!(
                "安装包大小不符：期望 {} 字节，实际 {} 字节",
                spec.size,
                meta.len()
            ),
        ));
    }
    let mut file = File::open(source).map_err(|e| {
        DeliveryError::new(
            DeliveryErrorKind::PackageUnavailable,
            true,
            format!("无法打开待交付安装包 {}：{e}", source.display()),
        )
    })?;
    let mut hasher = Sha256::new();
    let mut total: u64 = 0;
    let mut buf = vec![0u8; COPY_BUFFER_BYTES];
    loop {
        let n = file.read(&mut buf).map_err(|e| {
            DeliveryError::new(
                DeliveryErrorKind::PackageUnavailable,
                true,
                format!("读取待交付安装包 {} 失败：{e}", source.display()),
            )
        })?;
        if n == 0 {
            break;
        }
        total = total.saturating_add(n as u64);
        if total > spec.size {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let actual_sha = hex_digest(hasher.finalize());
    if total != spec.size || actual_sha != spec.sha256 {
        return Err(DeliveryError::new(
            DeliveryErrorKind::PackageMismatch,
            false,
            format!(
                "安装包摘要或大小不符：期望 {} 字节 / {}，实际 {} 字节 / {}",
                spec.size, spec.sha256, total, actual_sha
            ),
        ));
    }
    Ok(())
}

fn hex_digest(bytes: impl AsRef<[u8]>) -> String {
    let mut out = String::with_capacity(64);
    for b in bytes.as_ref() {
        use std::fmt::Write as _;
        let _ = write!(out, "{b:02x}");
    }
    out
}

/// 把源包写入临时文件并再次核对字节数与 SHA-256；写入失败为可重试写失败。
pub fn copy_source_into_temp(
    source: &Path,
    writer: &mut dyn DeliveryWriter,
    spec: &DeliverySpec,
) -> Result<(), DeliveryError> {
    let mut file = File::open(source).map_err(|e| {
        DeliveryError::new(
            DeliveryErrorKind::PackageUnavailable,
            true,
            format!("无法打开待交付安装包 {}：{e}", source.display()),
        )
    })?;
    let mut hasher = Sha256::new();
    let mut total: u64 = 0;
    let mut buf = vec![0u8; COPY_BUFFER_BYTES];
    loop {
        let n = file.read(&mut buf).map_err(|e| {
            DeliveryError::new(
                DeliveryErrorKind::PackageUnavailable,
                true,
                format!("读取待交付安装包 {} 失败：{e}", source.display()),
            )
        })?;
        if n == 0 {
            break;
        }
        total = total.saturating_add(n as u64);
        if total > spec.size {
            return Err(DeliveryError::new(
                DeliveryErrorKind::PackageMismatch,
                false,
                "复制过程中安装包大小与声明不符".to_string(),
            ));
        }
        hasher.update(&buf[..n]);
        writer.write_all(&buf[..n]).map_err(|e| {
            DeliveryError::new(
                DeliveryErrorKind::WriteFailed,
                true,
                format!("写入临时安装包失败：{e}"),
            )
        })?;
    }
    let actual_sha = hex_digest(hasher.finalize());
    if total != spec.size || actual_sha != spec.sha256 {
        return Err(DeliveryError::new(
            DeliveryErrorKind::PackageMismatch,
            false,
            "复制过程中安装包摘要与声明不符".to_string(),
        ));
    }
    Ok(())
}

static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

fn temp_path_in(dir: &Path, prefix: &str, seq: u64) -> PathBuf {
    dir.join(format!(".{prefix}.{}.{}.tmp", std::process::id(), seq))
}

/// 在交付目录内创建一个唯一命名的新临时文件（同目录，保证后续 rename 原子）。
fn create_temp_writer(
    fs_impl: &dyn DeliveryFs,
    dir: &Path,
    prefix: &str,
) -> Result<(PathBuf, Box<dyn DeliveryWriter>), DeliveryError> {
    for _ in 0..64 {
        let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = temp_path_in(dir, prefix, seq);
        match fs_impl.create_new(&path) {
            Ok(writer) => return Ok((path, writer)),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => {
                return Err(DeliveryError::new(
                    DeliveryErrorKind::WriteFailed,
                    true,
                    format!("无法创建临时文件 {}：{e}", path.display()),
                ));
            }
        }
    }
    Err(DeliveryError::new(
        DeliveryErrorKind::WriteFailed,
        true,
        "无法创建唯一的临时交付文件".to_string(),
    ))
}

fn manifest_bytes(manifest: &DeliveryManifest) -> Result<Vec<u8>, DeliveryError> {
    let mut bytes = serde_json::to_vec_pretty(manifest).map_err(|e| {
        DeliveryError::new(
            DeliveryErrorKind::Manifest,
            false,
            format!("无法序列化交付清单：{e}"),
        )
    })?;
    bytes.push(b'\n');
    Ok(bytes)
}

#[derive(Default)]
struct DeliveryAttemptState {
    created_dirs: Vec<PathBuf>,
    package_temp: Option<PathBuf>,
    manifest_temp: Option<PathBuf>,
    package_final: PathBuf,
    manifest_final: PathBuf,
    package_renamed: bool,
    manifest_renamed: bool,
    package_existed: bool,
    manifest_existed: bool,
}

fn remove_if_exists(fs_impl: &dyn DeliveryFs, path: &Path, what: &str, warnings: &mut Vec<String>) {
    match fs_impl.entry_kind(path) {
        Ok(FsEntryKind::Missing) => {}
        Ok(_) => {
            if let Err(e) = fs_impl.remove_file(path) {
                warnings.push(format!("删除{what} {} 失败：{e}", path.display()));
            }
        }
        Err(e) => warnings.push(format!("检查{what} {} 失败：{e}", path.display())),
    }
}

/// 失败后清理本次创建的半成品：临时文件、本次新建且中途写入的成品文件、本次新建的空目录。
/// 用户原有文件不删除；清理本身失败只作为警告返回，不掩盖原始错误。
fn cleanup_failed_delivery(
    fs_impl: &dyn DeliveryFs,
    state: &mut DeliveryAttemptState,
) -> Vec<String> {
    let mut warnings = Vec::new();
    if let Some(path) = state.manifest_temp.take() {
        remove_if_exists(fs_impl, &path, "临时清单", &mut warnings);
    }
    if let Some(path) = state.package_temp.take() {
        remove_if_exists(fs_impl, &path, "临时安装包", &mut warnings);
    }
    if state.manifest_renamed && !state.manifest_existed {
        state.manifest_renamed = false;
        remove_if_exists(
            fs_impl,
            &state.manifest_final,
            "未完成交付的清单",
            &mut warnings,
        );
    }
    if state.package_renamed && !state.package_existed {
        state.package_renamed = false;
        remove_if_exists(
            fs_impl,
            &state.package_final,
            "未完成交付的安装包",
            &mut warnings,
        );
    }
    for dir in state.created_dirs.drain(..).rev() {
        if let Err(e) = fs_impl.remove_dir(&dir) {
            warnings.push(format!("删除本次新建目录 {} 失败：{e}", dir.display()));
        }
    }
    warnings
}

fn fail_with_cleanup(
    fs_impl: &dyn DeliveryFs,
    mut state: DeliveryAttemptState,
    mut err: DeliveryError,
) -> DeliveryError {
    let warnings = cleanup_failed_delivery(fs_impl, &mut state);
    if !warnings.is_empty() {
        err.message = format!("{}；清理警告：{}", err.message, warnings.join("；"));
    }
    err
}

/// 确保交付专用目录链存在：已存在必须是目录；缺失则新建并记录以便失败清理。
fn ensure_delivery_dirs(
    fs_impl: &dyn DeliveryFs,
    downloads_dir: &Path,
    dest_dir: &Path,
    state: &mut DeliveryAttemptState,
) -> Result<(), DeliveryError> {
    let rel_parts: Vec<&std::ffi::OsStr> = dest_dir
        .strip_prefix(downloads_dir)
        .map(|p| p.components().map(|c| c.as_os_str()).collect())
        .unwrap_or_default();
    let mut cur = downloads_dir.to_path_buf();
    for part in rel_parts {
        cur.push(part);
        match fs_impl.entry_kind(&cur) {
            Ok(FsEntryKind::Dir) => continue,
            Ok(FsEntryKind::Missing) => match fs_impl.create_dir(&cur) {
                Ok(()) => state.created_dirs.push(cur.clone()),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                    match fs_impl.entry_kind(&cur) {
                        Ok(FsEntryKind::Dir) => {}
                        Ok(FsEntryKind::Missing)
                        | Ok(FsEntryKind::File)
                        | Ok(FsEntryKind::Other) => {
                            return Err(DeliveryError::new(
                                DeliveryErrorKind::DownloadsUnavailable,
                                true,
                                format!("交付目录 {} 被同名文件占用", cur.display()),
                            ));
                        }
                        Err(e) => {
                            return Err(DeliveryError::new(
                                DeliveryErrorKind::DownloadsUnavailable,
                                true,
                                format!("无法检查交付目录 {}：{e}", cur.display()),
                            ));
                        }
                    }
                }
                Err(e) => {
                    return Err(DeliveryError::new(
                        DeliveryErrorKind::DownloadsUnavailable,
                        true,
                        format!("无法创建交付目录 {}：{e}", cur.display()),
                    ));
                }
            },
            Ok(_) => {
                return Err(DeliveryError::new(
                    DeliveryErrorKind::DownloadsUnavailable,
                    false,
                    format!("交付目录 {} 已被同名非目录条目占用", cur.display()),
                ));
            }
            Err(e) => {
                return Err(DeliveryError::new(
                    DeliveryErrorKind::DownloadsUnavailable,
                    true,
                    format!("无法检查交付目录 {}：{e}", cur.display()),
                ));
            }
        }
    }
    Ok(())
}

fn cleanup_uncreated_dirs_after_early_error(
    fs_impl: &dyn DeliveryFs,
    state: &mut DeliveryAttemptState,
    err: DeliveryError,
) -> DeliveryError {
    fail_with_cleanup(fs_impl, std::mem::take(state), err)
}

/// 把已校验的完整包交付到用户 Downloads 下的专用子目录：
/// `Downloads/dsh-web-launcher-update/<version>/<platform>/dsh-web-launcher-<version>-<platform>.zip`
/// 与同目录 `launcher-delivery.json`。
///
/// 流程：核验源包（大小 + SHA-256）→ 解析并确认 Downloads → 建专用目录 → 写入同目录临时包文件并同步 →
/// 写入同目录临时清单并同步 → rename 包 → rename 清单 → 同步目录 → 调文件管理器显示并返回真实路径。
/// 中途失败会清理本次创建的半成品并以可重试错误返回；从不改写旧版、配置或 dsh 数据。
pub fn deliver_package(
    spec: &DeliverySpec,
    source: &Path,
    locator: &dyn DownloadsLocator,
    opener: &dyn OpenFolder,
    fs_impl: &dyn DeliveryFs,
) -> Result<DeliveryReceipt, DeliveryError> {
    spec.validate().map_err(|reason| {
        DeliveryError::new(
            DeliveryErrorKind::InvalidSpec,
            false,
            format!("交付声明无效：{reason}"),
        )
    })?;
    let manifest = DeliveryManifest::from_spec(spec);
    manifest.validate().map_err(|reason| {
        DeliveryError::new(
            DeliveryErrorKind::InvalidSpec,
            false,
            format!("交付清单无效：{reason}"),
        )
    })?;
    verify_source_package(source, spec)?;
    let downloads_dir = locator.downloads_dir().map_err(|reason| {
        DeliveryError::new(
            DeliveryErrorKind::DownloadsUnavailable,
            true,
            format!("无法定位用户下载目录：{reason}"),
        )
    })?;
    if !downloads_dir.is_absolute() {
        return Err(DeliveryError::new(
            DeliveryErrorKind::DownloadsUnavailable,
            false,
            format!("下载目录不是绝对路径：{}", downloads_dir.display()),
        ));
    }
    match fs_impl.entry_kind(&downloads_dir) {
        Ok(FsEntryKind::Dir) => {}
        Ok(_) => {
            return Err(DeliveryError::new(
                DeliveryErrorKind::DownloadsUnavailable,
                true,
                format!("下载目录不存在或不是目录：{}", downloads_dir.display()),
            ));
        }
        Err(e) => {
            return Err(DeliveryError::new(
                DeliveryErrorKind::DownloadsUnavailable,
                true,
                format!("无法检查下载目录 {}：{e}", downloads_dir.display()),
            ));
        }
    }
    let dest_dir = delivery_destination_dir(&downloads_dir, &spec.version, &spec.platform)
        .map_err(|reason| DeliveryError::new(DeliveryErrorKind::InvalidSpec, false, reason))?;
    let package_final = dest_dir.join(&spec.file);
    let manifest_final = dest_dir.join(DELIVERY_MANIFEST_FILE);
    let mut state = DeliveryAttemptState {
        package_final: package_final.clone(),
        manifest_final: manifest_final.clone(),
        ..DeliveryAttemptState::default()
    };
    if let Err(e) = ensure_delivery_dirs(fs_impl, &downloads_dir, &dest_dir, &mut state) {
        return Err(cleanup_uncreated_dirs_after_early_error(
            fs_impl, &mut state, e,
        ));
    }
    let check_final_slot = |path: &Path, label: &str| -> Result<bool, DeliveryError> {
        match fs_impl.entry_kind(path) {
            Ok(FsEntryKind::File) => Ok(true),
            Ok(FsEntryKind::Missing) => Ok(false),
            Ok(FsEntryKind::Dir) | Ok(FsEntryKind::Other) => Err(DeliveryError::new(
                DeliveryErrorKind::WriteFailed,
                false,
                format!("交付目标 {label} {} 被非普通文件占用", path.display()),
            )),
            Err(e) => Err(DeliveryError::new(
                DeliveryErrorKind::WriteFailed,
                true,
                format!("无法检查交付目标 {label} {}：{e}", path.display()),
            )),
        }
    };
    match check_final_slot(&package_final, "安装包") {
        Ok(existed) => state.package_existed = existed,
        Err(e) => {
            return Err(cleanup_uncreated_dirs_after_early_error(
                fs_impl, &mut state, e,
            ));
        }
    }
    match check_final_slot(&manifest_final, "清单") {
        Ok(existed) => state.manifest_existed = existed,
        Err(e) => {
            return Err(cleanup_uncreated_dirs_after_early_error(
                fs_impl, &mut state, e,
            ));
        }
    }
    // 阶段一：同目录临时包文件 → 写入（边写边核对）→ 同步。
    let (pkg_temp, mut pkg_writer, copy_result) =
        match create_temp_writer(fs_impl, &dest_dir, &spec.file) {
            Ok((path, mut writer)) => {
                state.package_temp = Some(path.clone());
                let copy_result = copy_source_into_temp(source, writer.as_mut(), spec);
                (path, writer, copy_result)
            }
            Err(e) => {
                return Err(cleanup_uncreated_dirs_after_early_error(
                    fs_impl, &mut state, e,
                ));
            }
        };
    let _ = pkg_temp;
    if let Err(e) = copy_result {
        drop(pkg_writer);
        return Err(fail_with_cleanup(fs_impl, state, e));
    }
    if let Err(e) = pkg_writer.sync_all() {
        drop(pkg_writer);
        return Err(fail_with_cleanup(
            fs_impl,
            state,
            DeliveryError::new(
                DeliveryErrorKind::SyncFailed,
                true,
                format!("同步临时安装包失败：{e}"),
            ),
        ));
    }
    drop(pkg_writer);
    // 阶段二：同目录临时清单 → 写入 → 同步。
    let manifest_bytes = match manifest_bytes(&manifest) {
        Ok(bytes) => bytes,
        Err(e) => return Err(fail_with_cleanup(fs_impl, state, e)),
    };
    let mut man_writer = match create_temp_writer(fs_impl, &dest_dir, DELIVERY_MANIFEST_FILE) {
        Ok((path, writer)) => {
            state.manifest_temp = Some(path);
            writer
        }
        Err(e) => return Err(fail_with_cleanup(fs_impl, state, e)),
    };
    if let Err(e) = man_writer.write_all(&manifest_bytes) {
        drop(man_writer);
        return Err(fail_with_cleanup(
            fs_impl,
            state,
            DeliveryError::new(
                DeliveryErrorKind::WriteFailed,
                true,
                format!("写入临时交付清单失败：{e}"),
            ),
        ));
    }
    if let Err(e) = man_writer.sync_all() {
        drop(man_writer);
        return Err(fail_with_cleanup(
            fs_impl,
            state,
            DeliveryError::new(
                DeliveryErrorKind::SyncFailed,
                true,
                format!("同步临时交付清单失败：{e}"),
            ),
        ));
    }
    drop(man_writer);
    // 阶段三：先 rename 包，再 rename 清单；任一失败清理半成品。
    let pkg_temp_path = state
        .package_temp
        .as_ref()
        .expect("package_temp 已设置")
        .clone();
    if let Err(e) = fs_impl.rename(&pkg_temp_path, &package_final) {
        return Err(fail_with_cleanup(
            fs_impl,
            state,
            DeliveryError::new(
                DeliveryErrorKind::RenameFailed,
                true,
                format!(
                    "重命名安装包 {} → {} 失败：{e}",
                    pkg_temp_path.display(),
                    package_final.display()
                ),
            ),
        ));
    }
    state.package_temp = None;
    state.package_renamed = true;
    let man_temp_path = state
        .manifest_temp
        .as_ref()
        .expect("manifest_temp 已设置")
        .clone();
    if let Err(e) = fs_impl.rename(&man_temp_path, &manifest_final) {
        return Err(fail_with_cleanup(
            fs_impl,
            state,
            DeliveryError::new(
                DeliveryErrorKind::RenameFailed,
                true,
                format!(
                    "重命名交付清单 {} → {} 失败：{e}",
                    man_temp_path.display(),
                    manifest_final.display()
                ),
            ),
        ));
    }
    state.manifest_temp = None;
    state.manifest_renamed = true;
    // 阶段四：同步交付目录，确保 rename 元数据落盘。
    if let Err(e) = fs_impl.sync_dir(&dest_dir) {
        return Err(fail_with_cleanup(
            fs_impl,
            state,
            DeliveryError::new(
                DeliveryErrorKind::SyncFailed,
                true,
                format!("同步交付目录 {} 失败：{e}", dest_dir.display()),
            ),
        ));
    }
    // 阶段五：仅在完整落盘并同步之后才用系统文件管理器显示位置；打开失败不推翻已完成的交付。
    let (opened, open_error) = match opener.open_folder(&dest_dir, &package_final) {
        Ok(()) => (true, None),
        Err(reason) => (false, Some(reason)),
    };
    Ok(DeliveryReceipt {
        package_path: package_final,
        manifest_path: manifest_final,
        folder: dest_dir,
        manifest,
        opened,
        open_error,
    })
}
