//! 有界 ZIP 解析、路径安全与受管发行包校验/解包。
//!
//! ## 范围
//! - 不新增 zip crate：只使用离线缓存的 `flate2`（deflate 解码）与 `crc32fast`（CRC-32 校验），
//!   自行做有界的 EOCD/中央目录/本地头解析；只支持 stored（0）与 deflate（8），明确拒绝 zip64。
//! - 本模块**不负责**下载大小与清单 SHA-256 校验；调用方传入的 `archive_path` 必须已经过
//!   CR-15 下载层按清单 `size`/`sha256` 校验。
//! - 解包前必须完成路径安全、条目上限、压缩比、CRC、平台受管布局与 marker 校验；
//!   macOS 的 codesign 自洽校验在 [`extract_validated`]/[`extract_validated_with`] 解出到空目录后执行，
//!   且仅表示现有 ad-hoc 签名结构自洽，**不宣称身份可信**。
//!
//! ## 有界参数（默认值）
//! 条目数 ≤ [`MAX_ARCHIVE_ENTRIES`]、单条目解压 ≤ [`MAX_ENTRY_UNCOMPRESSED_BYTES`]、
//! 总解压 ≤ [`MAX_TOTAL_UNCOMPRESSED_BYTES`]、deflate 压缩比 ≤ [`MAX_COMPRESSION_RATIO`]（按
//! `uncompressed / compressed` 计）、归档文件自身 ≤ [`MAX_ARCHIVE_BYTES`]；可通过 [`ArchiveLimits`] 覆盖。

use crate::update::delivery::{
    InstallExpectation, InstallMarker, MAX_INSTALL_MARKER_BYTES, validate_install_marker_json,
};
use crate::update::layout::{
    self, CodesignCheck, MAX_INFO_PLIST_BYTES, MAX_SYMLINK_TARGET_BYTES, MacosCodesignVerifier,
    SystemCodesign,
};
use flate2::read::DeflateDecoder;
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::error::Error;
use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

/// 归档默认最大条目数。
pub const MAX_ARCHIVE_ENTRIES: usize = 512;
/// 归档文件自身默认大小上限。
pub const MAX_ARCHIVE_BYTES: u64 = 256 * 1024 * 1024;
/// 单个条目默认解压大小上限。
pub const MAX_ENTRY_UNCOMPRESSED_BYTES: u64 = 64 * 1024 * 1024;
/// 所有条目默认总解压大小上限。
pub const MAX_TOTAL_UNCOMPRESSED_BYTES: u64 = 128 * 1024 * 1024;
/// deflate 条目最大压缩比（解压字节 / 压缩字节）。
pub const MAX_COMPRESSION_RATIO: u64 = 100;
/// ZIP data descriptor 标志位。
const FLAG_DATA_DESCRIPTOR: u16 = 0x0008;
/// 加密相关标志位（bit 0 加密、bit 6 strong encryption、bit 13 masked header）。
const FLAG_ENCRYPTED_MASK: u16 = 0x0001 | 0x0040 | 0x2000;
/// 支持的方法：stored。
pub const METHOD_STORED: u16 = 0;
/// 支持的方法：deflate。
pub const METHOD_DEFLATE: u16 = 8;

const EOCD_SIGNATURE: u32 = 0x0605_4b50;
const CENTRAL_SIGNATURE: u32 = 0x0201_4b50;
const LOCAL_SIGNATURE: u32 = 0x0403_4b50;
const ZIP64_LOCATOR_SIGNATURE: u32 = 0x0706_4b50;
const ZIP64_EXTRA_ID: u16 = 0x0001;
const EOCD_MIN_BYTES: usize = 22;
const MAX_ZIP_COMMENT: usize = 65_535;

/// ZIP 有界校验/解包参数。默认值见本模块常量；测试可逐项覆盖。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ArchiveLimits {
    pub max_entries: usize,
    pub max_archive_bytes: u64,
    pub max_entry_uncompressed_bytes: u64,
    pub max_total_uncompressed_bytes: u64,
    pub max_compression_ratio: u64,
}

impl Default for ArchiveLimits {
    fn default() -> Self {
        Self {
            max_entries: MAX_ARCHIVE_ENTRIES,
            max_archive_bytes: MAX_ARCHIVE_BYTES,
            max_entry_uncompressed_bytes: MAX_ENTRY_UNCOMPRESSED_BYTES,
            max_total_uncompressed_bytes: MAX_TOTAL_UNCOMPRESSED_BYTES,
            max_compression_ratio: MAX_COMPRESSION_RATIO,
        }
    }
}

/// 条目类型；只允许普通文件、目录与（受限的）符号链接，其他特殊文件一律拒绝。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ArchiveEntryKind {
    File,
    Directory,
    Symlink,
}

/// 已解析且通过安全校验的 ZIP 条目元数据。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ArchiveEntry {
    /// 规范化后的相对路径（不含结尾 `/`，无 `..`/`.`/反斜杠/绝对路径/盘符）。
    pub path: String,
    pub kind: ArchiveEntryKind,
    /// 0=stored，8=deflate。
    pub method: u16,
    pub crc32: u32,
    pub compressed_size: u64,
    pub uncompressed_size: u64,
    pub local_header_offset: u64,
    /// Unix 权限位（创建主机为 Unix/macOS 时的 external_attr 高 16 位）；Windows 打包器常为 None。
    pub unix_mode: Option<u32>,
    /// 解压内容的 SHA-256（小写 hex）；目录为空串。
    pub sha256: String,
    /// 符号链接目标（已校验在归档根内且指向包内已有条目）。
    pub symlink_target: Option<String>,
}

/// ZIP 校验/解包失败分类。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ArchiveError {
    /// 读取归档文件失败。
    Io(String),
    /// 归档文件自身超过上限。
    ArchiveTooLarge { size: u64, limit: u64 },
    /// 不是 ZIP（找不到 EOCD/签名）。
    NotZip(String),
    /// 截断或越界读取。
    Truncated(String),
    /// ZIP 结构损坏或不一致。
    Malformed(String),
    /// 明确拒绝 ZIP64。
    Zip64Unsupported(String),
    /// 不支持的压缩方法。
    UnsupportedCompression { path: String, method: u16 },
    /// 拒绝加密条目。
    EncryptedEntry { path: String },
    /// 不支持的特殊文件（设备/FIFO/socket 等）或未知文件类型。
    UnsupportedEntryKind { path: String, mode: u32 },
    /// 路径不安全（绝对路径、盘符、反斜杠、`..`、控制字符、保留名等）。
    UnsafePath { path: String, reason: String },
    /// 重复条目（含大小写折叠后的重复）。
    DuplicateEntry { path: String },
    /// 文件/目录路径冲突或重复条目。
    PathConflict { path: String, other: String },
    /// 符号链接目标逃逸归档根、含非法字符或指向包外。
    SymlinkEscape {
        path: String,
        target: String,
        reason: String,
    },
    /// 条目数超过上限。
    EntryCountExceeded { count: usize, limit: usize },
    /// 单条目解压大小超过上限。
    EntryTooLarge { path: String, size: u64, limit: u64 },
    /// 总解压大小超过上限。
    TotalUncompressedTooLarge { total: u64, limit: u64 },
    /// 压缩比超过上限。
    CompressionRatioExceeded {
        path: String,
        ratio: u64,
        limit: u64,
    },
    /// 解压大小与中央目录声明不一致。
    SizeMismatch {
        path: String,
        expected: u64,
        actual: u64,
    },
    /// CRC-32 与中央目录不一致。
    CrcMismatch {
        path: String,
        expected: u32,
        actual: u32,
    },
    /// 解压 deflate 流失败（损坏压缩数据）。
    DecompressFailed { path: String, message: String },
    /// 平台受管布局、marker 或 Info.plist 校验失败。
    Layout(String),
    /// macOS codesign 自洽校验失败。
    Codesign(String),
    /// 解包目标目录不存在、非空或不是目录。
    ExtractDestination(String),
    /// 解包写文件失败。
    WriteFailed { path: String, message: String },
    /// 当前平台不支持 / 不允许创建符号链接。
    SymlinkUnsupported { path: String },
}

impl fmt::Display for ArchiveError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(message) => write!(f, "读取更新包失败：{message}"),
            Self::ArchiveTooLarge { size, limit } => {
                write!(f, "更新包文件过大（{size} 字节，上限 {limit} 字节）")
            }
            Self::NotZip(message) => write!(f, "更新包不是有效 ZIP：{message}"),
            Self::Truncated(message) => write!(f, "更新包被截断或越界：{message}"),
            Self::Malformed(message) => write!(f, "ZIP 结构无效：{message}"),
            Self::Zip64Unsupported(message) => {
                write!(f, "不支持 ZIP64 格式：{message}")
            }
            Self::UnsupportedCompression { path, method } => {
                write!(f, "条目 {path} 使用了不支持的压缩方式 {method}")
            }
            Self::EncryptedEntry { path } => write!(f, "拒绝加密条目：{path}"),
            Self::UnsupportedEntryKind { path, mode } => {
                write!(f, "条目 {path} 是特殊文件或未知文件类型（mode {mode:#o}）")
            }
            Self::UnsafePath { path, reason } => {
                write!(f, "条目路径不安全（{path:?}）：{reason}")
            }
            Self::DuplicateEntry { path } => write!(f, "更新包含重复条目：{path}"),
            Self::PathConflict { path, other } => {
                write!(f, "条目路径冲突：{path} 与 {other}")
            }
            Self::SymlinkEscape {
                path,
                target,
                reason,
            } => {
                write!(f, "符号链接 {path} -> {target} 不被允许：{reason}")
            }
            Self::EntryCountExceeded { count, limit } => {
                write!(f, "更新包条目数过多（{count}，上限 {limit}）")
            }
            Self::EntryTooLarge { path, size, limit } => {
                write!(
                    f,
                    "条目 {path} 解压后过大（{size} 字节，上限 {limit} 字节）"
                )
            }
            Self::TotalUncompressedTooLarge { total, limit } => {
                write!(f, "更新包总解压大小过大（{total} 字节，上限 {limit} 字节）")
            }
            Self::CompressionRatioExceeded { path, ratio, limit } => {
                write!(f, "条目 {path} 压缩比过高（{ratio}，上限 {limit}）")
            }
            Self::SizeMismatch {
                path,
                expected,
                actual,
            } => {
                write!(
                    f,
                    "条目 {path} 解压大小与声明不一致（期望 {expected}，实际 {actual}）"
                )
            }
            Self::CrcMismatch {
                path,
                expected,
                actual,
            } => {
                write!(
                    f,
                    "条目 {path} CRC 校验失败（期望 {expected:#010x}，实际 {actual:#010x}）"
                )
            }
            Self::DecompressFailed { path, message } => {
                write!(f, "条目 {path} 解压失败：{message}")
            }
            Self::Layout(message) => write!(f, "平台布局校验失败：{message}"),
            Self::Codesign(message) => write!(f, "codesign 自洽校验失败：{message}"),
            Self::ExtractDestination(message) => write!(f, "解包目标目录无效：{message}"),
            Self::WriteFailed { path, message } => {
                write!(f, "写入解包文件 {path} 失败：{message}")
            }
            Self::SymlinkUnsupported { path } => {
                write!(f, "当前平台不支持创建符号链接：{path}")
            }
        }
    }
}

impl Error for ArchiveError {}

fn io_err(error: io::Error, context: &str) -> ArchiveError {
    ArchiveError::Io(format!("{context}: {error}"))
}

#[derive(Clone, Debug)]
struct ParsedEntry {
    entry: ArchiveEntry,
    data_start: usize,
    data_end: usize,
    header_start: usize,
}

fn read_u16(bytes: &[u8], offset: usize) -> Result<u16, ArchiveError> {
    let slice = bytes
        .get(offset..offset + 2)
        .ok_or_else(|| ArchiveError::Truncated(format!("读取 u16 越界（offset {offset}）")))?;
    Ok(u16::from_le_bytes([slice[0], slice[1]]))
}

fn read_u32(bytes: &[u8], offset: usize) -> Result<u32, ArchiveError> {
    let slice = bytes
        .get(offset..offset + 4)
        .ok_or_else(|| ArchiveError::Truncated(format!("读取 u32 越界（offset {offset}）")))?;
    Ok(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

fn check_extra_fields(path: &str, extra: &[u8]) -> Result<(), ArchiveError> {
    let mut offset = 0usize;
    while offset < extra.len() {
        if offset + 4 > extra.len() {
            return Err(ArchiveError::Malformed(format!(
                "条目 {path} 的 extra 字段被截断"
            )));
        }
        let id = read_u16(extra, offset)?;
        let size = read_u16(extra, offset + 2)? as usize;
        let data_start = offset + 4;
        let data_end = data_start + size;
        if data_end > extra.len() {
            return Err(ArchiveError::Malformed(format!(
                "条目 {path} 的 extra 字段长度越界"
            )));
        }
        if id == ZIP64_EXTRA_ID {
            return Err(ArchiveError::Zip64Unsupported(format!(
                "条目 {path} 含 ZIP64 extra 字段"
            )));
        }
        offset = data_end;
    }
    Ok(())
}

/// 校验并规范化 ZIP 内路径；返回（规范化路径，是否以 `/` 结尾）。
fn normalize_entry_path(raw: &str) -> Result<(String, bool), ArchiveError> {
    if raw.is_empty() {
        return Err(ArchiveError::UnsafePath {
            path: raw.to_string(),
            reason: "条目名称为空".to_string(),
        });
    }
    if raw.chars().any(|c| c.is_control()) {
        return Err(ArchiveError::UnsafePath {
            path: raw.to_string(),
            reason: "包含控制字符".to_string(),
        });
    }
    if raw.contains('\\') {
        return Err(ArchiveError::UnsafePath {
            path: raw.to_string(),
            reason: "不允许反斜杠路径".to_string(),
        });
    }
    if raw.starts_with('/') {
        return Err(ArchiveError::UnsafePath {
            path: raw.to_string(),
            reason: "不允许绝对路径".to_string(),
        });
    }
    let bytes = raw.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        return Err(ArchiveError::UnsafePath {
            path: raw.to_string(),
            reason: "不允许盘符路径".to_string(),
        });
    }
    let trailing_slash = raw.ends_with('/');
    let trimmed = if trailing_slash {
        &raw[..raw.len() - 1]
    } else {
        raw
    };
    if trimmed.is_empty() {
        return Err(ArchiveError::UnsafePath {
            path: raw.to_string(),
            reason: "路径为空".to_string(),
        });
    }
    if trimmed.contains("//") {
        return Err(ArchiveError::UnsafePath {
            path: raw.to_string(),
            reason: "包含空路径段".to_string(),
        });
    }
    for segment in trimmed.split('/') {
        if segment.is_empty() || segment == "." || segment == ".." {
            return Err(ArchiveError::UnsafePath {
                path: raw.to_string(),
                reason: format!("包含非法路径段 {segment:?}"),
            });
        }
        if segment.contains(':') {
            return Err(ArchiveError::UnsafePath {
                path: raw.to_string(),
                reason: "包含冒号（可能的盘符/替代数据流）".to_string(),
            });
        }
        if segment.ends_with('.') || segment.ends_with(' ') {
            return Err(ArchiveError::UnsafePath {
                path: raw.to_string(),
                reason: "路径段以点或空格结尾".to_string(),
            });
        }
        if is_windows_reserved_name(segment) {
            return Err(ArchiveError::UnsafePath {
                path: raw.to_string(),
                reason: format!("路径段 {segment:?} 为 Windows 保留设备名"),
            });
        }
    }
    Ok((trimmed.to_string(), trailing_slash))
}

fn is_windows_reserved_name(segment: &str) -> bool {
    let stem = segment
        .split('.')
        .next()
        .unwrap_or(segment)
        .trim_end_matches([' ', '.']);
    let upper = stem.to_ascii_uppercase();
    matches!(
        upper.as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    )
}

fn classify_entry_kind(
    path: &str,
    version_made_by: u16,
    external_attr: u32,
    trailing_slash: bool,
) -> Result<(ArchiveEntryKind, Option<u32>), ArchiveError> {
    let host_system = (version_made_by >> 8) as u8;
    let is_unix_host = host_system == 3 || host_system == 19;
    if is_unix_host {
        let mode = (external_attr >> 16) & 0xFFFF;
        let file_type = mode & 0o170000;
        let kind = match file_type {
            0o040000 => ArchiveEntryKind::Directory,
            0o100000 => {
                if trailing_slash {
                    return Err(ArchiveError::Malformed(format!(
                        "条目 {path} 以 / 结尾却标记为普通文件"
                    )));
                }
                ArchiveEntryKind::File
            }
            0o120000 => {
                if trailing_slash {
                    return Err(ArchiveError::Malformed(format!(
                        "符号链接条目 {path} 不应以 / 结尾"
                    )));
                }
                ArchiveEntryKind::Symlink
            }
            0 => {
                if trailing_slash {
                    ArchiveEntryKind::Directory
                } else {
                    ArchiveEntryKind::File
                }
            }
            _ => {
                return Err(ArchiveError::UnsupportedEntryKind {
                    path: path.to_string(),
                    mode,
                });
            }
        };
        Ok((kind, Some(mode)))
    } else {
        let dos_dir = (external_attr & 0x10) != 0;
        if trailing_slash || dos_dir {
            Ok((ArchiveEntryKind::Directory, None))
        } else {
            Ok((ArchiveEntryKind::File, None))
        }
    }
}

fn find_eocd(bytes: &[u8]) -> Result<usize, ArchiveError> {
    if bytes.len() < EOCD_MIN_BYTES {
        return Err(ArchiveError::NotZip("文件过短，不足 EOCD 长度".to_string()));
    }
    let min_start = bytes.len().saturating_sub(EOCD_MIN_BYTES + MAX_ZIP_COMMENT);
    let mut position = bytes.len() - EOCD_MIN_BYTES;
    loop {
        if bytes[position..position + 4] == EOCD_SIGNATURE.to_le_bytes() {
            let comment_len = read_u16(bytes, position + 20)? as usize;
            if position + EOCD_MIN_BYTES + comment_len == bytes.len() {
                return Ok(position);
            }
        }
        if position == min_start {
            break;
        }
        position -= 1;
    }
    Err(ArchiveError::NotZip(
        "找不到有效的 ZIP 结束记录".to_string(),
    ))
}

/// 读取归档文件并限制其最大字节数；不负责下载摘要校验。
fn read_archive_file(path: &Path, limits: &ArchiveLimits) -> Result<Vec<u8>, ArchiveError> {
    let metadata = fs::metadata(path)
        .map_err(|error| io_err(error, &format!("读取 {} 元数据", path.display())))?;
    if !metadata.is_file() {
        return Err(ArchiveError::Io(format!("{} 不是普通文件", path.display())));
    }
    if metadata.len() > limits.max_archive_bytes {
        return Err(ArchiveError::ArchiveTooLarge {
            size: metadata.len(),
            limit: limits.max_archive_bytes,
        });
    }
    let bytes =
        fs::read(path).map_err(|error| io_err(error, &format!("读取 {}", path.display())))?;
    if bytes.len() as u64 > limits.max_archive_bytes {
        return Err(ArchiveError::ArchiveTooLarge {
            size: bytes.len() as u64,
            limit: limits.max_archive_bytes,
        });
    }
    Ok(bytes)
}

fn hex_sha256(data: &[u8]) -> String {
    let digest = Sha256::digest(data);
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(out, "{byte:02x}");
    }
    out
}

fn parse_eocd(bytes: &[u8], limits: &ArchiveLimits) -> Result<(usize, usize, usize), ArchiveError> {
    let eocd_pos = find_eocd(bytes)?;
    if eocd_pos >= 20 && read_u32(bytes, eocd_pos - 20)? == ZIP64_LOCATOR_SIGNATURE {
        return Err(ArchiveError::Zip64Unsupported(
            "检测到 ZIP64 定位器".to_string(),
        ));
    }
    let disk_number = read_u16(bytes, eocd_pos + 4)?;
    let cd_disk = read_u16(bytes, eocd_pos + 6)?;
    let entries_on_disk = read_u16(bytes, eocd_pos + 8)?;
    let total_entries = read_u16(bytes, eocd_pos + 10)?;
    let cd_size = read_u32(bytes, eocd_pos + 12)?;
    let cd_offset = read_u32(bytes, eocd_pos + 16)?;
    if disk_number != 0 || cd_disk != 0 {
        return Err(ArchiveError::Malformed("不支持多卷 ZIP".to_string()));
    }
    if total_entries == 0xFFFF
        || entries_on_disk == 0xFFFF
        || cd_size == 0xFFFF_FFFF
        || cd_offset == 0xFFFF_FFFF
    {
        return Err(ArchiveError::Zip64Unsupported(
            "EOCD 使用 ZIP64 哨兵值".to_string(),
        ));
    }
    if entries_on_disk != total_entries {
        return Err(ArchiveError::Malformed("EOCD 条目计数不一致".to_string()));
    }
    let entry_count = total_entries as usize;
    if entry_count > limits.max_entries {
        return Err(ArchiveError::EntryCountExceeded {
            count: entry_count,
            limit: limits.max_entries,
        });
    }
    let cd_start = cd_offset as usize;
    let cd_size = cd_size as usize;
    let cd_end = cd_start
        .checked_add(cd_size)
        .ok_or_else(|| ArchiveError::Malformed("中央目录大小溢出".to_string()))?;
    if cd_end != eocd_pos {
        return Err(ArchiveError::Malformed(format!(
            "中央目录偏移/大小与结束记录不一致（可能被截断或损坏）：中央目录结束 {cd_end}，EOCD {eocd_pos}"
        )));
    }
    Ok((eocd_pos, cd_start, entry_count))
}

fn parse_entries(bytes: &[u8], limits: &ArchiveLimits) -> Result<Vec<ParsedEntry>, ArchiveError> {
    let (eocd_pos, cd_start, total_entries) = parse_eocd(bytes, limits)?;
    let mut entries: Vec<ParsedEntry> = Vec::with_capacity(total_entries);
    let mut seen_lower: HashMap<String, String> = HashMap::new();
    let mut total_uncompressed: u64 = 0;
    let mut pos = cd_start;
    for _index in 0..total_entries {
        if pos.checked_add(46).is_none_or(|end| end > eocd_pos) {
            return Err(ArchiveError::Truncated("中央目录条目被截断".to_string()));
        }
        if read_u32(bytes, pos)? != CENTRAL_SIGNATURE {
            return Err(ArchiveError::Malformed(format!(
                "中央目录签名无效（offset {pos}）"
            )));
        }
        let version_made_by = read_u16(bytes, pos + 4)?;
        let flags = read_u16(bytes, pos + 8)?;
        let method = read_u16(bytes, pos + 10)?;
        let crc32 = read_u32(bytes, pos + 16)?;
        let compressed_size = read_u32(bytes, pos + 20)? as u64;
        let uncompressed_size = read_u32(bytes, pos + 24)? as u64;
        let name_len = read_u16(bytes, pos + 28)? as usize;
        let extra_len = read_u16(bytes, pos + 30)? as usize;
        let comment_len = read_u16(bytes, pos + 32)? as usize;
        let disk_start = read_u16(bytes, pos + 34)?;
        let external_attr = read_u32(bytes, pos + 38)?;
        let local_header_offset = read_u32(bytes, pos + 42)? as u64;
        let name_start = pos + 46;
        let name_end = name_start
            .checked_add(name_len)
            .ok_or_else(|| ArchiveError::Malformed("条目名长度溢出".to_string()))?;
        let extra_end = name_end
            .checked_add(extra_len)
            .ok_or_else(|| ArchiveError::Malformed("extra 字段长度溢出".to_string()))?;
        let header_end = extra_end
            .checked_add(comment_len)
            .ok_or_else(|| ArchiveError::Malformed("条目注释长度溢出".to_string()))?;
        if header_end > eocd_pos {
            return Err(ArchiveError::Truncated(
                "中央目录条目越过中央目录末尾".to_string(),
            ));
        }
        let name_bytes = &bytes[name_start..name_end];
        let raw_name = std::str::from_utf8(name_bytes).map_err(|_| ArchiveError::UnsafePath {
            path: String::from_utf8_lossy(name_bytes).into_owned(),
            reason: "条目名称不是有效 UTF-8".to_string(),
        })?;
        let (path, trailing_slash) = normalize_entry_path(raw_name)?;
        let extra = &bytes[name_end..extra_end];
        check_extra_fields(&path, extra)?;
        if disk_start != 0 {
            return Err(ArchiveError::Malformed(format!(
                "条目 {path} 位于多卷磁盘，不受支持"
            )));
        }
        if (flags & FLAG_ENCRYPTED_MASK) != 0 {
            return Err(ArchiveError::EncryptedEntry { path });
        }
        if method != METHOD_STORED && method != METHOD_DEFLATE {
            return Err(ArchiveError::UnsupportedCompression { path, method });
        }
        let (kind, unix_mode) =
            classify_entry_kind(&path, version_made_by, external_attr, trailing_slash)?;
        let lower = path.to_ascii_lowercase();
        if let Some(existing) = seen_lower.get(&lower) {
            if existing == &path {
                return Err(ArchiveError::DuplicateEntry { path });
            }
            return Err(ArchiveError::DuplicateEntry {
                path: format!("{path}（与 {existing} 大小写冲突）"),
            });
        }
        seen_lower.insert(lower, path.clone());
        if uncompressed_size > limits.max_entry_uncompressed_bytes {
            return Err(ArchiveError::EntryTooLarge {
                path: path.clone(),
                size: uncompressed_size,
                limit: limits.max_entry_uncompressed_bytes,
            });
        }
        if method == METHOD_STORED && compressed_size != uncompressed_size {
            return Err(ArchiveError::SizeMismatch {
                path: path.clone(),
                expected: uncompressed_size,
                actual: compressed_size,
            });
        }
        if method == METHOD_DEFLATE && uncompressed_size > 0 {
            let ratio = if compressed_size == 0 {
                u64::MAX
            } else {
                uncompressed_size.div_ceil(compressed_size)
            };
            if ratio > limits.max_compression_ratio {
                return Err(ArchiveError::CompressionRatioExceeded {
                    path: path.clone(),
                    ratio,
                    limit: limits.max_compression_ratio,
                });
            }
        }
        total_uncompressed = total_uncompressed.checked_add(uncompressed_size).ok_or(
            ArchiveError::TotalUncompressedTooLarge {
                total: u64::MAX,
                limit: limits.max_total_uncompressed_bytes,
            },
        )?;
        if total_uncompressed > limits.max_total_uncompressed_bytes {
            return Err(ArchiveError::TotalUncompressedTooLarge {
                total: total_uncompressed,
                limit: limits.max_total_uncompressed_bytes,
            });
        }
        let local_offset = local_header_offset as usize;
        if local_offset >= cd_start
            || local_offset
                .checked_add(30)
                .is_none_or(|end| end > cd_start)
        {
            return Err(ArchiveError::Truncated(format!(
                "条目 {path} 的本地头偏移越界"
            )));
        }
        if read_u32(bytes, local_offset)? != LOCAL_SIGNATURE {
            return Err(ArchiveError::Malformed(format!(
                "条目 {path} 的本地头签名无效"
            )));
        }
        let local_flags = read_u16(bytes, local_offset + 6)?;
        let local_method = read_u16(bytes, local_offset + 8)?;
        let local_crc = read_u32(bytes, local_offset + 14)?;
        let local_compressed = read_u32(bytes, local_offset + 18)? as u64;
        let local_uncompressed = read_u32(bytes, local_offset + 22)? as u64;
        let local_name_len = read_u16(bytes, local_offset + 26)? as usize;
        let local_extra_len = read_u16(bytes, local_offset + 28)? as usize;
        let local_name_start = local_offset + 30;
        let local_name_end = local_name_start
            .checked_add(local_name_len)
            .ok_or_else(|| ArchiveError::Malformed("本地头条目名长度溢出".to_string()))?;
        let local_extra_end = local_name_end
            .checked_add(local_extra_len)
            .ok_or_else(|| ArchiveError::Malformed("本地头 extra 长度溢出".to_string()))?;
        if local_extra_end > cd_start {
            return Err(ArchiveError::Truncated(format!(
                "条目 {path} 的本地头越过中央目录起点"
            )));
        }
        if &bytes[local_name_start..local_name_end] != name_bytes {
            return Err(ArchiveError::Malformed(format!(
                "条目 {path} 的本地头名称与中央目录不一致"
            )));
        }
        check_extra_fields(&path, &bytes[local_name_end..local_extra_end])?;
        if local_method != method {
            return Err(ArchiveError::Malformed(format!(
                "条目 {path} 的本地头压缩方式与中央目录不一致"
            )));
        }
        if (local_flags & FLAG_ENCRYPTED_MASK) != 0 {
            return Err(ArchiveError::EncryptedEntry { path });
        }
        if (flags & FLAG_DATA_DESCRIPTOR) == 0
            && (local_flags & FLAG_DATA_DESCRIPTOR) == 0
            && (local_crc != crc32
                || local_compressed != compressed_size
                || local_uncompressed != uncompressed_size)
        {
            return Err(ArchiveError::Malformed(format!(
                "条目 {path} 的本地头大小/CRC 与中央目录不一致"
            )));
        }
        let data_start = local_extra_end;
        let data_end = data_start
            .checked_add(compressed_size as usize)
            .ok_or_else(|| ArchiveError::Truncated(format!("条目 {path} 数据大小溢出")))?;
        if data_end > cd_start {
            return Err(ArchiveError::Truncated(format!(
                "条目 {path} 的数据越过中央目录起点"
            )));
        }
        entries.push(ParsedEntry {
            entry: ArchiveEntry {
                path,
                kind,
                method,
                crc32,
                compressed_size,
                uncompressed_size,
                local_header_offset,
                unix_mode,
                sha256: String::new(),
                symlink_target: None,
            },
            data_start,
            data_end,
            header_start: local_offset,
        });
        pos = header_end;
    }
    if pos != eocd_pos {
        return Err(ArchiveError::Malformed(
            "中央目录长度与 EOCD 声明不一致".to_string(),
        ));
    }
    let mut ranges: Vec<(usize, usize)> = entries
        .iter()
        .map(|entry| (entry.header_start, entry.data_end))
        .collect();
    ranges.sort_unstable();
    for pair in ranges.windows(2) {
        if pair[1].0 < pair[0].1 {
            return Err(ArchiveError::Malformed("本地条目区域发生重叠".to_string()));
        }
    }
    let mut lower_kinds: HashMap<String, (String, ArchiveEntryKind)> = HashMap::new();
    for parsed in &entries {
        lower_kinds.insert(
            parsed.entry.path.to_ascii_lowercase(),
            (parsed.entry.path.clone(), parsed.entry.kind),
        );
    }
    for parsed in &entries {
        let path = parsed.entry.path.as_str();
        let segments: Vec<&str> = path.split('/').collect();
        let mut prefix = String::new();
        for (index, segment) in segments.iter().enumerate() {
            if index + 1 == segments.len() {
                break;
            }
            if index > 0 {
                prefix.push('/');
            }
            prefix.push_str(segment);
            if let Some((ancestor, ancestor_kind)) = lower_kinds.get(&prefix.to_ascii_lowercase())
                && *ancestor_kind != ArchiveEntryKind::Directory
            {
                return Err(ArchiveError::PathConflict {
                    path: ancestor.clone(),
                    other: path.to_string(),
                });
            }
        }
    }
    Ok(entries)
}

fn decode_payload(
    data: &[u8],
    method: u16,
    uncompressed_size: u64,
    path: &str,
) -> Result<Vec<u8>, ArchiveError> {
    match method {
        METHOD_STORED => {
            if data.len() as u64 != uncompressed_size {
                return Err(ArchiveError::SizeMismatch {
                    path: path.to_string(),
                    expected: uncompressed_size,
                    actual: data.len() as u64,
                });
            }
            Ok(data.to_vec())
        }
        METHOD_DEFLATE => {
            let mut out = Vec::new();
            let mut decoder = DeflateDecoder::new(data).take(uncompressed_size.saturating_add(1));
            decoder
                .read_to_end(&mut out)
                .map_err(|error| ArchiveError::DecompressFailed {
                    path: path.to_string(),
                    message: error.to_string(),
                })?;
            Ok(out)
        }
        other => Err(ArchiveError::UnsupportedCompression {
            path: path.to_string(),
            method: other,
        }),
    }
}

fn resolve_symlink_target(link_path: &str, raw_target: &str) -> Result<String, ArchiveError> {
    let fail = |reason: &str| ArchiveError::SymlinkEscape {
        path: link_path.to_string(),
        target: raw_target.to_string(),
        reason: reason.to_string(),
    };
    if raw_target.is_empty() {
        return Err(fail("符号链接目标为空"));
    }
    if raw_target.chars().any(|c| c.is_control()) {
        return Err(fail("符号链接目标包含控制字符"));
    }
    if raw_target.contains('\\') {
        return Err(fail("符号链接目标包含反斜杠"));
    }
    if raw_target.starts_with('/') {
        return Err(fail("符号链接目标是绝对路径"));
    }
    let trimmed = raw_target.trim_end_matches('/');
    if trimmed.is_empty() {
        return Err(fail("符号链接目标指向归档根"));
    }
    let bytes = trimmed.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        return Err(fail("符号链接目标包含盘符"));
    }
    let link_parent = match link_path.rsplit_once('/') {
        Some((parent, _)) if !parent.is_empty() => parent,
        _ => "",
    };
    let mut resolved: Vec<&str> = if link_parent.is_empty() {
        Vec::new()
    } else {
        link_parent.split('/').collect()
    };
    for segment in trimmed.split('/') {
        if segment.is_empty() {
            return Err(fail("符号链接目标包含空路径段"));
        }
        if segment == "." {
            continue;
        }
        if segment == ".." {
            if resolved.pop().is_none() {
                return Err(fail("符号链接目标逃逸归档根"));
            }
            continue;
        }
        if segment.contains(':') {
            return Err(fail("符号链接目标路径段含冒号"));
        }
        resolved.push(segment);
    }
    if resolved.is_empty() {
        return Err(fail("符号链接目标指向归档根"));
    }
    Ok(resolved.join("/"))
}

fn verify_contents(bytes: &[u8], parsed: &mut [ParsedEntry]) -> Result<(), ArchiveError> {
    for parsed_entry in parsed.iter_mut() {
        let path = parsed_entry.entry.path.clone();
        let kind = parsed_entry.entry.kind;
        if kind == ArchiveEntryKind::Directory {
            if parsed_entry.entry.compressed_size != 0
                || parsed_entry.entry.uncompressed_size != 0
                || parsed_entry.entry.crc32 != 0
            {
                return Err(ArchiveError::Malformed(format!(
                    "目录条目 {path} 不应包含数据"
                )));
            }
            continue;
        }
        if kind == ArchiveEntryKind::Symlink
            && parsed_entry.entry.uncompressed_size > MAX_SYMLINK_TARGET_BYTES
        {
            return Err(ArchiveError::EntryTooLarge {
                path: path.clone(),
                size: parsed_entry.entry.uncompressed_size,
                limit: MAX_SYMLINK_TARGET_BYTES,
            });
        }
        let data = &bytes[parsed_entry.data_start..parsed_entry.data_end];
        let payload = decode_payload(
            data,
            parsed_entry.entry.method,
            parsed_entry.entry.uncompressed_size,
            &path,
        )?;
        if payload.len() as u64 != parsed_entry.entry.uncompressed_size {
            return Err(ArchiveError::SizeMismatch {
                path: path.clone(),
                expected: parsed_entry.entry.uncompressed_size,
                actual: payload.len() as u64,
            });
        }
        let actual_crc = crc32fast::hash(&payload);
        if actual_crc != parsed_entry.entry.crc32 {
            return Err(ArchiveError::CrcMismatch {
                path: path.clone(),
                expected: parsed_entry.entry.crc32,
                actual: actual_crc,
            });
        }
        parsed_entry.entry.sha256 = hex_sha256(&payload);
        if kind == ArchiveEntryKind::Symlink {
            let target = String::from_utf8(payload).map_err(|_| ArchiveError::SymlinkEscape {
                path: path.clone(),
                target: String::new(),
                reason: "符号链接目标不是有效 UTF-8".to_string(),
            })?;
            let resolved = resolve_symlink_target(&path, &target)?;
            if resolved == path {
                return Err(ArchiveError::SymlinkEscape {
                    path: path.clone(),
                    target,
                    reason: "符号链接指向自身".to_string(),
                });
            }
            parsed_entry.entry.symlink_target = Some(resolved);
        }
    }
    let mut regular_paths: HashSet<String> = HashSet::new();
    let mut symlink_paths: HashSet<String> = HashSet::new();
    for parsed_entry in parsed.iter() {
        if parsed_entry.entry.kind == ArchiveEntryKind::Symlink {
            symlink_paths.insert(parsed_entry.entry.path.clone());
        } else {
            regular_paths.insert(parsed_entry.entry.path.clone());
        }
    }
    for parsed_entry in parsed.iter() {
        if let Some(target) = &parsed_entry.entry.symlink_target {
            if symlink_paths.contains(target) {
                return Err(ArchiveError::SymlinkEscape {
                    path: parsed_entry.entry.path.clone(),
                    target: target.clone(),
                    reason: "符号链接目标为另一个符号链接".to_string(),
                });
            }
            if !regular_paths.contains(target) {
                return Err(ArchiveError::SymlinkEscape {
                    path: parsed_entry.entry.path.clone(),
                    target: target.clone(),
                    reason: "符号链接目标不在归档内".to_string(),
                });
            }
        }
    }
    Ok(())
}

/// 通过 ZIP 结构/内容/路径安全/平台布局/marker/Info.plist 校验后的归档摘要。
/// 不包含 codesign 结论；需要对已解出的 macOS `.app` 做 codesign 自洽验证时请用
/// [`extract_validated`] 或 [`extract_validated_with`]。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ValidatedArchive {
    /// 构造归档期望时使用的版本、平台、架构与入口（已校验）。
    pub expectation: InstallExpectation,
    /// 已通过 delivery 语义校验的受管安装标识。
    pub marker: InstallMarker,
    /// 已按归档内顺序排列的条目清单（路径已规范化、sha256 已计算）。
    pub entries: Vec<ArchiveEntry>,
    /// 所有条目解压后大小之和。
    pub total_uncompressed_bytes: u64,
    /// 归档文件本身的 SHA-256（小写 hex）；仅供记录，不替代上层清单校验。
    pub archive_sha256: String,
    /// macOS `Info.plist` 中解析到的版本值（Windows 包或无法解析时为 None）。
    pub info_plist_version: Option<String>,
}

/// 解包校验结果：校验摘要、目标目录与 codesign 结论。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExtractedArchive {
    pub archive: ValidatedArchive,
    /// 实际写入的目录（调用方必须传入空目录或不存在路径）。
    pub destination: PathBuf,
    /// macOS 为 `VerifiedSelfConsistent`/`SkippedNotMacOs`/`SkippedUnavailable`；Windows 为 `NotApplicable`。
    pub codesign: CodesignCheck,
}

fn analyze_archive(
    bytes: &[u8],
    expectation: &InstallExpectation,
    limits: &ArchiveLimits,
) -> Result<(ValidatedArchive, Vec<ParsedEntry>), ArchiveError> {
    expectation.validate().map_err(ArchiveError::Layout)?;
    if bytes.len() as u64 > limits.max_archive_bytes {
        return Err(ArchiveError::ArchiveTooLarge {
            size: bytes.len() as u64,
            limit: limits.max_archive_bytes,
        });
    }
    let mut parsed = parse_entries(bytes, limits)?;
    verify_contents(bytes, &mut parsed)?;
    let entries: Vec<ArchiveEntry> = parsed.iter().map(|entry| entry.entry.clone()).collect();
    layout::validate_packaged_entries(expectation, &entries).map_err(ArchiveError::Layout)?;
    let platform = expectation.platform.as_str();
    let marker_path = layout::marker_archive_path(platform)
        .ok_or_else(|| ArchiveError::Layout(format!("不支持的更新平台标识：{platform}")))?;
    let marker_entry = parsed
        .iter()
        .find(|entry| entry.entry.path == marker_path)
        .ok_or_else(|| ArchiveError::Layout(format!("发行包缺少受管安装标识：{marker_path}")))?;
    if marker_entry.entry.kind != ArchiveEntryKind::File {
        return Err(ArchiveError::Layout(format!(
            "受管安装标识 {marker_path} 必须是普通文件"
        )));
    }
    if marker_entry.entry.uncompressed_size > MAX_INSTALL_MARKER_BYTES {
        return Err(ArchiveError::Layout(format!(
            "受管安装标识 {marker_path} 超过大小上限"
        )));
    }
    let marker_data = &bytes[marker_entry.data_start..marker_entry.data_end];
    let marker_payload = decode_payload(
        marker_data,
        marker_entry.entry.method,
        marker_entry.entry.uncompressed_size,
        marker_path,
    )?;
    let marker_raw = std::str::from_utf8(&marker_payload)
        .map_err(|_| ArchiveError::Layout(format!("{marker_path} 不是有效 UTF-8")))?;
    let marker = validate_install_marker_json(marker_raw, expectation)
        .map_err(|error| ArchiveError::Layout(format!("{marker_path} 无效：{error}")))?;
    let mut info_plist_version: Option<String> = None;
    if platform == "macos-x64" || platform == "macos-arm64" {
        let plist_path = layout::MACOS_INFO_PLIST_ARCHIVE_PATH;
        let plist_entry = parsed
            .iter()
            .find(|entry| entry.entry.path == plist_path)
            .ok_or_else(|| ArchiveError::Layout(format!("发行包缺少必需条目：{plist_path}")))?;
        if plist_entry.entry.kind != ArchiveEntryKind::File {
            return Err(ArchiveError::Layout(format!("{plist_path} 必须是普通文件")));
        }
        if plist_entry.entry.uncompressed_size > MAX_INFO_PLIST_BYTES {
            return Err(ArchiveError::Layout(format!("{plist_path} 超过大小上限")));
        }
        let plist_data = &bytes[plist_entry.data_start..plist_entry.data_end];
        let plist_payload = decode_payload(
            plist_data,
            plist_entry.entry.method,
            plist_entry.entry.uncompressed_size,
            plist_path,
        )?;
        if let Ok(text) = std::str::from_utf8(&plist_payload) {
            info_plist_version =
                layout::validate_macos_info_plist_version(text, &expectation.version)
                    .map_err(ArchiveError::Layout)?;
        }
    }
    let total_uncompressed_bytes: u64 = entries.iter().map(|entry| entry.uncompressed_size).sum();
    let validated = ValidatedArchive {
        expectation: expectation.clone(),
        marker,
        entries,
        total_uncompressed_bytes,
        archive_sha256: hex_sha256(bytes),
        info_plist_version,
    };
    Ok((validated, parsed))
}

/// 校验受管更新包（仅元数据/内容/布局/marker/Info.plist，不执行 codesign、不解包）。
///
/// `archive_path` 必须已由上层（CR-15 下载层）按发布清单的 `size`/`sha256` 校验；
/// 本函数不访问网络、不安装任何内容。完整校验（含解包后 macOS codesign 自洽验证）
/// 请使用 [`extract_validated`]。
pub fn inspect_archive(
    archive_path: &Path,
    expectation: &InstallExpectation,
) -> Result<ValidatedArchive, ArchiveError> {
    inspect_archive_with(archive_path, expectation, &ArchiveLimits::default())
}

/// 带自定义有界限值的 [`inspect_archive`]。
pub fn inspect_archive_with(
    archive_path: &Path,
    expectation: &InstallExpectation,
    limits: &ArchiveLimits,
) -> Result<ValidatedArchive, ArchiveError> {
    let bytes = read_archive_file(archive_path, limits)?;
    let (validated, _parsed) = analyze_archive(&bytes, expectation, limits)?;
    Ok(validated)
}

/// 完整校验并解包到空目标目录；Windows 不执行 codesign，macOS 解包后以系统
/// `/usr/bin/codesign --verify --deep --strict` 验证 ad-hoc 签名结构自洽（仅在 macOS 且
/// 该二进制存在时执行，否则按 `SkippedNotMacOs`/`SkippedUnavailable` 记录，不宣称身份可信）。
///
/// 目标目录必须不存在或为空目录；解包逐项路径均已在归档内规范化并限制在目标目录内。
/// 失败时可能留下部分已写入文件，调用方应使用独立暂存目录并在失败时清理。
pub fn extract_validated(
    archive_path: &Path,
    expectation: &InstallExpectation,
    destination: &Path,
) -> Result<ExtractedArchive, ArchiveError> {
    extract_validated_with(
        archive_path,
        expectation,
        destination,
        &ArchiveLimits::default(),
        &SystemCodesign,
    )
}

/// 带自定义有界限值与可注入 codesign 验证器的 [`extract_validated`]（供测试与后续任务使用）。
pub fn extract_validated_with(
    archive_path: &Path,
    expectation: &InstallExpectation,
    destination: &Path,
    limits: &ArchiveLimits,
    codesign: &dyn MacosCodesignVerifier,
) -> Result<ExtractedArchive, ArchiveError> {
    let bytes = read_archive_file(archive_path, limits)?;
    let (validated, parsed) = analyze_archive(&bytes, expectation, limits)?;
    prepare_destination(destination)?;
    write_entries(&bytes, &parsed, destination)?;
    let codesign_check = match expectation.platform.as_str() {
        "macos-x64" | "macos-arm64" => {
            let app_dir = destination.join(layout::MACOS_APP_BUNDLE_DIR_ENTRY);
            layout::verify_macos_app_bundle(&app_dir, codesign).map_err(ArchiveError::Codesign)?
        }
        _ => CodesignCheck::NotApplicable,
    };
    Ok(ExtractedArchive {
        archive: validated,
        destination: destination.to_path_buf(),
        codesign: codesign_check,
    })
}

fn prepare_destination(destination: &Path) -> Result<(), ArchiveError> {
    match fs::symlink_metadata(destination) {
        Ok(metadata) => {
            if !metadata.is_dir() {
                return Err(ArchiveError::ExtractDestination(format!(
                    "{} 不是目录",
                    destination.display()
                )));
            }
            let mut entries = fs::read_dir(destination).map_err(|error| {
                ArchiveError::ExtractDestination(format!(
                    "读取解包目标目录 {} 失败：{error}",
                    destination.display()
                ))
            })?;
            if entries.next().is_some() {
                return Err(ArchiveError::ExtractDestination(format!(
                    "解包目标目录 {} 非空",
                    destination.display()
                )));
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            fs::create_dir_all(destination).map_err(|error| {
                ArchiveError::ExtractDestination(format!(
                    "创建解包目标目录 {} 失败：{error}",
                    destination.display()
                ))
            })?;
        }
        Err(error) => {
            return Err(ArchiveError::ExtractDestination(format!(
                "检查解包目标目录 {} 失败：{error}",
                destination.display()
            )));
        }
    }
    Ok(())
}

fn join_relative(destination: &Path, relative: &str) -> PathBuf {
    let mut out = destination.to_path_buf();
    for segment in relative.split('/') {
        out.push(segment);
    }
    out
}

#[cfg(unix)]
fn relative_path_between(link_path: &str, resolved_target: &str) -> String {
    let parent: Vec<&str> = match link_path.rsplit_once('/') {
        Some((parent, _)) if !parent.is_empty() => parent.split('/').collect(),
        _ => Vec::new(),
    };
    let target_segments: Vec<&str> = resolved_target.split('/').collect();
    let common = parent
        .iter()
        .zip(target_segments.iter())
        .take_while(|(left, right)| left == right)
        .count();
    let mut parts: Vec<String> = Vec::new();
    for _ in common..parent.len() {
        parts.push("..".to_string());
    }
    for segment in &target_segments[common..] {
        parts.push((*segment).to_string());
    }
    if parts.is_empty() {
        ".".to_string()
    } else {
        parts.join("/")
    }
}

fn write_entries(
    bytes: &[u8],
    parsed: &[ParsedEntry],
    destination: &Path,
) -> Result<(), ArchiveError> {
    for parsed_entry in parsed
        .iter()
        .filter(|entry| entry.entry.kind == ArchiveEntryKind::Directory)
    {
        let out = join_relative(destination, &parsed_entry.entry.path);
        fs::create_dir_all(&out).map_err(|error| ArchiveError::WriteFailed {
            path: parsed_entry.entry.path.clone(),
            message: format!("创建目录失败：{error}"),
        })?;
    }
    for parsed_entry in parsed
        .iter()
        .filter(|entry| entry.entry.kind == ArchiveEntryKind::File)
    {
        let path = parsed_entry.entry.path.as_str();
        let data = &bytes[parsed_entry.data_start..parsed_entry.data_end];
        let payload = decode_payload(
            data,
            parsed_entry.entry.method,
            parsed_entry.entry.uncompressed_size,
            path,
        )?;
        if payload.len() as u64 != parsed_entry.entry.uncompressed_size {
            return Err(ArchiveError::SizeMismatch {
                path: path.to_string(),
                expected: parsed_entry.entry.uncompressed_size,
                actual: payload.len() as u64,
            });
        }
        let out = join_relative(destination, path);
        if let Some(parent) = out.parent() {
            fs::create_dir_all(parent).map_err(|error| ArchiveError::WriteFailed {
                path: path.to_string(),
                message: format!("创建父目录失败：{error}"),
            })?;
        }
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&out)
            .map_err(|error| ArchiveError::WriteFailed {
                path: path.to_string(),
                message: format!("创建文件失败：{error}"),
            })?;
        file.write_all(&payload)
            .map_err(|error| ArchiveError::WriteFailed {
                path: path.to_string(),
                message: format!("写入文件失败：{error}"),
            })?;
        file.flush().map_err(|error| ArchiveError::WriteFailed {
            path: path.to_string(),
            message: format!("刷新文件失败：{error}"),
        })?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if let Some(mode) = parsed_entry.entry.unix_mode {
                let permissions = mode & 0o777;
                if permissions != 0 {
                    fs::set_permissions(&out, fs::Permissions::from_mode(permissions)).map_err(
                        |error| ArchiveError::WriteFailed {
                            path: path.to_string(),
                            message: format!("设置文件权限失败：{error}"),
                        },
                    )?;
                }
            }
        }
    }
    if let Some(parsed_entry) = parsed
        .iter()
        .find(|entry| entry.entry.kind == ArchiveEntryKind::Symlink)
    {
        let path = parsed_entry.entry.path.as_str();
        let target = match &parsed_entry.entry.symlink_target {
            Some(target) => target,
            None => {
                return Err(ArchiveError::SymlinkEscape {
                    path: path.to_string(),
                    target: String::new(),
                    reason: "符号链接缺少已解析目标".to_string(),
                });
            }
        };
        let link_path = join_relative(destination, path);
        if let Some(parent) = link_path.parent() {
            fs::create_dir_all(parent).map_err(|error| ArchiveError::WriteFailed {
                path: path.to_string(),
                message: format!("创建符号链接父目录失败：{error}"),
            })?;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let relative_target = relative_path_between(path, target);
            symlink(&relative_target, &link_path).map_err(|error| ArchiveError::WriteFailed {
                path: path.to_string(),
                message: format!("创建符号链接失败：{error}"),
            })?;
        }
        #[cfg(not(unix))]
        {
            let _ = (target, link_path);
            return Err(ArchiveError::SymlinkUnsupported {
                path: path.to_string(),
            });
        }
    }
    Ok(())
}
