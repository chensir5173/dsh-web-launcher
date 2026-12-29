//! 固定 GitHub 仓库的 Release 读取、校验与候选版本判定。
//!
//! 只信任 `chensir5173/dsh-web-launcher` 的正式 GitHub Release 里由固定发布流程
//! 附带的 `launcher-update-manifest.json`，并从固定下载路径构造资产 URL；Release
//! 正文、`browser_download_url`、`html_url` 和 Link 里的任意地址都不作为下载来源。
//! 发现结果是“一次检查”的纯结论，不写每用户状态存储。

use crate::update::model::{
    CandidateSnapshot, CheckOutcome, UPDATE_MANIFEST_SCHEMA_VERSION, UpdateManifest,
};
use crate::update::semver::SemVer;
use crate::update::transport::{HttpReply, HttpRequest, HttpTransport};
use serde::Deserialize;
use std::cmp::Ordering;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, Mutex};

pub const REPOSITORY_OWNER: &str = "chensir5173";
pub const REPOSITORY_NAME: &str = "dsh-web-launcher";
pub const GITHUB_API_BASE: &str = "https://api.github.com";
pub const GITHUB_WEB_BASE: &str = "https://github.com";
pub const RELEASES_PAGE_SIZE: u32 = 100;
pub const MAX_RELEASE_PAGES: u32 = 10;
pub const SUPPORTED_PLATFORMS: [&str; 3] = ["windows-x64", "macos-x64", "macos-arm64"];
pub const MANIFEST_ASSET_NAME: &str = "launcher-update-manifest.json";
pub const MAX_MANIFEST_BYTES: usize = 256 * 1024;

/// 当前编译目标对应的更新平台标识。
pub fn host_platform() -> Result<&'static str, String> {
    #[cfg(all(target_os = "windows", target_arch = "x86_64"))]
    {
        return Ok("windows-x64");
    }
    #[cfg(all(target_os = "macos", target_arch = "x86_64"))]
    {
        return Ok("macos-x64");
    }
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    {
        return Ok("macos-arm64");
    }
    #[allow(unreachable_code)]
    Err(format!(
        "当前平台 {} / {} 没有启动器更新安装包",
        std::env::consts::OS,
        std::env::consts::ARCH
    ))
}

/// 已发布的 GitHub Release 中本客户端需要的字段；未列出的字段一律忽略。
#[derive(Clone, Debug, Deserialize)]
pub struct GitHubRelease {
    pub id: u64,
    pub tag_name: String,
    #[serde(default)]
    pub draft: bool,
    #[serde(default)]
    pub prerelease: bool,
    #[serde(default)]
    pub published_at: Option<String>,
    #[serde(default)]
    pub body: Option<String>,
    #[serde(default)]
    pub assets: Vec<GitHubAsset>,
}

/// Release 资产只是清单/包文件的“存在性与大小”依据；URL 永不取自这里。
#[derive(Clone, Debug, Deserialize)]
pub struct GitHubAsset {
    #[serde(default)]
    pub id: u64,
    pub name: String,
    #[serde(default)]
    pub size: u64,
}

/// 一次发现检查得到的下载目标；只在有效清单包含当前平台且资产匹配时产生。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DownloadTarget {
    pub release_id: u64,
    pub asset_id: u64,
    pub tag: String,
    pub file: String,
    pub size: u64,
    pub sha256: String,
    pub url: String,
}

/// 一次检查的发现输出：不会自行持久化，也不会启动安装。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Discovery {
    pub outcome: CheckOutcome,
    pub candidate: Option<CandidateSnapshot>,
    /// 当前平台有可验证包时的下载目标；缺包或失败时为 None。
    pub download: Option<DownloadTarget>,
    /// 当前平台缺包时的具体原因；UI 据此禁用安装并提供发布页。
    pub missing_platform_reason: Option<String>,
    /// 固定仓库中该 Release 的公开页面；缺包时用于“打开发布页”。
    pub release_page_url: Option<String>,
}

impl Discovery {
    fn failed(message: impl Into<String>) -> Self {
        Self {
            outcome: CheckOutcome::Failed {
                message: message.into(),
            },
            candidate: None,
            download: None,
            missing_platform_reason: None,
            release_page_url: None,
        }
    }

    fn uncomparable(message: impl Into<String>) -> Self {
        Self {
            outcome: CheckOutcome::Uncomparable {
                message: message.into(),
            },
            candidate: None,
            download: None,
            missing_platform_reason: None,
            release_page_url: None,
        }
    }

    /// 是否发现了高于当前版本、可展示的候选版本。
    pub fn has_update(&self) -> bool {
        self.candidate.is_some()
    }

    /// 当前平台是否有可验证的下载目标。
    pub fn can_download(&self) -> bool {
        self.download.is_some()
    }
}

/// 固定仓库 Release 列表的 URL；不接收调用方传入的 owner/repo。
pub fn releases_page_url(page: u32) -> String {
    format!(
        "{GITHUB_API_BASE}/repos/{REPOSITORY_OWNER}/{REPOSITORY_NAME}/releases?per_page={RELEASES_PAGE_SIZE}&page={page}"
    )
}

fn validate_asset_file_name(tag: &str, asset_name: &str) -> Result<(), String> {
    if asset_name.is_empty()
        || asset_name.contains('/')
        || asset_name.contains('\\')
        || asset_name.chars().any(|c| c.is_control())
        || std::path::Path::new(asset_name)
            .file_name()
            .and_then(|name| name.to_str())
            != Some(asset_name)
    {
        return Err(format!("资产 {asset_name:?} 的文件名不安全"));
    }
    SemVer::parse_strict_tag(tag).map_err(|error| format!("标签 {tag:?} 无效：{error}"))?;
    Ok(())
}

/// 唯一允许的下载 URL 构造函数：固定 github.com 仓库、已验证标签与安全文件名。
pub fn canonical_asset_url(tag: &str, asset_name: &str) -> Result<String, String> {
    validate_asset_file_name(tag, asset_name)?;
    Ok(format!(
        "{GITHUB_WEB_BASE}/{REPOSITORY_OWNER}/{REPOSITORY_NAME}/releases/download/{tag}/{asset_name}"
    ))
}

/// 固定仓库的公开 Release 页面 URL。
pub fn release_page_url(tag: &str) -> Result<String, String> {
    SemVer::parse_strict_tag(tag).map_err(|error| format!("标签 {tag:?} 无效：{error}"))?;
    Ok(format!(
        "{GITHUB_WEB_BASE}/{REPOSITORY_OWNER}/{REPOSITORY_NAME}/releases/tag/{tag}"
    ))
}

/// 解析一页 GitHub Releases JSON；错误不会携带远端正文。
pub fn parse_release_list(bytes: &[u8]) -> Result<Vec<GitHubRelease>, String> {
    let releases: Vec<GitHubRelease> = serde_json::from_slice(bytes)
        .map_err(|error| format!("解析 GitHub Releases 响应失败：{error}"))?;
    if releases.len() > RELEASES_PAGE_SIZE as usize {
        return Err("GitHub Releases 分页响应超过声明的单页条数".to_string());
    }
    Ok(releases)
}

#[derive(Clone)]
struct CachedPage {
    etag: Option<String>,
    releases: Vec<GitHubRelease>,
    has_next: bool,
}

#[derive(Clone)]
struct CachedManifest {
    etag: Option<String>,
    body: Vec<u8>,
}

#[derive(Default)]
struct ReleaseCache {
    pages: HashMap<u32, CachedPage>,
    manifests: HashMap<String, CachedManifest>,
}

/// 可注入传输的 Release 发现客户端；缓存 ETag 与 304 可用的响应，便于手动重试。
pub struct ReleaseClient {
    transport: Arc<dyn HttpTransport>,
    cache: Mutex<ReleaseCache>,
}

impl ReleaseClient {
    pub fn new(transport: Arc<dyn HttpTransport>) -> Self {
        Self {
            transport,
            cache: Mutex::new(ReleaseCache::default()),
        }
    }

    /// 读取固定仓库的全部 Release 列表（自动分页，最多 MAX_RELEASE_PAGES 页）。
    /// 每一页都只向传输层发固定 GitHub API URL，不跟随 Link 的任意 URL。
    pub async fn fetch_releases(&self) -> Result<Vec<GitHubRelease>, String> {
        let mut all = Vec::new();
        let mut page = 1u32;
        loop {
            if page > MAX_RELEASE_PAGES {
                return Err(format!(
                    "GitHub Releases 超过最多 {MAX_RELEASE_PAGES} 页，已停止读取"
                ));
            }
            let (releases, has_next) = self.fetch_page(page).await?;
            all.extend(releases);
            if !has_next {
                break;
            }
            page += 1;
        }
        // 成功后丢掉超出本次末页的旧缓存（例如仓库发布被收回后重查少了页）。
        if let Ok(mut cache) = self.cache.lock() {
            cache.pages.retain(|cached_page, _| *cached_page <= page);
        }
        Ok(all)
    }

    async fn fetch_page(&self, page: u32) -> Result<(Vec<GitHubRelease>, bool), String> {
        let url = releases_page_url(page);
        let cached = self.cached_page(page);
        let request = HttpRequest::conditional(
            url.clone(),
            cached.as_ref().and_then(|entry| entry.etag.as_deref()),
        );
        let reply = self
            .transport
            .get(request)
            .await
            .map_err(|error| format!("获取 GitHub Releases 失败：{error}"))?;
        match reply.status {
            200 => {
                let releases = parse_release_list(&reply.body)?;
                let has_next = match reply.link.as_deref() {
                    Some(link) => link_has_next(link),
                    None => releases.len() == RELEASES_PAGE_SIZE as usize,
                };
                self.store_page(
                    page,
                    CachedPage {
                        etag: reply.etag.clone(),
                        releases: releases.clone(),
                        has_next,
                    },
                );
                Ok((releases, has_next))
            }
            304 => {
                let mut entry = cached
                    .ok_or_else(|| "GitHub Releases 返回 304，但本地没有可用的缓存".to_string())?;
                if reply.etag.is_some() {
                    entry.etag = reply.etag.clone();
                }
                if let Some(link) = reply.link.as_deref() {
                    entry.has_next = link_has_next(link);
                }
                let result = (entry.releases.clone(), entry.has_next);
                self.store_page(page, entry);
                Ok(result)
            }
            _ => Err(describe_github_error(&reply, "获取 GitHub Releases")),
        }
    }

    fn cached_page(&self, page: u32) -> Option<CachedPage> {
        self.cache.lock().ok()?.pages.get(&page).cloned()
    }

    fn store_page(&self, page: u32, entry: CachedPage) {
        if let Ok(mut cache) = self.cache.lock() {
            cache.pages.insert(page, entry);
        }
    }

    async fn fetch_manifest(&self, release: &GitHubRelease) -> Result<UpdateManifest, String> {
        let url = canonical_asset_url(&release.tag_name, MANIFEST_ASSET_NAME)?;
        let cached = self
            .cache
            .lock()
            .ok()
            .and_then(|cache| cache.manifests.get(&url).cloned());
        let request = HttpRequest::conditional(
            url.clone(),
            cached.as_ref().and_then(|entry| entry.etag.as_deref()),
        );
        let reply = self
            .transport
            .get(request)
            .await
            .map_err(|error| format!("获取更新清单失败：{error}"))?;
        let body = match reply.status {
            200 => {
                if reply.body.len() > MAX_MANIFEST_BYTES {
                    return Err(format!(
                        "更新清单过大（{} 字节，上限 {MAX_MANIFEST_BYTES} 字节）",
                        reply.body.len()
                    ));
                }
                self.store_manifest(
                    &url,
                    CachedManifest {
                        etag: reply.etag.clone(),
                        body: reply.body.clone(),
                    },
                );
                reply.body.clone()
            }
            304 => {
                cached
                    .ok_or_else(|| "更新清单返回 304，但本地没有可用的缓存".to_string())?
                    .body
            }
            _ => return Err(describe_github_error(&reply, "获取更新清单")),
        };
        let manifest: UpdateManifest =
            serde_json::from_slice(&body).map_err(|error| format!("解析更新清单失败：{error}"))?;
        manifest
            .validate()
            .map_err(|error| format!("更新清单无效：{error}"))?;
        Ok(manifest)
    }

    fn store_manifest(&self, url: &str, entry: CachedManifest) {
        if let Ok(mut cache) = self.cache.lock() {
            cache.manifests.insert(url.to_string(), entry);
        }
    }

    /// 对当前版本做一次发现检查：只返回结论，不写存储、不启动安装。
    ///
    /// - 当前版本必须是严格稳定 SemVer，否则 Uncomparable 且不发起网络请求；
    /// - 只接受 draft=false、prerelease=false 且 tag 为严格 `vX.Y.Z` 的 Release；
    /// - 按 SemVer 选严格高于当前版本的最高正式版；它的清单无效即 Failed；
    /// - 缺当前平台时仍可返回该候选，但 download=None 并给出原因与发布页。
    pub async fn check(&self, current_version: &str, platform: &str) -> Discovery {
        let current = match SemVer::parse_strict_stable(current_version) {
            Ok(version) => version,
            Err(error) => {
                return Discovery::uncomparable(format!(
                    "当前版本 {current_version:?} 不是可比较的严格正式版 SemVer：{error}"
                ));
            }
        };
        if !SUPPORTED_PLATFORMS.contains(&platform) {
            return Discovery::failed(format!("不支持的更新平台标识：{platform}"));
        }
        let releases = match self.fetch_releases().await {
            Ok(releases) => releases,
            Err(error) => return Discovery::failed(error),
        };

        let mut eligible: Vec<(&GitHubRelease, SemVer)> = Vec::new();
        for release in &releases {
            if release.draft || release.prerelease {
                continue;
            }
            let Ok(version) = SemVer::parse_strict_tag(&release.tag_name) else {
                continue;
            };
            eligible.push((release, version));
        }
        eligible.sort_by(|(_, left), (_, right)| right.precedence(left));
        if eligible
            .windows(2)
            .any(|pair| pair[0].1.precedence(&pair[1].1) == Ordering::Equal)
        {
            return Discovery::failed("GitHub 仓库包含重复的正式版本 Release，无法确定最高版本");
        }
        let Some((release, latest)) = eligible.first().map(|(r, v)| (*r, v.clone())) else {
            return Discovery {
                outcome: CheckOutcome::UpToDate {
                    latest_version: None,
                },
                candidate: None,
                download: None,
                missing_platform_reason: None,
                release_page_url: None,
            };
        };
        let latest_version = latest.to_string();
        if latest.precedence(&current) != Ordering::Greater {
            return Discovery {
                outcome: CheckOutcome::UpToDate {
                    latest_version: Some(latest_version),
                },
                candidate: None,
                download: None,
                missing_platform_reason: None,
                release_page_url: None,
            };
        }

        // Release 资产中必须恰好有一个清单资产；绝不从 body 或其他 URL 处找清单。
        let manifest_assets: Vec<&GitHubAsset> = release
            .assets
            .iter()
            .filter(|asset| asset.name == MANIFEST_ASSET_NAME)
            .collect();
        if manifest_assets.len() != 1 {
            return Discovery::failed(format!(
                "最新正式版 {} 的 Release 资产中{}更新清单 {MANIFEST_ASSET_NAME}",
                release.tag_name,
                if manifest_assets.is_empty() {
                    "缺少"
                } else {
                    "有重复的"
                }
            ));
        }
        let manifest = match self.fetch_manifest(release).await {
            Ok(manifest) => manifest,
            Err(error) => {
                return Discovery::failed(format!(
                    "最新正式版 {} 的更新清单无效：{error}",
                    release.tag_name
                ));
            }
        };
        if let Err(error) = validate_manifest_against_release(release, &manifest, &latest) {
            return Discovery::failed(format!(
                "最新正式版 {} 的清单与 Release 不一致：{error}",
                release.tag_name
            ));
        }
        let published_at = match release.published_at.as_deref() {
            Some(value) if !value.trim().is_empty() && !value.chars().any(|c| c.is_control()) => {
                value.to_string()
            }
            _ => {
                return Discovery::failed(format!(
                    "最新正式版 {} 缺少合法的 publishedAt",
                    release.tag_name
                ));
            }
        };
        let candidate = CandidateSnapshot {
            version: manifest.version.clone(),
            tag: manifest.tag.clone(),
            published_at,
            notes: release.body.clone().unwrap_or_default(),
            manifest: manifest.clone(),
            release_id: Some(release.id),
        };
        if let Err(error) = candidate.validate() {
            return Discovery::failed(format!("候选快照无效：{error}"));
        }
        let page_url = match release_page_url(&release.tag_name) {
            Ok(url) => url,
            Err(error) => return Discovery::failed(error),
        };

        if !manifest.packages.contains_key(platform) {
            return Discovery {
                outcome: CheckOutcome::Available {
                    version: manifest.version.clone(),
                },
                candidate: Some(candidate),
                download: None,
                missing_platform_reason: Some(format!(
                    "此版本没有供 {platform} 使用的安装包；请前往发布页查看受支持平台。"
                )),
                release_page_url: Some(page_url),
            };
        }
        let package = manifest
            .packages
            .get(platform)
            .expect("manifest platform checked above");
        let Some(asset) = release
            .assets
            .iter()
            .find(|asset| asset.name == package.file)
        else {
            return Discovery::failed(format!(
                "最新正式版 {} 的清单列出了 {platform} 包 {}，但 Release 资产不存在",
                release.tag_name, package.file
            ));
        };
        if asset.size != package.size {
            return Discovery::failed(format!(
                "最新正式版 {} 的 {platform} 包大小与 Release 资产不一致",
                release.tag_name
            ));
        }
        let url = match canonical_asset_url(&release.tag_name, &package.file) {
            Ok(url) => url,
            Err(error) => return Discovery::failed(error),
        };
        let download = DownloadTarget {
            release_id: release.id,
            asset_id: asset.id,
            tag: release.tag_name.clone(),
            file: package.file.clone(),
            size: package.size,
            sha256: package.sha256.clone(),
            url,
        };
        Discovery {
            outcome: CheckOutcome::Available {
                version: manifest.version.clone(),
            },
            candidate: Some(candidate),
            download: Some(download),
            missing_platform_reason: None,
            release_page_url: Some(page_url),
        }
    }
}

/// 校验清单与 Release 元数据及资产的对应关系（所有平台条目都必须和资产一致）。
fn validate_manifest_against_release(
    release: &GitHubRelease,
    manifest: &UpdateManifest,
    latest: &SemVer,
) -> Result<(), String> {
    if manifest.schema_version != UPDATE_MANIFEST_SCHEMA_VERSION {
        return Err(format!(
            "不支持的 schemaVersion {}",
            manifest.schema_version
        ));
    }
    if manifest.version != latest.release_version() {
        return Err(format!(
            "清单 version {:?} 与 Release 版本 {:?} 不一致",
            manifest.version,
            latest.release_version()
        ));
    }
    if manifest.tag != release.tag_name {
        return Err(format!(
            "清单 tag {:?} 与 Release 标签 {:?} 不一致",
            manifest.tag, release.tag_name
        ));
    }
    let mut asset_sizes: BTreeMap<&str, u64> = BTreeMap::new();
    let mut seen: HashSet<&str> = HashSet::new();
    for asset in &release.assets {
        if !seen.insert(asset.name.as_str()) {
            return Err(format!("Release 资产名称 {:?} 重复", asset.name));
        }
        asset_sizes.insert(asset.name.as_str(), asset.size);
    }
    for (platform, package) in &manifest.packages {
        if !SUPPORTED_PLATFORMS.contains(&platform.as_str()) {
            return Err(format!("清单包含未知平台标识 {platform:?}"));
        }
        let expected_file = format!("dsh-web-launcher-{}-{}.zip", manifest.version, platform);
        if package.file != expected_file {
            return Err(format!(
                "平台 {platform} 的包文件名 {:?} 不是固定资产名 {expected_file:?}",
                package.file
            ));
        }
        let Some(asset_size) = asset_sizes.get(package.file.as_str()) else {
            return Err(format!(
                "清单列出的包 {:?} 不在 Release 资产中",
                package.file
            ));
        };
        if *asset_size != package.size {
            return Err(format!(
                "包 {:?} 的清单大小 {} 与 Release 资产大小 {} 不一致",
                package.file, package.size, asset_size
            ));
        }
    }
    Ok(())
}

fn link_has_next(link: &str) -> bool {
    link.split(',')
        .flat_map(|part| part.split(';'))
        .any(|piece| {
            let piece = piece.trim();
            let Some(value) = piece.strip_prefix("rel=") else {
                return false;
            };
            let relation = value.trim().trim_matches('"');
            relation
                .split_whitespace()
                .any(|word| word.eq_ignore_ascii_case("next"))
        })
}

fn remote_error_message(body: &[u8]) -> Option<String> {
    let value: serde_json::Value = serde_json::from_slice(body).ok()?;
    let message = value.get("message")?.as_str()?;
    let cleaned: String = message
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .take(200)
        .collect();
    let cleaned = cleaned.trim();
    if cleaned.is_empty() {
        None
    } else {
        Some(cleaned.to_string())
    }
}

fn describe_github_error(reply: &HttpReply, action: &str) -> String {
    let detail = remote_error_message(&reply.body);
    let rate_limited = reply.status == 429
        || (reply.status == 403
            && (reply.rate_limit_remaining.as_deref().map(str::trim) == Some("0")
                || detail
                    .as_deref()
                    .is_some_and(|message| message.to_ascii_lowercase().contains("rate limit"))));
    let mut message = if rate_limited {
        format!("GitHub 限流（HTTP {}）", reply.status)
    } else {
        format!("{action}失败（HTTP {}）", reply.status)
    };
    if let Some(retry_after) = reply.retry_after.as_deref() {
        let retry_after: String = retry_after.chars().take(64).collect();
        if !retry_after.trim().is_empty() {
            message.push_str(&format!("；Retry-After: {}", retry_after.trim()));
        }
    }
    if let Some(detail) = detail {
        message.push_str(&format!("；{detail}"));
    }
    message.push_str("；可在稍后手动重试");
    message
}
