//! 配置：结构、默认值、校验、路径解析与读写。

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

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

/// 保存配置（先规范化；写临时文件后重命名，尽量原子）。
pub fn save_config(path: &Path, cfg: &Config) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("创建配置目录失败（{}）：{}", parent.display(), e))?;
        }
    }
    let mut text =
        serde_json::to_string_pretty(cfg).map_err(|e| format!("序列化配置失败：{}", e))?;
    text.push('\n');
    let file_name = path
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "config.json".to_string());
    let tmp = path.with_file_name(format!("{}.tmp", file_name));
    std::fs::write(&tmp, text.as_bytes())
        .map_err(|e| format!("写入配置文件失败（{}）：{}", tmp.display(), e))?;
    match std::fs::rename(&tmp, path) {
        Ok(()) => Ok(()),
        Err(e) => {
            let _ = std::fs::remove_file(&tmp);
            Err(format!("保存配置文件失败（{}）：{}", path.display(), e))
        }
    }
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
}
