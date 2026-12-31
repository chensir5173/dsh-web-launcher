//! 第三方插件管理：清单解析、来源分类、启停原子写、删除与升级。

use crate::operations::NewOperation;
use crate::process::{ActiveOperation, Inner, RunState};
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
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

const OFFICIAL_SCOPE: &str = "@deepseek-ai/";
const MAX_BATCH_NAMES: usize = 200;
const PLUGIN_CMD_TIMEOUT: Duration = upgrade::INSTALL_TIMEOUT;
const UPGRADING_MSG: &str = "DSH 正在升级，请稍后再管理插件";
const ORIGIN_FORBIDDEN_MSG: &str = "仅允许来自本机界面的操作";
/// 插件导出文件格式标识（导入时校验）。
pub const PLUGIN_EXPORT_FORMAT: &str = "dsh-web-launcher.plugins";
/// 当前插件导出文件版本号。
pub const PLUGIN_EXPORT_VERSION: u32 = 1;
/// 迁移规格（非 registry spec / git URL 等）允许的最大长度。
const MAX_SPEC_LEN: usize = 2048;

/// 所有插件写操作共用的全局串行锁。
static PLUGIN_OP_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// 是否有插件写操作正在进行；状态来自协调器的活动操作登记表，不再另设全局布尔。
/// 供 DSH 升级启动前（`upgrade::start_upgrade`）检查，与 PLUGIN_OP_LOCK 配合实现双向互斥。
pub fn is_write_active(inner: &Arc<Inner>) -> bool {
    inner.lifecycle.registry().is_plugin_write_active()
}

/// 已拿到 `PLUGIN_OP_LOCK` 后，在停止 dsh 或修改文件前向协调器登记插件写操作。
/// 守卫待确认/收尾阶段拒绝登记时返回 409 响应；调用方必须直接返回，不得产生写副作用。
/// 返回的 `ActiveOperation` 是 RAII 句柄，成功、失败与提前返回都会移除自己的登记项。
fn begin_plugin_write_operation(
    inner: &Arc<Inner>,
    spec: NewOperation,
) -> Result<ActiveOperation, Response> {
    inner
        .begin_operation(spec)
        .map_err(|err| json_error(StatusCode::CONFLICT, err.message()))
}

/// 活动操作 detail 中列出的受影响插件；列表过长时只展示前 8 个，避免弹框被长名单淹没。
fn detail_names(names: &[String]) -> String {
    const MAX_LISTED: usize = 8;
    let listed = names
        .iter()
        .take(MAX_LISTED)
        .map(String::as_str)
        .collect::<Vec<_>>()
        .join("、");
    if names.len() > MAX_LISTED {
        format!("{} 等 {} 个插件", listed, names.len())
    } else {
        listed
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

/// 插件迁移导出文件中的单个插件条目（GET /api/plugins/export）。
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct PluginExportItem {
    pub name: String,
    /// profile package.json 中的依赖规格（registry 版本范围 / file / git / url）。
    pub spec: String,
    /// 导出主机上已安装的版本；未安装或读取失败为 null。
    pub version: Option<String>,
    /// 导出主机上是否启用（位于 dsh.profile.bundles）。
    pub enabled: bool,
    pub source: PluginSource,
}

/// GET /api/plugins/export 返回的跨主机迁移文档。
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PluginExportDocument {
    pub format: String,
    pub version: u32,
    pub exported_at: String,
    pub launcher_version: String,
    pub profile: String,
    pub plugins: Vec<PluginExportItem>,
}

/// 批量安装/更新中单个插件的处理结果。
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum InstallBatchStatus {
    Installed,
    Updated,
    Skipped,
    Failed,
}

/// POST /api/plugins/install-batch 中单个插件的处理结果与说明。
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct InstallBatchResult {
    pub name: String,
    pub action: InstallBatchStatus,
    pub from: Option<String>,
    pub version: Option<String>,
    pub message: Option<String>,
}

/// POST /api/plugins/install-batch 返回结构。部分插件失败仍返回 200，逐项报告。
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct InstallPluginsResponse {
    pub results: Vec<InstallBatchResult>,
    pub restarted: bool,
    pub warning: Option<String>,
    pub plugins: Vec<PluginInfo>,
}

/// 导入安装请求中的单个插件（已通过格式与安全校验）。
#[derive(Clone, Debug, PartialEq, Eq)]
struct InstallRequestItem {
    name: String,
    source: PluginSource,
    /// registry 项保留导出规格作参考；非 registry 项为实际安装规格。
    spec: String,
    /// registry 项可选目标版本；缺省由 dist-tags.latest 解析。
    version: Option<String>,
}

/// 待执行安装/更新动作。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum InstallPlanAction {
    Install,
    Update,
}

/// 待执行的单项安装计划（含完整参数，便于测试断言）。
#[derive(Clone, Debug, PartialEq, Eq)]
struct InstallPlanEntry {
    index: usize,
    name: String,
    action: InstallPlanAction,
    from: Option<String>,
    version: Option<String>,
    args: Vec<String>,
    spec: String,
    registry: bool,
}

/// 单个请求项的规划结果：跳过（已写入结果）或进入待执行队列。
#[derive(Clone, Debug, PartialEq, Eq)]
enum InstallPlanOutcome {
    Skip(InstallBatchResult),
    Run(InstallPlanEntry),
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
    if let Some(s) = scope
        && !seg_ok(s)
    {
        return false;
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
async fn run_dsh_plugin(
    operation: &ActiveOperation,
    inner: &Arc<Inner>,
    args: &[String],
) -> Result<CmdOutput, String> {
    let program = crate::args::resolve_dsh(&inner.current_config());
    let spec = crate::args::launch_spec(&program, args);
    let mut cmd = tokio::process::Command::new(&spec.program);
    crate::args::apply_std_launch(cmd.as_std_mut(), &spec);
    cmd.stdin(Stdio::null());
    cmd.stdout(Stdio::piped());
    cmd.stderr(Stdio::piped());
    cmd.env("DSH_HOME", dsh_home());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.as_std_mut()
            .creation_flags(crate::args::CREATE_NO_WINDOW);
    }
    // 通过操作取消域登记子进程：超时或退出收尾时终止整棵操作进程树。
    runner::run_capture_command_in_scope(operation.scope(), &mut cmd, PLUGIN_CMD_TIMEOUT).await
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

#[derive(Debug, Deserialize)]
struct RawInstallBody {
    items: Option<Value>,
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

/// 读取可选的字符串字段：缺失 / null / 空白字符串返回 None；非字符串返回中文错误。
fn optional_trimmed_string(value: Option<&Value>, label: &str) -> Result<Option<String>, String> {
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                Ok(None)
            } else {
                Ok(Some(trimmed.to_string()))
            }
        }
        Some(_) => Err(format!("{} 必须是字符串", label)),
    }
}

/// 解析导入请求里的 source 字段：缺失 / 空串返回 None（由 spec 推导），无效值报错。
fn parse_install_source(raw: Option<&Value>, name: &str) -> Result<Option<PluginSource>, String> {
    let Some(value) = raw else {
        return Ok(None);
    };
    let Some(text) = value.as_str() else {
        return Err(format!("插件 {} 的 source 必须是字符串", name));
    };
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    match trimmed.to_ascii_lowercase().as_str() {
        "registry" => Ok(Some(PluginSource::Registry)),
        "local" => Ok(Some(PluginSource::Local)),
        "git" => Ok(Some(PluginSource::Git)),
        "url" => Ok(Some(PluginSource::Url)),
        _ => Err(format!(
            "插件 {} 的来源无效：{}（仅支持 registry/local/git/url）",
            name, trimmed
        )),
    }
}

/// 校验非 registry 来源的迁移规格，防止 pnpm 选项注入（以 - 开头）与空白/控制字符。
fn validate_migration_spec(name: &str, spec: &str) -> Result<(), String> {
    if spec.len() > MAX_SPEC_LEN {
        return Err(format!(
            "插件 {} 的 spec 过长（最多 {} 个字符）",
            name, MAX_SPEC_LEN
        ));
    }
    if spec.starts_with('-') {
        return Err(format!("插件 {} 的 spec 不能以 - 开头", name));
    }
    if spec.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err(format!("插件 {} 的 spec 不能包含空白或控制字符", name));
    }
    Ok(())
}

/// 解析 POST /api/plugins/install-batch 请求体：校验数组、数量、包名、来源与迁移规格。
fn parse_install_body(body: &[u8]) -> Result<Vec<InstallRequestItem>, String> {
    let raw: RawInstallBody =
        serde_json::from_slice(body).map_err(|e| format!("请求 JSON 无效：{}", e))?;
    let Some(value) = raw.items else {
        return Err("缺少 items 字段（应为插件数组）".to_string());
    };
    let Some(arr) = value.as_array() else {
        return Err("items 必须是数组".to_string());
    };
    if arr.is_empty() {
        return Err("items 不能为空".to_string());
    }
    if arr.len() > MAX_BATCH_NAMES {
        return Err(format!("items 数量不能超过 {} 个", MAX_BATCH_NAMES));
    }
    let mut out = Vec::with_capacity(arr.len());
    let mut seen: HashSet<String> = HashSet::new();
    for (index, item) in arr.iter().enumerate() {
        let Some(obj) = item.as_object() else {
            return Err(format!("items[{}] 必须是对象", index));
        };
        let Some(name_value) = obj.get("name") else {
            return Err(format!("items[{}] 缺少 name 字段", index));
        };
        let Some(name_text) = name_value.as_str() else {
            return Err(format!("items[{}].name 必须是字符串", index));
        };
        let name = name_text.trim();
        if name.is_empty() {
            return Err(format!("items[{}].name 不能为空", index));
        }
        if is_official(name) {
            return Err(format!("官方插件不支持管理：{}", name));
        }
        if !is_safe_package_name(name) {
            return Err(format!("插件包名无效：{}", name));
        }
        if !seen.insert(name.to_string()) {
            return Err(format!("items 不能包含重复插件名：{}", name));
        }
        let source_raw = parse_install_source(obj.get("source"), name)?;
        let spec = optional_trimmed_string(obj.get("spec"), &format!("插件 {} 的 spec", name))?;
        let version =
            optional_trimmed_string(obj.get("version"), &format!("插件 {} 的 version", name))?;
        let source = match source_raw {
            Some(s) => s,
            None => spec
                .as_deref()
                .map(classify_source)
                .unwrap_or(PluginSource::Registry),
        };
        let spec = spec.unwrap_or_default();
        if source != PluginSource::Registry {
            if spec.is_empty() {
                return Err(format!(
                    "插件 {} 缺少 spec：非 npm 来源必须提供迁移规格",
                    name
                ));
            }
            validate_migration_spec(name, &spec)?;
            let actual = classify_source(&spec);
            if actual != source {
                return Err(format!(
                    "插件 {} 的来源声明（{}）与 spec 不一致（实际为{}）",
                    name,
                    source.label(),
                    actual.label()
                ));
            }
            out.push(InstallRequestItem {
                name: name.to_string(),
                source,
                spec,
                version: None,
            });
        } else {
            out.push(InstallRequestItem {
                name: name.to_string(),
                source,
                spec,
                version,
            });
        }
    }
    Ok(out)
}

/// 拼接非 registry 规格的 `dsh plugin add` 参数（按原规格迁移，不追加 --save-exact）。
fn build_spec_add_args(profile: &str, spec: &str) -> Vec<String> {
    vec![
        "plugin".to_string(),
        "--profile".to_string(),
        profile.to_string(),
        "add".to_string(),
        spec.to_string(),
    ]
}

/// 根据目标主机清单规划单个请求项：已满足则跳过，否则生成安装/更新计划。
fn plan_install_entry(
    index: usize,
    item: &InstallRequestItem,
    plugin: Option<&PluginInfo>,
    resolved_version: Option<&str>,
    profile: &str,
) -> Result<InstallPlanOutcome, String> {
    match item.source {
        PluginSource::Registry => {
            let target = resolved_version
                .filter(|v| !v.is_empty())
                .ok_or_else(|| format!("缺少插件 {} 的目标版本", item.name))?;
            let from = plugin.and_then(|p| p.version.clone());
            if from.as_deref() == Some(target) {
                return Ok(InstallPlanOutcome::Skip(InstallBatchResult {
                    name: item.name.clone(),
                    action: InstallBatchStatus::Skipped,
                    from,
                    version: Some(target.to_string()),
                    message: Some("已是目标版本，无需更新".to_string()),
                }));
            }
            let action = if plugin.is_some() {
                InstallPlanAction::Update
            } else {
                InstallPlanAction::Install
            };
            Ok(InstallPlanOutcome::Run(InstallPlanEntry {
                index,
                name: item.name.clone(),
                action,
                from,
                version: Some(target.to_string()),
                args: build_add_args(profile, &item.name, target),
                spec: item.spec.clone(),
                registry: true,
            }))
        }
        _ => {
            let from = plugin.and_then(|p| p.version.clone());
            if let Some(p) = plugin
                && p.spec == item.spec
            {
                return Ok(InstallPlanOutcome::Skip(InstallBatchResult {
                    name: item.name.clone(),
                    action: InstallBatchStatus::Skipped,
                    from: from.clone(),
                    version: from,
                    message: Some("已安装相同规格，无需更新".to_string()),
                }));
            }
            let action = if plugin.is_some() {
                InstallPlanAction::Update
            } else {
                InstallPlanAction::Install
            };
            Ok(InstallPlanOutcome::Run(InstallPlanEntry {
                index,
                name: item.name.clone(),
                action,
                from,
                version: None,
                args: build_spec_add_args(profile, &item.spec),
                spec: item.spec.clone(),
                registry: false,
            }))
        }
    }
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

/// GET /api/plugins/export
///
/// 导出当前 profile 的第三方插件（不含官方 @deepseek-ai/*）为可跨主机迁移的 JSON 文档。
/// 只读操作，不停止/重启 DSH；导出内容含来源、规格、已安装版本与启用状态供导入方参考。
pub async fn handle_export(State(inner): State<Arc<Inner>>) -> Response {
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
    let plugins = match load_plugins_from_dir(&dir) {
        Ok(p) => p,
        Err(e) => {
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("导出插件失败：{}", e),
            );
        }
    };
    let doc = PluginExportDocument {
        format: PLUGIN_EXPORT_FORMAT.to_string(),
        version: PLUGIN_EXPORT_VERSION,
        exported_at: crate::timefmt::now_rfc3339(),
        launcher_version: env!("CARGO_PKG_VERSION").to_string(),
        profile,
        plugins: plugins
            .into_iter()
            .map(|p| PluginExportItem {
                name: p.name,
                spec: p.spec,
                version: p.version,
                enabled: p.enabled,
                source: p.source,
            })
            .collect(),
    };
    Json(doc).into_response()
}

/// GET /api/plugins/registry-versions?name=<pkg>
///
/// 导入清单可能包含目标主机尚未安装的插件：允许按安全包名直接查询 npm 版本列表，
/// 不要求该插件已存在于当前 profile 清单；current 在已安装时返回目标主机现有版本。
pub async fn handle_registry_versions(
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
    if is_official(&name) {
        return json_error(
            StatusCode::BAD_REQUEST,
            format!("官方插件不支持管理：{}", name),
        );
    }
    if !is_safe_package_name(&name) {
        return json_error(StatusCode::BAD_REQUEST, format!("插件包名无效：{}", name));
    }
    let (_, dir) = match current_profile_dir(&inner) {
        Ok(v) => v,
        Err(e) => return json_error(StatusCode::BAD_REQUEST, e),
    };
    let current = load_plugins_from_dir(&dir)
        .ok()
        .and_then(|plugins| plugins.into_iter().find(|p| p.name == name))
        .and_then(|p| p.version);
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

/// 补齐批量安装结果：未写入结果的项按失败返回，保持与请求同序且不丢项。
fn fill_install_results(
    slots: Vec<Option<InstallBatchResult>>,
    items: &[InstallRequestItem],
) -> Vec<InstallBatchResult> {
    slots
        .into_iter()
        .enumerate()
        .map(|(index, slot)| {
            slot.unwrap_or_else(|| InstallBatchResult {
                name: items[index].name.clone(),
                action: InstallBatchStatus::Failed,
                from: None,
                version: None,
                message: Some("未得到插件安装结果".to_string()),
            })
        })
        .collect()
}

/// 并发解析批量安装中 registry 项的目标版本（顺序与 `requests` 一致）。
/// 显式版本必须存在于已发布版本列表；缺省取 dist-tags.latest。
async fn resolve_install_targets(
    dir: &Path,
    requests: &[(String, Option<String>)],
) -> Vec<Result<String, TargetError>> {
    if requests.is_empty() {
        return Vec::new();
    }
    let semaphore = Arc::new(tokio::sync::Semaphore::new(UPDATE_CHECK_CONCURRENCY));
    let mut tasks = tokio::task::JoinSet::new();
    for (index, (name, requested)) in requests.iter().cloned().enumerate() {
        let dir = dir.to_path_buf();
        let permit = Arc::clone(&semaphore);
        tasks.spawn(async move {
            let result = match permit.acquire_owned().await {
                Ok(_permit) => match query_pnpm_versions(&dir, &name).await {
                    Ok((versions, tags)) => {
                        resolve_upgrade_target(requested.as_deref(), &versions, &tags)
                    }
                    Err(e) => Err(TargetError::Upstream(e)),
                },
                Err(_) => Err(TargetError::Upstream("查询插件版本任务已取消".to_string())),
            };
            (index, result)
        });
    }
    let mut results: Vec<Option<Result<String, TargetError>>> =
        (0..requests.len()).map(|_| None).collect();
    while let Some(joined) = tasks.join_next().await {
        if let Ok((index, result)) = joined {
            results[index] = Some(result);
        }
    }
    results
        .into_iter()
        .map(|result| {
            result.unwrap_or_else(|| {
                Err(TargetError::Upstream(
                    "查询插件版本任务异常终止".to_string(),
                ))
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
    // 先登记写操作，再读取升级状态；与 upgrade::start_upgrade 的检查构成双向互斥。
    let operation = match begin_plugin_write_operation(
        &inner,
        NewOperation::plugin_write(
            "批量升级插件",
            format!("正在检查 {} 个插件的更新", names.len()),
        )
        .with_progress(0, names.len() as u64),
    ) {
        Ok(op) => op,
        Err(resp) => return resp,
    };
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
    let pending_names: Vec<String> = pending.iter().map(|(_, name, _, _)| name.clone()).collect();
    let pending_total = pending.len() as u64;
    operation.update(
        format!(
            "正在升级 {} 个插件：{}",
            pending_total,
            detail_names(&pending_names)
        ),
        0,
        pending_total,
    );
    let was_active = dsh_active(&inner);
    if was_active {
        inner.stop_process().await;
    }
    let mut upgraded_count = 0usize;
    for (position, (index, name, from, target)) in pending.into_iter().enumerate() {
        operation.update(
            format!(
                "正在升级 {}（第 {} 项，共 {} 项）",
                name,
                position + 1,
                pending_total
            ),
            position as u64,
            pending_total,
        );
        let args = build_add_args(&profile, &name, &target);
        match run_dsh_plugin(&operation, &inner, &args).await {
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
        operation.set_progress((position + 1) as u64, pending_total);
    }
    operation.set_progress(pending_total, pending_total);
    if was_active {
        operation.update_detail("正在恢复 dsh");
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

/// POST /api/plugins/install-batch
///
/// 导入后由用户主动点击「立即安装 / 立即更新」时调用：按目标主机当前清单决定每项
/// 安装（未安装）、更新（已安装且目标不同）或跳过（已是目标版本/相同规格）；
/// 全部 registry 目标版本在停止 DSH 前校验，只有存在待执行项时才停止并只重启一次。
pub async fn handle_install_batch(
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
    let items = match parse_install_body(&body) {
        Ok(v) => v,
        Err(e) => return json_error(StatusCode::BAD_REQUEST, e),
    };
    let _guard = PLUGIN_OP_LOCK.lock().await;
    // 先登记写操作，再读取升级状态；与 upgrade::start_upgrade 的检查构成双向互斥。
    let operation = match begin_plugin_write_operation(
        &inner,
        NewOperation::plugin_write("批量安装插件", format!("正在检查 {} 个安装项", items.len()))
            .with_progress(0, items.len() as u64),
    ) {
        Ok(op) => op,
        Err(resp) => return resp,
    };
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
                format!("安装插件失败：{}", e),
            );
        }
    };
    let plugins = match parse_plugins(&value, &dir) {
        Ok(p) => p,
        Err(e) => {
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("安装插件失败：{}", e),
            );
        }
    };
    // 先解析全部 registry 项目标版本；任何查询/版本校验失败都在停止 DSH 前拒绝整批请求。
    let registry_reqs: Vec<(String, Option<String>)> = items
        .iter()
        .filter(|item| item.source == PluginSource::Registry)
        .map(|item| (item.name.clone(), item.version.clone()))
        .collect();
    let registry_checked = resolve_install_targets(&dir, &registry_reqs).await;
    let mut resolved: HashMap<String, String> = HashMap::new();
    for ((name, _), result) in registry_reqs.iter().zip(registry_checked) {
        match result {
            Ok(target) => {
                resolved.insert(name.clone(), target);
            }
            Err(TargetError::BadRequest(e)) => {
                return json_error(StatusCode::BAD_REQUEST, e);
            }
            Err(TargetError::Upstream(e)) => {
                return json_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("安装插件失败：{}", e),
                );
            }
        }
    }
    let mut slots: Vec<Option<InstallBatchResult>> = items.iter().map(|_| None).collect();
    let mut pending: Vec<InstallPlanEntry> = Vec::new();
    for (index, item) in items.iter().enumerate() {
        let plugin = plugins.iter().find(|p| p.name == item.name);
        let target = if item.source == PluginSource::Registry {
            resolved.get(&item.name).map(String::as_str)
        } else {
            None
        };
        match plan_install_entry(index, item, plugin, target, &profile) {
            Ok(InstallPlanOutcome::Skip(result)) => slots[index] = Some(result),
            Ok(InstallPlanOutcome::Run(entry)) => pending.push(entry),
            Err(e) => {
                return json_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("安装插件失败：{}", e),
                );
            }
        }
    }
    if pending.is_empty() {
        return Json(InstallPluginsResponse {
            results: fill_install_results(slots, &items),
            restarted: false,
            warning: None,
            plugins,
        })
        .into_response();
    }
    let pending_names: Vec<String> = pending.iter().map(|entry| entry.name.clone()).collect();
    let pending_total = pending.len() as u64;
    operation.update(
        format!(
            "正在安装或更新 {} 个插件：{}",
            pending_total,
            detail_names(&pending_names)
        ),
        0,
        pending_total,
    );
    let was_active = dsh_active(&inner);
    if was_active {
        inner.stop_process().await;
    }
    let mut installed_count = 0usize;
    let mut updated_count = 0usize;
    for (position, entry) in pending.into_iter().enumerate() {
        let verb = match entry.action {
            InstallPlanAction::Install => "安装",
            InstallPlanAction::Update => "更新",
        };
        operation.update(
            format!(
                "正在{}插件 {}（第 {} 项，共 {} 项）",
                verb,
                entry.name,
                position + 1,
                pending_total
            ),
            position as u64,
            pending_total,
        );
        let op_result = run_dsh_plugin(&operation, &inner, &entry.args).await;
        match op_result {
            Ok(out) if out.success => {
                let final_version = if entry.registry {
                    entry.version.clone()
                } else {
                    read_installed_version(&dir, &entry.name).or_else(|| entry.version.clone())
                };
                let status = match entry.action {
                    InstallPlanAction::Install => {
                        installed_count += 1;
                        InstallBatchStatus::Installed
                    }
                    InstallPlanAction::Update => {
                        updated_count += 1;
                        InstallBatchStatus::Updated
                    }
                };
                let done_verb = if entry.action == InstallPlanAction::Install {
                    "已安装"
                } else {
                    "已更新"
                };
                if entry.registry {
                    inner.add_log(
                        "system",
                        format!(
                            "{}插件：{} → {}",
                            done_verb,
                            entry.name,
                            entry.version.as_deref().unwrap_or("未知版本")
                        ),
                    );
                } else if entry.action == InstallPlanAction::Install {
                    inner.add_log(
                        "system",
                        format!("已按原规格安装插件：{}（{}）", entry.name, entry.spec),
                    );
                } else {
                    inner.add_log(
                        "system",
                        format!("已按原规格更新插件：{}（{}）", entry.name, entry.spec),
                    );
                }
                let message = if entry.registry {
                    None
                } else if entry.action == InstallPlanAction::Install {
                    Some(format!("已按原规格安装：{}", entry.spec))
                } else {
                    Some(format!("已按原规格更新：{}", entry.spec))
                };
                slots[entry.index] = Some(InstallBatchResult {
                    name: entry.name.clone(),
                    action: status,
                    from: entry.from.clone(),
                    version: final_version,
                    message,
                });
            }
            Ok(out) => {
                let detail = upgrade::summarize_npm_error(&out.stdout, &out.stderr);
                let message = format!(
                    "插件{}失败（退出码 {}）：{}",
                    verb,
                    out.exit_code
                        .map(|c| c.to_string())
                        .unwrap_or_else(|| "未知".into()),
                    detail
                );
                inner.add_log(
                    "system",
                    format!("{}插件 {} 失败：{}", verb, entry.name, message),
                );
                slots[entry.index] = Some(InstallBatchResult {
                    name: entry.name.clone(),
                    action: InstallBatchStatus::Failed,
                    from: entry.from.clone(),
                    version: if entry.registry {
                        entry.version.clone()
                    } else {
                        None
                    },
                    message: Some(message),
                });
            }
            Err(e) => {
                let message = format!("插件{}失败：{}", verb, e);
                inner.add_log(
                    "system",
                    format!("{}插件 {} 失败：{}", verb, entry.name, message),
                );
                slots[entry.index] = Some(InstallBatchResult {
                    name: entry.name.clone(),
                    action: InstallBatchStatus::Failed,
                    from: entry.from.clone(),
                    version: if entry.registry {
                        entry.version.clone()
                    } else {
                        None
                    },
                    message: Some(message),
                });
            }
        }
        operation.set_progress((position + 1) as u64, pending_total);
    }
    operation.set_progress(pending_total, pending_total);
    if was_active {
        operation.update_detail("正在恢复 dsh");
    }
    let outcome = restart_dsh_if_needed(&inner, was_active).await;
    let completion = if installed_count + updated_count == 0 {
        "插件安装失败"
    } else if installed_count > 0 && updated_count > 0 {
        "插件安装与更新完成"
    } else if updated_count > 0 {
        "插件已更新"
    } else {
        "插件已安装"
    };
    let (restarted, warning) = outcome.into_parts(completion);
    let refreshed = load_plugins_from_dir(&dir).unwrap_or(plugins);
    Json(InstallPluginsResponse {
        results: fill_install_results(slots, &items),
        restarted,
        warning,
        plugins: refreshed,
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
    // 先登记写操作，再读取升级状态；与 upgrade::start_upgrade 的检查构成双向互斥。
    let _operation = match begin_plugin_write_operation(
        &inner,
        NewOperation::plugin_write(
            format!("{}插件", action),
            format!("正在{}插件：{}", action, detail_names(&names)),
        ),
    ) {
        Ok(op) => op,
        Err(resp) => return resp,
    };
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
    // 先登记写操作，再读取升级状态；与 upgrade::start_upgrade 的检查构成双向互斥。
    let _operation = match begin_plugin_write_operation(
        &inner,
        NewOperation::plugin_write(
            "删除插件",
            format!("正在删除插件：{}", detail_names(&names)),
        ),
    ) {
        Ok(op) => op,
        Err(resp) => return resp,
    };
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
    let op_result = run_dsh_plugin(&_operation, &inner, &args).await;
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
    // 先登记写操作，再读取升级状态；与 upgrade::start_upgrade 的检查构成双向互斥。
    let operation = match begin_plugin_write_operation(
        &inner,
        NewOperation::plugin_write("升级插件", format!("正在升级插件：{}", name)),
    ) {
        Ok(op) => op,
        Err(resp) => return resp,
    };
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
    operation.update_detail(format!("正在升级插件：{} → {}", name, target));
    let was_active = dsh_active(&inner);
    if was_active {
        inner.stop_process().await;
    }
    let args = build_add_args(&profile, &name, &target);
    let op_result = run_dsh_plugin(&operation, &inner, &args).await;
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
        let install_body = Bytes::from_static(
            br#"{"items":[{"name":"dsh-pet","source":"registry","version":"1.4.0"}]}"#,
        );
        let responses = vec![
            handle_enable(State(inner.clone()), headers.clone(), names_body.clone()).await,
            handle_disable(State(inner.clone()), headers.clone(), names_body.clone()).await,
            handle_remove(State(inner.clone()), headers.clone(), names_body.clone()).await,
            handle_upgrade(State(inner.clone()), headers.clone(), upgrade_body).await,
            handle_upgrade_batch(
                State(inner.clone()),
                headers.clone(),
                Bytes::from_static(br#"{"names":["dsh-pet"]}"#),
            )
            .await,
            handle_install_batch(State(inner.clone()), headers.clone(), install_body).await,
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
        // 唯一活动来源是登记表；不再用单独的 running 布尔伪装升级任务。
        let _upgrade_operation = inner
            .begin_operation(NewOperation::upgrade("测试升级", "升级任务进行中"))
            .unwrap();
        let names_body = Bytes::from_static(br#"{"names":["dsh-pet"]}"#);
        let upgrade_body = Bytes::from_static(br#"{"name":"dsh-pet"}"#);
        let responses = vec![
            handle_list(State(inner.clone())).await,
            handle_export(State(inner.clone())).await,
            handle_registry_versions(
                State(inner.clone()),
                Query(HashMap::from([("name".to_string(), "dsh-pet".to_string())])),
            )
            .await,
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
            handle_install_batch(
                State(inner.clone()),
                HeaderMap::new(),
                Bytes::from_static(
                    br#"{"items":[{"name":"dsh-pet","source":"registry","version":"1.4.0"}]}"#,
                ),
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
        {
            let operation = inner
                .begin_operation(NewOperation::plugin_write("测试写操作", "进行中"))
                .unwrap();
            assert!(is_write_active(&inner));
            let err = upgrade::start_upgrade(&inner, "0.2.0".to_string(), false).unwrap_err();
            assert_eq!(err.code, 409);
            assert_eq!(err.message, "插件管理操作正在进行中，请等待完成");
            assert!(!inner.upgrade.lock().unwrap().running);
            drop(operation);
        }
        assert!(!is_write_active(&inner));

        // 写操作释放后，已有升级登记（即使旧 running 字段仍为 false）会拒绝第二次升级。
        let upgrade_operation = inner
            .begin_operation(NewOperation::upgrade("测试升级", "进行中"))
            .unwrap();
        assert!(!inner.upgrade.lock().unwrap().running);
        let before = inner.lifecycle.registry().snapshot();
        let err = upgrade::start_upgrade(&inner, "0.2.0".to_string(), false).unwrap_err();
        assert_eq!(err.code, 409);
        assert_eq!(err.message, "已有升级任务正在进行中，请等待完成");
        assert_eq!(inner.lifecycle.registry().snapshot(), before);
        assert!(!inner.upgrade.lock().unwrap().running);
        drop(upgrade_operation);
        assert!(!inner.lifecycle.registry().is_upgrading());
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

    #[test]
    fn install_parse_plan_and_serialization_contract() {
        // ---- parse_install_body：结构、数量与安全校验 ----
        assert!(
            parse_install_body(b"")
                .unwrap_err()
                .contains("请求 JSON 无效")
        );
        assert!(
            parse_install_body(b"{bad")
                .unwrap_err()
                .contains("请求 JSON 无效")
        );
        assert!(
            parse_install_body(b"{}")
                .unwrap_err()
                .contains("缺少 items")
        );
        assert!(
            parse_install_body(br#"{"items":null}"#)
                .unwrap_err()
                .contains("缺少 items")
        );
        assert!(
            parse_install_body(br#"{"items":{}}"#)
                .unwrap_err()
                .contains("必须是数组")
        );
        assert!(
            parse_install_body(br#"{"items":[]}"#)
                .unwrap_err()
                .contains("不能为空")
        );
        assert!(
            parse_install_body(br#"{"items":[1]}"#)
                .unwrap_err()
                .contains("必须是对象")
        );
        assert!(
            parse_install_body(br#"{"items":[{}]}"#)
                .unwrap_err()
                .contains("缺少 name")
        );
        assert!(
            parse_install_body(br#"{"items":[{"name":1}]}"#)
                .unwrap_err()
                .contains("name 必须是字符串")
        );
        assert!(
            parse_install_body(br#"{"items":[{"name":"  "}]}"#)
                .unwrap_err()
                .contains("name 不能为空")
        );
        assert!(
            parse_install_body(br#"{"items":[{"name":"@deepseek-ai/dsh-foo"}]}"#)
                .unwrap_err()
                .contains("官方插件不支持管理")
        );
        assert!(
            parse_install_body(br#"{"items":[{"name":"../evil"}]}"#)
                .unwrap_err()
                .contains("插件包名无效")
        );
        assert!(
            parse_install_body(br#"{"items":[{"name":"a/b"}]}"#)
                .unwrap_err()
                .contains("插件包名无效")
        );
        assert!(
            parse_install_body(br#"{"items":[{"name":"dsh-a"},{"name":"dsh-a"}]}"#)
                .unwrap_err()
                .contains("重复插件名")
        );
        assert!(
            parse_install_body(br#"{"items":[{"name":"dsh-a","source":1}]}"#)
                .unwrap_err()
                .contains("source 必须是字符串")
        );
        assert!(
            parse_install_body(br#"{"items":[{"name":"dsh-a","source":"tar"}]}"#)
                .unwrap_err()
                .contains("来源无效")
        );
        assert!(
            parse_install_body(br#"{"items":[{"name":"dsh-a","spec":1}]}"#)
                .unwrap_err()
                .contains("spec 必须是字符串")
        );
        assert!(
            parse_install_body(br#"{"items":[{"name":"dsh-a","version":1}]}"#)
                .unwrap_err()
                .contains("version 必须是字符串")
        );
        assert!(
            parse_install_body(br#"{"items":[{"name":"dsh-a","source":"local"}]}"#)
                .unwrap_err()
                .contains("缺少 spec")
        );
        assert!(
            parse_install_body(br#"{"items":[{"name":"dsh-a","source":"local","spec":"^1.0.0"}]}"#)
                .unwrap_err()
                .contains("来源声明")
        );
        assert!(
            parse_install_body(br#"{"items":[{"name":"dsh-a","source":"local","spec":"-evil"}]}"#)
                .unwrap_err()
                .contains("不能以 - 开头")
        );
        assert!(
            parse_install_body(
                br#"{"items":[{"name":"dsh-a","source":"local","spec":"file:../a b.tgz"}]}"#
            )
            .unwrap_err()
            .contains("空白或控制字符")
        );
        assert!(parse_install_body(b"{\"items\":[{\"name\":\"dsh-a\",\"source\":\"local\",\"spec\":\"file:../a\\nb\"}]}").unwrap_err().contains("空白或控制字符"));
        let long_spec = format!("file:{}", "a".repeat(MAX_SPEC_LEN));
        let long_body = format!(
            "{{\"items\":[{{\"name\":\"dsh-a\",\"source\":\"local\",\"spec\":\"{}\"}}]}}",
            long_spec
        );
        assert!(
            parse_install_body(long_body.as_bytes())
                .unwrap_err()
                .contains("过长")
        );
        let too_many: Vec<String> = (0..=MAX_BATCH_NAMES)
            .map(|i| format!("{{\"name\":\"p{}\"}}", i))
            .collect();
        let too_many_body = format!("{{\"items\":[{}]}}", too_many.join(","));
        assert!(
            parse_install_body(too_many_body.as_bytes())
                .unwrap_err()
                .contains("不能超过 200")
        );
        let max_items: Vec<String> = (0..MAX_BATCH_NAMES)
            .map(|i| format!("{{\"name\":\"p{}\"}}", i))
            .collect();
        let max_body = format!("{{\"items\":[{}]}}", max_items.join(","));
        assert_eq!(
            parse_install_body(max_body.as_bytes()).unwrap().len(),
            MAX_BATCH_NAMES
        );

        // 合法请求：默认 source 由 spec 推导；空白字段视为 None；非 registry 忽略 version。
        let items = parse_install_body(
            br#"{"items":[
                {"name":" dsh-reg ","version":" 1.4.0 ","spec":"^1.0.0"},
                {"name":"dsh-local","source":"local","spec":"file:../vendor/a-1.0.0.tgz","version":"9.9.9"},
                {"name":"dsh-git","spec":"github:censir/dsh-plugins"},
                {"name":"dsh-url","source":"URL","spec":"https://example.com/dsh-url-1.0.0.tgz"},
                {"name":"dsh-empty","version":"  ","spec":"  "}
            ]}"#,
        )
        .unwrap();
        assert_eq!(items.len(), 5);
        assert_eq!(
            items[0],
            InstallRequestItem {
                name: "dsh-reg".into(),
                source: PluginSource::Registry,
                spec: "^1.0.0".into(),
                version: Some("1.4.0".into())
            }
        );
        assert_eq!(
            items[1],
            InstallRequestItem {
                name: "dsh-local".into(),
                source: PluginSource::Local,
                spec: "file:../vendor/a-1.0.0.tgz".into(),
                version: None
            }
        );
        assert_eq!(items[2].source, PluginSource::Git);
        assert_eq!(items[3].source, PluginSource::Url);
        assert_eq!(
            items[4],
            InstallRequestItem {
                name: "dsh-empty".into(),
                source: PluginSource::Registry,
                spec: String::new(),
                version: None
            }
        );

        // ---- plan_install_entry：未安装/旧版/同版本/清单版本未知/非 registry 规格变化 ----
        let profile = "web";
        let registry_item = &items[0];
        let installed = PluginInfo {
            name: "dsh-reg".into(),
            version: Some("1.2.3".into()),
            spec: "^1.2.3".into(),
            enabled: true,
            source: PluginSource::Registry,
            upgradable: true,
        };
        match plan_install_entry(0, registry_item, None, Some("1.4.0"), profile).unwrap() {
            InstallPlanOutcome::Run(entry) => {
                assert_eq!(entry.action, InstallPlanAction::Install);
                assert_eq!(entry.from, None);
                assert_eq!(entry.version.as_deref(), Some("1.4.0"));
                assert_eq!(entry.args, build_add_args("web", "dsh-reg", "1.4.0"));
                assert!(entry.registry);
            }
            other => panic!("未安装应进入安装队列：{other:?}"),
        }
        match plan_install_entry(1, registry_item, Some(&installed), Some("1.4.0"), profile)
            .unwrap()
        {
            InstallPlanOutcome::Run(entry) => {
                assert_eq!(entry.action, InstallPlanAction::Update);
                assert_eq!(entry.from.as_deref(), Some("1.2.3"));
                assert_eq!(entry.version.as_deref(), Some("1.4.0"));
                assert_eq!(entry.args, build_add_args("web", "dsh-reg", "1.4.0"));
            }
            other => panic!("旧版应进入更新队列：{other:?}"),
        }
        match plan_install_entry(2, registry_item, Some(&installed), Some("1.2.3"), profile)
            .unwrap()
        {
            InstallPlanOutcome::Skip(res) => {
                assert_eq!(res.action, InstallBatchStatus::Skipped);
                assert_eq!(res.from.as_deref(), Some("1.2.3"));
                assert_eq!(res.version.as_deref(), Some("1.2.3"));
                assert!(res.message.unwrap().contains("已是目标版本"));
            }
            other => panic!("同版本应跳过：{other:?}"),
        }
        let unknown_version = PluginInfo {
            version: None,
            ..installed.clone()
        };
        match plan_install_entry(
            3,
            registry_item,
            Some(&unknown_version),
            Some("1.4.0"),
            profile,
        )
        .unwrap()
        {
            InstallPlanOutcome::Run(entry) => {
                assert_eq!(entry.action, InstallPlanAction::Update);
                assert_eq!(entry.from, None);
                assert_eq!(entry.version.as_deref(), Some("1.4.0"));
            }
            other => panic!("清单版本未知应重装/更新：{other:?}"),
        }
        assert!(plan_install_entry(0, registry_item, None, None, profile).is_err());

        let local_item = &items[1];
        match plan_install_entry(4, local_item, None, None, profile).unwrap() {
            InstallPlanOutcome::Run(entry) => {
                assert_eq!(entry.action, InstallPlanAction::Install);
                assert_eq!(entry.from, None);
                assert_eq!(entry.version, None);
                assert_eq!(
                    entry.args,
                    names(&[
                        "plugin",
                        "--profile",
                        "web",
                        "add",
                        "file:../vendor/a-1.0.0.tgz"
                    ])
                );
                assert!(!entry.args.iter().any(|a| a == "--save-exact"));
                assert!(!entry.registry);
            }
            other => panic!("非 registry 未安装应按原规格安装：{other:?}"),
        }
        let local_installed = PluginInfo {
            name: "dsh-local".into(),
            version: Some("1.0.0".into()),
            spec: "file:../vendor/a-1.0.0.tgz".into(),
            enabled: false,
            source: PluginSource::Local,
            upgradable: false,
        };
        match plan_install_entry(5, local_item, Some(&local_installed), None, profile).unwrap() {
            InstallPlanOutcome::Skip(res) => {
                assert_eq!(res.action, InstallBatchStatus::Skipped);
                assert!(res.message.unwrap().contains("相同规格"));
            }
            other => panic!("非 registry 同规格应跳过：{other:?}"),
        }
        let local_old = PluginInfo {
            spec: "file:../vendor/a-0.9.0.tgz".into(),
            ..local_installed
        };
        match plan_install_entry(6, local_item, Some(&local_old), None, profile).unwrap() {
            InstallPlanOutcome::Run(entry) => {
                assert_eq!(entry.action, InstallPlanAction::Update);
                assert_eq!(entry.from.as_deref(), Some("1.0.0"));
                assert_eq!(
                    entry.args,
                    names(&[
                        "plugin",
                        "--profile",
                        "web",
                        "add",
                        "file:../vendor/a-1.0.0.tgz"
                    ])
                );
            }
            other => panic!("非 registry 规格变化应更新：{other:?}"),
        }

        // ---- 导出文档与批量结果序列化契约 ----
        let doc = PluginExportDocument {
            format: PLUGIN_EXPORT_FORMAT.to_string(),
            version: PLUGIN_EXPORT_VERSION,
            exported_at: "2026-12-23T00:00:00Z".into(),
            launcher_version: "0.1.7".into(),
            profile: "web".into(),
            plugins: vec![
                PluginExportItem {
                    name: "dsh-pet".into(),
                    spec: "^1.2.3".into(),
                    version: Some("1.2.3".into()),
                    enabled: true,
                    source: PluginSource::Registry,
                },
                PluginExportItem {
                    name: "dsh-local".into(),
                    spec: "file:../x".into(),
                    version: None,
                    enabled: false,
                    source: PluginSource::Local,
                },
            ],
        };
        let v = serde_json::to_value(&doc).unwrap();
        assert_eq!(v["format"], "dsh-web-launcher.plugins");
        assert_eq!(v["version"], 1);
        assert_eq!(v["exportedAt"], "2026-12-23T00:00:00Z");
        assert_eq!(v["launcherVersion"], "0.1.7");
        assert_eq!(v["profile"], "web");
        assert_eq!(v["plugins"][0]["source"], "registry");
        assert_eq!(v["plugins"][0]["enabled"], true);
        assert_eq!(v["plugins"][0]["version"], "1.2.3");
        assert_eq!(v["plugins"][1]["source"], "local");
        assert!(v["plugins"][1].as_object().unwrap().contains_key("version"));
        assert!(v["plugins"][1]["version"].is_null());
        let round: PluginExportDocument = serde_json::from_value(v.clone()).unwrap();
        assert_eq!(serde_json::to_value(&round).unwrap(), v);

        let resp = InstallPluginsResponse {
            results: vec![
                InstallBatchResult {
                    name: "a".into(),
                    action: InstallBatchStatus::Installed,
                    from: None,
                    version: Some("1.4.0".into()),
                    message: None,
                },
                InstallBatchResult {
                    name: "b".into(),
                    action: InstallBatchStatus::Updated,
                    from: Some("1.2.3".into()),
                    version: Some("1.4.0".into()),
                    message: None,
                },
                InstallBatchResult {
                    name: "c".into(),
                    action: InstallBatchStatus::Skipped,
                    from: Some("1.4.0".into()),
                    version: Some("1.4.0".into()),
                    message: Some("已是目标版本，无需更新".into()),
                },
                InstallBatchResult {
                    name: "d".into(),
                    action: InstallBatchStatus::Failed,
                    from: None,
                    version: Some("1.3.0".into()),
                    message: Some("插件安装失败".into()),
                },
            ],
            restarted: false,
            warning: None,
            plugins: vec![],
        };
        let v = serde_json::to_value(&resp).unwrap();
        assert_eq!(v["results"][0]["action"], "installed");
        assert_eq!(v["results"][1]["action"], "updated");
        assert_eq!(v["results"][2]["action"], "skipped");
        assert_eq!(v["results"][3]["action"], "failed");
        assert!(v["results"][0].as_object().unwrap().contains_key("from"));
        assert!(v["results"][0]["from"].is_null());
        assert!(v["results"][0].as_object().unwrap().contains_key("message"));
        assert!(v.as_object().unwrap().contains_key("warning"));
        assert_eq!(v["restarted"], false);
        let request_items =
            parse_install_body(br#"{"items":[{"name":"a"},{"name":"b"}]}"#).unwrap();
        let filled = fill_install_results(
            vec![
                Some(InstallBatchResult {
                    name: "a".into(),
                    action: InstallBatchStatus::Installed,
                    from: None,
                    version: Some("1.4.0".into()),
                    message: None,
                }),
                None,
            ],
            &request_items,
        );
        assert_eq!(filled.len(), 2);
        assert_eq!(filled[1].name, "b");
        assert_eq!(filled[1].action, InstallBatchStatus::Failed);
        assert!(
            filled[1]
                .message
                .as_deref()
                .unwrap()
                .contains("未得到插件安装结果")
        );
    }

    #[cfg(unix)]
    async fn resp_json(resp: Response) -> (StatusCode, Value) {
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), 4 * 1024 * 1024)
            .await
            .unwrap();
        let value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        (status, value)
    }

    #[cfg(unix)]
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn install_batch_export_and_registry_versions_flow_with_fake_tools() {
        use std::os::unix::fs::PermissionsExt;

        let _env_guard = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let base = temp_home("install-flow-unix");
        let home = base.join("dsh-home");
        let pdir = profile_dir_for(&home, "web").unwrap();
        let write_manifest = |value: &Value| {
            write_text(
                &pdir.join("package.json"),
                &(serde_json::to_string_pretty(value).unwrap() + "\n"),
            );
        };
        let write_pkg = |name: &str, version: &str| {
            write_text(
                &pdir.join("node_modules").join(name).join("package.json"),
                &format!("{{\"name\":\"{}\",\"version\":\"{}\"}}\n", name, version),
            );
        };
        let read_log = |path: &Path| -> Vec<String> {
            std::fs::read_to_string(path)
                .unwrap_or_default()
                .lines()
                .map(|line| line.trim().to_string())
                .filter(|line| !line.is_empty())
                .collect()
        };
        let read_manifest = |path: &Path| -> Value {
            serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
        };

        write_manifest(&json!({
            "name": "profile-web",
            "dependencies": {
                "dsh-pet": "^1.2.3",
                "dsh-latest": "^1.4.0",
                "dsh-local": "file:../vendor/dsh-local-1.0.0.tgz",
                "dsh-local-upd": "file:../vendor/dsh-local-upd-1.0.0.tgz",
                "@deepseek-ai/dsh": "^0.1.0"
            },
            "dsh": {"profile": {"bundles": ["dsh-pet", "dsh-local"]}}
        }));
        for (name, version) in [
            ("dsh-pet", "1.2.3"),
            ("dsh-latest", "1.4.0"),
            ("dsh-local", "1.0.0"),
            ("dsh-local-upd", "1.0.0"),
        ] {
            write_pkg(name, version);
        }

        let pnpm = base.join("fake-pnpm.sh");
        let pnpm_log = base.join("pnpm-calls.log");
        let pnpm_fail = base.join("pnpm-fail.flag");
        write_text(
            &pnpm,
            &format!(
                "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\nif [ -f '{}' ]; then\n  echo 'pnpm error code E404 fake' >&2\n  exit 1\nfi\nprintf '%s\\n' '{{\"versions\":[\"1.2.3\",\"1.0.0\",\"1.4.0\",\"1.3.0\"],\"dist-tags\":{{\"latest\":\"1.4.0\",\"beta\":\"1.3.0\"}}}}'\n",
                pnpm_log.display(),
                pnpm_fail.display()
            ),
        );
        std::fs::set_permissions(&pnpm, std::fs::Permissions::from_mode(0o755)).unwrap();

        let dsh = base.join("fake-dsh.sh");
        let dsh_log = base.join("dsh-calls.log");
        let dsh_fail = base.join("dsh-plugin-fail.flag");
        let plugin_js = base.join("fake-dsh-plugin.cjs");
        write_text(
            &plugin_js,
            r#"const fs = require('fs');
const path = require('path');
const home = process.env.DSH_HOME;
function fail(msg) { process.stderr.write(msg + '\n'); process.exit(2); }
if (!home) fail('fake dsh plugin: DSH_HOME missing');
const args = process.argv.slice(2);
if (args[0] !== 'plugin') fail('fake dsh plugin: expected plugin, got ' + args.join(' '));
let profile = null;
let action = null;
const rest = [];
for (let i = 1; i < args.length; i += 1) {
  const a = args[i];
  if (a === '--profile') { profile = args[i + 1]; i += 1; }
  else if (action === null && (a === 'add' || a === 'remove')) action = a;
  else if (action !== null) rest.push(a);
  else fail('fake dsh plugin: unexpected arg ' + a);
}
if (!profile || action !== 'add') fail('fake dsh plugin: unsupported args ' + args.join(' '));
const specs = rest.filter((a) => !a.startsWith('-'));
if (specs.length !== 1) fail('fake dsh plugin: add needs exactly one spec, got ' + specs.join(', '));
const spec = specs[0];
const dir = path.join(home, 'profiles', profile);
const manifestPath = path.join(dir, 'package.json');
const manifest = JSON.parse(fs.readFileSync(manifestPath, 'utf8'));
if (!manifest.dependencies || typeof manifest.dependencies !== 'object') manifest.dependencies = {};
let name;
let version;
if (/^(file:|https:|http:|github:|git@)/.test(spec)) {
  const m = spec.match(/^(.*)-(\d+\.\d+\.\d+(?:-[0-9A-Za-z.-]+)?)\.tgz$/);
  if (!m) fail('fake dsh plugin: cannot derive package from ' + spec);
  name = path.basename(m[1]);
  version = m[2];
  manifest.dependencies[name] = spec;
} else {
  const at = spec.startsWith('@') ? spec.indexOf('@', 1) : spec.indexOf('@');
  if (at <= 0) fail('fake dsh plugin: bad registry spec ' + spec);
  name = spec.slice(0, at);
  version = spec.slice(at + 1);
  manifest.dependencies[name] = version;
}
const pkgDir = path.join(dir, 'node_modules', name);
fs.mkdirSync(pkgDir, { recursive: true });
fs.writeFileSync(path.join(pkgDir, 'package.json'), JSON.stringify({ name, version }, null, 2) + '\n');
fs.writeFileSync(manifestPath, JSON.stringify(manifest, null, 2) + '\n');
process.stdout.write('fake dsh added ' + name + '@' + version + '\n');
"#,
        );
        write_text(
            &dsh,
            &format!(
                "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\nif [ -f '{}' ]; then\n  echo 'fake dsh plugin failed: simulated error' >&2\n  exit 1\nfi\nexec node '{}' \"$@\"\n",
                dsh_log.display(),
                dsh_fail.display(),
                plugin_js.display()
            ),
        );
        std::fs::set_permissions(&dsh, std::fs::Permissions::from_mode(0o755)).unwrap();

        struct RestoreEnv(Vec<(&'static str, Option<std::ffi::OsString>)>);
        impl Drop for RestoreEnv {
            fn drop(&mut self) {
                for (key, value) in &self.0 {
                    unsafe {
                        match value {
                            Some(v) => std::env::set_var(key, v),
                            None => std::env::remove_var(key),
                        }
                    }
                }
            }
        }
        let _restore = RestoreEnv(vec![
            (
                "DSH_LAUNCHER_DSH_HOME",
                std::env::var_os("DSH_LAUNCHER_DSH_HOME"),
            ),
            ("DSH_LAUNCHER_PNPM", std::env::var_os("DSH_LAUNCHER_PNPM")),
        ]);
        unsafe {
            std::env::set_var("DSH_LAUNCHER_DSH_HOME", &home);
            std::env::set_var("DSH_LAUNCHER_PNPM", &pnpm);
        }

        let cfg = crate::config::Config {
            dsh_path: Some(dsh.to_string_lossy().to_string()),
            ..Default::default()
        };
        let inner = Inner::new(PathBuf::from("unused.json"), cfg, 0, None);

        // 1) 导出：排除官方插件，带来源/规格/启用状态/版本
        let (status, export) = resp_json(handle_export(State(inner.clone())).await).await;
        assert_eq!(status, StatusCode::OK, "{export}");
        assert_eq!(export["format"], PLUGIN_EXPORT_FORMAT);
        assert_eq!(export["version"], 1);
        assert_eq!(export["profile"], "web");
        assert_eq!(export["launcherVersion"], env!("CARGO_PKG_VERSION"));
        assert!(export["exportedAt"].as_str().unwrap().ends_with('Z'));
        let exported = export["plugins"].as_array().unwrap();
        assert_eq!(exported.len(), 4, "{export}");
        assert!(exported.iter().all(|p| p["name"] != "@deepseek-ai/dsh"));
        let find_export = |name: &str| exported.iter().find(|p| p["name"] == name).unwrap();
        assert_eq!(find_export("dsh-pet")["version"], "1.2.3");
        assert_eq!(find_export("dsh-pet")["spec"], "^1.2.3");
        assert_eq!(find_export("dsh-pet")["enabled"], true);
        assert_eq!(find_export("dsh-pet")["source"], "registry");
        assert_eq!(find_export("dsh-local")["source"], "local");
        assert_eq!(find_export("dsh-local")["enabled"], true);
        assert_eq!(find_export("dsh-latest")["enabled"], false);

        // 2) 通用版本查询：未安装插件也可查；已安装返回 current；非法/官方拒绝；pnpm 失败软错误
        let query = |name: &str| Query(HashMap::from([("name".to_string(), name.to_string())]));
        let (status, rv) =
            resp_json(handle_registry_versions(State(inner.clone()), query("dsh-new")).await).await;
        assert_eq!(status, StatusCode::OK, "{rv}");
        assert_eq!(rv["name"], "dsh-new");
        assert!(rv["current"].is_null());
        assert_eq!(rv["latest"], "1.4.0");
        assert_eq!(rv["versions"], json!(["1.4.0", "1.3.0", "1.2.3", "1.0.0"]));
        assert_eq!(rv["tags"]["beta"], "1.3.0");
        assert!(rv["error"].is_null());
        let (_, rv) =
            resp_json(handle_registry_versions(State(inner.clone()), query("dsh-pet")).await).await;
        assert_eq!(rv["current"], "1.2.3");
        let (status, err) = resp_json(
            handle_registry_versions(State(inner.clone()), query("@deepseek-ai/x")).await,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(
            err["error"]
                .as_str()
                .unwrap()
                .contains("官方插件不支持管理")
        );
        let (status, err) =
            resp_json(handle_registry_versions(State(inner.clone()), query("../evil")).await).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(err["error"].as_str().unwrap().contains("插件包名无效"));
        let (status, err) =
            resp_json(handle_registry_versions(State(inner.clone()), Query(HashMap::new())).await)
                .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(err["error"].as_str().unwrap().contains("缺少插件名参数"));
        write_text(&pnpm_fail, "fail");
        let (status, rv) =
            resp_json(handle_registry_versions(State(inner.clone()), query("dsh-new")).await).await;
        assert_eq!(status, StatusCode::OK);
        assert!(rv["error"].as_str().unwrap().contains("获取插件版本失败"));
        assert!(rv["versions"].as_array().unwrap().is_empty());
        std::fs::remove_file(&pnpm_fail).unwrap();

        // 3) 批量安装校验失败：整批 400/500 且不调用 dsh plugin、不改清单
        let rejects: [(&'static str, &'static str); 9] = [
            (r#"{"items":[]}"#, "不能为空"),
            (
                r#"{"items":[{"name":"@deepseek-ai/dsh-x"}]}"#,
                "官方插件不支持管理",
            ),
            (r#"{"items":[{"name":"../evil"}]}"#, "插件包名无效"),
            (
                r#"{"items":[{"name":"dsh-a"},{"name":"dsh-a"}]}"#,
                "重复插件名",
            ),
            (
                r#"{"items":[{"name":"dsh-pet","version":"9.9.9"}]}"#,
                "版本不存在：9.9.9",
            ),
            (
                r#"{"items":[{"name":"dsh-pet","version":"1.2.3;bad"}]}"#,
                "版本号格式无效",
            ),
            (
                r#"{"items":[{"name":"dsh-local","source":"local","spec":"^1.0.0"}]}"#,
                "来源声明",
            ),
            (
                r#"{"items":[{"name":"dsh-local","source":"local","spec":"-evil"}]}"#,
                "不能以 - 开头",
            ),
            (
                r#"{"items":[{"name":"dsh-local","source":"local"}]}"#,
                "缺少 spec",
            ),
        ];
        let manifest_before = std::fs::read(pdir.join("package.json")).unwrap();
        for (body, needle) in rejects {
            let (status, err) = resp_json(
                handle_install_batch(
                    State(inner.clone()),
                    HeaderMap::new(),
                    Bytes::copy_from_slice(body.as_bytes()),
                )
                .await,
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{body} -> {err}");
            let message = err["error"].as_str().unwrap_or("");
            assert!(message.contains(needle), "{body} -> {err}");
        }
        assert!(read_log(&dsh_log).is_empty(), "校验失败不应调用 dsh plugin");
        assert_eq!(
            std::fs::read(pdir.join("package.json")).unwrap(),
            manifest_before
        );
        write_text(&pnpm_fail, "fail");
        let (status, err) = resp_json(
            handle_install_batch(
                State(inner.clone()),
                HeaderMap::new(),
                Bytes::from_static(br#"{"items":[{"name":"dsh-pet"}]}"#),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert!(err["error"].as_str().unwrap().contains("安装插件失败"));
        assert!(
            read_log(&dsh_log).is_empty(),
            "版本查询失败不应调用 dsh plugin"
        );
        std::fs::remove_file(&pnpm_fail).unwrap();

        // 4) 用户点击「立即安装 / 立即更新」：安装/更新/跳过按请求顺序逐项报告
        let batch_body = br#"{"items":[
            {"name":"dsh-new","source":"registry","spec":"^1.0.0"},
            {"name":"dsh-pet","source":"registry","spec":"^1.2.3","version":"1.4.0"},
            {"name":"dsh-latest","source":"registry","version":"1.4.0"},
            {"name":"dsh-local","source":"local","spec":"file:../vendor/dsh-local-1.0.0.tgz"},
            {"name":"dsh-local-upd","source":"local","spec":"file:../vendor/dsh-local-upd-2.0.0.tgz"},
            {"name":"dsh-local-new","source":"local","spec":"file:../vendor/dsh-local-new-3.1.0.tgz"},
            {"name":"dsh-pinned","source":"registry","version":"1.3.0"}
        ]}"#;
        let (status, out) = resp_json(
            handle_install_batch(
                State(inner.clone()),
                HeaderMap::new(),
                Bytes::from_static(batch_body),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{out}");
        assert_eq!(out["restarted"], false);
        assert!(out["warning"].is_null());
        let results = out["results"].as_array().unwrap();
        assert_eq!(results.len(), 7, "{out}");
        let expect =
            |i: usize, name: &str, action: &str, from: Option<&str>, version: Option<&str>| {
                assert_eq!(results[i]["name"], name, "结果顺序应与请求一致：{out}");
                assert_eq!(results[i]["action"], action, "{out}");
                assert_eq!(results[i]["from"].as_str(), from, "{out}");
                assert_eq!(results[i]["version"].as_str(), version, "{out}");
            };
        expect(0, "dsh-new", "installed", None, Some("1.4.0"));
        expect(1, "dsh-pet", "updated", Some("1.2.3"), Some("1.4.0"));
        expect(2, "dsh-latest", "skipped", Some("1.4.0"), Some("1.4.0"));
        expect(3, "dsh-local", "skipped", Some("1.0.0"), Some("1.0.0"));
        expect(4, "dsh-local-upd", "updated", Some("1.0.0"), Some("2.0.0"));
        expect(5, "dsh-local-new", "installed", None, Some("3.1.0"));
        expect(6, "dsh-pinned", "installed", None, Some("1.3.0"));
        assert!(
            results[2]["message"]
                .as_str()
                .unwrap()
                .contains("已是目标版本")
        );
        assert!(results[3]["message"].as_str().unwrap().contains("相同规格"));
        assert!(
            results[4]["message"]
                .as_str()
                .unwrap()
                .contains("已按原规格更新")
        );
        assert!(
            results[5]["message"]
                .as_str()
                .unwrap()
                .contains("已按原规格安装")
        );
        assert!(results[0]["message"].is_null());
        assert!(results[1]["message"].is_null());
        assert_eq!(
            read_log(&dsh_log),
            names(&[
                "plugin --profile web add dsh-new@1.4.0 --save-exact",
                "plugin --profile web add dsh-pet@1.4.0 --save-exact",
                "plugin --profile web add file:../vendor/dsh-local-upd-2.0.0.tgz",
                "plugin --profile web add file:../vendor/dsh-local-new-3.1.0.tgz",
                "plugin --profile web add dsh-pinned@1.3.0 --save-exact",
            ])
        );
        let pnpm_calls = read_log(&pnpm_log);
        assert!(
            pnpm_calls.len() >= 8,
            "应通过 pnpm view 解析 registry 目标版本：{pnpm_calls:?}"
        );
        assert!(
            pnpm_calls.iter().all(|c| c.contains("view ")),
            "{pnpm_calls:?}"
        );
        let refreshed = out["plugins"].as_array().unwrap();
        let find_p = |name: &str| refreshed.iter().find(|p| p["name"] == name).unwrap();
        assert_eq!(find_p("dsh-new")["version"], "1.4.0");
        assert_eq!(find_p("dsh-pet")["version"], "1.4.0");
        assert_eq!(find_p("dsh-local-upd")["version"], "2.0.0");
        assert_eq!(
            find_p("dsh-local-upd")["spec"],
            "file:../vendor/dsh-local-upd-2.0.0.tgz"
        );
        assert_eq!(find_p("dsh-local-upd")["source"], "local");
        assert_eq!(find_p("dsh-local-new")["version"], "3.1.0");
        assert_eq!(find_p("dsh-pinned")["version"], "1.3.0");
        let manifest = read_manifest(&pdir.join("package.json"));
        assert_eq!(manifest["dependencies"]["dsh-new"], "1.4.0");
        assert_eq!(manifest["dependencies"]["dsh-pet"], "1.4.0");
        assert_eq!(
            manifest["dependencies"]["dsh-local-upd"],
            "file:../vendor/dsh-local-upd-2.0.0.tgz"
        );
        assert_eq!(
            manifest["dsh"]["profile"]["bundles"],
            json!(["dsh-pet", "dsh-local"])
        );

        // 5) 再次执行同等请求：全部跳过且不再调用 dsh plugin
        let dsh_calls_before = read_log(&dsh_log).len();
        let (status, out) = resp_json(
            handle_install_batch(
                State(inner.clone()),
                HeaderMap::new(),
                Bytes::from_static(
                    br#"{"items":[{"name":"dsh-new","version":"1.4.0"},{"name":"dsh-pet","version":"1.4.0"},{"name":"dsh-local","source":"local","spec":"file:../vendor/dsh-local-1.0.0.tgz"}]}"#,
                ),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{out}");
        let results = out["results"].as_array().unwrap();
        assert_eq!(results.len(), 3);
        assert!(results.iter().all(|r| r["action"] == "skipped"), "{out}");
        assert_eq!(out["restarted"], false);
        assert_eq!(
            read_log(&dsh_log).len(),
            dsh_calls_before,
            "全部跳过不应再调用 dsh plugin"
        );

        // 6) 单项执行失败：200 逐项 failed，保留原版本与清单；重试成功
        write_text(&dsh_fail, "fail");
        let calls_before = read_log(&dsh_log).len();
        let retry_body = br#"{"items":[{"name":"dsh-fresh","version":"1.4.0"},{"name":"dsh-pet","version":"1.3.0"}]}"#;
        let (status, out) = resp_json(
            handle_install_batch(
                State(inner.clone()),
                HeaderMap::new(),
                Bytes::from_static(retry_body),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{out}");
        let results = out["results"].as_array().unwrap();
        assert_eq!(results[0]["action"], "failed", "{out}");
        assert_eq!(results[0]["version"], "1.4.0");
        assert!(results[0]["message"].as_str().unwrap().contains("退出码 1"));
        assert!(
            results[0]["message"]
                .as_str()
                .unwrap()
                .contains("simulated error")
        );
        assert_eq!(results[1]["action"], "failed", "{out}");
        assert_eq!(results[1]["from"], "1.4.0");
        assert_eq!(results[1]["version"], "1.3.0");
        assert!(
            results[1]["message"]
                .as_str()
                .unwrap()
                .contains("插件更新失败")
        );
        assert_eq!(read_log(&dsh_log).len(), calls_before + 2);
        let manifest = read_manifest(&pdir.join("package.json"));
        assert!(
            manifest["dependencies"].get("dsh-fresh").is_none(),
            "失败不应改动清单"
        );
        assert_eq!(manifest["dependencies"]["dsh-pet"], "1.4.0");
        let pet = out["plugins"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["name"] == "dsh-pet")
            .unwrap();
        assert_eq!(pet["version"], "1.4.0");
        std::fs::remove_file(&dsh_fail).unwrap();
        let (status, out) = resp_json(
            handle_install_batch(
                State(inner.clone()),
                HeaderMap::new(),
                Bytes::from_static(retry_body),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{out}");
        let results = out["results"].as_array().unwrap();
        assert_eq!(results[0]["action"], "installed");
        assert_eq!(results[1]["action"], "updated");
        assert_eq!(results[1]["from"], "1.4.0");
        assert_eq!(results[1]["version"], "1.3.0");

        // 7) 清单损坏/缺失：导出与批量安装返回 500 中文错误
        std::fs::remove_file(pdir.join("package.json")).unwrap();
        let (status, err) = resp_json(handle_export(State(inner.clone())).await).await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert!(err["error"].as_str().unwrap().contains("导出插件失败"));
        let (status, err) = resp_json(
            handle_install_batch(
                State(inner.clone()),
                HeaderMap::new(),
                Bytes::from_static(br#"{"items":[{"name":"dsh-new"}]}"#),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert!(err["error"].as_str().unwrap().contains("安装插件失败"));

        let _ = std::fs::remove_dir_all(&base);
    }

    #[cfg(unix)]
    struct TestEnvRestore(Vec<(&'static str, Option<std::ffi::OsString>)>);

    #[cfg(unix)]
    impl TestEnvRestore {
        fn set(pairs: &[(&'static str, &Path)]) -> Self {
            let previous = pairs
                .iter()
                .map(|(key, _)| (*key, std::env::var_os(key)))
                .collect();
            for (key, value) in pairs {
                unsafe {
                    std::env::set_var(key, value);
                }
            }
            Self(previous)
        }
    }

    #[cfg(unix)]
    impl Drop for TestEnvRestore {
        fn drop(&mut self) {
            for (key, value) in &self.0 {
                unsafe {
                    match value {
                        Some(value) => std::env::set_var(key, value),
                        None => std::env::remove_var(key),
                    }
                }
            }
        }
    }

    #[cfg(unix)]
    fn write_plugin_home(home: &Path, manifest: &Value, packages: &[(&str, &str)]) -> PathBuf {
        let dir = profile_dir_for(home, "web").unwrap();
        write_text(
            &dir.join("package.json"),
            &(serde_json::to_string_pretty(manifest).unwrap() + "\n"),
        );
        for (name, version) in packages {
            write_text(
                &dir.join("node_modules").join(name).join("package.json"),
                &(serde_json::to_string(&json!({"name": name, "version": version})).unwrap()
                    + "\n"),
            );
        }
        dir
    }

    /// 可阻塞的假 dsh：每次调用记录参数、递增 count、写出 started-N，等待 release-N。
    /// 设置 dsh-fail.flag 后本次调用退出 1，用于覆盖外部命令失败的登记清理。
    #[cfg(unix)]
    fn install_gate_dsh(base: &Path) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        std::fs::create_dir_all(base.join("started")).unwrap();
        std::fs::create_dir_all(base.join("release")).unwrap();
        let script = base.join("gate-dsh.sh");
        let source = format!(
            concat!(
                "#!/bin/sh\n",
                "printf '%s\\n' \"$*\" >> '{}'\n",
                "count=$(cat '{}' 2>/dev/null || echo 0)\n",
                "count=$((count + 1))\n",
                "printf '%s' \"$count\" > '{}'\n",
                "touch \"{}/started-$count\"\n",
                "while [ ! -f \"{}/release-$count\" ]; do sleep 0.02; done\n",
                "if [ -f '{}' ]; then\n",
                "  echo 'fake dsh plugin failed: simulated error' >&2\n",
                "  exit 1\n",
                "fi\n",
                "exit 0\n"
            ),
            base.join("dsh-calls.log").display(),
            base.join("dsh-count").display(),
            base.join("dsh-count").display(),
            base.join("started").display(),
            base.join("release").display(),
            base.join("dsh-fail.flag").display()
        );
        write_text(&script, &source);
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        script
    }

    #[cfg(unix)]
    fn gate_calls(base: &Path) -> Vec<String> {
        std::fs::read_to_string(base.join("dsh-calls.log"))
            .unwrap_or_default()
            .lines()
            .map(|line| line.trim().to_string())
            .filter(|line| !line.is_empty())
            .collect()
    }

    #[cfg(unix)]
    async fn wait_for_gate(path: &Path) {
        for _ in 0..1000 {
            if path.exists() {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        panic!("等待假 dsh 门闩超时：{}", path.display());
    }

    #[cfg(unix)]
    fn release_gate(base: &Path, index: u32) {
        write_text(&base.join("release").join(format!("release-{index}")), "go");
    }

    #[cfg(unix)]
    async fn all_plugin_write_responses(inner: &Arc<Inner>) -> Vec<Response> {
        let names = || Bytes::from_static(br#"{"names":["dsh-pet"]}"#);
        let upgrade = || Bytes::from_static(br#"{"name":"dsh-pet"}"#);
        let install = || {
            Bytes::from_static(
                br#"{"items":[{"name":"dsh-pet","source":"registry","version":"1.4.0"}]}"#,
            )
        };
        vec![
            handle_enable(State(inner.clone()), HeaderMap::new(), names()).await,
            handle_disable(State(inner.clone()), HeaderMap::new(), names()).await,
            handle_remove(State(inner.clone()), HeaderMap::new(), names()).await,
            handle_upgrade(State(inner.clone()), HeaderMap::new(), upgrade()).await,
            handle_upgrade_batch(State(inner.clone()), HeaderMap::new(), names()).await,
            handle_install_batch(State(inner.clone()), HeaderMap::new(), install()).await,
        ]
    }

    #[cfg(unix)]
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn plugin_write_registration_is_live_during_write_and_cleans_up_on_all_outcomes() {
        let _env_guard = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let base = temp_home("plugin-write-inflight-unix");
        let home = base.join("dsh-home");
        let pdir = write_plugin_home(
            &home,
            &json!({
                "name": "profile-web",
                "dependencies": {"dsh-pet": "^1.0.0"},
                "dsh": {"profile": {"bundles": ["dsh-pet"]}}
            }),
            &[("dsh-pet", "1.0.0")],
        );
        let dsh = install_gate_dsh(&base);
        let _env = TestEnvRestore::set(&[("DSH_LAUNCHER_DSH_HOME", home.as_path())]);
        let cfg = crate::config::Config {
            dsh_path: Some(dsh.to_string_lossy().to_string()),
            ..Default::default()
        };
        let inner = Inner::new(PathBuf::from("unused.json"), cfg, 0, None);

        // 只读列表不登记写操作。
        let (status, listed) = resp_json(handle_list(State(inner.clone())).await).await;
        assert_eq!(status, StatusCode::OK, "{listed}");
        assert!(inner.lifecycle.registry().is_empty());
        assert!(!is_write_active(&inner));

        let body = Bytes::from_static(br#"{"names":["dsh-pet"]}"#);

        // 成功：假 dsh 停在门闩时，登记表里只有一条 plugin-write；完成后 RAII 清空。
        let task = tokio::spawn(handle_remove(
            State(inner.clone()),
            HeaderMap::new(),
            body.clone(),
        ));
        wait_for_gate(&base.join("started").join("started-1")).await;
        let snapshot = inner.lifecycle.registry().snapshot();
        assert_eq!(snapshot.len(), 1, "{snapshot:?}");
        assert_eq!(
            snapshot[0].kind,
            crate::operations::OperationKind::PluginWrite
        );
        assert_eq!(snapshot[0].title, "删除插件");
        assert!(
            snapshot[0].detail.contains("dsh-pet"),
            "{}",
            snapshot[0].detail
        );
        assert!(is_write_active(&inner));
        release_gate(&base, 1);
        let (status, out) = resp_json(task.await.unwrap()).await;
        assert_eq!(status, StatusCode::OK, "{out}");
        assert!(inner.lifecycle.registry().is_empty());
        assert!(!is_write_active(&inner));
        assert_eq!(gate_calls(&base).len(), 1);

        // 外部命令失败：登记仍在，失败响应后也清空（不残留阻塞退出）。
        write_text(&base.join("dsh-fail.flag"), "fail");
        let task = tokio::spawn(handle_remove(
            State(inner.clone()),
            HeaderMap::new(),
            body.clone(),
        ));
        wait_for_gate(&base.join("started").join("started-2")).await;
        let snapshot = inner.lifecycle.registry().snapshot();
        assert_eq!(snapshot.len(), 1);
        assert_eq!(
            snapshot[0].kind,
            crate::operations::OperationKind::PluginWrite
        );
        assert!(is_write_active(&inner));
        release_gate(&base, 2);
        let (status, out) = resp_json(task.await.unwrap()).await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{out}");
        assert!(inner.lifecycle.registry().is_empty());
        assert!(!is_write_active(&inner));
        assert_eq!(gate_calls(&base).len(), 2);
        std::fs::remove_file(base.join("dsh-fail.flag")).unwrap();

        // 校验失败提前返回（不存在的插件名）：登记也必须被 RAII 清掉。
        let resp = handle_remove(
            State(inner.clone()),
            HeaderMap::new(),
            Bytes::from_static(br#"{"names":["dsh-missing"]}"#),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        assert!(inner.lifecycle.registry().is_empty());
        assert!(!is_write_active(&inner));
        assert_eq!(gate_calls(&base).len(), 2);
        let manifest: Value =
            serde_json::from_str(&std::fs::read_to_string(pdir.join("package.json")).unwrap())
                .unwrap();
        assert!(
            manifest["dependencies"]["dsh-pet"].is_string(),
            "{manifest}"
        );

        drop(_env);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[cfg(unix)]
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn guard_pending_and_finalizing_reject_all_plugin_writes_without_side_effects() {
        let _env_guard = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let base = temp_home("plugin-write-guard-unix");
        let home = base.join("dsh-home");
        let manifest = json!({
            "name": "profile-web",
            "dependencies": {"dsh-pet": "^1.0.0"},
            "dsh": {"profile": {"bundles": []}}
        });
        let pdir = write_plugin_home(&home, &manifest, &[("dsh-pet", "1.0.0")]);
        let manifest_path = pdir.join("package.json");
        let initial_manifest = std::fs::read(&manifest_path).unwrap();
        let dsh = install_gate_dsh(&base);
        let _env = TestEnvRestore::set(&[("DSH_LAUNCHER_DSH_HOME", home.as_path())]);
        let cfg = crate::config::Config {
            dsh_path: Some(dsh.to_string_lossy().to_string()),
            ..Default::default()
        };
        let inner = Inner::new(PathBuf::from("unused.json"), cfg, 0, None);
        inner.proc_info.lock().unwrap().state = RunState::Running;

        // 用另一条 plugin-write 占住活动登记（upgrade 类型会走旧的 is_upgrading 409）。
        let blocker = inner
            .begin_operation(NewOperation::plugin_write("占位写操作", "进行中"))
            .unwrap();
        let admission = inner.try_admit_exit(crate::lifecycle::ExitSource::Tray);
        let guard_id = admission
            .guard_id()
            .expect("有活动操作时应进入 GuardPending")
            .to_string();
        assert!(admission.created());
        let baseline = inner.lifecycle.registry().snapshot();
        assert_eq!(baseline.len(), 1);

        for resp in all_plugin_write_responses(&inner).await {
            let (status, body) = resp_json(resp).await;
            assert_eq!(status, StatusCode::CONFLICT, "{body}");
            assert_eq!(
                body["error"], "正在等待退出确认，暂时不能开始新操作",
                "{body}"
            );
            assert_eq!(inner.lifecycle.registry().snapshot(), baseline);
        }
        assert!(
            matches!(inner.status().state, RunState::Running),
            "被拒绝的写请求不得先停 dsh"
        );
        assert_eq!(std::fs::read(&manifest_path).unwrap(), initial_manifest);
        assert!(
            gate_calls(&base).is_empty(),
            "被拒绝的写请求不得调用 dsh plugin"
        );
        assert!(!base.join("started").join("started-1").exists());
        let same = inner.try_admit_exit(crate::lifecycle::ExitSource::Tray);
        assert_eq!(same.guard_id(), Some(guard_id.as_str()));
        assert!(!same.created());

        // 取消守卫后释放占位写，恢复正常准入；启用插件确实可以落盘。
        inner.cancel_guard(&guard_id).unwrap();
        drop(blocker);
        assert!(inner.lifecycle.registry().is_empty());
        inner.proc_info.lock().unwrap().state = RunState::Stopped;
        let (status, body) = resp_json(
            handle_enable(
                State(inner.clone()),
                HeaderMap::new(),
                Bytes::from_static(br#"{"names":["dsh-pet"]}"#),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(inner.lifecycle.registry().is_empty());
        let enabled: Value =
            serde_json::from_str(&std::fs::read_to_string(&manifest_path).unwrap()).unwrap();
        assert_eq!(enabled["dsh"]["profile"]["bundles"], json!(["dsh-pet"]));

        // 空登记表上的显式退出进入 Finalizing；六个写入口仍须 409 且无副作用。
        let exit = inner.try_admit_exit(crate::lifecycle::ExitSource::Tray);
        assert!(
            matches!(exit, crate::lifecycle::ExitAdmission::Finalizing),
            "{exit:?}"
        );
        let before_finalizing = std::fs::read(&manifest_path).unwrap();
        for resp in all_plugin_write_responses(&inner).await {
            let (status, body) = resp_json(resp).await;
            assert_eq!(status, StatusCode::CONFLICT, "{body}");
            assert_eq!(body["error"], "启动器正在退出，不能开始新操作", "{body}");
            assert!(inner.lifecycle.registry().is_empty());
        }
        assert!(matches!(inner.status().state, RunState::Stopped));
        assert_eq!(std::fs::read(&manifest_path).unwrap(), before_finalizing);
        assert!(gate_calls(&base).is_empty());

        inner.abort_finalizing().unwrap();
        drop(_env);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[cfg(unix)]
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn batch_upgrade_registers_one_plugin_write_and_reports_progress() {
        use std::os::unix::fs::PermissionsExt;
        let _env_guard = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let base = temp_home("plugin-write-batch-progress-unix");
        let home = base.join("dsh-home");
        write_plugin_home(
            &home,
            &json!({
                "name": "profile-web",
                "dependencies": {"dsh-pet": "^1.0.0", "dsh-latest": "^1.0.0"},
                "dsh": {"profile": {"bundles": ["dsh-pet"]}}
            }),
            &[("dsh-pet", "1.0.0"), ("dsh-latest", "1.0.0")],
        );
        let pnpm = base.join("fake-pnpm.sh");
        write_text(
            &pnpm,
            "#!/bin/sh\nprintf '%s\\n' '{\"versions\":[\"1.0.0\",\"1.4.0\"],\"dist-tags\":{\"latest\":\"1.4.0\"}}'\n",
        );
        std::fs::set_permissions(&pnpm, std::fs::Permissions::from_mode(0o755)).unwrap();
        let dsh = install_gate_dsh(&base);
        let _env = TestEnvRestore::set(&[
            ("DSH_LAUNCHER_DSH_HOME", home.as_path()),
            ("DSH_LAUNCHER_PNPM", pnpm.as_path()),
        ]);
        let cfg = crate::config::Config {
            dsh_path: Some(dsh.to_string_lossy().to_string()),
            ..Default::default()
        };
        let inner = Inner::new(PathBuf::from("unused.json"), cfg, 0, None);

        let task = tokio::spawn(handle_upgrade_batch(
            State(inner.clone()),
            HeaderMap::new(),
            Bytes::from_static(br#"{"names":["dsh-pet","dsh-latest"]}"#),
        ));
        wait_for_gate(&base.join("started").join("started-1")).await;
        let first = inner.lifecycle.registry().snapshot();
        assert_eq!(first.len(), 1, "批量升级只登记一条：{first:?}");
        assert_eq!(first[0].kind, crate::operations::OperationKind::PluginWrite);
        assert_eq!(first[0].title, "批量升级插件");
        assert_eq!(first[0].completed, Some(0));
        assert_eq!(first[0].total, Some(2));
        assert!(
            first[0].detail.contains("dsh-pet") && first[0].detail.contains("第 1 项"),
            "{}",
            first[0].detail
        );

        release_gate(&base, 1);
        wait_for_gate(&base.join("started").join("started-2")).await;
        let second = inner.lifecycle.registry().snapshot();
        assert_eq!(second.len(), 1, "第二项期间仍只有同一条登记：{second:?}");
        assert_eq!(second[0].completed, Some(1));
        assert_eq!(second[0].total, Some(2));
        assert!(
            second[0].detail.contains("dsh-latest") && second[0].detail.contains("第 2 项"),
            "{}",
            second[0].detail
        );

        release_gate(&base, 2);
        let (status, out) = resp_json(task.await.unwrap()).await;
        assert_eq!(status, StatusCode::OK, "{out}");
        let results = out["results"].as_array().unwrap();
        assert_eq!(results.len(), 2, "{out}");
        assert!(results.iter().all(|r| r["status"] == "upgraded"), "{out}");
        assert!(inner.lifecycle.registry().is_empty(), "完成后不得残留登记");
        assert!(!is_write_active(&inner));
        assert_eq!(gate_calls(&base).len(), 2, "两项各执行一次插件升级命令");

        drop(_env);
        let _ = std::fs::remove_dir_all(&base);
    }
}
