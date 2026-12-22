//! 第三方插件管理：清单解析、来源分类、启停原子写、删除与升级。

use crate::process::{Inner, RunState};
use crate::runner::{self, CmdOutput};
use crate::upgrade;
use axum::Json;
use axum::body::Bytes;
use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

const OFFICIAL_SCOPE: &str = "@deepseek-ai/";
const MAX_BATCH_NAMES: usize = 200;
const PLUGIN_CMD_TIMEOUT: Duration = upgrade::INSTALL_TIMEOUT;
const UPGRADING_MSG: &str = "DSH 正在升级，请稍后再管理插件";
const ORIGIN_FORBIDDEN_MSG: &str = "仅允许来自本机界面的操作";

/// 所有插件写操作共用的全局串行锁。
static PLUGIN_OP_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// 是否有插件写操作正在进行（供 DSH 升级启动前检查，与 PLUGIN_OP_LOCK 配合实现双向互斥）。
static PLUGIN_WRITE_ACTIVE: AtomicBool = AtomicBool::new(false);

/// DSH 升级启动前调用：有插件写操作进行中时返回 true。
pub fn is_write_active() -> bool {
    PLUGIN_WRITE_ACTIVE.load(Ordering::SeqCst)
}

/// 持有期间标记插件写操作进行中；必须在持有 PLUGIN_OP_LOCK 后创建，Drop 时清除。
struct PluginWriteMarker;

impl PluginWriteMarker {
    fn acquire() -> Self {
        PLUGIN_WRITE_ACTIVE.store(true, Ordering::SeqCst);
        PluginWriteMarker
    }
}

impl Drop for PluginWriteMarker {
    fn drop(&mut self) {
        PLUGIN_WRITE_ACTIVE.store(false, Ordering::SeqCst);
    }
}

/// 插件来源分类。
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum PluginSource {
    Registry,
    Local,
    Git,
    Url,
}

impl PluginSource {
    fn label(self) -> &'static str {
        match self {
            PluginSource::Registry => "npm registry",
            PluginSource::Local => "本地",
            PluginSource::Git => "Git",
            PluginSource::Url => "URL",
        }
    }
}

/// 单个第三方插件信息。
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct PluginInfo {
    pub name: String,
    pub version: Option<String>,
    pub spec: String,
    pub enabled: bool,
    pub source: PluginSource,
    pub upgradable: bool,
}

/// GET /api/plugins 返回结构。
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PluginsResponse {
    pub profile: String,
    pub profile_dir: String,
    pub plugins: Vec<PluginInfo>,
    pub error: Option<String>,
}

/// GET /api/plugins/versions 返回结构。
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct PluginVersionsResponse {
    pub name: String,
    pub current: Option<String>,
    pub latest: Option<String>,
    pub tags: BTreeMap<String, String>,
    pub versions: Vec<String>,
    pub error: Option<String>,
}

/// POST /api/plugins/enable|disable 返回结构。
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct SetEnabledResponse {
    pub changed: Vec<String>,
    pub unchanged: Vec<String>,
    pub restarted: bool,
    pub warning: Option<String>,
    pub plugins: Vec<PluginInfo>,
}

/// POST /api/plugins/remove 返回结构。
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct RemovePluginsResponse {
    pub removed: Vec<String>,
    pub restarted: bool,
    pub warning: Option<String>,
    pub plugins: Vec<PluginInfo>,
}

/// POST /api/plugins/upgrade 返回结构。
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct UpgradePluginResponse {
    pub name: String,
    pub from: Option<String>,
    pub version: String,
    pub restarted: bool,
    pub warning: Option<String>,
    pub plugins: Vec<PluginInfo>,
}

/// 单个 npm 插件的更新检查结果。
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PluginUpdateInfo {
    pub name: String,
    pub current: Option<String>,
    pub latest: Option<String>,
    pub update_available: bool,
    pub error: Option<String>,
}

/// GET /api/plugins/updates 返回结构。
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct PluginUpdatesResponse {
    pub plugins: Vec<PluginUpdateInfo>,
}

/// 批量升级中单个插件的处理结果。
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum BatchUpgradeStatus {
    Upgraded,
    Skipped,
    Failed,
}

/// 批量升级中单个插件的处理结果与说明。
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct BatchUpgradeResult {
    pub name: String,
    pub status: BatchUpgradeStatus,
    pub from: Option<String>,
    pub version: Option<String>,
    pub message: Option<String>,
}

/// POST /api/plugins/upgrade-batch 返回结构。部分插件失败仍返回 200，逐项报告。
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct UpgradePluginsResponse {
    pub results: Vec<BatchUpgradeResult>,
    pub restarted: bool,
    pub warning: Option<String>,
    pub plugins: Vec<PluginInfo>,
}

fn json_error(code: StatusCode, message: impl Into<String>) -> Response {
    (code, Json(serde_json::json!({ "error": message.into() }))).into_response()
}

fn non_empty_env(key: &str) -> Option<std::ffi::OsString> {
    std::env::var_os(key).filter(|v| !v.is_empty())
}

fn resolve_dsh_home_values(
    override_home: Option<PathBuf>,
    dsh_home_env: Option<PathBuf>,
    userprofile: Option<PathBuf>,
    home: Option<PathBuf>,
    cwd: &Path,
) -> PathBuf {
    if let Some(p) = override_home {
        return p;
    }
    if let Some(p) = dsh_home_env {
        return p;
    }
    #[cfg(windows)]
    {
        if let Some(p) = userprofile {
            return p.join(".dsh");
        }
        if let Some(p) = home {
            return p.join(".dsh");
        }
    }
    #[cfg(not(windows))]
    {
        if let Some(p) = home {
            return p.join(".dsh");
        }
        if let Some(p) = userprofile {
            return p.join(".dsh");
        }
    }
    cwd.join(".dsh")
}

/// 解析 DSH_HOME：DSH_LAUNCHER_DSH_HOME > DSH_HOME > 用户目录/.dsh。
pub fn dsh_home() -> PathBuf {
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    resolve_dsh_home_values(
        non_empty_env("DSH_LAUNCHER_DSH_HOME").map(PathBuf::from),
        non_empty_env("DSH_HOME").map(PathBuf::from),
        non_empty_env("USERPROFILE").map(PathBuf::from),
        non_empty_env("HOME").map(PathBuf::from),
        &cwd,
    )
}

/// pnpm 可执行文件：默认 pnpm.cmd（Windows）/ pnpm；测试可用 DSH_LAUNCHER_PNPM 覆盖。
pub fn pnpm_program() -> String {
    if let Some(v) = non_empty_env("DSH_LAUNCHER_PNPM") {
        return v.to_string_lossy().to_string();
    }
    #[cfg(windows)]
    {
        "pnpm.cmd".to_string()
    }
    #[cfg(not(windows))]
    {
        "pnpm".to_string()
    }
}

/// 校验 profile 名称：只允许 [A-Za-z0-9._-]，且不能是 . 或 ..。
pub fn validate_profile_name(profile: &str) -> Result<(), String> {
    if profile.is_empty() {
        return Err("profile 名称无效：不能为空".to_string());
    }
    if profile == "." || profile == ".." {
        return Err(format!("profile 名称无效：{}（不能是 . 或 ..）", profile));
    }
    if !profile
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
    {
        return Err(format!(
            "profile 名称无效：{}（只允许字母、数字、点、下划线、短横线）",
            profile
        ));
    }
    Ok(())
}

/// 计算 profile 目录：<home>/profiles/<profile>。
pub fn profile_dir_for(home: &Path, profile: &str) -> Result<PathBuf, String> {
    let profile = profile.trim();
    validate_profile_name(profile)?;
    Ok(home.join("profiles").join(profile))
}

/// 插件包名格式安全校验（防路径穿越与命令参数注入）。
pub fn is_safe_package_name(name: &str) -> bool {
    if name.is_empty() || name.len() > 214 {
        return false;
    }
    let (scope, base) = if let Some(rest) = name.strip_prefix('@') {
        match rest.split_once('/') {
            Some((s, b)) => (Some(s), b),
            None => return false,
        }
    } else {
        if name.contains('/') {
            return false;
        }
        (None, name)
    };
    let seg_ok = |s: &str| {
        !s.is_empty()
            && !s.starts_with('.')
            && s.chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
    };
    if let Some(s) = scope {
        if !seg_ok(s) {
            return false;
        }
    }
    seg_ok(base)
}

/// 官方 scope 包不在管理范围。
pub fn is_official(name: &str) -> bool {
    name.starts_with(OFFICIAL_SCOPE)
}

/// 按 spec 对插件来源分类。
pub fn classify_source(spec: &str) -> PluginSource {
    let lower = spec.trim().to_ascii_lowercase();
    if ["file:", "link:", "portal:", "workspace:"]
        .iter()
        .any(|p| lower.starts_with(p))
    {
        return PluginSource::Local;
    }
    if ["github:", "gitlab:", "bitbucket:", "git+", "git@"]
        .iter()
        .any(|p| lower.starts_with(p))
        || lower.ends_with(".git")
    {
        return PluginSource::Git;
    }
    if lower.starts_with("http:") || lower.starts_with("https:") {
        return PluginSource::Url;
    }
    PluginSource::Registry
}

fn parse_dependencies(root: &Value) -> Result<Vec<(String, String)>, String> {
    let mut out = Vec::new();
    let Some(deps) = root.get("dependencies") else {
        return Ok(out);
    };
    let Some(obj) = deps.as_object() else {
        return Err("profile 清单格式无效：dependencies 必须是对象".to_string());
    };
    for (name, spec) in obj {
        let Some(spec_str) = spec.as_str() else {
            return Err(format!(
                "profile 清单格式无效：dependencies.{} 必须是字符串",
                name
            ));
        };
        out.push((name.clone(), spec_str.to_string()));
    }
    Ok(out)
}

fn parse_bundles(root: &Value) -> Result<Vec<String>, String> {
    let Some(dsh) = root.get("dsh") else {
        return Ok(Vec::new());
    };
    let Some(dsh_obj) = dsh.as_object() else {
        return Err("profile 清单格式无效：dsh 必须是对象".to_string());
    };
    let Some(profile) = dsh_obj.get("profile") else {
        return Ok(Vec::new());
    };
    let Some(profile_obj) = profile.as_object() else {
        return Err("profile 清单格式无效：dsh.profile 必须是对象".to_string());
    };
    let Some(bundles) = profile_obj.get("bundles") else {
        return Ok(Vec::new());
    };
    let Some(arr) = bundles.as_array() else {
        return Err("profile 清单格式无效：dsh.profile.bundles 必须是字符串数组".to_string());
    };
    let mut out = Vec::new();
    for item in arr {
        let Some(s) = item.as_str() else {
            return Err("profile 清单格式无效：dsh.profile.bundles 只能包含字符串".to_string());
        };
        out.push(s.to_string());
    }
    Ok(out)
}

fn bundles_array_mut(root: &mut Value) -> Result<&mut Vec<Value>, String> {
    let root_obj = root
        .as_object_mut()
        .ok_or_else(|| "profile 清单格式无效：根节点必须是 JSON 对象".to_string())?;
    let dsh = root_obj
        .entry("dsh".to_string())
        .or_insert_with(|| Value::Object(Map::new()));
    let dsh_obj = dsh
        .as_object_mut()
        .ok_or_else(|| "profile 清单格式无效：dsh 必须是对象".to_string())?;
    let profile = dsh_obj
        .entry("profile".to_string())
        .or_insert_with(|| Value::Object(Map::new()));
    let profile_obj = profile
        .as_object_mut()
        .ok_or_else(|| "profile 清单格式无效：dsh.profile 必须是对象".to_string())?;
    let bundles = profile_obj
        .entry("bundles".to_string())
        .or_insert_with(|| Value::Array(Vec::new()));
    bundles
        .as_array_mut()
        .ok_or_else(|| "profile 清单格式无效：dsh.profile.bundles 必须是字符串数组".to_string())
}

fn read_manifest(path: &Path) -> Result<Value, String> {
    if !path.is_file() {
        return Err(format!("未找到 profile 清单：{}", path.display()));
    }
    let text = std::fs::read_to_string(path)
        .map_err(|e| format!("读取 profile 清单失败（{}）：{}", path.display(), e))?;
    let value: Value = serde_json::from_str(&text)
        .map_err(|e| format!("解析 profile 清单失败（{}）：{}", path.display(), e))?;
    if !value.is_object() {
        return Err(format!(
            "profile 清单格式无效（{}）：根节点必须是 JSON 对象",
            path.display()
        ));
    }
    Ok(value)
}

fn read_installed_version(profile_dir: &Path, name: &str) -> Option<String> {
    if !is_safe_package_name(name) {
        return None;
    }
    let pkg = profile_dir
        .join("node_modules")
        .join(name)
        .join("package.json");
    let text = std::fs::read_to_string(pkg).ok()?;
    let value: Value = serde_json::from_str(&text).ok()?;
    value.get("version")?.as_str().map(|s| s.to_string())
}

/// 解析清单：只取 dependencies（排除 @deepseek-ai/*）；enabled 由 bundles 决定。
pub fn parse_plugins(root: &Value, profile_dir: &Path) -> Result<Vec<PluginInfo>, String> {
    let deps = parse_dependencies(root)?;
    let bundles = parse_bundles(root)?;
    let enabled_set: HashSet<&str> = bundles.iter().map(|s| s.as_str()).collect();
    let mut out = Vec::new();
    for (name, spec) in deps {
        if is_official(&name) {
            continue;
        }
        let source = classify_source(&spec);
        let version = read_installed_version(profile_dir, &name);
        out.push(PluginInfo {
            enabled: enabled_set.contains(name.as_str()),
            upgradable: source == PluginSource::Registry,
            version,
            spec,
            source,
            name,
        });
    }
    Ok(out)
}

fn load_plugins_from_dir(dir: &Path) -> Result<Vec<PluginInfo>, String> {
    let value = read_manifest(&dir.join("package.json"))?;
    parse_plugins(&value, dir)
}

/// 进程内测试/只读查询辅助：按显式 home 与 profile 列出插件。
#[cfg(test)]
fn list_at(home: &Path, profile: &str) -> PluginsResponse {
    let trimmed = profile.trim();
    let dir = home.join("profiles").join(trimmed);
    let dir_str = dir.to_string_lossy().to_string();
    if let Err(e) = validate_profile_name(trimmed) {
        return PluginsResponse {
            profile: trimmed.to_string(),
            profile_dir: String::new(),
            plugins: Vec::new(),
            error: Some(e),
        };
    }
    match load_plugins_from_dir(&dir) {
        Ok(plugins) => PluginsResponse {
            profile: trimmed.to_string(),
            profile_dir: dir_str,
            plugins,
            error: None,
        },
        Err(e) => PluginsResponse {
            profile: trimmed.to_string(),
            profile_dir: dir_str,
            plugins: Vec::new(),
            error: Some(e),
        },
    }
}

fn write_manifest_atomic(path: &Path, value: &Value) -> Result<(), String> {
    let mut text = serde_json::to_string_pretty(value)
        .map_err(|e| format!("序列化 profile 清单失败：{}", e))?;
    text.push('\n');
    let dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp = dir.join(format!(
        ".package.json.dsh-tmp-{}-{}",
        std::process::id(),
        seq
    ));
    let write_result = (|| -> std::io::Result<()> {
        use std::io::Write;
        let mut file = std::fs::File::create(&tmp)?;
        file.write_all(text.as_bytes())?;
        file.sync_all()?;
        Ok(())
    })();
    if let Err(e) = write_result {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("写入 profile 清单失败（{}）：{}", tmp.display(), e));
    }
    if let Err(e) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!(
            "保存 profile 清单失败（{}）：{}",
            path.display(),
            e
        ));
    }
    Ok(())
}

fn check_manageable(plugins: &[PluginInfo], name: &str) -> Result<(), String> {
    if is_official(name) {
        return Err(format!("官方插件不支持管理：{}", name));
    }
    if !is_safe_package_name(name) {
        return Err(format!("插件包名无效：{}", name));
    }
    if !plugins.iter().any(|p| p.name == name) {
        return Err(format!("插件不在当前清单中：{}", name));
    }
    Ok(())
}

fn current_profile_dir(inner: &Arc<Inner>) -> Result<(String, PathBuf), String> {
    let profile = inner.current_config().profile.trim().to_string();
    validate_profile_name(&profile)?;
    let home = dsh_home();
    let dir = profile_dir_for(&home, &profile)?;
    Ok((profile, dir))
}

fn dsh_active(inner: &Arc<Inner>) -> bool {
    matches!(
        inner.status().state,
        RunState::Starting | RunState::Running | RunState::Stopping
    )
}

/// 只允许本机回环 http 来源（无 Origin 放行；Origin: null / https / 其它域名拒绝）。
fn allowed_local_origin(origin: &str) -> bool {
    let Some((scheme, rest)) = origin.split_once("://") else {
        return false;
    };
    if !scheme.eq_ignore_ascii_case("http") {
        return false;
    }
    if rest.is_empty() || rest.contains(['/', '?', '#', '@', '\\', ' ', '\t', '\r', '\n']) {
        return false;
    }
    let (host, port) = match rest.rsplit_once(':') {
        Some((h, p)) => (h, Some(p)),
        None => (rest, None),
    };
    if let Some(p) = port {
        if p.is_empty() || p.len() > 5 || !p.bytes().all(|b| b.is_ascii_digit()) {
            return false;
        }
        if p.parse::<u16>().is_err() {
            return false;
        }
    }
    host.eq_ignore_ascii_case("localhost") || host == "127.0.0.1"
}

fn check_write_origin(headers: &HeaderMap) -> Result<(), Response> {
    for value in headers.get_all(header::ORIGIN).iter() {
        let ok = value
            .to_str()
            .ok()
            .map(str::trim)
            .is_some_and(allowed_local_origin);
        if !ok {
            return Err(json_error(StatusCode::FORBIDDEN, ORIGIN_FORBIDDEN_MSG));
        }
    }
    Ok(())
}

/// 版本降序比较（兼容 pre-release；无法解析时回退字符串比较）。
fn compare_versions(a: &str, b: &str) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    type Parsed = ((u64, u64, u64), Option<Vec<String>>);
    let parse = |v: &str| -> Option<Parsed> {
        let no_build = v.split('+').next().unwrap_or(v).trim();
        let (core, pre) = match no_build.split_once('-') {
            Some((c, p)) => (c, Some(p.to_string())),
            None => (no_build, None),
        };
        let mut nums = [0u64; 3];
        let mut count = 0usize;
        for part in core.split('.') {
            if count >= 3 || part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            nums[count] = part.parse().ok()?;
            count += 1;
        }
        if count == 0 {
            return None;
        }
        Some((
            (nums[0], nums[1], nums[2]),
            pre.map(|p| p.split('.').map(|s| s.to_string()).collect()),
        ))
    };
    match (parse(a), parse(b)) {
        (Some((ca, pa)), Some((cb, pb))) => match ca.cmp(&cb) {
            Ordering::Equal => match (pa, pb) {
                (None, None) => Ordering::Equal,
                (None, Some(_)) => Ordering::Greater,
                (Some(_), None) => Ordering::Less,
                (Some(pa), Some(pb)) => {
                    for (x, y) in pa.iter().zip(pb.iter()) {
                        let xn = x.parse::<u64>();
                        let yn = y.parse::<u64>();
                        let ord = match (xn, yn) {
                            (Ok(xn), Ok(yn)) => xn.cmp(&yn),
                            (Ok(_), Err(_)) => Ordering::Less,
                            (Err(_), Ok(_)) => Ordering::Greater,
                            (Err(_), Err(_)) => x.cmp(y),
                        };
                        if ord != Ordering::Equal {
                            return ord;
                        }
                    }
                    pa.len().cmp(&pb.len())
                }
            },
            other => other,
        },
        _ => a.cmp(b),
    }
}

fn sort_versions_desc(versions: &mut [String]) {
    versions.sort_by(|a, b| compare_versions(b, a));
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum RestartOutcome {
    NotNeeded,
    Restarted,
    Failed(String),
}

impl RestartOutcome {
    fn into_parts(self, completion: &str) -> (bool, Option<String>) {
        match self {
            RestartOutcome::NotNeeded => (false, None),
            RestartOutcome::Restarted => (true, None),
            RestartOutcome::Failed(reason) => (
                false,
                Some(format!("{}，但重启 DSH 失败：{}", completion, reason)),
            ),
        }
    }

    fn failure_reason(&self) -> Option<&str> {
        match self {
            RestartOutcome::Failed(reason) => Some(reason.as_str()),
            _ => None,
        }
    }
}

async fn restart_dsh_if_needed(inner: &Arc<Inner>, was_active: bool) -> RestartOutcome {
    if !was_active {
        return RestartOutcome::NotNeeded;
    }
    match inner.restart_process().await {
        Ok(st) if st.state != RunState::Error => RestartOutcome::Restarted,
        Ok(st) => RestartOutcome::Failed(st.error.unwrap_or_else(|| "dsh 启动失败".to_string())),
        Err(e) => RestartOutcome::Failed(e.message),
    }
}

fn append_restart_failure(msg: &mut String, outcome: &RestartOutcome) {
    if let Some(reason) = outcome.failure_reason() {
        msg.push_str(&format!("；重启 DSH 失败：{}", reason));
    }
}

/// 启用/关闭核心：读取清单 → 校验 → 原子写回（保留其它字段，2 空格缩进 + 末尾换行）。
/// 返回 (changed, unchanged)，均按请求顺序；无变化时不写盘。
fn set_enabled_in_manifest(
    manifest_path: &Path,
    names: &[String],
    enable: bool,
) -> Result<(Vec<String>, Vec<String>), String> {
    let mut value = read_manifest(manifest_path)?;
    let dir = manifest_path.parent().unwrap_or_else(|| Path::new("."));
    let plugins = parse_plugins(&value, dir)?;
    for name in names {
        check_manageable(&plugins, name)?;
    }
    let current = parse_bundles(&value)?;
    let present: HashSet<String> = current.iter().cloned().collect();
    let mut changed = Vec::new();
    let mut unchanged = Vec::new();
    let mut to_add = Vec::new();
    let mut to_remove: HashSet<String> = HashSet::new();
    for name in names {
        let is_enabled = present.contains(name);
        if enable {
            if is_enabled {
                unchanged.push(name.clone());
            } else {
                changed.push(name.clone());
                to_add.push(name.clone());
            }
        } else if is_enabled {
            changed.push(name.clone());
            to_remove.insert(name.clone());
        } else {
            unchanged.push(name.clone());
        }
    }
    if changed.is_empty() {
        return Ok((changed, unchanged));
    }
    let bundles = bundles_array_mut(&mut value)?;
    if enable {
        for name in &to_add {
            bundles.push(Value::String(name.clone()));
        }
    } else {
        bundles.retain(|v| match v.as_str() {
            Some(s) => !to_remove.contains(s),
            None => true,
        });
    }
    write_manifest_atomic(manifest_path, &value)?;
    Ok((changed, unchanged))
}

fn build_remove_args(profile: &str, names: &[String]) -> Vec<String> {
    let mut args = vec![
        "plugin".to_string(),
        "--profile".to_string(),
        profile.to_string(),
        "remove".to_string(),
    ];
    args.extend(names.iter().cloned());
    args
}

fn build_add_args(profile: &str, name: &str, version: &str) -> Vec<String> {
    vec![
        "plugin".to_string(),
        "--profile".to_string(),
        profile.to_string(),
        "add".to_string(),
        format!("{}@{}", name, version),
        "--save-exact".to_string(),
    ]
}

/// 在 profile 目录下执行 `pnpm view <name> versions dist-tags --json`（超时 10s）。
async fn query_pnpm_versions(
    profile_dir: &Path,
    name: &str,
) -> Result<(Vec<String>, BTreeMap<String, String>), String> {
    let pnpm = pnpm_program();
    let args = vec![
        "view".to_string(),
        name.to_string(),
        "versions".to_string(),
        "dist-tags".to_string(),
        "--json".to_string(),
    ];
    let out = runner::run_capture_in_dir(&pnpm, &args, upgrade::VERSIONS_TIMEOUT, profile_dir)
        .await
        .map_err(|e| format!("执行 pnpm 失败：{}", e))?;
    if !out.success {
        return Err(format!(
            "pnpm view 失败（退出码 {}）：{}",
            out.exit_code
                .map(|c| c.to_string())
                .unwrap_or_else(|| "未知".into()),
            upgrade::summarize_npm_error(&out.stdout, &out.stderr)
        ));
    }
    upgrade::parse_npm_view_info(&out.stdout)
}

#[derive(Debug, PartialEq, Eq)]
enum TargetError {
    BadRequest(String),
    Upstream(String),
}

/// 解析升级目标版本：显式版本必须是版本列表成员；缺省取 dist-tags.latest。
fn resolve_upgrade_target(
    requested: Option<&str>,
    versions: &[String],
    tags: &BTreeMap<String, String>,
) -> Result<String, TargetError> {
    match requested.map(str::trim).filter(|s| !s.is_empty()) {
        Some(raw) => {
            let v = upgrade::validate_version(raw).map_err(TargetError::BadRequest)?;
            if !versions.iter().any(|x| x == &v) {
                return Err(TargetError::BadRequest(format!("版本不存在：{}", v)));
            }
            Ok(v)
        }
        None => {
            let latest = tags.get("latest").ok_or_else(|| {
                TargetError::Upstream("无法确定最新版本：未返回 latest 标签".to_string())
            })?;
            let v = upgrade::validate_version(latest).map_err(|e| {
                TargetError::Upstream(format!("无法确定最新版本：latest 标签无效（{}）", e))
            })?;
            if !versions.iter().any(|x| x == &v) {
                return Err(TargetError::Upstream(format!(
                    "无法确定最新版本：latest 标签指向的版本 {} 不在版本列表中",
                    v
                )));
            }
            Ok(v)
        }
    }
}

/// 同时检查的 npm 插件数量上限，避免一次更新检查启动过多 pnpm 子进程。
const UPDATE_CHECK_CONCURRENCY: usize = 4;

/// 查询一个 npm 插件的合法最新版本（dist-tags.latest）。
async fn query_latest_target(profile_dir: &Path, name: &str) -> Result<String, String> {
    let (versions, tags) = query_pnpm_versions(profile_dir, name).await?;
    resolve_upgrade_target(None, &versions, &tags).map_err(|e| match e {
        TargetError::BadRequest(message) | TargetError::Upstream(message) => message,
    })
}

/// 并发查询多个插件的最新版本，返回顺序与 `names` 一致。
/// 单个查询失败只影响该项；调用方根据每项结果决定是否升级。
async fn query_latest_targets(profile_dir: &Path, names: &[String]) -> Vec<Result<String, String>> {
    if names.is_empty() {
        return Vec::new();
    }
    let semaphore = Arc::new(tokio::sync::Semaphore::new(UPDATE_CHECK_CONCURRENCY));
    let mut tasks = tokio::task::JoinSet::new();
    for (index, name) in names.iter().cloned().enumerate() {
        let dir = profile_dir.to_path_buf();
        let permit = Arc::clone(&semaphore);
        tasks.spawn(async move {
            let result = match permit.acquire_owned().await {
                Ok(_permit) => query_latest_target(&dir, &name).await,
                Err(_) => Err("检查更新任务已取消".to_string()),
            };
            (index, result)
        });
    }
    let mut results: Vec<Option<Result<String, String>>> = (0..names.len()).map(|_| None).collect();
    while let Some(joined) = tasks.join_next().await {
        if let Ok((index, result)) = joined {
            results[index] = Some(result);
        }
    }
    results
        .into_iter()
        .map(|result| result.unwrap_or_else(|| Err("检查更新任务异常终止".to_string())))
        .collect()
}

/// 经 cmd.exe 启动时沿用 launch_spec 的参数引用；参数始终以数组传递。
async fn run_dsh_plugin(inner: &Arc<Inner>, args: &[String]) -> Result<CmdOutput, String> {
    let program = crate::args::resolve_dsh(&inner.current_config());
    let spec = crate::args::launch_spec(&program, args);
    let mut cmd = tokio::process::Command::new(&spec.program);
    crate::args::apply_std_launch(cmd.as_std_mut(), &spec);
    cmd.stdin(Stdio::null());
    cmd.stdout(Stdio::piped());
    cmd.stderr(Stdio::piped());
    cmd.env("DSH_HOME", dsh_home());
    cmd.kill_on_drop(true);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.as_std_mut()
            .creation_flags(crate::args::CREATE_NO_WINDOW);
    }
    let fut = cmd.output();
    match tokio::time::timeout(PLUGIN_CMD_TIMEOUT, fut).await {
        Ok(Ok(out)) => Ok(CmdOutput {
            success: out.status.success(),
            exit_code: out.status.code(),
            stdout: String::from_utf8_lossy(&out.stdout).to_string(),
            stderr: String::from_utf8_lossy(&out.stderr).to_string(),
        }),
        Ok(Err(e)) => Err(format!("无法执行 dsh 命令（{}）：{}", program, e)),
        Err(_) => Err(format!(
            "dsh plugin 命令执行超时（{} 秒）",
            PLUGIN_CMD_TIMEOUT.as_secs()
        )),
    }
}

#[derive(Debug, Deserialize)]
struct RawNamesBody {
    names: Option<Value>,
}

fn parse_names_body(body: &[u8]) -> Result<Vec<String>, String> {
    let raw: RawNamesBody =
        serde_json::from_slice(body).map_err(|e| format!("请求 JSON 无效：{}", e))?;
    let Some(val) = raw.names else {
        return Err("缺少 names 字段（应为字符串数组）".to_string());
    };
    let Some(arr) = val.as_array() else {
        return Err("names 必须是字符串数组".to_string());
    };
    if arr.is_empty() {
        return Err("names 不能为空".to_string());
    }
    if arr.len() > MAX_BATCH_NAMES {
        return Err(format!("names 数量不能超过 {} 个", MAX_BATCH_NAMES));
    }
    let mut out: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for item in arr {
        let Some(s) = item.as_str() else {
            return Err("names 只能包含字符串".to_string());
        };
        if s.is_empty() {
            return Err("names 不能包含空字符串".to_string());
        }
        if seen.insert(s.to_string()) {
            out.push(s.to_string());
        }
    }
    Ok(out)
}

#[derive(Debug, Deserialize)]
struct RawUpgradeBody {
    name: Option<String>,
    version: Option<String>,
}

fn parse_upgrade_body(body: &[u8]) -> Result<(String, Option<String>), String> {
    let raw: RawUpgradeBody =
        serde_json::from_slice(body).map_err(|e| format!("请求 JSON 无效：{}", e))?;
    let name = raw
        .name
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "缺少 name 字段".to_string())?;
    let version = raw
        .version
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty());
    Ok((name, version))
}

/// GET /api/plugins
pub async fn handle_list(State(inner): State<Arc<Inner>>) -> Response {
    if upgrade::is_upgrading(&inner) {
        return json_error(StatusCode::CONFLICT, UPGRADING_MSG);
    }
    let profile = inner.current_config().profile.trim().to_string();
    if let Err(e) = validate_profile_name(&profile) {
        return json_error(StatusCode::BAD_REQUEST, e);
    }
    let home = dsh_home();
    let dir = match profile_dir_for(&home, &profile) {
        Ok(d) => d,
        Err(e) => return json_error(StatusCode::BAD_REQUEST, e),
    };
    let resp = match load_plugins_from_dir(&dir) {
        Ok(plugins) => PluginsResponse {
            profile,
            profile_dir: dir.to_string_lossy().to_string(),
            plugins,
            error: None,
        },
        Err(e) => PluginsResponse {
            profile,
            profile_dir: dir.to_string_lossy().to_string(),
            plugins: Vec::new(),
            error: Some(e),
        },
    };
    Json(resp).into_response()
}

/// GET /api/plugins/versions?name=<pkg>
pub async fn handle_versions(
    State(inner): State<Arc<Inner>>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    if upgrade::is_upgrading(&inner) {
        return json_error(StatusCode::CONFLICT, UPGRADING_MSG);
    }
    let Some(name) = q
        .get("name")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
    else {
        return json_error(StatusCode::BAD_REQUEST, "缺少插件名参数 name");
    };
    let (_, dir) = match current_profile_dir(&inner) {
        Ok(v) => v,
        Err(e) => return json_error(StatusCode::BAD_REQUEST, e),
    };
    let plugins = match load_plugins_from_dir(&dir) {
        Ok(p) => p,
        Err(e) => return json_error(StatusCode::INTERNAL_SERVER_ERROR, e),
    };
    if let Err(e) = check_manageable(&plugins, &name) {
        return json_error(StatusCode::BAD_REQUEST, e);
    }
    let Some(plugin) = plugins.iter().find(|p| p.name == name) else {
        return json_error(
            StatusCode::BAD_REQUEST,
            format!("插件不在当前清单中：{}", name),
        );
    };
    if plugin.source != PluginSource::Registry {
        return json_error(
            StatusCode::BAD_REQUEST,
            format!(
                "插件 {} 的来源为{}，非 npm registry 来源，不支持查询版本",
                name,
                plugin.source.label()
            ),
        );
    }
    let current = plugin.version.clone();
    match query_pnpm_versions(&dir, &name).await {
        Ok((versions, tags)) => {
            let mut versions = versions;
            sort_versions_desc(&mut versions);
            let latest = tags.get("latest").cloned();
            Json(PluginVersionsResponse {
                name,
                current,
                latest,
                tags,
                versions,
                error: None,
            })
            .into_response()
        }
        Err(e) => Json(PluginVersionsResponse {
            name,
            current,
            latest: None,
            tags: BTreeMap::new(),
            versions: Vec::new(),
            error: Some(format!("获取插件版本失败：{}", e)),
        })
        .into_response(),
    }
}

/// GET /api/plugins/updates
///
/// 只检查 npm registry 来源的插件。单项查询失败不影响其他插件。
/// 是否可升级由服务端比较合法的最新版本与当前版本决定，前端不依赖版本号字符串是否相同。
pub async fn handle_updates(State(inner): State<Arc<Inner>>) -> Response {
    if upgrade::is_upgrading(&inner) {
        return json_error(StatusCode::CONFLICT, UPGRADING_MSG);
    }
    let (_, dir) = match current_profile_dir(&inner) {
        Ok(v) => v,
        Err(e) => return json_error(StatusCode::BAD_REQUEST, e),
    };
    let plugins = match load_plugins_from_dir(&dir) {
        Ok(p) => p,
        Err(e) => {
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("检查插件更新失败：{}", e),
            );
        }
    };
    let candidates: Vec<&PluginInfo> = plugins
        .iter()
        .filter(|p| p.source == PluginSource::Registry && p.upgradable)
        .collect();
    let names: Vec<String> = candidates.iter().map(|p| p.name.clone()).collect();
    let checked = query_latest_targets(&dir, &names).await;
    let mut items = Vec::with_capacity(candidates.len());
    for (plugin, result) in candidates.into_iter().zip(checked) {
        let current = plugin.version.clone();
        match result {
            Ok(latest) => {
                let update_available = current.as_deref().is_some_and(|cur| {
                    compare_versions(&latest, cur) == std::cmp::Ordering::Greater
                });
                items.push(PluginUpdateInfo {
                    name: plugin.name.clone(),
                    current,
                    latest: Some(latest),
                    update_available,
                    error: None,
                });
            }
            Err(e) => items.push(PluginUpdateInfo {
                name: plugin.name.clone(),
                current,
                latest: None,
                update_available: false,
                error: Some(format!("检查更新失败：{}", e)),
            }),
        }
    }
    Json(PluginUpdatesResponse { plugins: items }).into_response()
}

fn fill_batch_results(
    slots: Vec<Option<BatchUpgradeResult>>,
    names: &[String],
) -> Vec<BatchUpgradeResult> {
    slots
        .into_iter()
        .enumerate()
        .map(|(index, slot)| {
            slot.unwrap_or_else(|| BatchUpgradeResult {
                name: names[index].clone(),
                status: BatchUpgradeStatus::Failed,
                from: None,
                version: None,
                message: Some("未得到插件升级结果".to_string()),
            })
        })
        .collect()
}

/// POST /api/plugins/upgrade-batch
///
/// 只升级确实有新版本的 npm 插件；其余选择项跳过并在 results 中逐项说明。
/// 有候选时才停止 DSH，全部候选处理完只重启一次。部分安装失败仍返回 200，
/// 通过每个 result 的 status/message 与顶层 warning 反馈。
pub async fn handle_upgrade_batch(
    State(inner): State<Arc<Inner>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Err(resp) = check_write_origin(&headers) {
        return resp;
    }
    if upgrade::is_upgrading(&inner) {
        return json_error(StatusCode::CONFLICT, UPGRADING_MSG);
    }
    let names = match parse_names_body(&body) {
        Ok(v) => v,
        Err(e) => return json_error(StatusCode::BAD_REQUEST, e),
    };
    let _guard = PLUGIN_OP_LOCK.lock().await;
    let _write_marker = PluginWriteMarker::acquire();
    if upgrade::is_upgrading(&inner) {
        return json_error(StatusCode::CONFLICT, UPGRADING_MSG);
    }
    let (profile, dir) = match current_profile_dir(&inner) {
        Ok(v) => v,
        Err(e) => return json_error(StatusCode::BAD_REQUEST, e),
    };
    let manifest_path = dir.join("package.json");
    let value = match read_manifest(&manifest_path) {
        Ok(v) => v,
        Err(e) => {
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("批量升级插件失败：{}", e),
            );
        }
    };
    let plugins = match parse_plugins(&value, &dir) {
        Ok(p) => p,
        Err(e) => {
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("批量升级插件失败：{}", e),
            );
        }
    };
    // 先整体校验名字，再开始停止 DSH 等有副作用的操作：请求里有非法/受保护的名字就不动任何插件。
    for name in &names {
        if let Err(e) = check_manageable(&plugins, name) {
            return json_error(StatusCode::BAD_REQUEST, e);
        }
    }
    let mut slots: Vec<Option<BatchUpgradeResult>> = names.iter().map(|_| None).collect();
    let mut query_indexes = Vec::new();
    let mut query_names = Vec::new();
    let mut installed = Vec::new();
    for (index, name) in names.iter().enumerate() {
        let Some(plugin) = plugins.iter().find(|p| p.name == *name) else {
            return json_error(
                StatusCode::BAD_REQUEST,
                format!("插件不在当前清单中：{}", name),
            );
        };
        if plugin.source != PluginSource::Registry || !plugin.upgradable {
            slots[index] = Some(BatchUpgradeResult {
                name: name.clone(),
                status: BatchUpgradeStatus::Skipped,
                from: plugin.version.clone(),
                version: None,
                message: Some("非 npm 来源，仅支持启停/删除".to_string()),
            });
        } else if let Some(current) = plugin.version.clone() {
            query_indexes.push(index);
            query_names.push(name.clone());
            installed.push(current);
        } else {
            slots[index] = Some(BatchUpgradeResult {
                name: name.clone(),
                status: BatchUpgradeStatus::Skipped,
                from: None,
                version: None,
                message: Some("未读取到当前版本，无法确认是否需要升级".to_string()),
            });
        }
    }
    let checked = query_latest_targets(&dir, &query_names).await;
    // (请求中的下标, 名字, 当前版本, 目标版本)
    let mut pending: Vec<(usize, String, String, String)> = Vec::new();
    for (position, result) in checked.into_iter().enumerate() {
        let index = query_indexes[position];
        let name = names[index].clone();
        let current = installed[position].clone();
        match result {
            Ok(latest) if compare_versions(&latest, &current) == std::cmp::Ordering::Greater => {
                pending.push((index, name, current, latest));
            }
            Ok(latest) => {
                slots[index] = Some(BatchUpgradeResult {
                    name,
                    status: BatchUpgradeStatus::Skipped,
                    from: Some(current),
                    version: Some(latest),
                    message: Some("已是最新版本".to_string()),
                });
            }
            Err(e) => {
                slots[index] = Some(BatchUpgradeResult {
                    name,
                    status: BatchUpgradeStatus::Failed,
                    from: Some(current),
                    version: None,
                    message: Some(format!("检查最新版本失败：{}", e)),
                });
            }
        }
    }
    if pending.is_empty() {
        return Json(UpgradePluginsResponse {
            results: fill_batch_results(slots, &names),
            restarted: false,
            warning: None,
            plugins,
        })
        .into_response();
    }
    let was_active = dsh_active(&inner);
    if was_active {
        inner.stop_process().await;
    }
    let mut upgraded_count = 0usize;
    for (index, name, from, target) in pending {
        let args = build_add_args(&profile, &name, &target);
        match run_dsh_plugin(&inner, &args).await {
            Ok(out) if out.success => {
                upgraded_count += 1;
                inner.add_log(
                    "system",
                    format!("已升级插件：{} → {}@{}", name, from, target),
                );
                slots[index] = Some(BatchUpgradeResult {
                    name,
                    status: BatchUpgradeStatus::Upgraded,
                    from: Some(from),
                    version: Some(target),
                    message: None,
                });
            }
            Ok(out) => {
                let message = format!(
                    "升级插件失败（退出码 {}）：{}",
                    out.exit_code
                        .map(|c| c.to_string())
                        .unwrap_or_else(|| "未知".into()),
                    upgrade::summarize_npm_error(&out.stdout, &out.stderr)
                );
                inner.add_log("system", format!("批量升级 {} 失败：{}", name, message));
                slots[index] = Some(BatchUpgradeResult {
                    name,
                    status: BatchUpgradeStatus::Failed,
                    from: Some(from),
                    version: Some(target),
                    message: Some(message),
                });
            }
            Err(e) => {
                let message = format!("升级插件失败：{}", e);
                inner.add_log("system", format!("批量升级 {} 失败：{}", name, message));
                slots[index] = Some(BatchUpgradeResult {
                    name,
                    status: BatchUpgradeStatus::Failed,
                    from: Some(from),
                    version: Some(target),
                    message: Some(message),
                });
            }
        }
    }
    let outcome = restart_dsh_if_needed(&inner, was_active).await;
    let completion = if upgraded_count == 0 {
        "插件升级失败"
    } else {
        "插件已升级"
    };
    let (restarted, warning) = outcome.into_parts(completion);
    let plugins = load_plugins_from_dir(&dir).unwrap_or_default();
    Json(UpgradePluginsResponse {
        results: fill_batch_results(slots, &names),
        restarted,
        warning,
        plugins,
    })
    .into_response()
}

/// POST /api/plugins/enable
pub async fn handle_enable(
    State(inner): State<Arc<Inner>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    set_enabled_handler(inner, headers, body, true).await
}

/// POST /api/plugins/disable
pub async fn handle_disable(
    State(inner): State<Arc<Inner>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    set_enabled_handler(inner, headers, body, false).await
}

async fn set_enabled_handler(
    inner: Arc<Inner>,
    headers: HeaderMap,
    body: Bytes,
    enable: bool,
) -> Response {
    if let Err(resp) = check_write_origin(&headers) {
        return resp;
    }
    if upgrade::is_upgrading(&inner) {
        return json_error(StatusCode::CONFLICT, UPGRADING_MSG);
    }
    let action = if enable { "启用" } else { "关闭" };
    let names = match parse_names_body(&body) {
        Ok(n) => n,
        Err(e) => return json_error(StatusCode::BAD_REQUEST, e),
    };
    let _guard = PLUGIN_OP_LOCK.lock().await;
    // 先占写标记再检查 DSH 升级状态：与 upgrade::start_upgrade 的检查构成双向互斥。
    let _write_marker = PluginWriteMarker::acquire();
    if upgrade::is_upgrading(&inner) {
        return json_error(StatusCode::CONFLICT, UPGRADING_MSG);
    }
    let (_, dir) = match current_profile_dir(&inner) {
        Ok(v) => v,
        Err(e) => return json_error(StatusCode::BAD_REQUEST, e),
    };
    let manifest_path = dir.join("package.json");
    let pre_value = match read_manifest(&manifest_path) {
        Ok(v) => v,
        Err(e) => {
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("{}插件失败：{}", action, e),
            );
        }
    };
    let pre_plugins = match parse_plugins(&pre_value, &dir) {
        Ok(p) => p,
        Err(e) => {
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("{}插件失败：{}", action, e),
            );
        }
    };
    for name in &names {
        if let Err(e) = check_manageable(&pre_plugins, name) {
            return json_error(StatusCode::BAD_REQUEST, e);
        }
    }
    let was_active = dsh_active(&inner);
    if was_active {
        inner.stop_process().await;
    }
    let op_result = set_enabled_in_manifest(&manifest_path, &names, enable);
    let outcome = restart_dsh_if_needed(&inner, was_active).await;
    match op_result {
        Ok((changed, unchanged)) => {
            let (restarted, warning) = outcome.into_parts(&format!("插件已{}", action));
            if !changed.is_empty() {
                inner.add_log(
                    "system",
                    format!("已{}插件：{}", action, changed.join("、")),
                );
            }
            let plugins = load_plugins_from_dir(&dir).unwrap_or_default();
            Json(SetEnabledResponse {
                changed,
                unchanged,
                restarted,
                warning,
                plugins,
            })
            .into_response()
        }
        Err(e) => {
            let mut msg = format!("{}插件失败：{}", action, e);
            append_restart_failure(&mut msg, &outcome);
            inner.add_log("system", msg.clone());
            json_error(StatusCode::INTERNAL_SERVER_ERROR, msg)
        }
    }
}

/// POST /api/plugins/remove
pub async fn handle_remove(
    State(inner): State<Arc<Inner>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Err(resp) = check_write_origin(&headers) {
        return resp;
    }
    if upgrade::is_upgrading(&inner) {
        return json_error(StatusCode::CONFLICT, UPGRADING_MSG);
    }
    let names = match parse_names_body(&body) {
        Ok(n) => n,
        Err(e) => return json_error(StatusCode::BAD_REQUEST, e),
    };
    let _guard = PLUGIN_OP_LOCK.lock().await;
    // 先占写标记再检查 DSH 升级状态：与 upgrade::start_upgrade 的检查构成双向互斥。
    let _write_marker = PluginWriteMarker::acquire();
    if upgrade::is_upgrading(&inner) {
        return json_error(StatusCode::CONFLICT, UPGRADING_MSG);
    }
    let (profile, dir) = match current_profile_dir(&inner) {
        Ok(v) => v,
        Err(e) => return json_error(StatusCode::BAD_REQUEST, e),
    };
    let manifest_path = dir.join("package.json");
    let value = match read_manifest(&manifest_path) {
        Ok(v) => v,
        Err(e) => {
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("删除插件失败：{}", e),
            );
        }
    };
    let plugins = match parse_plugins(&value, &dir) {
        Ok(p) => p,
        Err(e) => {
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("删除插件失败：{}", e),
            );
        }
    };
    for name in &names {
        if let Err(e) = check_manageable(&plugins, name) {
            return json_error(StatusCode::BAD_REQUEST, e);
        }
    }
    let was_active = dsh_active(&inner);
    if was_active {
        inner.stop_process().await;
    }
    let args = build_remove_args(&profile, &names);
    let op_result = run_dsh_plugin(&inner, &args).await;
    let outcome = restart_dsh_if_needed(&inner, was_active).await;
    match op_result {
        Ok(out) if out.success => {
            let (restarted, warning) = outcome.into_parts("插件已删除");
            inner.add_log("system", format!("已删除插件：{}", names.join("、")));
            let plugins = load_plugins_from_dir(&dir).unwrap_or_default();
            Json(RemovePluginsResponse {
                removed: names,
                restarted,
                warning,
                plugins,
            })
            .into_response()
        }
        Ok(out) => {
            let detail = upgrade::summarize_npm_error(&out.stdout, &out.stderr);
            let mut msg = format!(
                "删除插件失败（退出码 {}）：{}",
                out.exit_code
                    .map(|c| c.to_string())
                    .unwrap_or_else(|| "未知".into()),
                detail
            );
            append_restart_failure(&mut msg, &outcome);
            inner.add_log("system", msg.clone());
            json_error(StatusCode::INTERNAL_SERVER_ERROR, msg)
        }
        Err(e) => {
            let mut msg = format!("删除插件失败：{}", e);
            append_restart_failure(&mut msg, &outcome);
            inner.add_log("system", msg.clone());
            json_error(StatusCode::INTERNAL_SERVER_ERROR, msg)
        }
    }
}

/// POST /api/plugins/upgrade
pub async fn handle_upgrade(
    State(inner): State<Arc<Inner>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Err(resp) = check_write_origin(&headers) {
        return resp;
    }
    if upgrade::is_upgrading(&inner) {
        return json_error(StatusCode::CONFLICT, UPGRADING_MSG);
    }
    let (name, requested) = match parse_upgrade_body(&body) {
        Ok(v) => v,
        Err(e) => return json_error(StatusCode::BAD_REQUEST, e),
    };
    let _guard = PLUGIN_OP_LOCK.lock().await;
    // 先占写标记再检查 DSH 升级状态：与 upgrade::start_upgrade 的检查构成双向互斥。
    let _write_marker = PluginWriteMarker::acquire();
    if upgrade::is_upgrading(&inner) {
        return json_error(StatusCode::CONFLICT, UPGRADING_MSG);
    }
    let (profile, dir) = match current_profile_dir(&inner) {
        Ok(v) => v,
        Err(e) => return json_error(StatusCode::BAD_REQUEST, e),
    };
    let manifest_path = dir.join("package.json");
    let value = match read_manifest(&manifest_path) {
        Ok(v) => v,
        Err(e) => {
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("升级插件失败：{}", e),
            );
        }
    };
    let plugins = match parse_plugins(&value, &dir) {
        Ok(p) => p,
        Err(e) => {
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("升级插件失败：{}", e),
            );
        }
    };
    if let Err(e) = check_manageable(&plugins, &name) {
        return json_error(StatusCode::BAD_REQUEST, e);
    }
    let Some(plugin) = plugins.iter().find(|p| p.name == name) else {
        return json_error(
            StatusCode::BAD_REQUEST,
            format!("插件不在当前清单中：{}", name),
        );
    };
    if plugin.source != PluginSource::Registry || !plugin.upgradable {
        return json_error(
            StatusCode::BAD_REQUEST,
            format!(
                "插件 {} 的来源为{}，非 npm registry 来源，不支持升级（仅支持启停/删除）",
                name,
                plugin.source.label()
            ),
        );
    }
    let from = plugin.version.clone();
    let (versions, tags) = match query_pnpm_versions(&dir, &name).await {
        Ok(v) => v,
        Err(e) => {
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("升级插件失败：{}", e),
            );
        }
    };
    let target = match resolve_upgrade_target(requested.as_deref(), &versions, &tags) {
        Ok(v) => v,
        Err(TargetError::BadRequest(e)) => return json_error(StatusCode::BAD_REQUEST, e),
        Err(TargetError::Upstream(e)) => {
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("升级插件失败：{}", e),
            );
        }
    };
    let was_active = dsh_active(&inner);
    if was_active {
        inner.stop_process().await;
    }
    let args = build_add_args(&profile, &name, &target);
    let op_result = run_dsh_plugin(&inner, &args).await;
    let outcome = restart_dsh_if_needed(&inner, was_active).await;
    match op_result {
        Ok(out) if out.success => {
            let (restarted, warning) = outcome.into_parts("插件已升级");
            inner.add_log(
                "system",
                format!(
                    "已升级插件：{} → {}@{}",
                    name,
                    from.as_deref().unwrap_or("未安装"),
                    target
                ),
            );
            let plugins = load_plugins_from_dir(&dir).unwrap_or_default();
            Json(UpgradePluginResponse {
                name,
                from,
                version: target,
                restarted,
                warning,
                plugins,
            })
            .into_response()
        }
        Ok(out) => {
            let detail = upgrade::summarize_npm_error(&out.stdout, &out.stderr);
            let mut msg = format!(
                "升级插件失败（退出码 {}）：{}",
                out.exit_code
                    .map(|c| c.to_string())
                    .unwrap_or_else(|| "未知".into()),
                detail
            );
            append_restart_failure(&mut msg, &outcome);
            inner.add_log("system", msg.clone());
            json_error(StatusCode::INTERNAL_SERVER_ERROR, msg)
        }
        Err(e) => {
            let mut msg = format!("升级插件失败：{}", e);
            append_restart_failure(&mut msg, &outcome);
            inner.add_log("system", msg.clone());
            json_error(StatusCode::INTERNAL_SERVER_ERROR, msg)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;
    use serde_json::json;

    fn temp_home(name: &str) -> PathBuf {
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join("test-tmp-plugins")
            .join(format!("{}-{}", name, std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write_text(path: &Path, text: &str) {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(path, text).unwrap();
    }

    fn write_manifest(dir: &Path, value: &Value) -> PathBuf {
        let path = dir.join("package.json");
        write_text(
            &path,
            &(serde_json::to_string_pretty(value).unwrap() + "\n"),
        );
        path
    }

    fn names(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn profile_name_validation_rejects_traversal() {
        for ok in ["web", "dev-1", "a.b_c", "A0", "---"] {
            assert!(validate_profile_name(ok).is_ok(), "{ok} should pass");
        }
        for bad in [
            "", ".", "..", "a/b", "a\\b", "..\\x", "a b", "web/../x", "a:b", "中文", "a*b",
        ] {
            let err = validate_profile_name(bad).unwrap_err();
            assert!(err.contains("profile 名称无效"), "{bad}: {err}");
        }
        let home = Path::new("C:/home/.dsh");
        let dir = profile_dir_for(home, " web ").unwrap();
        assert!(dir.ends_with(Path::new("profiles").join("web")));
        assert!(profile_dir_for(home, "../evil").is_err());
    }

    #[test]
    fn source_classification_matches_contract() {
        use PluginSource::*;
        let cases: &[(&str, PluginSource)] = &[
            ("file:../dsh-ops-1.0.0.tgz", Local),
            ("link:../dsh-ops", Local),
            ("portal:../dsh-ops", Local),
            ("workspace:*", Local),
            ("FILE:./x", Local),
            ("github:chensir5173/dsh-plugins", Git),
            ("gitlab:foo/bar", Git),
            ("bitbucket:foo/bar", Git),
            ("git+https://example.com/x.git", Git),
            ("git@github.com:foo/bar.git", Git),
            ("https://example.com/foo/bar.git", Git),
            ("https://example.com/dsh-url.tgz", Url),
            ("http://example.com/x.tgz", Url),
            ("^1.2.3", Registry),
            ("~1.2.3", Registry),
            ("1.2.3", Registry),
            ("latest", Registry),
            ("next", Registry),
            ("", Registry),
        ];
        for (spec, want) in cases {
            assert_eq!(classify_source(spec), *want, "spec {spec}");
        }
    }

    #[test]
    fn parse_manifest_dependencies_only_and_official_filtered() {
        let home = temp_home("parse-manifest");
        let dir = profile_dir_for(&home, "web").unwrap();
        let root = json!({
            "name": "dsh-profile-web",
            "dependencies": {
                "dsh-pet": "^1.2.3",
                "dsh-ops": "file:./vendor/dsh-ops-1.0.0.tgz",
                "dsh-git": "github:chensir5173/dsh-plugins",
                "dsh-url": "https://example.com/dsh-url.tgz",
                "dsh-scoped": "~2.0.0",
                "dsh-missing": "1.0.0",
                "@deepseek-ai/dsh": "^0.1.0",
                "@deepseek-ai/dsh-web-app": "^0.1.0"
            },
            "dsh": {
                "profile": {
                    "bundles": ["dsh-pet", "dsh-ops", "@deepseek-ai/dsh", "dsh-experimental-x", "dsh-web-app"]
                }
            }
        });
        let path = write_manifest(&dir, &root);
        assert!(path.is_file());
        write_text(
            &dir.join("node_modules")
                .join("dsh-pet")
                .join("package.json"),
            r#"{"name":"dsh-pet","version":"1.2.3"}"#,
        );
        write_text(
            &dir.join("node_modules")
                .join("dsh-ops")
                .join("package.json"),
            "{ not json",
        );
        write_text(
            &dir.join("node_modules")
                .join("dsh-scoped")
                .join("package.json"),
            r#"{"version":123}"#,
        );
        let value = read_manifest(&path).unwrap();
        let plugins = parse_plugins(&value, &dir).unwrap();
        let all_names: Vec<&str> = plugins.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(all_names.len(), 6, "{all_names:?}");
        assert!(!all_names.iter().any(|n| n.starts_with("@deepseek-ai/")));
        assert!(!all_names.contains(&"dsh-experimental-x"));
        assert!(!all_names.contains(&"dsh-web-app"));
        let find = |n: &str| plugins.iter().find(|p| p.name == n).unwrap();
        let pet = find("dsh-pet");
        assert_eq!(pet.version.as_deref(), Some("1.2.3"));
        assert_eq!(pet.spec, "^1.2.3");
        assert!(pet.enabled);
        assert_eq!(pet.source, PluginSource::Registry);
        assert!(pet.upgradable);
        let ops = find("dsh-ops");
        assert_eq!(ops.version, None);
        assert_eq!(ops.spec, "file:./vendor/dsh-ops-1.0.0.tgz");
        assert!(ops.enabled);
        assert_eq!(ops.source, PluginSource::Local);
        assert!(!ops.upgradable);
        let git = find("dsh-git");
        assert_eq!(git.version, None);
        assert!(!git.enabled);
        assert_eq!(git.source, PluginSource::Git);
        assert!(!git.upgradable);
        let url = find("dsh-url");
        assert_eq!(url.source, PluginSource::Url);
        assert!(!url.upgradable);
        let scoped = find("dsh-scoped");
        assert_eq!(scoped.version, None);
        assert_eq!(scoped.spec, "~2.0.0");
        assert!(!scoped.enabled);
        assert_eq!(scoped.source, PluginSource::Registry);
        assert!(scoped.upgradable);
        assert_eq!(find("dsh-missing").version, None);
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn missing_or_broken_manifest_reports_chinese_error() {
        let home = temp_home("broken-manifest");
        let dir = profile_dir_for(&home, "web").unwrap();
        std::fs::create_dir_all(&dir).unwrap();
        let missing = list_at(&home, "web");
        assert_eq!(missing.profile, "web");
        assert!(Path::new(&missing.profile_dir).ends_with(Path::new("profiles").join("web")));
        assert!(missing.plugins.is_empty());
        let err = missing.error.unwrap();
        assert!(err.contains("未找到 profile 清单"), "{err}");

        let path = dir.join("package.json");
        write_text(&path, "{ not json");
        let err = load_plugins_from_dir(&dir).unwrap_err();
        assert!(err.contains("解析 profile 清单失败"), "{err}");
        let resp = list_at(&home, "web");
        assert!(resp.plugins.is_empty());
        assert!(resp.error.unwrap().contains("解析 profile 清单失败"));

        for (text, needle) in [
            ("[]", "根节点必须是 JSON 对象"),
            (r#"{"dependencies":[]}"#, "dependencies 必须是对象"),
            (r#"{"dependencies":{"dsh-pet":1}}"#, "必须是字符串"),
            (r#"{"dsh":[]}"#, "dsh 必须是对象"),
            (r#"{"dsh":{"profile":[]}}"#, "dsh.profile 必须是对象"),
            (
                r#"{"dsh":{"profile":{"bundles":"x"}}}"#,
                "bundles 必须是字符串数组",
            ),
            (
                r#"{"dsh":{"profile":{"bundles":[1]}}}"#,
                "bundles 只能包含字符串",
            ),
        ] {
            write_text(&path, text);
            let err = load_plugins_from_dir(&dir).unwrap_err();
            assert!(err.contains(needle), "{text} -> {err}");
        }
        let bad_profile = list_at(&home, "..");
        assert!(bad_profile.plugins.is_empty());
        assert!(bad_profile.error.unwrap().contains("profile 名称无效"));
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn enable_disable_batch_is_atomic_idempotent_and_preserves_fields() {
        let home = temp_home("enable-disable");
        let dir = profile_dir_for(&home, "web").unwrap();
        let root = json!({
            "name": "profile-web",
            "private": true,
            "custom": {"keep": [1, 2, 3], "nested": {"x": true}},
            "dependencies": {
                "dsh-pet": "^1.2.3",
                "dsh-ops": "^0.2.0",
                "dsh-git": "github:chensir5173/dsh-plugins",
                "@deepseek-ai/dsh": "^0.1.0"
            },
            "dsh": {"profile": {"bundles": ["dsh-pet", "dsh-ops", "@deepseek-ai/dsh"]}, "other": "keep"},
            "devDependencies": {"foo": "1.0.0"}
        });
        let mp = write_manifest(&dir, &root);
        let pkg = dir
            .join("node_modules")
            .join("dsh-pet")
            .join("package.json");
        write_text(&pkg, r#"{"name":"dsh-pet","version":"1.2.3"}"#);

        // 批量关闭一次写盘
        let (changed, unchanged) =
            set_enabled_in_manifest(&mp, &names(&["dsh-pet", "dsh-ops"]), false).unwrap();
        assert_eq!(changed, names(&["dsh-pet", "dsh-ops"]));
        assert!(unchanged.is_empty());
        let text = std::fs::read_to_string(&mp).unwrap();
        assert!(
            text.starts_with("{\n  \"custom\": {\n    \"keep\": [\n"),
            "{text}"
        );
        assert!(text.ends_with("}\n"));
        assert!(!text.contains('\t'));
        let after: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(after["name"], "profile-web");
        assert_eq!(after["private"], true);
        assert_eq!(
            after["custom"],
            json!({"keep": [1, 2, 3], "nested": {"x": true}})
        );
        assert_eq!(after["devDependencies"], json!({"foo": "1.0.0"}));
        assert_eq!(after["dsh"]["other"], "keep");
        assert_eq!(
            after["dsh"]["profile"]["bundles"],
            json!(["@deepseek-ai/dsh"])
        );
        assert_eq!(after["dependencies"], root["dependencies"]);
        assert!(pkg.is_file());
        let entries: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().to_string())
            .collect();
        assert!(entries.iter().any(|e| e == "package.json"));
        assert!(entries.iter().any(|e| e == "node_modules"));
        assert!(
            !entries.iter().any(|e| e.contains("dsh-tmp")),
            "{entries:?}"
        );

        // 幂等：重复关闭不写盘
        let (changed, unchanged) =
            set_enabled_in_manifest(&mp, &names(&["dsh-pet"]), false).unwrap();
        assert!(changed.is_empty());
        assert_eq!(unchanged, names(&["dsh-pet"]));
        assert_eq!(std::fs::read_to_string(&mp).unwrap(), text);

        // 批量启用（追加顺序按请求顺序）
        let (changed, unchanged) =
            set_enabled_in_manifest(&mp, &names(&["dsh-git", "dsh-pet"]), true).unwrap();
        assert_eq!(changed, names(&["dsh-git", "dsh-pet"]));
        assert!(unchanged.is_empty());
        let after: Value = serde_json::from_str(&std::fs::read_to_string(&mp).unwrap()).unwrap();
        assert_eq!(
            after["dsh"]["profile"]["bundles"],
            json!(["@deepseek-ai/dsh", "dsh-git", "dsh-pet"])
        );
        let (changed, unchanged) =
            set_enabled_in_manifest(&mp, &names(&["dsh-pet"]), true).unwrap();
        assert!(changed.is_empty());
        assert_eq!(unchanged, names(&["dsh-pet"]));

        // 非清单包 / 官方包拒绝且不改文件
        let before = std::fs::read_to_string(&mp).unwrap();
        let err =
            set_enabled_in_manifest(&mp, &names(&["dsh-pet", "dsh-unknown"]), false).unwrap_err();
        assert!(err.contains("插件不在当前清单中"), "{err}");
        let err = set_enabled_in_manifest(&mp, &names(&["@deepseek-ai/dsh"]), false).unwrap_err();
        assert!(err.contains("官方插件不支持管理"), "{err}");
        let err =
            set_enabled_in_manifest(&mp, &names(&["@deepseek-ai/dsh-web-app"]), false).unwrap_err();
        assert!(err.contains("官方插件"), "{err}");
        let err = set_enabled_in_manifest(&mp, &names(&["dsh-experimental-x"]), false).unwrap_err();
        assert!(err.contains("插件不在当前清单中"), "{err}");
        let err = set_enabled_in_manifest(&mp, &names(&["../evil"]), false).unwrap_err();
        assert!(err.contains("插件包名无效"), "{err}");
        assert_eq!(std::fs::read_to_string(&mp).unwrap(), before);
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn enable_creates_bundles_when_missing_and_rejects_corrupt_types() {
        let home = temp_home("enable-create");
        let dir = profile_dir_for(&home, "web").unwrap();
        let mp = write_manifest(&dir, &json!({"dependencies": {"dsh-pet": "^1.2.3"}}));
        let (changed, unchanged) =
            set_enabled_in_manifest(&mp, &names(&["dsh-pet"]), true).unwrap();
        assert_eq!(changed, names(&["dsh-pet"]));
        assert!(unchanged.is_empty());
        let after: Value = serde_json::from_str(&std::fs::read_to_string(&mp).unwrap()).unwrap();
        assert_eq!(after["dsh"]["profile"]["bundles"], json!(["dsh-pet"]));
        assert_eq!(after["dependencies"], json!({"dsh-pet": "^1.2.3"}));
        let (changed, _) = set_enabled_in_manifest(&mp, &names(&["dsh-pet"]), false).unwrap();
        assert_eq!(changed, names(&["dsh-pet"]));
        let after: Value = serde_json::from_str(&std::fs::read_to_string(&mp).unwrap()).unwrap();
        assert_eq!(after["dsh"]["profile"]["bundles"], json!([]));

        // 损坏的 dsh / bundles 类型：报错且不覆写
        for (text, needle) in [
            (
                r#"{"dependencies":{"dsh-pet":"^1.0.0"},"dsh":[]}"#,
                "dsh 必须是对象",
            ),
            (
                r#"{"dependencies":{"dsh-pet":"^1.0.0"},"dsh":{"profile":{"bundles":[1]}}}"#,
                "bundles",
            ),
        ] {
            write_text(&mp, text);
            let err = set_enabled_in_manifest(&mp, &names(&["dsh-pet"]), true).unwrap_err();
            assert!(err.contains(needle), "{err}");
            assert_eq!(std::fs::read_to_string(&mp).unwrap(), text);
        }
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn upgrade_target_validation_and_latest_resolution() {
        let versions = names(&["0.1.0", "0.2.0", "0.2.0-beta.1", "9.9.9"]);
        let mut tags = BTreeMap::new();
        tags.insert("latest".to_string(), "9.9.9".to_string());
        tags.insert("beta".to_string(), "0.2.0-beta.1".to_string());
        assert_eq!(
            resolve_upgrade_target(None, &versions, &tags),
            Ok("9.9.9".to_string())
        );
        assert_eq!(
            resolve_upgrade_target(Some(""), &versions, &tags),
            Ok("9.9.9".to_string())
        );
        assert_eq!(
            resolve_upgrade_target(Some("  "), &versions, &tags),
            Ok("9.9.9".to_string())
        );
        assert_eq!(
            resolve_upgrade_target(Some(" 0.2.0 "), &versions, &tags),
            Ok("0.2.0".to_string())
        );
        assert_eq!(
            resolve_upgrade_target(Some("0.2.0-beta.1"), &versions, &tags),
            Ok("0.2.0-beta.1".to_string())
        );
        assert_eq!(
            resolve_upgrade_target(Some("0.1.0"), &versions, &tags),
            Ok("0.1.0".to_string())
        );
        for bad in ["1.0.0", "latest", "v9.9.9", "9.9.9 & calc", "--force"] {
            match resolve_upgrade_target(Some(bad), &versions, &tags) {
                Err(TargetError::BadRequest(msg)) => {
                    assert!(
                        msg.contains("版本不存在") || msg.contains("版本号格式无效"),
                        "{bad}: {msg}"
                    );
                }
                other => panic!("{bad} -> {other:?}"),
            }
        }
        let empty_tags = BTreeMap::new();
        match resolve_upgrade_target(None, &versions, &empty_tags) {
            Err(TargetError::Upstream(msg)) => assert!(msg.contains("latest"), "{msg}"),
            other => panic!("{other:?}"),
        }
        let mut missing_tags = BTreeMap::new();
        missing_tags.insert("latest".to_string(), "1.2.3".to_string());
        match resolve_upgrade_target(None, &versions, &missing_tags) {
            Err(TargetError::Upstream(msg)) => assert!(msg.contains("不在版本列表"), "{msg}"),
            other => panic!("{other:?}"),
        }
        let mut bad_tags = BTreeMap::new();
        bad_tags.insert("latest".to_string(), "--save-exact".to_string());
        match resolve_upgrade_target(None, &versions, &bad_tags) {
            Err(TargetError::Upstream(msg)) => assert!(msg.contains("latest 标签无效"), "{msg}"),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn versions_sorted_descending_semver() {
        let mut list = names(&[
            "0.1.0",
            "0.2.0",
            "0.2.0-beta.1",
            "9.9.9",
            "1.10.0",
            "1.9.0",
            "1.0.0",
            "1.0.0-rc.1",
            "1.0.0-beta.2",
            "1.0.0-beta.10",
        ]);
        sort_versions_desc(&mut list);
        assert_eq!(
            list,
            names(&[
                "9.9.9",
                "1.10.0",
                "1.9.0",
                "1.0.0",
                "1.0.0-rc.1",
                "1.0.0-beta.10",
                "1.0.0-beta.2",
                "0.2.0",
                "0.2.0-beta.1",
                "0.1.0"
            ])
        );
    }

    #[test]
    fn plugin_command_args_match_contract() {
        assert_eq!(
            build_remove_args("web", &names(&["dsh-pet", "dsh-ops"])),
            names(&["plugin", "--profile", "web", "remove", "dsh-pet", "dsh-ops"])
        );
        assert_eq!(
            build_add_args("web", "dsh-pet", "1.4.0"),
            names(&[
                "plugin",
                "--profile",
                "web",
                "add",
                "dsh-pet@1.4.0",
                "--save-exact"
            ])
        );
        assert_eq!(
            build_add_args("dev", "@scope/pkg", "2.0.0-rc.1"),
            names(&[
                "plugin",
                "--profile",
                "dev",
                "add",
                "@scope/pkg@2.0.0-rc.1",
                "--save-exact"
            ])
        );
    }

    #[test]
    fn request_body_parsing_enforces_limits_and_dedupe() {
        assert!(
            parse_names_body(b"")
                .unwrap_err()
                .contains("请求 JSON 无效")
        );
        assert!(
            parse_names_body(b"{bad")
                .unwrap_err()
                .contains("请求 JSON 无效")
        );
        assert!(parse_names_body(b"{}").unwrap_err().contains("缺少 names"));
        assert!(
            parse_names_body(br#"{"names":null}"#)
                .unwrap_err()
                .contains("缺少 names")
        );
        assert!(
            parse_names_body(br#"{"names":"dsh-pet"}"#)
                .unwrap_err()
                .contains("必须是字符串数组")
        );
        assert!(
            parse_names_body(br#"{"names":{}}"#)
                .unwrap_err()
                .contains("必须是字符串数组")
        );
        assert!(
            parse_names_body(br#"{"names":[]}"#)
                .unwrap_err()
                .contains("不能为空")
        );
        assert!(
            parse_names_body(br#"{"names":[1]}"#)
                .unwrap_err()
                .contains("只能包含字符串")
        );
        assert!(
            parse_names_body(br#"{"names":["a",""]}"#)
                .unwrap_err()
                .contains("不能包含空字符串")
        );
        assert_eq!(
            parse_names_body(br#"{"names":["a","b","a"]}"#).unwrap(),
            names(&["a", "b"])
        );
        let max_list: Vec<String> = (0..MAX_BATCH_NAMES)
            .map(|i| format!("\"p{}\"", i))
            .collect();
        let ok_body = format!("{{\"names\":[{}]}}", max_list.join(","));
        assert_eq!(
            parse_names_body(ok_body.as_bytes()).unwrap().len(),
            MAX_BATCH_NAMES
        );
        let mut too_many = max_list.clone();
        too_many.push("\"p-over\"".to_string());
        let bad_body = format!("{{\"names\":[{}]}}", too_many.join(","));
        assert!(
            parse_names_body(bad_body.as_bytes())
                .unwrap_err()
                .contains("不能超过 200")
        );
        let too_many_dupes = format!(
            "{{\"names\":[{}]}}",
            vec!["\"a\""; MAX_BATCH_NAMES + 1].join(",")
        );
        assert!(
            parse_names_body(too_many_dupes.as_bytes())
                .unwrap_err()
                .contains("不能超过 200")
        );

        assert!(parse_upgrade_body(b"{}").unwrap_err().contains("缺少 name"));
        assert!(
            parse_upgrade_body(br#"{"name":"   "}"#)
                .unwrap_err()
                .contains("缺少 name")
        );
        assert_eq!(
            parse_upgrade_body(br#"{"name":" dsh-pet ","version":" 1.2.0 "}"#).unwrap(),
            ("dsh-pet".to_string(), Some("1.2.0".to_string()))
        );
        assert_eq!(
            parse_upgrade_body(br#"{"name":"dsh-pet","version":""}"#).unwrap(),
            ("dsh-pet".to_string(), None)
        );
        assert_eq!(
            parse_upgrade_body(br#"{"name":"dsh-pet","version":null}"#).unwrap(),
            ("dsh-pet".to_string(), None)
        );
        assert_eq!(
            parse_upgrade_body(br#"{"name":"dsh-pet"}"#).unwrap(),
            ("dsh-pet".to_string(), None)
        );
    }

    #[test]
    fn origin_policy_allows_only_loopback_http() {
        for ok in [
            "http://localhost",
            "http://localhost:5173",
            "http://LOCALHOST:8080",
            "http://127.0.0.1",
            "http://127.0.0.1:3080",
        ] {
            assert!(allowed_local_origin(ok), "{ok} should be allowed");
        }
        for bad in [
            "https://localhost:5173",
            "https://127.0.0.1:3080",
            "https://evil.example",
            "http://evil.example",
            "http://localhost.evil.com",
            "http://127.0.0.1.evil.com",
            "http://127.0.0.2:8080",
            "http://evil.com@localhost",
            "http://localhost:80:90",
            "http://localhost:",
            "http://localhost:abc",
            "http://localhost:99999",
            "http://localhost/path",
            "http://localhost?x=1",
            "http://[::1]:8080",
            "http://localhost:5173 ",
            "http://localhost http://evil.example",
            "file://localhost",
            "javascript:alert(1)",
            "null",
            "",
        ] {
            assert!(!allowed_local_origin(bad), "{bad} should be rejected");
        }
    }

    #[tokio::test]
    async fn plugin_write_handlers_reject_foreign_origin_with_403() {
        let inner = Inner::new(
            PathBuf::from("unused.json"),
            crate::config::Config::default(),
            0,
            None,
        );
        let mut headers = HeaderMap::new();
        headers.insert(
            header::ORIGIN,
            HeaderValue::from_static("https://evil.example"),
        );
        let names_body = Bytes::from_static(br#"{"names":["dsh-pet"]}"#);
        let upgrade_body = Bytes::from_static(br#"{"name":"dsh-pet"}"#);
        let responses = vec![
            handle_enable(State(inner.clone()), headers.clone(), names_body.clone()).await,
            handle_disable(State(inner.clone()), headers.clone(), names_body.clone()).await,
            handle_remove(State(inner.clone()), headers.clone(), names_body.clone()).await,
            handle_upgrade(State(inner.clone()), headers.clone(), upgrade_body).await,
            handle_upgrade_batch(State(inner.clone()), headers.clone(), names_body.clone()).await,
        ];
        for resp in responses {
            assert_eq!(resp.status(), StatusCode::FORBIDDEN);
            let bytes = axum::body::to_bytes(resp.into_body(), 1024 * 1024)
                .await
                .unwrap();
            let v: Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(v, json!({"error": "仅允许来自本机界面的操作"}));
        }
        // Origin: null / https 回环同样拒绝
        for origin in ["null", "https://localhost:5173"] {
            let mut h = HeaderMap::new();
            h.insert(header::ORIGIN, HeaderValue::from_static(origin));
            let resp = handle_enable(State(inner.clone()), h, names_body.clone()).await;
            assert_eq!(resp.status(), StatusCode::FORBIDDEN, "{origin}");
        }
        // 合法回环来源通过 Origin 校验（随后因测试无清单返回 500，而非 403）
        let mut h = HeaderMap::new();
        h.insert(
            header::ORIGIN,
            HeaderValue::from_static("http://localhost:5173"),
        );
        let resp = handle_enable(State(inner.clone()), h, names_body).await;
        assert_ne!(resp.status(), StatusCode::FORBIDDEN);
        // 无 Origin 头放行（本机 CLI/测试）
        let resp = handle_enable(
            State(inner.clone()),
            HeaderMap::new(),
            Bytes::from_static(br#"{"names":["dsh-pet"]}"#),
        )
        .await;
        assert_ne!(resp.status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn all_plugin_handlers_return_409_while_upgrading() {
        let inner = Inner::new(
            PathBuf::from("unused.json"),
            crate::config::Config::default(),
            0,
            None,
        );
        inner.upgrade.lock().unwrap().running = true;
        let names_body = Bytes::from_static(br#"{"names":["dsh-pet"]}"#);
        let upgrade_body = Bytes::from_static(br#"{"name":"dsh-pet"}"#);
        let responses = vec![
            handle_list(State(inner.clone())).await,
            handle_versions(
                State(inner.clone()),
                Query(HashMap::from([("name".to_string(), "dsh-pet".to_string())])),
            )
            .await,
            handle_enable(State(inner.clone()), HeaderMap::new(), names_body.clone()).await,
            handle_disable(State(inner.clone()), HeaderMap::new(), names_body.clone()).await,
            handle_remove(State(inner.clone()), HeaderMap::new(), names_body).await,
            handle_upgrade(State(inner.clone()), HeaderMap::new(), upgrade_body).await,
            handle_updates(State(inner.clone())).await,
            handle_upgrade_batch(
                State(inner.clone()),
                HeaderMap::new(),
                Bytes::from_static(br#"{"names":["dsh-pet"]}"#),
            )
            .await,
        ];
        for resp in responses {
            assert_eq!(resp.status(), StatusCode::CONFLICT);
            let bytes = axum::body::to_bytes(resp.into_body(), 1024 * 1024)
                .await
                .unwrap();
            let v: Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(v, json!({"error": "DSH 正在升级，请稍后再管理插件"}));
        }
    }

    #[tokio::test]
    async fn upgrade_start_is_rejected_while_plugin_write_is_active() {
        let inner = Inner::new(
            PathBuf::from("unused.json"),
            crate::config::Config::default(),
            0,
            None,
        );
        // 持有 PLUGIN_OP_LOCK 防止并行测试的其它写 handler 同时置位全局写标记
        let _guard = PLUGIN_OP_LOCK.lock().await;
        {
            let _marker = PluginWriteMarker::acquire();
            assert!(is_write_active());
            let err = upgrade::start_upgrade(&inner, "0.2.0".to_string(), false).unwrap_err();
            assert_eq!(err.code, 409);
            assert_eq!(err.message, "插件管理操作正在进行中，请等待完成");
            assert!(!inner.upgrade.lock().unwrap().running);
        }
        assert!(!is_write_active());

        // 写标记释放后，升级启动不再被插件互斥拦截（仍会命中已有升级任务）
        inner.upgrade.lock().unwrap().running = true;
        let err = upgrade::start_upgrade(&inner, "0.2.0".to_string(), false).unwrap_err();
        assert_eq!(err.code, 409);
        assert_eq!(err.message, "已有升级任务正在进行中，请等待完成");
        inner.upgrade.lock().unwrap().running = false;
    }

    #[test]
    fn dsh_home_precedence_and_env_override() {
        let _guard = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let base = temp_home("home-env");
        let override_dir = base.join("override-home");
        let dsh_home_dir = base.join("dsh-home");
        let user_dir = base.join("user");
        std::fs::create_dir_all(&override_dir).unwrap();
        std::fs::create_dir_all(&dsh_home_dir).unwrap();
        let cwd = base.join("cwd");
        // 纯函数：override > DSH_HOME > 用户目录/.dsh > cwd/.dsh
        assert_eq!(
            resolve_dsh_home_values(
                Some(override_dir.clone()),
                Some(dsh_home_dir.clone()),
                Some(user_dir.clone()),
                Some(user_dir.clone()),
                &cwd,
            ),
            override_dir
        );
        assert_eq!(
            resolve_dsh_home_values(
                None,
                Some(dsh_home_dir.clone()),
                Some(user_dir.clone()),
                Some(user_dir.clone()),
                &cwd
            ),
            dsh_home_dir
        );
        let defaulted = resolve_dsh_home_values(
            None,
            None,
            Some(user_dir.clone()),
            Some(user_dir.clone()),
            &cwd,
        );
        assert_eq!(defaulted, user_dir.join(".dsh"));
        assert_eq!(
            resolve_dsh_home_values(None, None, None, None, &cwd),
            cwd.join(".dsh")
        );

        let keys = ["DSH_LAUNCHER_DSH_HOME", "DSH_HOME", "DSH_LAUNCHER_PNPM"];
        let saved: Vec<(&str, Option<std::ffi::OsString>)> =
            keys.iter().map(|k| (*k, std::env::var_os(k))).collect();
        struct Restore(Vec<(&'static str, Option<std::ffi::OsString>)>);
        impl Drop for Restore {
            fn drop(&mut self) {
                for (k, v) in &self.0 {
                    unsafe {
                        match v {
                            Some(val) => std::env::set_var(k, val),
                            None => std::env::remove_var(k),
                        }
                    }
                }
            }
        }
        let _restore = Restore(saved);
        unsafe {
            std::env::set_var("DSH_LAUNCHER_DSH_HOME", &override_dir);
            std::env::set_var("DSH_HOME", &dsh_home_dir);
            std::env::set_var("DSH_LAUNCHER_PNPM", "fake-pnpm-bin");
        }
        assert_eq!(dsh_home(), override_dir);
        assert_eq!(pnpm_program(), "fake-pnpm-bin");
        unsafe {
            std::env::remove_var("DSH_LAUNCHER_DSH_HOME");
        }
        assert_eq!(dsh_home(), dsh_home_dir);
        unsafe {
            std::env::remove_var("DSH_HOME");
            std::env::remove_var("DSH_LAUNCHER_PNPM");
        }
        assert!(dsh_home().ends_with(".dsh"));
        let default_pnpm = pnpm_program();
        assert!(
            default_pnpm.ends_with("pnpm") || default_pnpm.ends_with("pnpm.cmd"),
            "{default_pnpm}"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    static ENV_MUTEX: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn response_shapes_match_contract() {
        let item = PluginInfo {
            name: "dsh-pet".to_string(),
            version: None,
            spec: "^1.2.3".to_string(),
            enabled: true,
            source: PluginSource::Registry,
            upgradable: true,
        };
        let list = PluginsResponse {
            profile: "web".to_string(),
            profile_dir: "C:/x/profiles/web".to_string(),
            plugins: vec![item.clone()],
            error: None,
        };
        let v = serde_json::to_value(&list).unwrap();
        assert_eq!(v["profile"], "web");
        assert_eq!(v["profileDir"], "C:/x/profiles/web");
        assert!(v["plugins"][0].get("hasUpdate").is_none());
        assert!(v["plugins"][0].as_object().unwrap().contains_key("version"));
        assert!(v["plugins"][0]["version"].is_null());
        assert_eq!(v["plugins"][0]["source"], "registry");
        assert_eq!(v["plugins"][0]["upgradable"], true);
        assert!(v.as_object().unwrap().contains_key("error"));
        assert!(v["error"].is_null());
        for src in ["local", "git", "url", "registry"] {
            let round: PluginSource = serde_json::from_value(json!(src)).unwrap();
            assert_eq!(serde_json::to_value(round).unwrap(), json!(src));
        }

        let versions = PluginVersionsResponse {
            name: "dsh-pet".to_string(),
            current: Some("1.2.3".to_string()),
            latest: Some("1.4.0".to_string()),
            tags: BTreeMap::from([("latest".to_string(), "1.4.0".to_string())]),
            versions: names(&["1.4.0", "1.2.3"]),
            error: None,
        };
        let v = serde_json::to_value(&versions).unwrap();
        assert_eq!(v["name"], "dsh-pet");
        assert_eq!(v["current"], "1.2.3");
        assert_eq!(v["latest"], "1.4.0");
        assert_eq!(v["tags"]["latest"], "1.4.0");
        assert_eq!(v["versions"], json!(["1.4.0", "1.2.3"]));
        assert!(v.as_object().unwrap().contains_key("error"));
        assert!(v["error"].is_null());

        let set_resp = SetEnabledResponse {
            changed: names(&["dsh-ops"]),
            unchanged: names(&["dsh-pet"]),
            restarted: false,
            warning: None,
            plugins: vec![item.clone()],
        };
        let v = serde_json::to_value(&set_resp).unwrap();
        assert_eq!(v["changed"], json!(["dsh-ops"]));
        assert_eq!(v["unchanged"], json!(["dsh-pet"]));
        assert_eq!(v["restarted"], false);
        assert!(v.as_object().unwrap().contains_key("warning"));
        assert!(v["warning"].is_null());
        assert_eq!(v["plugins"].as_array().unwrap().len(), 1);

        let remove_resp = RemovePluginsResponse {
            removed: names(&["dsh-pet"]),
            restarted: true,
            warning: Some("w".to_string()),
            plugins: vec![],
        };
        let v = serde_json::to_value(&remove_resp).unwrap();
        assert_eq!(v["removed"], json!(["dsh-pet"]));
        assert_eq!(v["restarted"], true);
        assert_eq!(v["warning"], "w");
        assert_eq!(v["plugins"], json!([]));

        let upgrade_resp = UpgradePluginResponse {
            name: "dsh-pet".to_string(),
            from: None,
            version: "1.4.0".to_string(),
            restarted: false,
            warning: None,
            plugins: vec![],
        };
        let v = serde_json::to_value(&upgrade_resp).unwrap();
        assert_eq!(v["name"], "dsh-pet");
        assert!(v.as_object().unwrap().contains_key("from"));
        assert!(v["from"].is_null());
        assert_eq!(v["version"], "1.4.0");
        assert_eq!(v["restarted"], false);
        assert!(v.as_object().unwrap().contains_key("warning"));
        assert_eq!(v["plugins"], json!([]));

        let update = PluginUpdateInfo {
            name: "dsh-pet".to_string(),
            current: Some("1.2.3".to_string()),
            latest: Some("1.4.0".to_string()),
            update_available: true,
            error: None,
        };
        let updates = PluginUpdatesResponse {
            plugins: vec![
                update.clone(),
                PluginUpdateInfo {
                    name: "dsh-broken".to_string(),
                    current: Some("1.0.0".to_string()),
                    latest: None,
                    update_available: false,
                    error: Some("检查更新失败：offline".to_string()),
                },
            ],
        };
        let v = serde_json::to_value(&updates).unwrap();
        assert_eq!(v["plugins"][0]["name"], "dsh-pet");
        assert_eq!(v["plugins"][0]["current"], "1.2.3");
        assert_eq!(v["plugins"][0]["latest"], "1.4.0");
        assert_eq!(v["plugins"][0]["updateAvailable"], true);
        assert!(v["plugins"][0].as_object().unwrap().contains_key("error"));
        assert!(v["plugins"][0]["error"].is_null());
        assert_eq!(v["plugins"][1]["updateAvailable"], false);
        assert_eq!(v["plugins"][1]["error"], "检查更新失败：offline");

        let batch = UpgradePluginsResponse {
            results: vec![
                BatchUpgradeResult {
                    name: "dsh-pet".to_string(),
                    status: BatchUpgradeStatus::Upgraded,
                    from: Some("1.2.3".to_string()),
                    version: Some("1.4.0".to_string()),
                    message: None,
                },
                BatchUpgradeResult {
                    name: "dsh-ops".to_string(),
                    status: BatchUpgradeStatus::Skipped,
                    from: Some("0.5.9".to_string()),
                    version: None,
                    message: Some("非 npm 来源，仅支持启停/删除".to_string()),
                },
                BatchUpgradeResult {
                    name: "dsh-failed".to_string(),
                    status: BatchUpgradeStatus::Failed,
                    from: Some("1.0.0".to_string()),
                    version: Some("1.2.0".to_string()),
                    message: Some("升级插件失败".to_string()),
                },
            ],
            restarted: true,
            warning: Some("w".to_string()),
            plugins: vec![item.clone()],
        };
        let v = serde_json::to_value(&batch).unwrap();
        assert_eq!(v["results"][0]["status"], "upgraded");
        assert_eq!(v["results"][0]["from"], "1.2.3");
        assert_eq!(v["results"][0]["version"], "1.4.0");
        assert!(v["results"][0].as_object().unwrap().contains_key("message"));
        assert!(v["results"][0]["message"].is_null());
        assert_eq!(v["results"][1]["status"], "skipped");
        assert_eq!(v["results"][2]["status"], "failed");
        assert_eq!(v["restarted"], true);
        assert_eq!(v["warning"], "w");
        assert_eq!(v["plugins"].as_array().unwrap().len(), 1);

        // 部分结果缺失时必须补齐成 failed，不能丢掉请求中的插件。
        let names = names(&["a", "b"]);
        let filled = fill_batch_results(
            vec![
                Some(BatchUpgradeResult {
                    name: "a".to_string(),
                    status: BatchUpgradeStatus::Upgraded,
                    from: None,
                    version: None,
                    message: None,
                }),
                None,
            ],
            &names,
        );
        assert_eq!(filled.len(), 2);
        assert_eq!(filled[1].name, "b");
        assert_eq!(filled[1].status, BatchUpgradeStatus::Failed);
    }
}
