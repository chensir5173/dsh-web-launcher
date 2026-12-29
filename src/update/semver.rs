//! 启动器更新使用的 SemVer 解析与优先级比较。
//!
//! 这里只接受 SemVer 2.0.0 的严格语法，不依赖外部 semver crate。发布发现另要求
//! 严格稳定版本（`major.minor.patch`）和对应的 `v<version>` 标签。

use std::cmp::Ordering;
use std::fmt;

/// 一个通过严格语法校验的 SemVer 版本。
///
/// `pre` 保存预发布标识（不含前导 `-`），`build` 保存构建元数据（不含前导 `+`）。
/// 构建元数据不参与优先级比较，但保留在等值与显示中。
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct SemVer {
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
    pub pre: Vec<String>,
    pub build: Vec<String>,
}

impl SemVer {
    /// 按 SemVer 2.0.0 严格语法解析版本（可带 prerelease 和 build metadata）。
    pub fn parse(input: &str) -> Result<Self, String> {
        if input.is_empty() {
            return Err("版本不能为空".to_string());
        }
        if input.chars().any(|c| c.is_whitespace() || c.is_control()) {
            return Err("版本不能包含空白或控制字符".to_string());
        }
        let (without_build, build) = match input.split_once('+') {
            Some((head, tail)) => (head, parse_build(tail)?),
            None => (input, Vec::new()),
        };
        let (core, pre) = match without_build.split_once('-') {
            Some((head, tail)) => (head, parse_prerelease(tail)?),
            None => (without_build, Vec::new()),
        };
        let parts: Vec<&str> = core.split('.').collect();
        if parts.len() != 3 {
            return Err("版本必须由 major.minor.patch 三段组成".to_string());
        }
        let major = parse_numeric_core(parts[0], "major")?;
        let minor = parse_numeric_core(parts[1], "minor")?;
        let patch = parse_numeric_core(parts[2], "patch")?;
        Ok(Self {
            major,
            minor,
            patch,
            pre,
            build,
        })
    }

    /// 解析严格稳定版本：恰好 `major.minor.patch`，无预发布后缀、无构建元数据。
    pub fn parse_strict_stable(input: &str) -> Result<Self, String> {
        let version = Self::parse(input)?;
        if !version.pre.is_empty() {
            return Err("不是正式版：不允许预发布后缀".to_string());
        }
        if !version.build.is_empty() {
            return Err("不是严格发布版本：不允许构建元数据".to_string());
        }
        Ok(version)
    }

    /// 解析严格稳定标签：只接受 `v<major>.<minor>.<patch>`。
    pub fn parse_strict_tag(tag: &str) -> Result<Self, String> {
        let rest = tag
            .strip_prefix('v')
            .ok_or_else(|| "标签必须以 v 开头".to_string())?;
        Self::parse_strict_stable(rest)
    }

    /// 是否是预发布版本（优先级低于同 core 的正式版）。
    pub fn is_prerelease(&self) -> bool {
        !self.pre.is_empty()
    }

    /// SemVer 2.0.0 第 11 节规定的优先级比较；构建元数据不参与。
    pub fn precedence(&self, other: &Self) -> Ordering {
        self.major
            .cmp(&other.major)
            .then_with(|| self.minor.cmp(&other.minor))
            .then_with(|| self.patch.cmp(&other.patch))
            .then_with(|| compare_prerelease(&self.pre, &other.pre))
    }

    /// 正式版的规范版本字符串（不含 v 前缀）；用于比较 manifest.version。
    pub fn release_version(&self) -> String {
        format!("{}.{}.{}", self.major, self.minor, self.patch)
    }

    /// 正式版的规范标签 `v<version>`。
    pub fn release_tag(&self) -> String {
        format!("v{}", self.release_version())
    }
}

impl fmt::Display for SemVer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)?;
        if !self.pre.is_empty() {
            write!(f, "-{}", self.pre.join("."))?;
        }
        if !self.build.is_empty() {
            write!(f, "+{}", self.build.join("."))?;
        }
        Ok(())
    }
}

fn parse_numeric_core(part: &str, name: &str) -> Result<u64, String> {
    if part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit()) {
        return Err(format!("{name} 必须是非负整数"));
    }
    if part.len() > 1 && part.starts_with('0') {
        return Err(format!("{name} 不能有前导零"));
    }
    part.parse::<u64>()
        .map_err(|_| format!("{name} 数值超出范围"))
}

fn parse_prerelease(tail: &str) -> Result<Vec<String>, String> {
    if tail.is_empty() {
        return Err("预发布标识不能为空".to_string());
    }
    let mut identifiers = Vec::new();
    for identifier in tail.split('.') {
        if identifier.is_empty()
            || !identifier
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        {
            return Err("预发布标识只允许字母、数字和连字符".to_string());
        }
        if identifier.bytes().all(|b| b.is_ascii_digit())
            && identifier.len() > 1
            && identifier.starts_with('0')
        {
            return Err("数字预发布标识不能有前导零".to_string());
        }
        identifiers.push(identifier.to_string());
    }
    Ok(identifiers)
}

fn parse_build(tail: &str) -> Result<Vec<String>, String> {
    if tail.is_empty() {
        return Err("构建元数据不能为空".to_string());
    }
    let mut identifiers = Vec::new();
    for identifier in tail.split('.') {
        if identifier.is_empty()
            || !identifier
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        {
            return Err("构建标识只允许字母、数字和连字符".to_string());
        }
        identifiers.push(identifier.to_string());
    }
    Ok(identifiers)
}

fn is_numeric_identifier(identifier: &str) -> bool {
    identifier.bytes().all(|b| b.is_ascii_digit())
}

fn compare_prerelease(left: &[String], right: &[String]) -> Ordering {
    match (left.is_empty(), right.is_empty()) {
        (true, true) => return Ordering::Equal,
        (true, false) => return Ordering::Greater,
        (false, true) => return Ordering::Less,
        (false, false) => {}
    }
    for (a, b) in left.iter().zip(right.iter()) {
        let a_numeric = is_numeric_identifier(a);
        let b_numeric = is_numeric_identifier(b);
        let ordering = match (a_numeric, b_numeric) {
            (true, true) => a
                .len()
                .cmp(&b.len())
                .then_with(|| a.as_bytes().cmp(b.as_bytes())),
            (true, false) => Ordering::Less,
            (false, true) => Ordering::Greater,
            (false, false) => a.as_bytes().cmp(b.as_bytes()),
        };
        if ordering != Ordering::Equal {
            return ordering;
        }
    }
    left.len().cmp(&right.len())
}
