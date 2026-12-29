//! 启动器自更新的每用户状态存储。
//!
//! 状态根是生效配置文件同目录下的 updater/，与安装目录、共享配置和 dsh 数据分开。
//! 候选快照、最近检查结果和忽略版本分别存为 JSON（各自带 schemaVersion）。
//! 所有写入走同目录临时文件 + fsync + rename + 父目录同步；损坏的状态文件被重命名
//! 保留为 .corrupt 副本后按空状态重建，不静默删除任何未知数据。本模块不处理
//! 进程内“稍后”状态，也不在保存检查结果时自动清除忽略；只有显式 unignore_version
//! （由更新服务在手动检查后调用）才会解除。

use crate::update::model::{CandidateSnapshot, CheckRecord, UPDATE_STATE_SCHEMA_VERSION};
use serde::{Deserialize, Serialize};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

/// 每用户更新状态目录名。
pub const UPDATER_DIR: &str = "updater";
pub const CANDIDATE_FILE: &str = "candidate.json";
pub const LAST_CHECK_FILE: &str = "last-check.json";
pub const IGNORED_FILE: &str = "ignored-versions.json";

static STORE_IO_LOCK: Mutex<()> = Mutex::new(());
static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// 更新状态的根目录：<配置文件目录>/updater。
pub fn root(config_path: &Path) -> PathBuf {
    crate::retention::config_dir(config_path).join(UPDATER_DIR)
}

pub fn candidate_path(config_path: &Path) -> PathBuf {
    root(config_path).join(CANDIDATE_FILE)
}

pub fn last_check_path(config_path: &Path) -> PathBuf {
    root(config_path).join(LAST_CHECK_FILE)
}

pub fn ignored_versions_path(config_path: &Path) -> PathBuf {
    root(config_path).join(IGNORED_FILE)
}

/// 一次读取得到的三类状态（缺失或损坏的单项按空状态处理）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StoredUpdateState {
    pub candidate: Option<CandidateSnapshot>,
    pub last_check: Option<CheckRecord>,
    pub ignored_versions: Vec<String>,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CandidateFile {
    schema_version: u32,
    #[serde(flatten)]
    candidate: CandidateSnapshot,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CheckFile {
    schema_version: u32,
    #[serde(flatten)]
    record: CheckRecord,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct IgnoredFile {
    schema_version: u32,
    versions: Vec<String>,
}

fn lock_io() -> std::sync::MutexGuard<'static, ()> {
    STORE_IO_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn read_optional(path: &Path) -> Result<Option<Vec<u8>>, String> {
    match fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(format!("读取更新状态 {} 失败：{err}", path.display())),
    }
}

fn sync_dir(dir: &Path) -> io::Result<()> {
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

fn create_temp(destination: &Path) -> Result<(PathBuf, File), String> {
    let parent = destination
        .parent()
        .ok_or_else(|| format!("更新状态路径没有父目录：{}", destination.display()))?;
    let file_name = destination
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| format!("更新状态路径没有合法文件名：{}", destination.display()))?;
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    for _ in 0..32 {
        let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let tmp = parent.join(format!(
            ".{file_name}.{}.{nanos}.{seq}.tmp",
            std::process::id()
        ));
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        match options.open(&tmp) {
            Ok(file) => {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    if let Err(err) = file.set_permissions(fs::Permissions::from_mode(0o600)) {
                        drop(file);
                        let _ = fs::remove_file(&tmp);
                        return Err(format!(
                            "设置更新状态临时文件权限失败（{}）：{err}",
                            tmp.display()
                        ));
                    }
                }
                return Ok((tmp, file));
            }
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(err) => {
                return Err(format!(
                    "创建更新状态临时文件 {} 失败：{err}",
                    tmp.display()
                ));
            }
        }
    }
    Err(format!(
        "无法为更新状态 {} 创建唯一临时文件",
        destination.display()
    ))
}

/// 原子写入 JSON：临时文件 + sync_all + 同目录 rename + 父目录 sync。
/// rename 前任何失败都会清理临时文件并保持原文件字节不变。
fn write_json_atomic<T: Serialize>(destination: &Path, value: &T) -> Result<(), String> {
    let parent = destination
        .parent()
        .ok_or_else(|| format!("更新状态路径没有父目录：{}", destination.display()))?;
    fs::create_dir_all(parent)
        .map_err(|err| format!("创建更新状态目录 {} 失败：{err}", parent.display()))?;
    let mut text =
        serde_json::to_string_pretty(value).map_err(|err| format!("序列化更新状态失败：{err}"))?;
    text.push('\n');

    let (tmp, mut file) = create_temp(destination)?;
    if let Err(err) = file.write_all(text.as_bytes()) {
        drop(file);
        let _ = fs::remove_file(&tmp);
        return Err(format!(
            "写入更新状态临时文件 {} 失败：{err}",
            tmp.display()
        ));
    }
    if let Err(err) = file.sync_all() {
        drop(file);
        let _ = fs::remove_file(&tmp);
        return Err(format!(
            "同步更新状态临时文件 {} 失败：{err}",
            tmp.display()
        ));
    }
    drop(file);
    if let Err(err) = fs::rename(&tmp, destination) {
        let _ = fs::remove_file(&tmp);
        return Err(format!(
            "原子替换更新状态 {} 失败：{err}",
            destination.display()
        ));
    }
    if let Err(err) = sync_dir(parent) {
        // rename 已经提交；不能谎报旧文件未动。返回错误让上层披露持久性告警。
        return Err(format!(
            "更新状态 {} 已替换，但同步父目录 {} 失败：{err}",
            destination.display(),
            parent.display()
        ));
    }
    Ok(())
}

fn quarantine_corrupt_unlocked(path: &Path) -> Result<PathBuf, String> {
    let parent = path
        .parent()
        .ok_or_else(|| format!("损坏状态文件没有父目录：{}", path.display()))?;
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| format!("损坏状态文件没有合法文件名：{}", path.display()))?;
    let mut index = 0u32;
    loop {
        let name = if index == 0 {
            format!("{file_name}.corrupt")
        } else {
            format!("{file_name}.corrupt.{index}")
        };
        let backup = parent.join(name);
        match fs::symlink_metadata(&backup) {
            Ok(_) => {
                index += 1;
                if index > 10000 {
                    return Err(format!(
                        "为损坏状态 {} 寻找备份名失败（已有过多 .corrupt 副本）",
                        path.display()
                    ));
                }
                continue;
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => {
                return Err(format!(
                    "检查损坏状态备份路径 {} 失败：{err}",
                    backup.display()
                ));
            }
        }
        fs::rename(path, &backup).map_err(|err| {
            format!(
                "保留损坏的更新状态 {} 到 {} 失败：{err}",
                path.display(),
                backup.display()
            )
        })?;
        if let Err(err) = sync_dir(parent) {
            return Err(format!(
                "损坏状态已保留为 {}，但同步父目录失败：{err}",
                backup.display()
            ));
        }
        return Ok(backup);
    }
}

fn reject_corrupt<T>(path: &Path, reason: String) -> Result<Option<T>, String> {
    let backup = quarantine_corrupt_unlocked(path)?;
    eprintln!(
        "启动器更新状态 {} 损坏或结构不符（{}），已保留为 {}；将按空状态重建。",
        path.display(),
        reason,
        backup.display()
    );
    Ok(None)
}

fn load_candidate_unlocked(config_path: &Path) -> Result<Option<CandidateSnapshot>, String> {
    let path = candidate_path(config_path);
    let Some(bytes) = read_optional(&path)? else {
        return Ok(None);
    };
    let file: CandidateFile = match serde_json::from_slice(&bytes) {
        Ok(file) => file,
        Err(err) => return reject_corrupt(&path, format!("解析失败：{err}")),
    };
    if file.schema_version != UPDATE_STATE_SCHEMA_VERSION {
        return reject_corrupt(
            &path,
            format!(
                "不支持的 schemaVersion {}（仅支持 {}）",
                file.schema_version, UPDATE_STATE_SCHEMA_VERSION
            ),
        );
    }
    if let Err(err) = file.candidate.validate() {
        return reject_corrupt(&path, err);
    }
    Ok(Some(file.candidate))
}

fn load_check_unlocked(config_path: &Path) -> Result<Option<CheckRecord>, String> {
    let path = last_check_path(config_path);
    let Some(bytes) = read_optional(&path)? else {
        return Ok(None);
    };
    let file: CheckFile = match serde_json::from_slice(&bytes) {
        Ok(file) => file,
        Err(err) => return reject_corrupt(&path, format!("解析失败：{err}")),
    };
    if file.schema_version != UPDATE_STATE_SCHEMA_VERSION {
        return reject_corrupt(
            &path,
            format!(
                "不支持的 schemaVersion {}（仅支持 {}）",
                file.schema_version, UPDATE_STATE_SCHEMA_VERSION
            ),
        );
    }
    if let Err(err) = file.record.validate() {
        return reject_corrupt(&path, err);
    }
    Ok(Some(file.record))
}

fn validate_version_value(version: &str) -> Result<(), String> {
    if version.is_empty() || version.len() > 128 {
        return Err("忽略版本必须是非空且不超过 128 字符的版本字符串".to_string());
    }
    if version.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err("忽略版本不能含空白或控制字符".to_string());
    }
    Ok(())
}

fn load_ignored_unlocked(config_path: &Path) -> Result<Vec<String>, String> {
    let path = ignored_versions_path(config_path);
    let Some(bytes) = read_optional(&path)? else {
        return Ok(Vec::new());
    };
    let file: IgnoredFile = match serde_json::from_slice(&bytes) {
        Ok(file) => file,
        Err(err) => {
            reject_corrupt::<()>(&path, format!("解析失败：{err}"))?;
            return Ok(Vec::new());
        }
    };
    if file.schema_version != UPDATE_STATE_SCHEMA_VERSION {
        reject_corrupt::<()>(
            &path,
            format!(
                "不支持的 schemaVersion {}（仅支持 {}）",
                file.schema_version, UPDATE_STATE_SCHEMA_VERSION
            ),
        )?;
        return Ok(Vec::new());
    }
    for version in &file.versions {
        if let Err(err) = validate_version_value(version) {
            reject_corrupt::<()>(&path, err)?;
            return Ok(Vec::new());
        }
    }
    let mut versions = file.versions;
    versions.sort();
    versions.dedup();
    Ok(versions)
}

fn save_ignored_unlocked(config_path: &Path, versions: &[String]) -> Result<(), String> {
    let mut normalized = Vec::with_capacity(versions.len());
    for version in versions {
        validate_version_value(version)?;
        normalized.push(version.clone());
    }
    normalized.sort();
    normalized.dedup();
    let file = IgnoredFile {
        schema_version: UPDATE_STATE_SCHEMA_VERSION,
        versions: normalized,
    };
    write_json_atomic(&ignored_versions_path(config_path), &file)
}

/// 读取最近确认的候选快照；缺失或损坏时返回 None（损坏文件已保留备份）。
pub fn load_candidate(config_path: &Path) -> Result<Option<CandidateSnapshot>, String> {
    let _guard = lock_io();
    load_candidate_unlocked(config_path)
}

/// 保存候选快照。不会读取、修改或自动清除忽略版本。
pub fn save_candidate(config_path: &Path, candidate: &CandidateSnapshot) -> Result<(), String> {
    candidate.validate()?;
    let file = CandidateFile {
        schema_version: UPDATE_STATE_SCHEMA_VERSION,
        candidate: candidate.clone(),
    };
    let _guard = lock_io();
    write_json_atomic(&candidate_path(config_path), &file)
}

/// 清除候选快照（缺失视为成功）；损坏的 .corrupt 副本不会被删除。
pub fn clear_candidate(config_path: &Path) -> Result<(), String> {
    let path = candidate_path(config_path);
    let parent = root(config_path);
    let _guard = lock_io();
    match fs::remove_file(&path) {
        Ok(()) => sync_dir(&parent)
            .map_err(|err| format!("同步更新状态目录 {} 失败：{err}", parent.display())),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(format!("删除候选快照 {} 失败：{err}", path.display())),
    }
}

/// 读取最近一次完成的检查结果；缺失或损坏时返回 None。
pub fn load_last_check(config_path: &Path) -> Result<Option<CheckRecord>, String> {
    let _guard = lock_io();
    load_check_unlocked(config_path)
}

/// 保存最近一次完成的检查结果。不会自动改变候选快照或忽略集合。
pub fn save_last_check(config_path: &Path, record: &CheckRecord) -> Result<(), String> {
    record.validate()?;
    let file = CheckFile {
        schema_version: UPDATE_STATE_SCHEMA_VERSION,
        record: record.clone(),
    };
    let _guard = lock_io();
    write_json_atomic(&last_check_path(config_path), &file)
}

/// 读取忽略版本集合（排序去重）；缺失或损坏时返回空集合。
pub fn load_ignored_versions(config_path: &Path) -> Result<Vec<String>, String> {
    let _guard = lock_io();
    load_ignored_unlocked(config_path)
}

/// 保存完整的忽略版本集合（排序去重）；不会改变候选或检查记录。
pub fn save_ignored_versions(config_path: &Path, versions: &[String]) -> Result<(), String> {
    let _guard = lock_io();
    save_ignored_unlocked(config_path, versions)
}

/// 把某个版本写入忽略集合，保留其余版本。仅表示本版本不用于自动提示。
pub fn ignore_version(config_path: &Path, version: &str) -> Result<(), String> {
    validate_version_value(version)?;
    let _guard = lock_io();
    let mut versions = load_ignored_unlocked(config_path)?;
    if !versions.iter().any(|existing| existing == version) {
        versions.push(version.to_string());
        save_ignored_unlocked(config_path, &versions)?;
    }
    Ok(())
}

/// 仅移除与给定版本完全相等的忽略项。由更新服务在手动检查确认同一可用候选后调用。
/// 返回是否确实删除了忽略项。
pub fn unignore_version(config_path: &Path, version: &str) -> Result<bool, String> {
    validate_version_value(version)?;
    let _guard = lock_io();
    let mut versions = load_ignored_unlocked(config_path)?;
    let before = versions.len();
    versions.retain(|existing| existing != version);
    if versions.len() == before {
        return Ok(false);
    }
    save_ignored_unlocked(config_path, &versions)?;
    Ok(true)
}

/// 精确匹配该版本是否在忽略集合中；更高版本不会继承旧版本的忽略。
pub fn is_version_ignored(config_path: &Path, version: &str) -> Result<bool, String> {
    validate_version_value(version)?;
    let _guard = lock_io();
    let versions = load_ignored_unlocked(config_path)?;
    Ok(versions.iter().any(|existing| existing == version))
}

/// 一次取得候选、最近检查结果与忽略集合。各项损坏的隔离与降级独立进行。
pub fn load_state(config_path: &Path) -> Result<StoredUpdateState, String> {
    let _guard = lock_io();
    Ok(StoredUpdateState {
        candidate: load_candidate_unlocked(config_path)?,
        last_check: load_check_unlocked(config_path)?,
        ignored_versions: load_ignored_unlocked(config_path)?,
    })
}
