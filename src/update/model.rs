//! 启动器自更新的共享数据模型：候选快照、更新清单和检查结果。
//!
//! 这里只描述持久化与跨模块传递的纯数据类型，不读取网络、不访问文件。

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// 每用户更新状态的 JSON schema 版本。
pub const UPDATE_STATE_SCHEMA_VERSION: u32 = 1;
/// 更新清单的 JSON schema 版本。
pub const UPDATE_MANIFEST_SCHEMA_VERSION: u32 = 1;

/// 清单中的一个平台安装包条目。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdatePackage {
    pub file: String,
    pub size: u64,
    pub sha256: String,
}

impl UpdatePackage {
    /// 校验平台条目的结构：文件名只能是普通文件名、大小非零、摘要是 64 位小写 hex。
    pub fn validate(&self, platform: &str) -> Result<(), String> {
        if platform.trim().is_empty() {
            return Err("更新清单包含空平台标识".to_string());
        }
        if self.file.is_empty()
            || self.file.contains('/')
            || self.file.contains('\\')
            || self.file.chars().any(|c| c.is_control())
            || std::path::Path::new(&self.file)
                .file_name()
                .and_then(|name| name.to_str())
                != Some(self.file.as_str())
        {
            return Err(format!("平台 {platform} 的包文件名无效"));
        }
        if self.size == 0 {
            return Err(format!("平台 {platform} 的包大小必须大于 0"));
        }
        if self.sha256.len() != 64
            || !self
                .sha256
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        {
            return Err(format!(
                "平台 {platform} 的 sha256 必须是 64 位小写十六进制字符串"
            ));
        }
        Ok(())
    }
}

/// Release 附带的更新清单正文（由固定发布流程生成，仍按不可信输入防御性校验）。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateManifest {
    pub schema_version: u32,
    pub version: String,
    pub tag: String,
    pub packages: BTreeMap<String, UpdatePackage>,
}

impl UpdateManifest {
    pub fn validate(&self) -> Result<(), String> {
        if self.schema_version != UPDATE_MANIFEST_SCHEMA_VERSION {
            return Err(format!(
                "不支持的更新清单 schemaVersion {}（仅支持 {}）",
                self.schema_version, UPDATE_MANIFEST_SCHEMA_VERSION
            ));
        }
        if self.version.trim().is_empty() || self.tag.trim().is_empty() {
            return Err("更新清单缺少 version 或 tag".to_string());
        }
        if self
            .version
            .chars()
            .any(|c| c.is_whitespace() || c.is_control())
            || self
                .tag
                .chars()
                .any(|c| c.is_whitespace() || c.is_control())
        {
            return Err("更新清单的 version 或 tag 含非法字符".to_string());
        }
        if self.packages.is_empty() {
            return Err("更新清单没有任何平台包条目".to_string());
        }
        for (platform, package) in &self.packages {
            package.validate(platform)?;
        }
        Ok(())
    }
}

/// 检查成功时确认并保存的候选快照；只从这里读取已确认的版本元数据。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CandidateSnapshot {
    pub version: String,
    pub tag: String,
    pub published_at: String,
    pub notes: String,
    pub manifest: UpdateManifest,
    /// GitHub Release 的数字 id；只记录来源，不用于构造任意下载 URL。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release_id: Option<u64>,
}

impl CandidateSnapshot {
    pub fn validate(&self) -> Result<(), String> {
        if self.version.trim().is_empty() || self.tag.trim().is_empty() {
            return Err("候选快照缺少 version 或 tag".to_string());
        }
        if self
            .version
            .chars()
            .any(|c| c.is_whitespace() || c.is_control())
            || self
                .tag
                .chars()
                .any(|c| c.is_whitespace() || c.is_control())
        {
            return Err("候选快照的 version 或 tag 含非法字符".to_string());
        }
        if self.published_at.trim().is_empty() || self.published_at.chars().any(|c| c.is_control())
        {
            return Err("候选快照缺少合法的 publishedAt".to_string());
        }
        if self.version != self.manifest.version || self.tag != self.manifest.tag {
            return Err("候选快照与更新清单的 version/tag 不一致".to_string());
        }
        self.manifest.validate()?;
        Ok(())
    }
}

/// 一次已结束检查的结果。失败不影响此前仍有效的候选快照。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "kebab-case",
    rename_all_fields = "camelCase"
)]
pub enum CheckOutcome {
    /// 没有高于当前版本的正式版；可记录最高正式版用于展示。
    UpToDate { latest_version: Option<String> },
    /// 找到高于当前版本且有有效清单的正式版。
    Available { version: String },
    /// 网络、发布元数据或清单校验失败。
    Failed { message: String },
    /// 当前版本不是可比较的严格正式版 SemVer。
    Uncomparable { message: String },
}

impl CheckOutcome {
    pub fn validate(&self) -> Result<(), String> {
        match self {
            Self::UpToDate { latest_version } => {
                if let Some(v) = latest_version
                    && (v.trim().is_empty()
                        || v.chars().any(|c| c.is_whitespace() || c.is_control()))
                {
                    return Err("最近检查的 latestVersion 无效".to_string());
                }
            }
            Self::Available { version } => {
                if version.trim().is_empty()
                    || version.chars().any(|c| c.is_whitespace() || c.is_control())
                {
                    return Err("最近检查的候选版本无效".to_string());
                }
            }
            Self::Failed { message } | Self::Uncomparable { message } => {
                if message.trim().is_empty() {
                    return Err("失败检查结果缺少 message".to_string());
                }
            }
        }
        Ok(())
    }
}

/// 最近一次完成检查的时间与结果。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CheckRecord {
    pub checked_at: String,
    pub outcome: CheckOutcome,
}

impl CheckRecord {
    pub fn validate(&self) -> Result<(), String> {
        if self.checked_at.trim().is_empty() || self.checked_at.chars().any(|c| c.is_control()) {
            return Err("最近检查缺少合法的 checkedAt".to_string());
        }
        self.outcome.validate()
    }
}
