//! 版本查询与升级（npm view / npm install -g，流式日志与状态）。

use crate::logbuf::strip_ansi;
use crate::process::{Inner, RunState, StartError, Status, UpgradeStatus};
use crate::runner::run_streaming;
use crate::timefmt::{now_rfc3339, now_unix};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

pub const DSH_PACKAGE: &str = "@deepseek-ai/dsh";
pub const VERSIONS_TIMEOUT: Duration = Duration::from_secs(10);
pub const VERSIONS_CACHE_TTL_SECS: u64 = 60;
pub const INSTALL_TIMEOUT: Duration = Duration::from_secs(600);

/// GET /api/versions 返回结构。
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct VersionsResponse {
    pub current: Option<String>,
    pub tags: BTreeMap<String, String>,
    pub versions: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// npm 可执行文件：默认 npm.cmd（Windows）/ npm；测试可用 DSH_LAUNCHER_NPM 覆盖。
pub fn npm_program() -> String {
    if let Some(v) = std::env::var_os("DSH_LAUNCHER_NPM") {
        if !v.is_empty() {
            return v.to_string_lossy().to_string();
        }
    }
    #[cfg(windows)]
    {
        "npm.cmd".to_string()
    }
    #[cfg(not(windows))]
    {
        "npm".to_string()
    }
}

/// 解析 `npm view @deepseek-ai/dsh versions --json` 的输出。
pub fn parse_npm_versions(text: &str) -> Result<Vec<String>, String> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Err("npm versions 返回为空".to_string());
    }
    let value: serde_json::Value =
        serde_json::from_str(trimmed).map_err(|e| format!("无法解析 npm versions JSON：{}", e))?;
    let arr = match value {
        serde_json::Value::Array(arr) => arr,
        serde_json::Value::String(s) => return Ok(vec![s]),
        serde_json::Value::Object(ref map) => match map.get("versions") {
            Some(serde_json::Value::Array(arr)) => arr.clone(),
            Some(serde_json::Value::String(s)) => return Ok(vec![s.clone()]),
            _ => return Err("npm versions 返回了无法识别的 JSON 格式".to_string()),
        },
        _ => return Err("npm versions 返回了无法识别的 JSON 格式".to_string()),
    };
    let mut out = Vec::new();
    for item in arr {
        match item {
            serde_json::Value::String(s) => out.push(s),
            _ => return Err("npm versions 数组元素不是字符串".to_string()),
        }
    }
    if out.is_empty() {
        return Err("npm versions 返回了空列表".to_string());
    }
    Ok(out)
}

/// 解析 `npm view @deepseek-ai/dsh dist-tags --json` 的输出。
pub fn parse_npm_tags(text: &str) -> Result<BTreeMap<String, String>, String> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Err("npm dist-tags 返回为空".to_string());
    }
    let value: serde_json::Value =
        serde_json::from_str(trimmed).map_err(|e| format!("无法解析 npm dist-tags JSON：{}", e))?;
    let map = value
        .as_object()
        .ok_or_else(|| "npm dist-tags 返回的不是 JSON 对象".to_string())?;
    let mut out = BTreeMap::new();
    for (k, v) in map {
        if let Some(s) = v.as_str() {
            out.insert(k.clone(), s.to_string());
        }
    }
    if out.is_empty() {
        return Err("npm dist-tags 为空".to_string());
    }
    Ok(out)
}

/// 解析 `npm view @deepseek-ai/dsh versions dist-tags --json` 的合并输出。
/// 期望 `{ "versions": [...], "dist-tags": {...} }`；兼容仅数组/字符串（旧格式，tags 为空）。
/// dist-tags 缺失或不是对象时不报错（返回空 tags），避免已拿到版本列表却整页报错。
pub fn parse_npm_view_info(text: &str) -> Result<(Vec<String>, BTreeMap<String, String>), String> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Err("npm 版本信息返回为空".to_string());
    }
    let value: serde_json::Value =
        serde_json::from_str(trimmed).map_err(|e| format!("无法解析 npm 版本信息 JSON：{}", e))?;

    // npm 12 起，多字段 --json 会用单元素数组包一层：
    // [{"versions": [...], "dist-tags": {...}}]；解包后再走顶层对象逻辑。
    let value = match value {
        serde_json::Value::Array(mut arr) if arr.len() == 1 && arr[0].is_object() => arr.remove(0),
        other => other,
    };

    match value {
        serde_json::Value::Object(map) => {
            let versions_value = map
                .get("versions")
                .ok_or_else(|| "npm 版本信息缺少 versions 字段".to_string())?;
            let arr = match versions_value {
                serde_json::Value::Array(arr) => arr.clone(),
                serde_json::Value::String(s) => vec![serde_json::Value::String(s.clone())],
                _ => return Err("npm versions 返回了无法识别的 JSON 格式".to_string()),
            };
            let mut versions = Vec::new();
            for item in arr {
                match item {
                    serde_json::Value::String(s) => versions.push(s),
                    _ => return Err("npm versions 数组元素不是字符串".to_string()),
                }
            }
            if versions.is_empty() {
                return Err("npm versions 返回了空列表".to_string());
            }
            let mut tags = BTreeMap::new();
            if let Some(serde_json::Value::Object(tag_map)) = map.get("dist-tags") {
                for (k, v) in tag_map {
                    if let Some(s) = v.as_str() {
                        tags.insert(k.clone(), s.to_string());
                    }
                }
            }
            Ok((versions, tags))
        }
        serde_json::Value::Array(_) => Ok((parse_npm_versions(trimmed)?, BTreeMap::new())),
        serde_json::Value::String(s) => Ok((vec![s], BTreeMap::new())),
        _ => Err("npm 版本信息返回了无法识别的 JSON 格式".to_string()),
    }
}

/// 从命令输出里提炼简洁的错误摘要（取 stderr 最后几行，否则 stdout）。
pub fn summarize_npm_error(stdout: &str, stderr: &str) -> String {
    let clean = |s: &str| -> Vec<String> {
        strip_ansi(s)
            .lines()
            .map(|l| l.trim().to_string())
            .filter(|l| !l.is_empty())
            .collect()
    };
    let stderr_lines = clean(stderr);
    let stdout_lines = clean(stdout);
    let lines = if !stderr_lines.is_empty() {
        stderr_lines
    } else {
        stdout_lines
    };
    if lines.is_empty() {
        return "npm 未输出错误信息".to_string();
    }
    let start = lines.len().saturating_sub(5);
    let joined = lines[start..].join(" | ");
    if joined.chars().count() > 400 {
        let truncated: String = joined.chars().take(400).collect();
        format!("{}…", truncated)
    } else {
        joined
    }
}

/// 校验升级目标版本号（防止参数注入）。
pub fn validate_version(version: &str) -> Result<String, String> {
    let v = version.trim();
    if v.is_empty() {
        return Err("version 不能为空".to_string());
    }
    if v.chars().count() > 128 {
        return Err("版本号过长".to_string());
    }
    let first_ok = v.chars().next().is_some_and(|c| c.is_ascii_alphanumeric());
    let chars_ok = v
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '+' | '_'));
    if !first_ok || !chars_ok {
        return Err(format!(
            "版本号格式无效：{}（只能包含字母、数字、点、短横线、加号和下划线，且以字母或数字开头）",
            version
        ));
    }
    Ok(v.to_string())
}

/// 查询 npm 版本列表与 dist-tags；结果缓存 60 秒（仅缓存成功结果）。
pub async fn fetch_versions(inner: &Arc<Inner>, refresh: bool) -> VersionsResponse {
    let current = inner.version.lock().unwrap().clone();
    if !refresh {
        let cached = {
            let cache = inner.versions_cache.lock().unwrap();
            cache.clone()
        };
        if let Some((at, mut resp)) = cached {
            if now_unix().saturating_sub(at) < VERSIONS_CACHE_TTL_SECS {
                resp.current = current;
                return resp;
            }
        }
    }

    let npm = npm_program();
    // 一次 npm view 同时查询 versions 与 dist-tags：只发一次 registry 请求，
    // 避免两次并行查询的缓存竞态/部分失败；缺少 dist-tags 时前端按最高版本号兜底。
    let args = vec![
        "view".to_string(),
        DSH_PACKAGE.to_string(),
        "versions".to_string(),
        "dist-tags".to_string(),
        "--json".to_string(),
    ];
    let res = crate::runner::run_capture(&npm, &args, VERSIONS_TIMEOUT).await;
    let mut errors: Vec<String> = Vec::new();
    let (versions, tags) = match res {
        Ok(out) if out.success => match parse_npm_view_info(&out.stdout) {
            Ok((v, t)) => (v, t),
            Err(e) => {
                errors.push(e);
                (Vec::new(), BTreeMap::new())
            }
        },
        Ok(out) => {
            errors.push(format!(
                "npm view versions dist-tags 失败（退出码 {}）：{}",
                out.exit_code
                    .map(|c| c.to_string())
                    .unwrap_or_else(|| "未知".into()),
                summarize_npm_error(&out.stdout, &out.stderr)
            ));
            (Vec::new(), BTreeMap::new())
        }
        Err(e) => {
            errors.push(format!("获取版本列表失败：{}", e));
            (Vec::new(), BTreeMap::new())
        }
    };

    let error = if errors.is_empty() {
        None
    } else {
        Some(format!(
            "无法获取版本信息（请确认已安装 Node.js/npm 并在 PATH 中）：{}",
            errors.join("；")
        ))
    };
    let resp = VersionsResponse {
        current,
        tags,
        versions,
        error,
    };
    if resp.error.is_none() {
        let mut cache = inner.versions_cache.lock().unwrap();
        *cache = Some((now_unix(), resp.clone()));
    }
    resp
}

fn set_upgrade(inner: &Arc<Inner>, status: UpgradeStatus) {
    {
        let mut u = inner.upgrade.lock().unwrap();
        *u = status;
    }
    inner.broadcast_upgrade();
    inner.broadcast_status();
}

/// 触发升级：校验版本 → 占位（进行中 409）→ 后台执行 npm install -g。
pub fn start_upgrade(inner: &Arc<Inner>, version: String, restart: bool) -> Result<(), StartError> {
    let version = validate_version(&version).map_err(|m| StartError::new(400, m))?;
    let initial_state;
    {
        // 与 start_process 使用同一把 upgrade 锁：在升级占位前完成进程状态快照，
        // 避免“刚判定未运行，另一个启动请求抢先 spawn”或启动中的 dsh 被漏停。
        let mut u = inner.upgrade.lock().unwrap();
        if u.running {
            return Err(StartError::new(409, "已有升级任务正在进行中，请等待完成"));
        }
        if crate::plugins::is_write_active() {
            return Err(StartError::new(409, "插件管理操作正在进行中，请等待完成"));
        }
        initial_state = inner.proc_info.lock().unwrap().state;
        *u = UpgradeStatus {
            running: true,
            target: Some(version.clone()),
            phase: "running".to_string(),
            message: Some(format!("正在安装 {}@{}…", DSH_PACKAGE, version)),
            finished_at: None,
        };
    }
    inner.add_log(
        "system",
        format!("开始升级：npm install -g {}@{}", DSH_PACKAGE, version),
    );
    inner.broadcast_upgrade();
    inner.broadcast_status();

    let inner_task = Arc::clone(inner);
    tokio::spawn(async move {
        run_upgrade_task(inner_task, version, restart, initial_state).await;
    });
    Ok(())
}

/// 升级任务自己启动 dsh（此时 upgrade.running 仍为 true，必须绕过对外启动门禁）。
/// 成功返回仍处于 Starting/Running 且带 PID 的状态；失败返回中文原因。
fn start_dsh_after_upgrade(inner: &Arc<Inner>) -> Result<Status, String> {
    match inner.start_process_for_upgrade() {
        Ok(st) if matches!(st.state, RunState::Starting | RunState::Running) => Ok(st),
        Ok(st) => Err(st
            .error
            .unwrap_or_else(|| format!("dsh 启动失败（状态 {:?}）", st.state))),
        Err(e) => Err(e.message),
    }
}

async fn run_upgrade_task(
    inner: Arc<Inner>,
    version: String,
    restart: bool,
    initial_state: RunState,
) {
    let was_running = matches!(initial_state, RunState::Starting | RunState::Running);
    let should_stop = restart && was_running;
    let mut stopped_for_upgrade = false;

    // npm install -g 会替换全局包文件。运行中甚至仍在启动（Starting）的 dsh 已占用
    // 包内原生模块/目录，必须先停止整棵进程树并确认退出，否则 Windows 上 npm rename 会 EBUSY。
    // 初始 Stopping 也要等停止收敛；restart=false 时不主动停止原本运行的 dsh（保留旧语义）。
    if should_stop || initial_state == RunState::Stopping {
        if should_stop {
            inner.add_log("system", "升级前停止 dsh，避免 npm 覆盖文件时被占用…");
        } else {
            inner.add_log(
                "system",
                "升级前等待 dsh 完成停止，避免 npm 覆盖文件时被占用…",
            );
        }
        let stop_status = inner.stop_process().await;
        if stop_status.state != RunState::Stopped {
            let reason = stop_status
                .error
                .unwrap_or_else(|| format!("当前状态 {:?}", stop_status.state));
            let message = format!(
                "升级失败：升级前停止 dsh 未完成（{}），已取消 npm install",
                reason
            );
            inner.add_log("system", message.clone());
            {
                let mut cache = inner.versions_cache.lock().unwrap();
                *cache = None;
            }
            set_upgrade(
                &inner,
                UpgradeStatus {
                    running: false,
                    target: Some(version),
                    phase: "error".to_string(),
                    message: Some(message),
                    finished_at: Some(now_rfc3339()),
                },
            );
            return;
        }
        stopped_for_upgrade = should_stop;
    }

    let npm = npm_program();
    let args = vec![
        "install".to_string(),
        "-g".to_string(),
        format!("{}@{}", DSH_PACKAGE, version),
    ];
    let inner_line = Arc::clone(&inner);
    let outcome = run_streaming(&npm, &args, INSTALL_TIMEOUT, move |text, _is_err| {
        let cleaned = strip_ansi(text);
        let line = cleaned.trim_end();
        if !line.trim().is_empty() {
            inner_line.add_log("upgrade", line.to_string());
        }
    })
    .await;

    let (ok, mut message) = match outcome {
        Ok(out) if out.success => (
            true,
            format!("升级成功：已安装 {}@{}", DSH_PACKAGE, version),
        ),
        Ok(out) => {
            let detail = summarize_npm_error(&out.stdout, &out.stderr);
            (
                false,
                format!(
                    "升级失败（npm install 退出码 {}）：{}",
                    out.exit_code
                        .map(|c| c.to_string())
                        .unwrap_or_else(|| "未知".into()),
                    detail
                ),
            )
        }
        Err(e) => (false, format!("升级失败：{}", e)),
    };

    if ok {
        inner.add_log("system", message.clone());
        inner.refresh_version().await;
        if restart && was_running && stopped_for_upgrade {
            inner.add_log("system", "升级完成，正在重启 dsh…");
            match start_dsh_after_upgrade(&inner) {
                Ok(_) => {}
                Err(reason) => {
                    inner.add_log("system", format!("重启 dsh 失败：{}", reason));
                    message.push_str(&format!("；重启 dsh 失败：{}", reason));
                }
            }
        }
    } else {
        inner.add_log("system", message.clone());
        // 升级失败不能把原本运行中的 dsh 留在停止状态；包安装失败时旧版本仍在，恢复启动。
        if restart && was_running && stopped_for_upgrade {
            inner.add_log("system", "升级失败，正在恢复运行原版本 dsh…");
            match start_dsh_after_upgrade(&inner) {
                Ok(_) => {
                    message.push_str("；已自动恢复运行原版本 dsh");
                    inner.add_log("system", "已自动恢复运行原版本 dsh");
                }
                Err(reason) => {
                    message.push_str(&format!("；恢复 dsh 运行失败：{}", reason));
                    inner.add_log("system", format!("恢复 dsh 运行失败：{}", reason));
                }
            }
        }
    }

    // 清空版本缓存，便于前端拿到新版本列表
    {
        let mut cache = inner.versions_cache.lock().unwrap();
        *cache = None;
    }

    let status = UpgradeStatus {
        running: false,
        target: Some(version),
        phase: if ok { "done" } else { "error" }.to_string(),
        message: Some(message),
        finished_at: Some(now_rfc3339()),
    };
    set_upgrade(&inner, status);
}

/// 当前 upgrade 状态是否在运行（供测试/其它模块）。
pub fn is_upgrading(inner: &Arc<Inner>) -> bool {
    inner.upgrade.lock().unwrap().running
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_versions_array_string_object() {
        assert_eq!(
            parse_npm_versions("[\"1.0.0\",\"1.1.0\"]").unwrap(),
            vec!["1.0.0".to_string(), "1.1.0".to_string()]
        );
        // npm 单版本时可能返回字符串
        assert_eq!(
            parse_npm_versions("\"0.1.0\"").unwrap(),
            vec!["0.1.0".to_string()]
        );
        assert_eq!(
            parse_npm_versions("{\"versions\":[\"2.0.0\"]}").unwrap(),
            vec!["2.0.0".to_string()]
        );
        assert!(parse_npm_versions("not json").is_err());
        assert!(parse_npm_versions("[]").is_err());
        assert!(parse_npm_versions("").is_err());
        assert!(parse_npm_versions("[1,2]").is_err());
    }

    #[test]
    fn parse_npm_view_info_combined_bundle() {
        let (v, t) = parse_npm_view_info(
            r#"{"versions":["0.1.0","0.2.0"],"dist-tags":{"latest":"0.2.0","next":"0.2.0"}}"#,
        )
        .unwrap();
        assert_eq!(v, vec!["0.1.0".to_string(), "0.2.0".to_string()]);
        assert_eq!(t.get("latest").unwrap(), "0.2.0");
        assert_eq!(t.get("next").unwrap(), "0.2.0");
        // dist-tags 缺失或不是对象：仍返回版本列表，tags 为空且不报错
        let (v, t) = parse_npm_view_info(r#"{"versions":["0.1.0"]}"#).unwrap();
        assert_eq!(v, vec!["0.1.0".to_string()]);
        assert!(t.is_empty());
        let (v, t) = parse_npm_view_info(r#"{"versions":["0.1.0"],"dist-tags":["x"]}"#).unwrap();
        assert_eq!(v, vec!["0.1.0".to_string()]);
        assert!(t.is_empty());
        // 兼容旧数组/字符串格式
        let (v, t) = parse_npm_view_info(r#"["1.0.0"]"#).unwrap();
        assert_eq!(v, vec!["1.0.0".to_string()]);
        assert!(t.is_empty());
        // 没有 versions 字段或非法 JSON 才报错
        assert!(parse_npm_view_info(r#"{"dist-tags":{"latest":"1.0.0"}}"#).is_err());
        assert!(parse_npm_view_info("not json").is_err());
    }

    #[test]
    fn parse_npm_view_info_npm12_wrapped_array() {
        // npm 12 多字段 --json 输出：单元素数组包住 {versions, dist-tags}
        let (v, t) = parse_npm_view_info(
            r#"[{"versions":["0.1.0","0.2.0"],"dist-tags":{"latest":"0.2.0","next":"0.2.0"}}]"#,
        )
        .unwrap();
        assert_eq!(v, vec!["0.1.0".to_string(), "0.2.0".to_string()]);
        assert_eq!(t.get("latest").unwrap(), "0.2.0");
        assert_eq!(t.get("next").unwrap(), "0.2.0");
        // 缺少 dist-tags 时仍可解析版本列表
        let (v, t) = parse_npm_view_info(r#"[{"versions":["0.1.0"]}]"#).unwrap();
        assert_eq!(v, vec!["0.1.0".to_string()]);
        assert!(t.is_empty());
    }

    #[test]
    fn parse_tags_object() {
        let tags =
            parse_npm_tags("{\"latest\":\"0.3.0-rc.2\",\"alpha\":\"0.3.0-alpha.1\"}").unwrap();
        assert_eq!(tags.get("latest").unwrap(), "0.3.0-rc.2");
        assert_eq!(tags.get("alpha").unwrap(), "0.3.0-alpha.1");
        assert!(parse_npm_tags("[]").is_err());
        assert!(parse_npm_tags("{}").is_err());
        assert!(parse_npm_tags("oops").is_err());
    }

    #[test]
    fn validate_version_rejects_injection() {
        assert_eq!(validate_version(" 0.3.0-rc.2 ").unwrap(), "0.3.0-rc.2");
        assert_eq!(validate_version("latest").unwrap(), "latest");
        assert!(validate_version("").is_err());
        assert!(validate_version("1.0.0 & calc").is_err());
        assert!(validate_version("--force").is_err());
        assert!(validate_version("1.0.0;rm").is_err());
        assert!(validate_version("foo\"bar").is_err());
    }

    #[test]
    fn summarize_error_prefers_stderr_tail() {
        let s = summarize_npm_error("out line", "npm ERR! code E404\nnpm ERR! 404 not found\n");
        assert!(s.contains("npm ERR! code E404"), "{s}");
        assert!(s.contains("404 not found"), "{s}");
        let s = summarize_npm_error("\x1b[31mboom\x1b[0m\n", "");
        assert_eq!(s, "boom");
        assert_eq!(summarize_npm_error("", ""), "npm 未输出错误信息");
    }

    #[test]
    fn versions_response_serializes_contract_fields() {
        let resp = VersionsResponse {
            current: Some("0.2.2-rc.5".into()),
            tags: BTreeMap::from([("latest".to_string(), "0.3.0-rc.2".to_string())]),
            versions: vec!["0.3.0-rc.2".into()],
            error: None,
        };
        let v = serde_json::to_value(&resp).unwrap();
        assert_eq!(v["current"], "0.2.2-rc.5");
        assert_eq!(v["tags"]["latest"], "0.3.0-rc.2");
        assert_eq!(v["versions"][0], "0.3.0-rc.2");
        assert!(
            v.get("error").is_none(),
            "error should be omitted when None"
        );
        let with_err = VersionsResponse {
            error: Some("x".into()),
            ..resp
        };
        let v2 = serde_json::to_value(&with_err).unwrap();
        assert_eq!(v2["error"], "x");
    }
}
