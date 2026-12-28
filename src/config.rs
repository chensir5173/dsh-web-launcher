//! 配置：结构、默认值、校验、路径解析与读写。

use serde::{Deserialize, Serialize};
use std::io::Write;
use std::path::{Path, PathBuf};

/// 主窗口收到普通关闭请求时的行为（JSON/CLI 值为 `ask` / `minimize` / `quit`）。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CloseWindowAction {
    /// 每次询问（缺省）。
    #[default]
    Ask,
    /// 最小化到托盘。
    Minimize,
    /// 直接退出启动器。
    Quit,
}

impl CloseWindowAction {
    /// 返回序列化与 CLI 使用的规范小写名称。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ask => "ask",
            Self::Minimize => "minimize",
            Self::Quit => "quit",
        }
    }
}

impl std::fmt::Display for CloseWindowAction {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for CloseWindowAction {
    type Err = String;

    /// 严格解析小写枚举值；`Ask`、`hide`、空串等非法值返回错误。
    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        match raw {
            "ask" => Ok(Self::Ask),
            "minimize" => Ok(Self::Minimize),
            "quit" => Ok(Self::Quit),
            other => Err(format!(
                "closeWindowAction 只能是 \"ask\"、\"minimize\" 或 \"quit\"（收到：{}）",
                other
            )),
        }
    }
}

/// 配置（JSON 使用 camelCase 字段名）。
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct Config {
    pub profile: String,
    pub dsh_path: Option<String>,
    pub host: Option<String>,
    pub port: Option<i64>,
    pub no_open: bool,
    pub public_url: Option<String>,
    pub trusted_hosts: Vec<String>,
    pub tls_cert: Option<String>,
    pub tls_key: Option<String>,
    pub extra_args: Vec<String>,
    pub auto_start: bool,
    pub open_window_on_launch: bool,
    pub window_mode: String,
    pub log_buffer_size: usize,
    pub close_window_action: CloseWindowAction,
    pub keep_dsh_on_exit: bool,
    pub auto_check_launcher_updates: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            profile: "web".to_string(),
            dsh_path: None,
            host: None,
            port: None,
            no_open: true,
            public_url: None,
            trusted_hosts: Vec::new(),
            tls_cert: None,
            tls_key: None,
            extra_args: Vec::new(),
            auto_start: true,
            open_window_on_launch: true,
            window_mode: "app".to_string(),
            log_buffer_size: 5000,
            close_window_action: CloseWindowAction::Ask,
            keep_dsh_on_exit: false,
            auto_check_launcher_updates: true,
        }
    }
}

fn clean_opt(v: Option<String>) -> Option<String> {
    v.map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
}

/// 规范化：去空白、trustedHosts 去空去重（保持顺序）。
/// 注意 host / publicUrl 保留空串以便 validate 报错。
pub fn normalize(mut cfg: Config) -> Config {
    cfg.profile = cfg.profile.trim().to_string();
    cfg.dsh_path = clean_opt(cfg.dsh_path);
    cfg.host = cfg.host.map(|h| h.trim().to_string());
    cfg.public_url = cfg.public_url.map(|u| u.trim().to_string());
    cfg.tls_cert = clean_opt(cfg.tls_cert);
    cfg.tls_key = clean_opt(cfg.tls_key);
    let mut seen = Vec::new();
    for h in cfg.trusted_hosts {
        let h = h.trim().to_string();
        if !h.is_empty() && !seen.contains(&h) {
            seen.push(h);
        }
    }
    cfg.trusted_hosts = seen;
    cfg.extra_args = cfg
        .extra_args
        .into_iter()
        .filter(|a| !a.is_empty())
        .collect();
    cfg.window_mode = cfg.window_mode.trim().to_ascii_lowercase();
    cfg
}

/// 校验配置，失败返回中文错误信息。
pub fn validate(cfg: &Config) -> Result<(), String> {
    if cfg.profile.trim().is_empty() {
        return Err("profile 不能为空".to_string());
    }
    if let Some(host) = &cfg.host {
        if host.trim().is_empty() {
            return Err("host 不能为空字符串（不需要时请设为 null）".to_string());
        }
    }
    if let Some(port) = cfg.port {
        if !(0..=65535).contains(&port) {
            return Err("port 必须在 0 到 65535 之间".to_string());
        }
    }
    if let Some(url) = &cfg.public_url {
        if !(url.starts_with("http://") || url.starts_with("https://")) {
            return Err("publicUrl 必须以 http:// 或 https:// 开头".to_string());
        }
    }
    let has_cert = cfg
        .tls_cert
        .as_deref()
        .is_some_and(|s| !s.trim().is_empty());
    let has_key = cfg.tls_key.as_deref().is_some_and(|s| !s.trim().is_empty());
    if has_cert != has_key {
        return Err("tlsCert 与 tlsKey 必须成对配置".to_string());
    }
    if cfg.window_mode != "app" && cfg.window_mode != "browser" {
        return Err("windowMode 只能是 \"app\" 或 \"browser\"".to_string());
    }
    if cfg.log_buffer_size == 0 || cfg.log_buffer_size > 1_000_000 {
        return Err("logBufferSize 必须在 1 到 1000000 之间".to_string());
    }
    Ok(())
}

/// 默认配置目录：Windows 用 %APPDATA%\\dsh-web-launcher，其它用 $HOME/.config/dsh-web-launcher。
pub fn default_config_dir() -> PathBuf {
    if let Some(appdata) = std::env::var_os("APPDATA") {
        if !appdata.is_empty() {
            return PathBuf::from(appdata).join("dsh-web-launcher");
        }
    }
    if let Some(home) = std::env::var_os("HOME") {
        if !home.is_empty() {
            return PathBuf::from(home).join(".config").join("dsh-web-launcher");
        }
    }
    std::env::current_dir()
        .unwrap_or_else(|_| PathBuf::from("."))
        .join(".dsh-web-launcher")
}

/// 解析配置文件路径：--config > DSH_LAUNCHER_CONFIG > 默认目录/config.json。
pub fn resolve_config_path(cli: Option<&str>) -> PathBuf {
    if let Some(p) = cli {
        if !p.trim().is_empty() {
            return PathBuf::from(p);
        }
    }
    if let Some(v) = std::env::var_os("DSH_LAUNCHER_CONFIG") {
        if !v.is_empty() {
            return PathBuf::from(v);
        }
    }
    default_config_dir().join("config.json")
}

/// 独立浏览器窗口的 --user-data-dir 目录。
pub fn window_profile_dir() -> PathBuf {
    default_config_dir().join("window-profile")
}

/// 读取配置：文件不存在返回默认配置；解析失败返回中文错误。
/// 返回的是已规范化的配置（尚未校验，调用方需要时再 validate）。
pub fn load_config(path: &Path) -> Result<Config, String> {
    if !path.exists() {
        return Ok(Config::default());
    }
    let text = std::fs::read_to_string(path)
        .map_err(|e| format!("读取配置文件失败（{}）：{}", path.display(), e))?;
    if text.trim().is_empty() {
        return Ok(Config::default());
    }
    let cfg: Config = serde_json::from_str(&text)
        .map_err(|e| format!("解析配置文件失败（{}）：{}", path.display(), e))?;
    Ok(normalize(cfg))
}

/// 保存配置（兼容旧调用方）：委托给唯一的原子保存入口 `save_config_atomic`。
pub fn save_config(path: &Path, cfg: &Config) -> Result<(), String> {
    save_config_atomic(path, cfg)
}

/// 保存配置的唯一原子入口：同目录 pid 临时文件 → write + sync_all → rename，
/// 成功后 fsync 父目录；Unix 上为 0600。任何失败都不改动原文件并清理本次临时文件。
pub fn save_config_atomic(path: &Path, cfg: &Config) -> Result<(), String> {
    static SAVE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _guard = SAVE_LOCK.lock().unwrap_or_else(|e| e.into_inner());

    let mut text =
        serde_json::to_string_pretty(cfg).map_err(|e| format!("序列化配置失败：{}", e))?;
    text.push('\n');

    let parent = path.parent().filter(|p| !p.as_os_str().is_empty());
    if let Some(parent) = parent {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("创建配置目录失败（{}）：{}", parent.display(), e))?;
    }
    let parent_for_sync = parent.unwrap_or_else(|| Path::new("."));

    let file_name = path
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "config.json".to_string());
    let tmp = path.with_file_name(format!("{}.{}.tmp", file_name, std::process::id()));

    let write_result = (|| -> std::io::Result<()> {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&tmp)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        }
        file.write_all(text.as_bytes())?;
        file.sync_all()?;
        Ok(())
    })();

    if let Err(e) = write_result {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("写入配置文件失败（{}）：{}", tmp.display(), e));
    }
    if let Err(e) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("保存配置文件失败（{}）：{}", path.display(), e));
    }
    if let Err(e) = sync_parent_dir(parent_for_sync) {
        return Err(format!("刷新配置目录失败（{}）：{}", parent_for_sync.display(), e));
    }
    Ok(())
}

/// fsync 已重命名的父目录（Unix）；其它平台没有可移植的目录句柄 fsync。
#[cfg(unix)]
fn sync_parent_dir(dir: &Path) -> std::io::Result<()> {
    std::fs::File::open(dir)?.sync_all()
}

#[cfg(not(unix))]
fn sync_parent_dir(_dir: &Path) -> std::io::Result<()> {
    Ok(())
}

/// 把命令行 key 映射到规范 camelCase 字段名（同时接受 snake_case 别名）。
pub fn canonical_config_key(key: &str) -> Option<&'static str> {
    Some(match key {
        "profile" => "profile",
        "dshPath" | "dsh_path" => "dshPath",
        "host" => "host",
        "port" => "port",
        "noOpen" | "no_open" => "noOpen",
        "publicUrl" | "public_url" => "publicUrl",
        "trustedHosts" | "trusted_hosts" => "trustedHosts",
        "tlsCert" | "tls_cert" => "tlsCert",
        "tlsKey" | "tls_key" => "tlsKey",
        "extraArgs" | "extra_args" => "extraArgs",
        "autoStart" | "auto_start" => "autoStart",
        "openWindowOnLaunch" | "open_window_on_launch" => "openWindowOnLaunch",
        "windowMode" | "window_mode" => "windowMode",
        "logBufferSize" | "log_buffer_size" => "logBufferSize",
        "closeWindowAction" | "close_window_action" => "closeWindowAction",
        "keepDshOnExit" | "keep_dsh_on_exit" => "keepDshOnExit",
        "autoCheckLauncherUpdates" | "auto_check_launcher_updates" => "autoCheckLauncherUpdates",
        _ => return None,
    })
}

fn parse_bool_value(key: &str, raw: &str) -> Result<bool, String> {
    match raw.trim() {
        "true" | "1" => Ok(true),
        "false" | "0" => Ok(false),
        other => Err(format!("{} 必须是 true 或 false（收到：{}）", key, other)),
    }
}

/// 严格布尔解析：只接受 `true` / `false`，不接受 1/0/yes/null。
fn parse_strict_bool(key: &str, raw: &str) -> Result<bool, String> {
    match raw.trim() {
        "true" => Ok(true),
        "false" => Ok(false),
        other => Err(format!("{} 必须是 true 或 false（收到：{}）", key, other)),
    }
}

/// 解析可选字符串：`null` 或空值 → None；带引号的 JSON 字符串去引号；其它按字面量。
fn parse_opt_string(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed == "null" || trimmed == "~" {
        return None;
    }
    if trimmed.starts_with('"') {
        if let Ok(serde_json::Value::String(s)) = serde_json::from_str::<serde_json::Value>(trimmed)
        {
            return Some(s);
        }
    }
    Some(trimmed.to_string())
}

fn parse_string_list(key: &str, raw: &str) -> Result<Vec<String>, String> {
    let trimmed = raw.trim();
    let v: serde_json::Value = serde_json::from_str(trimmed)
        .map_err(|_| format!("{} 必须是 JSON 字符串数组，例如 [\"a\",\"b\"]", key))?;
    let arr = v
        .as_array()
        .ok_or_else(|| format!("{} 必须是 JSON 字符串数组，例如 [\"a\",\"b\"]", key))?;
    let mut out = Vec::new();
    for item in arr {
        match item.as_str() {
            Some(s) => out.push(s.to_string()),
            None => return Err(format!("{} 的元素必须是字符串", key)),
        }
    }
    Ok(out)
}

/// `config set <key> <value>` 的核心：修改单个字段（尚未校验）。
pub fn apply_config_kv(cfg: &mut Config, key: &str, raw: &str) -> Result<(), String> {
    let canon = canonical_config_key(key).ok_or_else(|| format!("未知配置项：{}", key))?;
    match canon {
        "profile" => {
            cfg.profile = parse_opt_string(raw).unwrap_or_default();
        }
        "dshPath" => cfg.dsh_path = parse_opt_string(raw),
        "host" => cfg.host = parse_opt_string(raw),
        "port" => {
            let t = raw.trim();
            if t.is_empty() || t == "null" || t == "~" {
                cfg.port = None;
            } else {
                let n: i64 = t
                    .parse()
                    .map_err(|_| format!("port 必须是 0-65535 的整数或 null（收到：{}）", t))?;
                cfg.port = Some(n);
            }
        }
        "noOpen" => cfg.no_open = parse_bool_value(canon, raw)?,
        "publicUrl" => cfg.public_url = parse_opt_string(raw),
        "trustedHosts" => cfg.trusted_hosts = parse_string_list(canon, raw)?,
        "tlsCert" => cfg.tls_cert = parse_opt_string(raw),
        "tlsKey" => cfg.tls_key = parse_opt_string(raw),
        "extraArgs" => cfg.extra_args = parse_string_list(canon, raw)?,
        "autoStart" => cfg.auto_start = parse_bool_value(canon, raw)?,
        "openWindowOnLaunch" => cfg.open_window_on_launch = parse_bool_value(canon, raw)?,
        "windowMode" => {
            cfg.window_mode = parse_opt_string(raw).ok_or_else(|| {
                "windowMode 不能为 null，只能是 \"app\" 或 \"browser\"".to_string()
            })?;
        }
        "closeWindowAction" => {
            let value = parse_opt_string(raw).ok_or_else(|| {
                "closeWindowAction 不能为 null，只能是 ask、minimize 或 quit".to_string()
            })?;
            cfg.close_window_action = value.parse()?;
        }
        "keepDshOnExit" => cfg.keep_dsh_on_exit = parse_strict_bool(canon, raw)?,
        "autoCheckLauncherUpdates" => {
            cfg.auto_check_launcher_updates = parse_strict_bool(canon, raw)?
        }
        "logBufferSize" => {
            let t = raw.trim();
            cfg.log_buffer_size = t
                .parse::<usize>()
                .map_err(|_| format!("logBufferSize 必须是正整数（收到：{}）", t))?;
        }
        _ => unreachable!(),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn defaults_match_contract() {
        let c = Config::default();
        assert_eq!(c.profile, "web");
        assert_eq!(c.dsh_path, None);
        assert_eq!(c.host, None);
        assert_eq!(c.port, None);
        assert!(c.no_open);
        assert_eq!(c.public_url, None);
        assert!(c.trusted_hosts.is_empty());
        assert_eq!(c.tls_cert, None);
        assert_eq!(c.tls_key, None);
        assert!(c.extra_args.is_empty());
        assert!(c.auto_start);
        assert!(c.open_window_on_launch);
        assert_eq!(c.window_mode, "app");
        assert_eq!(c.log_buffer_size, 5000);
        assert_eq!(c.close_window_action, CloseWindowAction::Ask);
        assert!(!c.keep_dsh_on_exit);
        assert!(c.auto_check_launcher_updates);
        assert!(validate(&c).is_ok());
    }

    #[test]
    fn serializes_camel_case_and_roundtrips() {
        let c = Config::default();
        let v = serde_json::to_value(&c).unwrap();
        for k in [
            "profile",
            "dshPath",
            "host",
            "port",
            "noOpen",
            "publicUrl",
            "trustedHosts",
            "tlsCert",
            "tlsKey",
            "extraArgs",
            "autoStart",
            "openWindowOnLaunch",
            "windowMode",
            "logBufferSize",
            "closeWindowAction",
            "keepDshOnExit",
            "autoCheckLauncherUpdates",
        ] {
            assert!(v.get(k).is_some(), "missing key {k}");
        }
        let back: Config = serde_json::from_value(v).unwrap();
        assert_eq!(back, c);
    }

    #[test]
    fn missing_fields_use_defaults() {
        let c: Config = serde_json::from_value(json!({"host": "0.0.0.0"})).unwrap();
        assert_eq!(c.host.as_deref(), Some("0.0.0.0"));
        assert_eq!(c.profile, "web");
        assert!(c.auto_start);
        assert_eq!(c.log_buffer_size, 5000);
        assert_eq!(c.close_window_action, CloseWindowAction::Ask);
        assert!(!c.keep_dsh_on_exit);
        assert!(c.auto_check_launcher_updates);
    }

    #[test]
    fn normalize_trusted_hosts_trims_dedupes() {
        let c = normalize(Config {
            trusted_hosts: vec![
                " a.example ".into(),
                "".into(),
                "a.example".into(),
                "b.example".into(),
            ],
            ..Default::default()
        });
        assert_eq!(
            c.trusted_hosts,
            vec!["a.example".to_string(), "b.example".to_string()]
        );
    }

    #[test]
    fn validate_tls_pair() {
        let mut c = Config::default();
        c.tls_cert = Some("cert.pem".into());
        let err = validate(&normalize(c.clone())).unwrap_err();
        assert!(err.contains("成对"), "{err}");
        c.tls_key = Some("key.pem".into());
        assert!(validate(&normalize(c.clone())).is_ok());
        c.tls_cert = None;
        assert!(validate(&normalize(c)).is_err());
    }

    #[test]
    fn validate_port_range() {
        for bad in [-1, 65536, 99999] {
            let c = Config {
                port: Some(bad),
                ..Default::default()
            };
            assert!(validate(&c).is_err(), "port {bad} should fail");
        }
        for ok in [0, 80, 65535] {
            let c = Config {
                port: Some(ok),
                ..Default::default()
            };
            assert!(validate(&c).is_ok(), "port {ok} should pass");
        }
    }

    #[test]
    fn validate_host_public_url_window_mode() {
        let c = normalize(Config {
            host: Some("  ".into()),
            ..Default::default()
        });
        let err = validate(&c).unwrap_err();
        assert!(err.contains("host"), "{err}");
        assert!(
            validate(&normalize(Config {
                host: Some("0.0.0.0".into()),
                ..Default::default()
            }))
            .is_ok()
        );

        for bad in ["ftp://x", "example.com", ""] {
            let c = normalize(Config {
                public_url: Some(bad.into()),
                ..Default::default()
            });
            assert!(validate(&c).is_err(), "publicUrl {bad} should fail");
        }
        for ok in ["http://x", "https://example.com/path"] {
            let c = normalize(Config {
                public_url: Some(ok.into()),
                ..Default::default()
            });
            assert!(validate(&c).is_ok(), "publicUrl {ok} should pass");
        }

        let c = normalize(Config {
            window_mode: "APP".into(),
            ..Default::default()
        });
        assert_eq!(c.window_mode, "app");
        let c = normalize(Config {
            window_mode: "ie".into(),
            ..Default::default()
        });
        assert!(validate(&c).is_err());
        let c = Config {
            log_buffer_size: 0,
            ..Default::default()
        };
        assert!(validate(&c).is_err());
    }

    #[test]
    fn apply_kv_handles_types() {
        let mut c = Config::default();
        apply_config_kv(&mut c, "port", "0").unwrap();
        assert_eq!(c.port, Some(0));
        apply_config_kv(&mut c, "port", "null").unwrap();
        assert_eq!(c.port, None);
        apply_config_kv(&mut c, "host", "127.0.0.1").unwrap();
        assert_eq!(c.host.as_deref(), Some("127.0.0.1"));
        apply_config_kv(&mut c, "host", "null").unwrap();
        assert_eq!(c.host, None);
        apply_config_kv(&mut c, "noOpen", "false").unwrap();
        assert!(!c.no_open);
        apply_config_kv(&mut c, "autoStart", "true").unwrap();
        assert!(c.auto_start);
        apply_config_kv(&mut c, "trustedHosts", "[\"a\",\"b\"]").unwrap();
        assert_eq!(c.trusted_hosts, vec!["a".to_string(), "b".to_string()]);
        apply_config_kv(&mut c, "extra_args", "[\"--foo\"]").unwrap();
        assert_eq!(c.extra_args, vec!["--foo".to_string()]);
        apply_config_kv(&mut c, "windowMode", "browser").unwrap();
        assert_eq!(c.window_mode, "browser");
        apply_config_kv(&mut c, "logBufferSize", "100").unwrap();
        assert_eq!(c.log_buffer_size, 100);
        apply_config_kv(&mut c, "publicUrl", "\"https://x.example\"").unwrap();
        assert_eq!(c.public_url.as_deref(), Some("https://x.example"));
        assert!(apply_config_kv(&mut c, "nope", "1").is_err());
        assert!(apply_config_kv(&mut c, "port", "abc").is_err());
        assert!(apply_config_kv(&mut c, "trustedHosts", "not-json").is_err());
    }

    #[test]
    fn save_and_load_roundtrip() {
        let dir =
            std::env::temp_dir().join(format!("dsh-web-launcher-cfg-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("config.json");
        let mut c = Config::default();
        c.host = Some("0.0.0.0".into());
        c.port = Some(8080);
        c.trusted_hosts = vec!["a.example".into()];
        save_config(&path, &c).unwrap();
        let loaded = load_config(&path).unwrap();
        assert_eq!(loaded, normalize(c));
        // 文件不存在 → 默认配置
        let missing = dir.join("missing.json");
        assert_eq!(load_config(&missing).unwrap(), Config::default());
        // 损坏文件 → 中文错误
        std::fs::write(dir.join("bad.json"), "{ not json").unwrap();
        let err = load_config(&dir.join("bad.json")).unwrap_err();
        assert!(err.contains("解析配置文件失败"), "{err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn close_window_action_roundtrips_three_values() {
        assert_eq!(CloseWindowAction::default(), CloseWindowAction::Ask);
        for (action, text) in [
            (CloseWindowAction::Ask, "ask"),
            (CloseWindowAction::Minimize, "minimize"),
            (CloseWindowAction::Quit, "quit"),
        ] {
            assert_eq!(action.as_str(), text);
            assert_eq!(action.to_string(), text);
            assert_eq!(text.parse::<CloseWindowAction>().unwrap(), action);
            let json_value = serde_json::to_value(action).unwrap();
            assert_eq!(json_value, json!(text));
            assert_eq!(
                serde_json::from_value::<CloseWindowAction>(json_value).unwrap(),
                action
            );

            let c = Config {
                close_window_action: action,
                ..Default::default()
            };
            let serialized = serde_json::to_value(&c).unwrap();
            assert_eq!(serialized["closeWindowAction"], json!(text));
            let back: Config = serde_json::from_value(serialized).unwrap();
            assert_eq!(back.close_window_action, action);
        }
    }

    #[test]
    fn invalid_close_window_action_is_rejected_without_mutating() {
        let mut c = Config {
            close_window_action: CloseWindowAction::Minimize,
            ..Default::default()
        };
        for bad in ["hide", "", "Ask", "MINIMIZE", "null", "~"] {
            let err = apply_config_kv(&mut c, "closeWindowAction", bad).unwrap_err();
            assert!(err.contains("closeWindowAction"), "{bad:?}: {err}");
            assert_eq!(c.close_window_action, CloseWindowAction::Minimize);
        }
        // JSON 里的枚举值同样严格；只有缺失该字段时才走缺省。
        for bad in [
            json!("hide"),
            json!(""),
            json!("Ask"),
            json!("MINIMIZE"),
            json!(1),
            serde_json::Value::Null,
        ] {
            let parsed =
                serde_json::from_value::<Config>(json!({"closeWindowAction": bad.clone()}));
            assert!(parsed.is_err(), "bad JSON value {bad} should fail");
        }
        let missing: Config = serde_json::from_value(json!({"host": "0.0.0.0"})).unwrap();
        assert_eq!(missing.close_window_action, CloseWindowAction::Ask);
    }

    #[test]
    fn keep_dsh_on_exit_requires_strict_booleans() {
        let mut c = Config::default();
        assert!(!c.keep_dsh_on_exit);
        apply_config_kv(&mut c, "keepDshOnExit", "true").unwrap();
        assert!(c.keep_dsh_on_exit);
        for bad in ["1", "0", "yes", "null", "TRUE", ""] {
            let err = apply_config_kv(&mut c, "keepDshOnExit", bad).unwrap_err();
            assert!(err.contains("keepDshOnExit"), "{bad:?}: {err}");
            assert!(c.keep_dsh_on_exit, "must stay unchanged after {bad:?}");
        }
        apply_config_kv(&mut c, "keep_dsh_on_exit", "false").unwrap();
        assert!(!c.keep_dsh_on_exit);
        for bad in [
            json!("yes"),
            json!(1),
            json!(0),
            json!("true"),
            serde_json::Value::Null,
        ] {
            let parsed = serde_json::from_value::<Config>(json!({"keepDshOnExit": bad.clone()}));
            assert!(parsed.is_err(), "bad JSON value {bad} should fail");
        }
        let parsed: Config = serde_json::from_value(json!({"keepDshOnExit": true})).unwrap();
        assert!(parsed.keep_dsh_on_exit);
        let missing: Config = serde_json::from_value(json!({})).unwrap();
        assert!(!missing.keep_dsh_on_exit);
    }

    #[test]
    fn auto_check_launcher_updates_defaults_true_and_requires_strict_booleans() {
        // 旧配置没有该字段时保持启用；显式 false 才能关闭自动检查。
        let c: Config =
            serde_json::from_value(json!({"profile": "web", "autoStart": true})).unwrap();
        assert!(c.auto_check_launcher_updates);
        let mut c2 = Config::default();
        apply_config_kv(&mut c2, "autoCheckLauncherUpdates", "false").unwrap();
        assert!(!c2.auto_check_launcher_updates);
        apply_config_kv(&mut c2, "auto_check_launcher_updates", "true").unwrap();
        assert!(c2.auto_check_launcher_updates);
        assert_eq!(
            canonical_config_key("auto_check_launcher_updates"),
            Some("autoCheckLauncherUpdates")
        );

        // CLI 值严格为 true/false；失败不得改动内存。
        let mut c = Config {
            auto_check_launcher_updates: false,
            ..Default::default()
        };
        for bad in ["1", "0", "yes", "no", "null", "TRUE", "False", ""] {
            let err = apply_config_kv(&mut c, "autoCheckLauncherUpdates", bad).unwrap_err();
            assert!(err.contains("autoCheckLauncherUpdates"), "{bad:?}: {err}");
            assert!(!c.auto_check_launcher_updates, "must stay unchanged after {bad:?}");
        }
        apply_config_kv(&mut c, "autoCheckLauncherUpdates", "true").unwrap();
        assert!(c.auto_check_launcher_updates);

        // 配置文件/HTTP JSON 的布尔值也严格；非法值不改变原配置。
        for bad in [
            json!("yes"),
            json!("true"),
            json!(1),
            json!(0),
            serde_json::Value::Null,
        ] {
            let parsed = serde_json::from_value::<Config>(json!({
                "autoCheckLauncherUpdates": bad.clone()
            }));
            assert!(parsed.is_err(), "bad JSON value {bad} should fail");
        }
        let parsed: Config =
            serde_json::from_value(json!({"autoCheckLauncherUpdates": false})).unwrap();
        assert!(!parsed.auto_check_launcher_updates);
        let value = serde_json::to_value(&parsed).unwrap();
        assert_eq!(value["autoCheckLauncherUpdates"], json!(false));
    }

    #[test]
    fn new_config_keys_have_camel_and_snake_aliases() {
        assert_eq!(
            canonical_config_key("closeWindowAction"),
            Some("closeWindowAction")
        );
        assert_eq!(
            canonical_config_key("close_window_action"),
            Some("closeWindowAction")
        );
        assert_eq!(canonical_config_key("keepDshOnExit"), Some("keepDshOnExit"));
        assert_eq!(
            canonical_config_key("keep_dsh_on_exit"),
            Some("keepDshOnExit")
        );

        let mut c = Config::default();
        apply_config_kv(&mut c, "closeWindowAction", "quit").unwrap();
        assert_eq!(c.close_window_action, CloseWindowAction::Quit);
        apply_config_kv(&mut c, "close_window_action", "minimize").unwrap();
        assert_eq!(c.close_window_action, CloseWindowAction::Minimize);
        apply_config_kv(&mut c, "closeWindowAction", "ask").unwrap();
        assert_eq!(c.close_window_action, CloseWindowAction::Ask);
        apply_config_kv(&mut c, "keepDshOnExit", "true").unwrap();
        assert!(c.keep_dsh_on_exit);
        apply_config_kv(&mut c, "keep_dsh_on_exit", "false").unwrap();
        assert!(!c.keep_dsh_on_exit);
    }

    #[test]
    fn load_config_rejects_stored_invalid_new_fields() {
        let dir = unique_test_dir("invalid-load");
        for (name, content) in [
            ("bad-action.json", r#"{"closeWindowAction":"hide"}"#),
            ("bad-keep.json", r#"{"keepDshOnExit":"yes"}"#),
            (
                "bad-auto-check.json",
                r#"{"autoCheckLauncherUpdates":"yes"}"#,
            ),
        ] {
            let path = dir.join(name);
            std::fs::write(&path, content).unwrap();
            let err = load_config(&path).unwrap_err();
            assert!(err.contains("解析配置文件失败"), "{err}");
            assert_eq!(std::fs::read_to_string(&path).unwrap(), content);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn unique_test_dir(label: &str) -> PathBuf {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "dsh-web-launcher-cfg-test-{}-{}-{}",
            std::process::id(),
            label,
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn tmp_entries(dir: &Path) -> Vec<String> {
        std::fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().to_string())
            .filter(|name| name.ends_with(".tmp"))
            .collect()
    }

    #[test]
    fn save_config_atomic_writes_full_json_with_mode_0600() {
        let dir = unique_test_dir("save-atomic");
        let path = dir.join("config.json");
        let c = Config {
            host: Some("0.0.0.0".into()),
            close_window_action: CloseWindowAction::Quit,
            keep_dsh_on_exit: true,
            ..Default::default()
        };

        save_config_atomic(&path, &c).unwrap();
        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(raw.ends_with('\n'));
        assert_eq!(serde_json::from_str::<Config>(&raw).unwrap(), c);
        assert!(
            tmp_entries(&dir).is_empty(),
            "leftover: {:?}",
            tmp_entries(&dir)
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }

        let replaced = Config {
            close_window_action: CloseWindowAction::Minimize,
            keep_dsh_on_exit: false,
            ..c.clone()
        };
        save_config_atomic(&path, &replaced).unwrap();
        assert_eq!(load_config(&path).unwrap(), replaced);
        assert!(tmp_entries(&dir).is_empty());
        // 旧入口仍是同一原子实现（0600 一致，且不残留临时文件）。
        save_config(&path, &replaced).unwrap();
        assert!(tmp_entries(&dir).is_empty());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn save_config_atomic_fails_when_parent_is_regular_file() {
        let dir = unique_test_dir("fail-parent");
        let blocker = dir.join("blocker");
        std::fs::write(&blocker, b"not a directory").unwrap();
        let err =
            save_config_atomic(&blocker.join("config.json"), &Config::default()).unwrap_err();
        assert!(err.contains("创建配置目录失败"), "{err}");
        assert_eq!(std::fs::read(&blocker).unwrap(), b"not a directory");
        assert!(std::fs::metadata(&blocker).unwrap().is_file());
        assert!(tmp_entries(&dir).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn save_config_atomic_failure_keeps_original_and_cleans_up() {
        let dir = unique_test_dir("fail-write");
        let path = dir.join("config.json");
        let original = b"original bytes that must survive".to_vec();
        std::fs::write(&path, &original).unwrap();

        // 占住本进程的临时文件路径，在 rename 之前制造一次确定的写失败。
        let tmp = dir.join(format!("config.json.{}.tmp", std::process::id()));
        std::fs::create_dir(&tmp).unwrap();
        let err = save_config_atomic(&path, &Config::default()).unwrap_err();
        assert!(err.contains("写入配置文件失败"), "{err}");
        assert_eq!(std::fs::read(&path).unwrap(), original);
        assert!(tmp.is_dir(), "pre-existing blocker must not be removed");

        std::fs::remove_dir(&tmp).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
