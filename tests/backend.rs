//! 后端集成测试：真实绑定 127.0.0.1:0，用工作区内的假 dsh.cmd / npm.cmd shim
//! 走通 HTTP API、SSE、静态托管、升级流程与 CLI 子命令。

use dsh_web_launcher::api;
use dsh_web_launcher::config::{self, Config};
use dsh_web_launcher::http_client::{self, HttpResponse};
use dsh_web_launcher::process::{Inner, RunState, Status};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const DSH_URL: &str = "http://127.0.0.1:45678/?token=abc";

fn workspace_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

static NPM_SHIM: OnceLock<PathBuf> = OnceLock::new();

/// 共享根目录（工作区内 target/test-tmp），并写入假 npm.cmd。
fn test_root() -> &'static PathBuf {
    static ROOT: OnceLock<PathBuf> = OnceLock::new();
    ROOT.get_or_init(|| {
        let root = workspace_root()
            .join("target")
            .join("test-tmp")
            .join(format!("backend-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let npm_dir = root.join("npm");
        std::fs::create_dir_all(&npm_dir).unwrap();
        let npm = npm_dir.join("npm.cmd");
        let script = [
            "@echo off",
            "setlocal",
            ">>\"%~dp0npm-calls.log\" echo %*",
            "if \"%~1\"==\"view\" goto :view",
            "if \"%~1\"==\"install\" goto :install",
            "echo unknown npm command 1>&2",
            "exit /b 2",
            ":view",
            "if \"%~3\"==\"versions\" (",
            "  if \"%~4\"==\"dist-tags\" (",
            "    echo {\"versions\":[\"0.1.0\",\"0.2.0\",\"0.2.0-beta.1\",\"9.9.9\"],\"dist-tags\":{\"latest\":\"0.2.0\",\"beta\":\"0.2.0-beta.1\"}}",
            "    exit /b 0",
            "  )",
            "  echo [\"0.1.0\",\"0.2.0\",\"0.2.0-beta.1\",\"9.9.9\"]",
            "  exit /b 0",
            ")",
            "if \"%~3\"==\"dist-tags\" (",
            "  echo {\"latest\":\"0.2.0\",\"beta\":\"0.2.0-beta.1\"}",
            "  exit /b 0",
            ")",
            "exit /b 2",
            ":install",
            "echo installing %~2",
            "echo npm warn fake warning 1>&2",
            "if exist \"%~dp0npm-slow.flag\" ping -n 3 127.0.0.1 >nul",
            "if exist \"%~dp0npm-lock-check.flag\" (",
            "  node \"%~dp0npm-lock-check.cjs\" || exit /b 1",
            ")",
            "if exist \"%~dp0npm-fail.flag\" goto :install_fail",
            "echo added 1 package in 2s",
            "exit /b 0",
            ":install_fail",
            "echo npm error code E404 1>&2",
            "echo npm error 404 Not Found 1>&2",
            "exit /b 1",
        ]
        .join("\r\n")
            + "\r\n";
        std::fs::write(&npm, script).unwrap();
        // 可选的 npm 文件锁模拟：如果 npm-lock-pid.txt 指向的 dsh 进程仍存活，返回 EBUSY。
        let lock_check = [
            "const fs = require('fs');",
            "const path = require('path');",
            "const pidPath = fs.readFileSync(path.join(__dirname, 'npm-lock-pid.txt'), 'utf8').trim();",
            "const pid = Number(fs.readFileSync(pidPath, 'utf8').trim());",
            "let alive = false;",
            "try { process.kill(pid, 0); alive = true; } catch (e) { alive = !!(e && e.code === 'EPERM'); }",
            "if (alive) { process.stderr.write('npm error code EBUSY: resource busy or locked, rename dsh native module (dsh pid=' + pid + ')\\n'); process.exit(1); }",
            "process.stdout.write('lock-check: dsh stopped, package files unlocked\\n');",
        ].join("\n");
        std::fs::write(npm_dir.join("npm-lock-check.cjs"), lock_check).unwrap();
        NPM_SHIM.set(npm.clone()).unwrap();
        // 测试进程内 API（upgrade/versions）通过环境变量找到假 npm。
        // edition 2024 下 set_var 为 unsafe；仅在 OnceLock 初始化时调用一次，此时无并发读取。
        unsafe {
            std::env::set_var("DSH_LAUNCHER_NPM", &npm);
            std::env::remove_var("DSH_LAUNCHER_API_PORT");
            std::env::remove_var("DSH_LAUNCHER_CONFIG");
            std::env::remove_var("DSH_LAUNCHER_WEB_DIR");
        }
        root
    })
}

fn npm_dir() -> PathBuf {
    test_root().join("npm")
}

/// 为单个测试准备独立目录与假 dsh.cmd，返回 (dir, dsh_path)。
fn new_case(name: &str) -> (PathBuf, PathBuf) {
    let _ = test_root();
    let dir = test_root().join(name);
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let dsh = dir.join("dsh.cmd");
    let script = [
        "@echo off",
        "if \"%~1\"==\"--version\" (",
        "  echo 0.1.0",
        "  exit /b 0",
        ")",
        "if \"%~1\"==\"plugin\" goto :plugin",
        "if exist \"%~dp0lock-mode.flag\" goto :lockrun",
        "if exist \"%~dp0dsh-fail.flag\" (",
        "  echo boom-stderr 1>&2",
        "  exit /b 7",
        ")",
        "echo starting fake dsh",
        concat!(
            "echo ",
            "",
            "[32mdsh web:",
            "",
            "[0m http://127.0.0.1:45678/?token=abc"
        ),
        ":loop",
        "ping -n 2 127.0.0.1 >nul",
        "goto loop",
        ":lockrun",
        "node \"%~dp0lock-dsh.cjs\"",
        "exit /b %ERRORLEVEL%",
        ":plugin",
        ">>\"%~dp0dsh-plugin-calls.txt\" echo %*",
        "if exist \"%~dp0dsh-plugin-fail.flag\" (",
        "  echo fake dsh plugin failed: simulated error 1>&2",
        "  exit /b 1",
        ")",
        "node \"%~dp0fake-dsh-plugin.cjs\" %*",
        "exit /b %ERRORLEVEL%",
    ]
    .join("\r\n")
        + "\r\n";
    std::fs::write(&dsh, script).unwrap();
    // lock-mode.flag：模拟仍占用原生文件/目录的 dsh，启动约 2 秒后才输出 URL（可覆盖 Starting 阶段）。
    let lock_js = [
        "const fs = require('fs');",
        "const path = require('path');",
        "const pidFile = path.join(__dirname, 'lock.pid');",
        "fs.writeFileSync(pidFile, String(process.pid));",
        "process.stdout.write('fake lock dsh: starting pid=' + process.pid + '\\n');",
        "setTimeout(() => { process.stdout.write('dsh web: http://127.0.0.1:45678/?token=abc\\n'); }, 2000);",
        "const keepAlive = setInterval(() => {}, 1 << 30);",
        "function stop() { clearInterval(keepAlive); process.exit(0); }",
        "process.on('SIGTERM', stop); process.on('SIGINT', stop);",
    ].join("\n");
    std::fs::write(dir.join("lock-dsh.cjs"), lock_js).unwrap();
    let plugin_js = r#"const fs = require('fs');
const path = require('path');
function fail(message) {
  process.stderr.write(message + '\n');
  process.exit(1);
}
try {
  const args = process.argv.slice(2);
  if (args[0] !== 'plugin') fail('fake dsh: expected plugin subcommand, got: ' + args.join(' '));
  let profile = null;
  let action = null;
  const rest = [];
  for (let i = 1; i < args.length; i += 1) {
    const a = args[i];
    if (a === '--profile') {
      profile = args[i + 1];
      i += 1;
    } else if (action === null && (a === 'add' || a === 'remove')) {
      action = a;
    } else if (action !== null) {
      rest.push(a);
    } else {
      fail('fake dsh: unexpected argument before action: ' + a);
    }
  }
  if (!profile || !action) fail('fake dsh: missing --profile or action in: ' + args.join(' '));
  const home = process.env.DSH_HOME;
  if (!home) fail('fake dsh: DSH_HOME is not set');
  const profileDir = path.join(home, 'profiles', profile);
  const manifestPath = path.join(profileDir, 'package.json');
  const manifest = JSON.parse(fs.readFileSync(manifestPath, 'utf8'));
  const writeManifest = () => fs.writeFileSync(manifestPath, JSON.stringify(manifest, null, 2) + '\n', 'utf8');
  const bundles = manifest && manifest.dsh && manifest.dsh.profile && Array.isArray(manifest.dsh.profile.bundles)
    ? manifest.dsh.profile.bundles : null;
  if (action === 'remove') {
    const names = rest.filter((s) => !s.startsWith('-'));
    if (names.length === 0) fail('fake dsh: remove needs at least one package');
    if (manifest.dependencies) {
      for (const name of names) delete manifest.dependencies[name];
    }
    if (bundles) manifest.dsh.profile.bundles = bundles.filter((b) => !names.includes(b));
    for (const name of names) fs.rmSync(path.join(profileDir, 'node_modules', name), { recursive: true, force: true });
    writeManifest();
    process.stdout.write('fake dsh removed: ' + names.join(', ') + '\n');
    process.exit(0);
  }
  if (action === 'add') {
    const specs = rest.filter((s) => !s.startsWith('-'));
    if (specs.length !== 1) fail('fake dsh: add needs exactly one name@version, got: ' + specs.join(', '));
    const spec = specs[0];
    const at = spec.startsWith('@') ? spec.indexOf('@', 1) : spec.indexOf('@');
    if (at <= 0) fail('fake dsh: add spec must be name@version: ' + spec);
    const name = spec.slice(0, at);
    const version = spec.slice(at + 1);
    if (!manifest.dependencies || typeof manifest.dependencies !== 'object') manifest.dependencies = {};
    manifest.dependencies[name] = version;
    const pkgDir = path.join(profileDir, 'node_modules', name);
    fs.mkdirSync(pkgDir, { recursive: true });
    fs.writeFileSync(path.join(pkgDir, 'package.json'), JSON.stringify({ name, version }, null, 2) + '\n', 'utf8');
    writeManifest();
    process.stdout.write('fake dsh added ' + name + '@' + version + '\n');
    process.exit(0);
  }
  fail('fake dsh: unsupported action ' + action);
} catch (e) {
  fail('fake dsh plugin error: ' + (e && e.message ? e.message : String(e)));
}
"#;
    std::fs::write(dir.join("fake-dsh-plugin.cjs"), plugin_js).unwrap();
    (dir, dsh)
}

fn base_config(dir: &Path, dsh: &Path) -> Config {
    let mut cfg = Config::default();
    cfg.dsh_path = Some(dsh.to_string_lossy().to_string());
    cfg.auto_start = false;
    cfg.open_window_on_launch = false;
    cfg.log_buffer_size = 200;
    let _ = dir;
    cfg
}

/// 绑定随机端口后再用真实端口构造 Inner，保证 status.apiPort 与实际监听端口一致。
async fn spawn_with<F: FnOnce(u16) -> Arc<Inner>>(make: F) -> (u16, Arc<Inner>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let inner = make(port);
    let app = api::build_router(Arc::clone(&inner));
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (port, inner)
}

async fn req(port: u16, method: &str, path: &str, body: Option<&str>) -> HttpResponse {
    let (m, p, b) = (
        method.to_string(),
        path.to_string(),
        body.map(|s| s.to_string()),
    );
    let (m2, p2) = (m.clone(), p.clone());
    tokio::task::spawn_blocking(move || {
        http_client::request(
            port,
            &m,
            &p,
            b.as_deref(),
            Duration::from_millis(1500),
            Duration::from_secs(20),
        )
        .unwrap_or_else(|e| panic!("{m2} {p2} 失败：{e}"))
    })
    .await
    .unwrap()
}

async fn get_json(port: u16, path: &str) -> serde_json::Value {
    let resp = req(port, "GET", path, None).await;
    assert_eq!(resp.status, 200, "GET {path} -> {}", resp.body);
    serde_json::from_str(&resp.body).unwrap()
}

async fn status_of(port: u16) -> Status {
    serde_json::from_value(get_json(port, "/api/status").await).unwrap()
}

async fn wait_status<F: Fn(&Status) -> bool>(port: u16, pred: F, timeout: Duration) -> Status {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let st = status_of(port).await;
        if pred(&st) {
            return st;
        }
        if tokio::time::Instant::now() >= deadline {
            panic!("等待状态超时：{:?} error={:?}", st.state, st.error);
        }
        tokio::time::sleep(Duration::from_millis(80)).await;
    }
}

/// 测试结束（含断言失败）时移除动态夹具开关，避免污染后续串行测试。
struct CleanupFiles(Vec<PathBuf>);
impl Drop for CleanupFiles {
    fn drop(&mut self) {
        for p in &self.0 {
            let _ = std::fs::remove_file(p);
        }
    }
}

/// 同步原始 HTTP 请求，返回完整响应文本（用于检查响应头/CORS）。
async fn raw_http(port: u16, request_text: &str) -> String {
    let text = request_text.to_string();
    tokio::task::spawn_blocking(move || {
        use std::io::{Read, Write};
        use std::net::TcpStream;
        let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        stream.write_all(text.as_bytes()).unwrap();
        stream.flush().unwrap();
        let mut buf = Vec::new();
        stream.read_to_end(&mut buf).unwrap();
        String::from_utf8_lossy(&buf).to_string()
    })
    .await
    .unwrap()
}

struct SseConn {
    rd: tokio::net::tcp::OwnedReadHalf,
    _wr: tokio::net::tcp::OwnedWriteHalf,
    buf: String,
}

async fn sse_connect(port: u16) -> SseConn {
    let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", port))
        .await
        .unwrap();
    stream
        .write_all(
            b"GET /api/events HTTP/1.1\r\nHost: 127.0.0.1\r\nAccept: text/event-stream\r\n\r\n",
        )
        .await
        .unwrap();
    let (rd, wr) = stream.into_split();
    SseConn {
        rd,
        _wr: wr,
        buf: String::new(),
    }
}

impl SseConn {
    async fn read_until(&mut self, needle: &str, timeout: Duration) -> bool {
        if self.buf.contains(needle) {
            return true;
        }
        let deadline = tokio::time::Instant::now() + timeout;
        let mut chunk = [0u8; 4096];
        loop {
            let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
            if rem.is_zero() {
                return false;
            }
            match tokio::time::timeout(rem, self.rd.read(&mut chunk)).await {
                Ok(Ok(0)) => return false,
                Ok(Ok(n)) => {
                    self.buf.push_str(&String::from_utf8_lossy(&chunk[..n]));
                    if self.buf.contains(needle) {
                        return true;
                    }
                }
                _ => return false,
            }
        }
    }
}

static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn last_seq(port_body: &serde_json::Value) -> u64 {
    port_body["lines"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|l| l["seq"].as_u64())
                .max()
                .unwrap_or(0)
        })
        .unwrap_or(0)
}

#[tokio::test]
async fn api_core_flow_start_stop_restart_config_logs_sse_static() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (dir, dsh) = new_case("core");
    let cfg = base_config(&dir, &dsh);
    let config_path = dir.join("config.json");
    let web_dist = dir.join("dist");
    std::fs::create_dir_all(web_dist.join("assets")).unwrap();
    std::fs::write(
        web_dist.join("index.html"),
        "<html><body>SPA-INDEX</body></html>",
    )
    .unwrap();
    std::fs::write(web_dist.join("assets").join("app.js"), "console.log('ok');").unwrap();

    let (port, _inner) =
        spawn_with(|p| Inner::new(config_path.clone(), cfg.clone(), p, Some(web_dist.clone())))
            .await;

    // health / CORS
    let h = get_json(port, "/api/health").await;
    assert_eq!(h["ok"], true);
    assert_eq!(h["version"], env!("CARGO_PKG_VERSION"));
    let raw = raw_http(
        port,
        "GET /api/health HTTP/1.1\r\nHost: 127.0.0.1\r\nOrigin: http://example.com\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert!(
        raw.to_ascii_lowercase()
            .contains("access-control-allow-origin"),
        "缺少 CORS 响应头：{raw}"
    );

    // local-ips：枚举本机地址（结构稳定，不依赖具体网卡）
    let ips = get_json(port, "/api/local-ips").await;
    assert!(ips["ips"].is_array(), "local-ips.ips 应为数组：{ips}");
    assert!(
        ips.get("recommended").is_some(),
        "local-ips 缺少 recommended 字段：{ips}"
    );
    for item in ips["ips"].as_array().unwrap() {
        assert!(
            item["address"].is_string(),
            "local-ips 项缺少 address：{item}"
        );
        assert!(
            matches!(item["family"].as_str(), Some("ipv4" | "ipv6")),
            "local-ips 项 family 非法：{item}"
        );
    }

    // status 初始状态
    let st = status_of(port).await;
    assert_eq!(st.state, RunState::Stopped);
    assert_eq!(st.profile, "web");
    assert_eq!(st.api_port, port);
    assert!(!st.upgrading);
    assert_eq!(st.upgrade.phase, "idle");
    let sv = get_json(port, "/api/status").await;
    for k in [
        "state",
        "pid",
        "url",
        "startedAt",
        "exitCode",
        "error",
        "version",
        "profile",
        "config",
        "upgrading",
        "upgrade",
        "apiPort",
    ] {
        assert!(sv.get(k).is_some(), "status 缺少字段 {k}");
    }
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
        assert!(sv["config"].get(k).is_some(), "config 缺少字段 {k}");
    }

    // config 校验失败 → 400 + 中文错误
    let mut bad = cfg.clone();
    bad.port = Some(70000);
    let resp = req(
        port,
        "PUT",
        "/api/config",
        Some(&serde_json::to_string(&bad).unwrap()),
    )
    .await;
    assert_eq!(resp.status, 400, "{}", resp.body);
    assert!(
        resp.body.contains("port") && resp.body.contains("65535"),
        "{}",
        resp.body
    );
    let mut bad = cfg.clone();
    bad.tls_cert = Some("c.pem".into());
    let resp = req(
        port,
        "PUT",
        "/api/config",
        Some(&serde_json::to_string(&bad).unwrap()),
    )
    .await;
    assert_eq!(resp.status, 400);
    let mut bad = cfg.clone();
    bad.public_url = Some("ftp://x".into());
    let resp = req(
        port,
        "PUT",
        "/api/config",
        Some(&serde_json::to_string(&bad).unwrap()),
    )
    .await;
    assert_eq!(resp.status, 400);
    let resp = req(port, "PUT", "/api/config", Some("{not json")).await;
    assert_eq!(resp.status, 400);
    assert!(!config_path.exists(), "校验失败不应写盘");

    // config 合法 PUT → 写盘、规范化 trustedHosts
    let mut good = cfg.clone();
    good.trusted_hosts = vec![
        " example.com ".into(),
        "".into(),
        "example.com".into(),
        "a.test".into(),
    ];
    good.host = Some("127.0.0.1".into());
    good.public_url = Some("http://localhost:8080".into());
    let body = serde_json::to_string(&good).unwrap();
    let resp = req(port, "PUT", "/api/config", Some(&body)).await;
    assert_eq!(resp.status, 200, "{}", resp.body);
    let saved: Config =
        serde_json::from_str(&std::fs::read_to_string(&config_path).unwrap()).unwrap();
    assert_eq!(saved.host.as_deref(), Some("127.0.0.1"));
    assert_eq!(
        saved.trusted_hosts,
        vec!["example.com".to_string(), "a.test".to_string()]
    );
    let got = get_json(port, "/api/config").await;
    assert_eq!(
        got["trustedHosts"],
        serde_json::json!(["example.com", "a.test"])
    );

    // command-preview
    let preview = get_json(port, "/api/command-preview").await;
    let program = preview["program"].as_str().unwrap();
    assert!(
        program.to_ascii_lowercase().contains("dsh"),
        "program={program}"
    );
    let args: Vec<String> = preview["args"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a.as_str().unwrap().to_string())
        .collect();
    assert_eq!(args[0], "--profile");
    assert_eq!(args[1], "web");
    assert!(args.contains(&"--host".to_string()));
    assert!(args.contains(&"--public-url".to_string()));
    let hs: Vec<&String> = args
        .windows(2)
        .filter(|w| w[0] == "--trusted-host")
        .map(|w| &w[1])
        .collect();
    assert_eq!(hs, vec![&"example.com".to_string(), &"a.test".to_string()]);
    assert!(args.contains(&"--no-open".to_string()));
    assert!(
        preview["commandLine"]
            .as_str()
            .unwrap()
            .contains("--profile")
    );
    // trusted-host 必须成对出现（--trusted-host h）
    for (i, a) in args.iter().enumerate() {
        if a == "--trusted-host" {
            assert!(args.get(i + 1).is_some());
        }
    }

    // 初始 logs
    let logs0 = get_json(port, "/api/logs").await;
    assert_eq!(logs0["lines"].as_array().unwrap().len(), 0);
    assert_eq!(logs0["nextSeq"], 0);
    assert_eq!(logs0["total"], 0);

    // open 无 URL → 409
    let resp = req(port, "POST", "/api/open", Some("{}")).await;
    assert_eq!(resp.status, 409, "{}", resp.body);
    assert!(resp.body.contains("error"));

    // SSE：连接立即收到 status 事件
    let mut sse = sse_connect(port).await;
    assert!(
        sse.read_until("event: status", Duration::from_secs(3))
            .await,
        "SSE 未收到初始 status：{}",
        sse.buf
    );
    assert!(sse.buf.contains("\"state\":\"stopped\""), "{}", sse.buf);

    // start → 200（Starting），并发再次 start → 409
    let resp = req(port, "POST", "/api/start", Some("{}")).await;
    assert_eq!(resp.status, 200, "{}", resp.body);
    let st0: Status = serde_json::from_str(&resp.body).unwrap();
    assert!(
        matches!(st0.state, RunState::Starting | RunState::Running),
        "{:?}",
        st0.state
    );
    let resp2 = req(port, "POST", "/api/start", Some("{}")).await;
    assert_eq!(resp2.status, 409, "{}", resp2.body);
    assert!(resp2.body.contains("error"));

    // 等待 running（URL 从带 ANSI 的输出中解析）
    let st = wait_status(
        port,
        |s| s.state == RunState::Running,
        Duration::from_secs(10),
    )
    .await;
    assert_eq!(st.url.as_deref(), Some(DSH_URL));
    assert!(st.pid.is_some());
    assert!(st.started_at.is_some());
    let pid1 = st.pid.unwrap();
    // SSE 收到状态变化（running 的 status 事件）
    assert!(
        sse.read_until("\"state\":\"running\"", Duration::from_secs(5))
            .await,
        "SSE 未收到 running：{}",
        sse.buf
    );

    // logs：包含 stdout 行与 system 行，ANSI 已清理
    let logs = get_json(port, "/api/logs").await;
    let lines = logs["lines"].as_array().unwrap();
    assert!(!lines.is_empty());
    let texts: Vec<String> = lines
        .iter()
        .map(|l| l["text"].as_str().unwrap().to_string())
        .collect();
    assert!(texts.iter().any(|t| t == "starting fake dsh"), "{texts:?}");
    assert!(
        texts
            .iter()
            .any(|t| t.contains("dsh web: http://127.0.0.1:45678/?token=abc")),
        "{texts:?}"
    );
    assert!(
        texts.iter().all(|t| !t.contains('\u{1b}')),
        "日志未去除 ANSI：{texts:?}"
    );
    assert!(texts.iter().any(|t| t.contains("dsh 已就绪")));
    let total = logs["total"].as_u64().unwrap() as usize;
    assert_eq!(total, lines.len());
    let seq_before_clear = last_seq(&logs);
    assert!(seq_before_clear > 0);
    let next_seq = logs["nextSeq"].as_u64().unwrap();
    assert_eq!(next_seq, lines.last().unwrap()["seq"].as_u64().unwrap());
    for l in lines {
        for k in ["seq", "ts", "stream", "text"] {
            assert!(l.get(k).is_some(), "LogLine 缺少 {k}");
        }
        let stream = l["stream"].as_str().unwrap();
        assert!(matches!(stream, "stdout" | "stderr" | "system" | "upgrade"));
        let ts = l["ts"].as_str().unwrap();
        assert!(ts.ends_with('Z') && ts.len() >= 20, "ts={ts}");
    }

    // logs 分页
    let page = get_json(port, &format!("/api/logs?after=0&limit=1")).await;
    assert_eq!(page["lines"].as_array().unwrap().len(), 1);
    assert_eq!(page["lines"][0]["seq"], 1);
    assert_eq!(page["nextSeq"], 1);
    let page2 = get_json(port, "/api/logs?after=1&limit=2").await;
    let seqs: Vec<u64> = page2["lines"]
        .as_array()
        .unwrap()
        .iter()
        .map(|l| l["seq"].as_u64().unwrap())
        .collect();
    assert_eq!(seqs, vec![2, 3]);
    // 非法参数 400
    let resp = req(port, "GET", "/api/logs?after=abc", None).await;
    assert_eq!(resp.status, 400);
    let resp = req(port, "GET", "/api/logs?limit=-1", None).await;
    assert_eq!(resp.status, 400);

    // restart → 新 pid
    let resp = req(port, "POST", "/api/restart", Some("{}")).await;
    assert_eq!(resp.status, 200, "{}", resp.body);
    let st = wait_status(
        port,
        |s| s.state == RunState::Running && s.pid != Some(pid1),
        Duration::from_secs(12),
    )
    .await;
    let pid2 = st.pid.unwrap();
    assert_ne!(pid1, pid2);
    assert_eq!(st.url.as_deref(), Some(DSH_URL));

    // logs/clear：total=0，之后序号继续递增（重启不丢 seq）
    let resp = req(port, "POST", "/api/logs/clear", Some("{}")).await;
    assert_eq!(resp.status, 200, "{}", resp.body);
    let cleared: serde_json::Value = serde_json::from_str(&resp.body).unwrap();
    assert_eq!(cleared["ok"], true);
    let logs_c = get_json(port, "/api/logs").await;
    assert_eq!(logs_c["total"], 0);
    assert!(logs_c["lines"].as_array().unwrap().is_empty());

    // stop → stopped
    let resp = req(port, "POST", "/api/stop", Some("{}")).await;
    assert_eq!(resp.status, 200, "{}", resp.body);
    let st = wait_status(
        port,
        |s| s.state == RunState::Stopped,
        Duration::from_secs(8),
    )
    .await;
    assert!(st.pid.is_none());
    assert!(st.url.is_none());
    // 幂等 stop
    let resp = req(port, "POST", "/api/stop", Some("{}")).await;
    assert_eq!(resp.status, 200);
    let st: Status = serde_json::from_str(&resp.body).unwrap();
    assert_eq!(st.state, RunState::Stopped);

    // 启动失败：假 dsh 退出码 7，stderr 输出
    std::fs::write(dir.join("dsh-fail.flag"), "1").unwrap();
    let resp = req(port, "POST", "/api/start", Some("{}")).await;
    assert_eq!(resp.status, 200);
    let st = wait_status(port, |s| s.state == RunState::Error, Duration::from_secs(8)).await;
    assert_eq!(st.exit_code, Some(7));
    let err = st.error.clone().unwrap_or_default();
    assert!(err.contains("退出码 7"), "error={err}");
    assert!(st.pid.is_none());
    let logs = get_json(port, "/api/logs").await;
    let lines = logs["lines"].as_array().unwrap();
    let first_seq = lines[0]["seq"].as_u64().unwrap();
    assert!(
        first_seq > seq_before_clear,
        "清空后序号应继续递增：{first_seq} <= {seq_before_clear}"
    );
    assert!(lines.iter().any(|l| l["stream"] == "stderr" && l["text"].as_str().unwrap().contains("boom-stderr")), "{lines:?}");
    std::fs::remove_file(dir.join("dsh-fail.flag")).unwrap();

    // 静态托管：文件、SPA fallback、防穿越
    let raw_home = raw_http(
        port,
        "GET / HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert!(raw_home.starts_with("HTTP/1.1 200"), "{raw_home}");
    assert!(raw_home.contains("SPA-INDEX"));
    let raw_js = raw_http(
        port,
        "GET /assets/app.js HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert!(
        raw_js.to_ascii_lowercase().contains("javascript"),
        "{raw_js}"
    );
    assert!(raw_js.contains("console.log"));
    let raw_spa = raw_http(
        port,
        "GET /deep/spa/route HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert!(raw_spa.starts_with("HTTP/1.1 200"));
    assert!(raw_spa.contains("SPA-INDEX"));
    let raw_trav = raw_http(
        port,
        "GET /..%2f..%2fCargo.toml HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert!(
        !raw_trav.contains("[package]"),
        "路径穿越泄漏文件：{raw_trav}"
    );
    let raw_api404 = raw_http(
        port,
        "GET /api/nope HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert!(raw_api404.starts_with("HTTP/1.1 404"), "{raw_api404}");
    assert!(raw_api404.contains("error"));
}

#[tokio::test]
async fn missing_external_web_dist_uses_embedded_frontend() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let path = PathBuf::from("unused.json");
    let (port, _inner) = spawn_with(|p| Inner::new(path, Config::default(), p, None)).await;
    let embedded_index = std::str::from_utf8(include_bytes!("../web/dist/index.html")).unwrap();
    for p in ["/", "/some/route", "/assets/not-found.js"] {
        let raw = raw_http(
            port,
            &format!("GET {p} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n"),
        )
        .await;
        assert!(raw.starts_with("HTTP/1.1 200"), "{p}: {raw}");
        assert!(
            raw.to_ascii_lowercase().contains("content-type: text/html"),
            "{p}: {raw}"
        );
        assert!(
            raw.ends_with(embedded_index),
            "{p}: 未返回内嵌 index.html\n{raw}"
        );
        assert!(!raw.contains("前端资源未找到"), "{p}: {raw}");
    }
    // 内嵌非入口静态资源也可直接访问
    let raw = raw_http(
        port,
        "GET /icons.svg HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert!(raw.starts_with("HTTP/1.1 200"), "{raw}");
    assert!(
        raw.to_ascii_lowercase()
            .contains("content-type: image/svg+xml"),
        "{raw}"
    );
    // 路径穿越仍被拒绝
    let raw = raw_http(
        port,
        "GET /..%2f..%2fCargo.toml HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert!(raw.starts_with("HTTP/1.1 404"), "{raw}");
    assert!(!raw.contains("[package]"), "{raw}");
    // 静态资源走内嵌后 api 路由仍正常
    let raw = raw_http(
        port,
        "GET /api/health HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert!(raw.contains("\"ok\":true"), "{raw}");
}

#[tokio::test]
async fn upgrade_flow_versions_conflict_failure_restart_sse() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (dir, dsh) = new_case("upgrade");
    let cfg = base_config(&dir, &dsh);
    let config_path = dir.join("config.json");
    let (port, _inner) = spawn_with(|p| Inner::new(config_path, cfg.clone(), p, None)).await;

    // 启动 dsh 到 running
    let resp = req(port, "POST", "/api/start", Some("{}")).await;
    assert_eq!(resp.status, 200);
    let st = wait_status(
        port,
        |s| s.state == RunState::Running,
        Duration::from_secs(10),
    )
    .await;
    let pid1 = st.pid.unwrap();

    // versions（npm view 由假 npm.cmd 返回）
    let v = get_json(port, "/api/versions").await;
    assert!(v.get("error").is_none() || v["error"].is_null(), "{v}");
    assert_eq!(v["tags"]["latest"], "0.2.0");
    assert_eq!(v["tags"]["beta"], "0.2.0-beta.1");
    let versions: Vec<String> = v["versions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|x| x.as_str().unwrap().to_string())
        .collect();
    assert!(versions.contains(&"0.2.0".to_string()));
    // 再次查询（缓存）与 refresh=1
    let v2 = get_json(port, "/api/versions").await;
    assert_eq!(v2["versions"], v["versions"]);
    let v3 = get_json(port, "/api/versions?refresh=1").await;
    assert_eq!(v3["versions"], v["versions"]);

    // 升级请求校验
    let resp = req(port, "POST", "/api/upgrade", Some("{}")).await;
    assert_eq!(resp.status, 400);
    let resp = req(
        port,
        "POST",
        "/api/upgrade",
        Some("{\"version\":\"; rm -rf\"}"),
    )
    .await;
    assert_eq!(resp.status, 400);
    assert!(resp.body.contains("error"));

    // 慢 npm + SSE + 并发 409
    std::fs::write(npm_dir().join("npm-slow.flag"), "1").unwrap();
    let mut sse = sse_connect(port).await;
    assert!(
        sse.read_until("event: status", Duration::from_secs(3))
            .await
    );
    let resp = req(
        port,
        "POST",
        "/api/upgrade",
        Some("{\"version\":\"0.2.0\"}"),
    )
    .await;
    assert_eq!(resp.status, 202, "{}", resp.body);
    let accepted: serde_json::Value = serde_json::from_str(&resp.body).unwrap();
    assert_eq!(accepted["accepted"], true);
    let resp = req(
        port,
        "POST",
        "/api/upgrade",
        Some("{\"version\":\"0.2.0\",\"restart\":true}"),
    )
    .await;
    assert_eq!(resp.status, 409, "{}", resp.body);
    assert!(resp.body.contains("error"));
    let ups: serde_json::Value = get_json(port, "/api/upgrade/status").await;
    assert_eq!(ups["running"], true);
    assert_eq!(ups["phase"], "running");
    assert_eq!(ups["target"], "0.2.0");
    let st = status_of(port).await;
    assert!(st.upgrading);

    // 等待升级完成（含重启 dsh）
    let deadline = tokio::time::Instant::now() + Duration::from_secs(25);
    let final_up: serde_json::Value;
    loop {
        let u: serde_json::Value = get_json(port, "/api/upgrade/status").await;
        if u["running"] == false && u["phase"] == "done" {
            final_up = u;
            break;
        }
        if tokio::time::Instant::now() >= deadline {
            panic!("升级超时：{u}");
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(final_up["target"], "0.2.0");
    assert!(
        final_up["message"].as_str().unwrap().contains("升级成功"),
        "{final_up}"
    );
    assert!(final_up["finishedAt"].as_str().unwrap().ends_with('Z'));
    std::fs::remove_file(npm_dir().join("npm-slow.flag")).unwrap();

    // SSE 收到 upgrade 事件与 stream=upgrade 的 log 事件
    assert!(
        sse.read_until("\"stream\":\"upgrade\"", Duration::from_secs(5))
            .await,
        "SSE 缺少 upgrade 日志：{}",
        sse.buf
    );
    assert!(
        sse.read_until("\"stream\":\"upgrade\"", Duration::from_millis(10))
            .await
            || sse.buf.contains("\"stream\":\"upgrade\"")
    );
    assert!(
        sse.read_until("\"phase\":\"done\"", Duration::from_secs(10))
            .await,
        "SSE 缺少 upgrade 完成事件：{}",
        sse.buf
    );
    assert!(
        sse.buf.contains("event: upgrade"),
        "SSE 缺少 upgrade 事件：{}",
        sse.buf
    );

    // 日志包含 stream=upgrade 行
    let logs = get_json(port, "/api/logs").await;
    let lines = logs["lines"].as_array().unwrap();
    let up_lines: Vec<&str> = lines
        .iter()
        .filter(|l| l["stream"] == "upgrade")
        .map(|l| l["text"].as_str().unwrap())
        .collect();
    assert!(
        up_lines.iter().any(|t| t.contains("installing -g")),
        "{up_lines:?}"
    );
    assert!(
        up_lines.iter().any(|t| t.contains("added 1 package in 2s")),
        "{up_lines:?}"
    );
    assert!(
        up_lines.iter().any(|t| t.contains("npm warn fake warning")),
        "{up_lines:?}"
    );

    // 升级后已重启 dsh：新 pid、running，版本刷新为 0.1.0
    let st = wait_status(
        port,
        |s| s.state == RunState::Running && s.pid != Some(pid1),
        Duration::from_secs(15),
    )
    .await;
    assert_ne!(st.pid, Some(pid1));
    assert_eq!(
        st.version.as_deref(),
        Some("0.1.0"),
        "version={:?}",
        st.version
    );
    let st = status_of(port).await;
    assert!(!st.upgrading);
    assert!(!st.upgrade.running);

    // 升级失败：npm 退出码 1 → 中文错误 message；之后可再次升级
    std::fs::write(npm_dir().join("npm-fail.flag"), "1").unwrap();
    let resp = req(
        port,
        "POST",
        "/api/upgrade",
        Some("{\"version\":\"9.9.9\",\"restart\":false}"),
    )
    .await;
    assert_eq!(resp.status, 202, "{}", resp.body);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    let failed: serde_json::Value;
    loop {
        let u: serde_json::Value = get_json(port, "/api/upgrade/status").await;
        if u["running"] == false && u["phase"] == "error" {
            failed = u;
            break;
        }
        if tokio::time::Instant::now() >= deadline {
            panic!("等待升级失败超时：{u}");
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(failed["target"], "9.9.9");
    let msg = failed["message"].as_str().unwrap();
    assert!(
        msg.contains("升级失败") && msg.contains("退出码 1"),
        "message={msg}"
    );
    assert!(msg.contains("E404"), "message={msg}");
    std::fs::remove_file(npm_dir().join("npm-fail.flag")).unwrap();
    let st = status_of(port).await;
    assert!(!st.upgrading);
    assert!(st.pid.is_some(), "restart=false 不应重启/停止运行中的 dsh");

    // 失败后再次升级成功（restart=false，不重启）
    let resp = req(
        port,
        "POST",
        "/api/upgrade",
        Some("{\"version\":\"0.2.0-beta.1\",\"restart\":false}"),
    )
    .await;
    assert_eq!(resp.status, 202);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    loop {
        let u: serde_json::Value = get_json(port, "/api/upgrade/status").await;
        if u["running"] == false && u["phase"] == "done" && u["target"] == "0.2.0-beta.1" {
            break;
        }
        if tokio::time::Instant::now() >= deadline {
            panic!("等待再次升级超时：{u}");
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    // 清理
    let resp = req(port, "POST", "/api/stop", Some("{}")).await;
    assert_eq!(resp.status, 200);
    let _ = wait_status(
        port,
        |s| s.state == RunState::Stopped,
        Duration::from_secs(8),
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn upgrade_stops_starting_dsh_before_npm_then_restarts_and_restores_on_failure() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (dir, dsh) = new_case("upgrade-lock");
    std::fs::write(dir.join("lock-mode.flag"), "1").unwrap();
    let cfg = base_config(&dir, &dsh);
    let config_path = dir.join("config.json");
    let (port, _inner) = spawn_with(|p| Inner::new(config_path, cfg.clone(), p, None)).await;

    let lock_flag = npm_dir().join("npm-lock-check.flag");
    let lock_pid_ptr = npm_dir().join("npm-lock-pid.txt");
    let fail_flag = npm_dir().join("npm-fail.flag");
    let _cleanup = CleanupFiles(vec![
        lock_flag.clone(),
        lock_pid_ptr.clone(),
        fail_flag.clone(),
    ]);
    let _ = std::fs::remove_file(&fail_flag);
    let lock_pid = dir.join("lock.pid");
    std::fs::write(&lock_pid_ptr, lock_pid.to_string_lossy().as_bytes()).unwrap();
    std::fs::write(&lock_flag, "1").unwrap();

    // 初始 dsh 仍在 Starting；运行中/启动中的真实 dsh 会占用包内原生文件，旧实现让 npm 直接撞上 EBUSY。
    let resp = req(port, "POST", "/api/start", Some("{}")).await;
    assert_eq!(resp.status, 200, "{}", resp.body);
    let st = wait_status(
        port,
        |s| s.state == RunState::Starting && s.pid.is_some(),
        Duration::from_secs(5),
    )
    .await;
    let pid1 = st.pid.unwrap();
    let mut node_pid1 = 0u32;
    for _ in 0..80 {
        if let Ok(text) = std::fs::read_to_string(&lock_pid) {
            if let Ok(pid) = text.trim().parse::<u32>() {
                node_pid1 = pid;
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_ne!(node_pid1, 0, "fake lock dsh 应写出自身 PID");

    let resp = req(
        port,
        "POST",
        "/api/upgrade",
        Some("{\"version\":\"0.2.0\",\"restart\":true}"),
    )
    .await;
    assert_eq!(resp.status, 202, "{}", resp.body);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(25);
    let final_up: serde_json::Value;
    loop {
        let u: serde_json::Value = get_json(port, "/api/upgrade/status").await;
        if u["running"] == false && (u["phase"] == "done" || u["phase"] == "error") {
            final_up = u;
            break;
        }
        if tokio::time::Instant::now() >= deadline {
            panic!("升级超时：{u}");
        }
        tokio::time::sleep(Duration::from_millis(80)).await;
    }
    assert_eq!(
        final_up["phase"], "done",
        "启动中的 dsh 必须先被停止，否则 npm 会因文件被占用而 EBUSY：{final_up}"
    );
    assert!(
        final_up["message"].as_str().unwrap().contains("升级成功"),
        "{final_up}"
    );

    // 成功后自动启动新进程；假 npm 已确认旧 dsh 在安装前已退出。
    let st2 = wait_status(
        port,
        |s| s.state == RunState::Running && s.pid != Some(pid1),
        Duration::from_secs(15),
    )
    .await;
    let pid2 = st2.pid.unwrap();
    let node_pid2: u32 = std::fs::read_to_string(&lock_pid)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert_ne!(node_pid2, node_pid1, "升级成功后应启动新的 dsh 进程");
    assert_eq!(
        st2.version.as_deref(),
        Some("0.1.0"),
        "成功升级后应刷新版本"
    );

    // 安装失败也必须恢复原先运行中的 dsh，不能把它留在停止状态。
    std::fs::write(&fail_flag, "1").unwrap();
    let resp = req(
        port,
        "POST",
        "/api/upgrade",
        Some("{\"version\":\"0.2.0-beta.1\",\"restart\":true}"),
    )
    .await;
    assert_eq!(resp.status, 202, "{}", resp.body);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    let failed: serde_json::Value;
    loop {
        let u: serde_json::Value = get_json(port, "/api/upgrade/status").await;
        if u["running"] == false && (u["phase"] == "error" || u["phase"] == "done") {
            failed = u;
            break;
        }
        if tokio::time::Instant::now() >= deadline {
            panic!("等待升级失败超时：{u}");
        }
        tokio::time::sleep(Duration::from_millis(80)).await;
    }
    assert_eq!(failed["phase"], "error", "{failed}");
    let msg = failed["message"].as_str().unwrap();
    assert!(
        msg.contains("升级失败") && msg.contains("E404"),
        "message={msg}"
    );
    let st3 = wait_status(
        port,
        |s| s.state == RunState::Running && s.pid != Some(pid2),
        Duration::from_secs(15),
    )
    .await;
    assert_ne!(st3.pid.unwrap(), pid2, "升级失败后应自动恢复运行原版本 dsh");
    assert_eq!(
        st3.version.as_deref(),
        Some("0.1.0"),
        "失败恢复后版本不应变化"
    );
    let logs = get_json(port, "/api/logs").await;
    let lines = logs["lines"].as_array().unwrap();
    assert!(
        lines.iter().any(|l| l["stream"] == "system"
            && l["text"].as_str().unwrap().contains("升级前")
            && l["text"].as_str().unwrap().contains("停止 dsh")),
        "日志应说明升级前停止 dsh"
    );
    assert!(
        lines.iter().any(|l| l["stream"] == "system"
            && l["text"].as_str().unwrap().contains("恢复")
            && l["text"].as_str().unwrap().contains("dsh")),
        "失败日志应说明恢复运行 dsh"
    );

    let resp = req(port, "POST", "/api/stop", Some("{}")).await;
    assert_eq!(resp.status, 200);
    let _ = wait_status(
        port,
        |s| s.state == RunState::Stopped,
        Duration::from_secs(8),
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn upgrade_install_blocks_new_dsh_start_until_finished() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (dir, dsh) = new_case("upgrade-start-guard");
    let cfg = base_config(&dir, &dsh);
    let config_path = dir.join("config.json");
    let (port, _inner) = spawn_with(|p| Inner::new(config_path, cfg.clone(), p, None)).await;
    let slow_flag = npm_dir().join("npm-slow.flag");
    let _cleanup = CleanupFiles(vec![slow_flag.clone()]);
    std::fs::write(&slow_flag, "1").unwrap();

    let resp = req(port, "POST", "/api/start", Some("{}")).await;
    assert_eq!(resp.status, 200, "{}", resp.body);
    let st = wait_status(
        port,
        |s| s.state == RunState::Running,
        Duration::from_secs(10),
    )
    .await;
    let pid1 = st.pid.unwrap();

    let resp = req(
        port,
        "POST",
        "/api/upgrade",
        Some("{\"version\":\"0.2.0\",\"restart\":true}"),
    )
    .await;
    assert_eq!(resp.status, 202, "{}", resp.body);
    // npm-slow 约 2 秒；旧实现从未停 dsh，等待 Stopped 会超时。新实现先停 dsh，安装期间保持停止。
    let stopped = wait_status(
        port,
        |s| s.state == RunState::Stopped,
        Duration::from_millis(1600),
    )
    .await;
    assert!(stopped.pid.is_none());
    let resp = req(port, "POST", "/api/start", Some("{}")).await;
    assert_eq!(
        resp.status, 409,
        "升级安装期间不能再启动 dsh：{}",
        resp.body
    );
    assert!(
        resp.body.contains("升级"),
        "错误应说明升级进行中，避免与 npm 文件写入冲突：{}",
        resp.body
    );
    let during = status_of(port).await;
    assert_eq!(
        during.state,
        RunState::Stopped,
        "被拒绝的启动不能改变状态：{:?}",
        during.state
    );

    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    loop {
        let u: serde_json::Value = get_json(port, "/api/upgrade/status").await;
        if u["running"] == false && (u["phase"] == "done" || u["phase"] == "error") {
            assert_eq!(u["phase"], "done", "升级应成功：{u}");
            break;
        }
        if tokio::time::Instant::now() >= deadline {
            panic!("升级超时：{u}");
        }
        tokio::time::sleep(Duration::from_millis(80)).await;
    }
    let _ = wait_status(
        port,
        |s| s.state == RunState::Running && s.pid != Some(pid1),
        Duration::from_secs(15),
    )
    .await;
    let resp = req(port, "POST", "/api/stop", Some("{}")).await;
    assert_eq!(resp.status, 200);
    let _ = wait_status(
        port,
        |s| s.state == RunState::Stopped,
        Duration::from_secs(8),
    )
    .await;
}

fn run_cli(args: &[&str], config: &Path) -> std::process::Output {
    let exe = env!("CARGO_BIN_EXE_dsh-web-launcher");
    let mut cmd = std::process::Command::new(exe);
    cmd.args(args);
    cmd.arg("--config").arg(config);
    cmd.env_remove("DSH_LAUNCHER_API_PORT");
    cmd.output().expect("运行 CLI 失败")
}

async fn run_cli_async(args: &[&str], config: &Path) -> std::process::Output {
    let exe = env!("CARGO_BIN_EXE_dsh-web-launcher");
    let mut cmd = tokio::process::Command::new(exe);
    cmd.args(args);
    cmd.arg("--config").arg(config);
    cmd.env_remove("DSH_LAUNCHER_API_PORT");
    cmd.kill_on_drop(true);
    cmd.output().await.expect("运行 CLI 失败")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cli_commands_against_running_api_and_local_config() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let _ = test_root();
    let (dir, dsh) = new_case("cli");
    let cfg = base_config(&dir, &dsh);
    let config_path = dir.join("config.json");
    config::save_config(&config_path, &cfg).unwrap();
    let (port, _inner) =
        spawn_with(|p| Inner::new(config_path.clone(), cfg.clone(), p, None)).await;
    let port_s = port.to_string();

    // --version / --help
    let out = run_cli(&["--version"], &config_path);
    assert!(out.status.success());
    assert!(
        String::from_utf8_lossy(&out.stdout)
            .contains(concat!("dsh-web-launcher ", env!("CARGO_PKG_VERSION")))
    );
    let out = run_cli(&["--help"], &config_path);
    assert!(out.status.success());
    let help = String::from_utf8_lossy(&out.stdout);
    assert!(help.contains("serve") && help.contains("upgrade") && help.contains("config"));

    // 未运行 API 时 status → not running，退出码 0
    let probe = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let dead_port = probe.local_addr().unwrap().port();
    drop(probe);
    let dead_s = dead_port.to_string();
    let out = run_cli(&["status", "--api-port", &dead_s], &config_path);
    assert!(
        out.status.success(),
        "status={:?} err={}",
        out.status,
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(String::from_utf8_lossy(&out.stdout).contains("not running"));

    // status 运行中（server stopped，但 API 可达）
    let out = run_cli(&["status", "--api-port", &port_s], &config_path);
    assert!(out.status.success());
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("state: stopped"),
        "stdout={:?} stderr={:?}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    // start 通过 CLI（等待至 running），再 start 冲突 → 退出码 1
    let out = run_cli_async(&["start", "--api-port", &port_s], &config_path).await;
    let so = String::from_utf8_lossy(&out.stdout).to_string();
    let se = String::from_utf8_lossy(&out.stderr).to_string();
    assert!(out.status.success(), "stdout={so} stderr={se}");
    assert!(so.contains("state: running"), "stdout={so}");
    assert!(
        so.contains("http://127.0.0.1:45678/?token=abc"),
        "stdout={so}"
    );
    let out = run_cli_async(&["start", "--api-port", &port_s], &config_path).await;
    assert!(!out.status.success());
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("409"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );

    // logs --lines 3 / logs -f
    let out = run_cli(
        &["logs", "--lines", "3", "--api-port", &port_s],
        &config_path,
    );
    assert!(out.status.success());
    let lo = String::from_utf8_lossy(&out.stdout);
    assert_eq!(lo.lines().count(), 3, "logs 输出：{lo}");
    assert!(lo.contains("[stdout]") || lo.contains("[system]"), "{lo}");

    {
        let exe = env!("CARGO_BIN_EXE_dsh-web-launcher");
        let mut cmd = tokio::process::Command::new(exe);
        cmd.args(["logs", "-f", "--lines", "100", "--api-port", &port_s]);
        cmd.arg("--config").arg(&config_path);
        cmd.stdout(std::process::Stdio::piped());
        cmd.stderr(std::process::Stdio::piped());
        cmd.kill_on_drop(true);
        let mut child = cmd.spawn().unwrap();
        tokio::time::sleep(Duration::from_millis(900)).await;
        // 跟随期间新增日志应被输出
        let resp = req(port, "POST", "/api/start", Some("{}")).await;
        let _ = resp;
        tokio::time::sleep(Duration::from_millis(1200)).await;
        let _ = child.kill().await;
        let out = child.wait_with_output().await.unwrap();
        let lo = String::from_utf8_lossy(&out.stdout);
        assert!(
            lo.contains("dsh web:") || lo.contains("starting fake dsh"),
            "logs -f 输出：{lo}"
        );
    }
    // 让 dsh 进入 running
    let _ = wait_status(
        port,
        |s| s.state == RunState::Running || s.state == RunState::Error,
        Duration::from_secs(10),
    )
    .await;

    // versions
    let out = run_cli(&["versions", "--api-port", &port_s], &config_path);
    assert!(
        out.status.success(),
        "err={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let vo = String::from_utf8_lossy(&out.stdout);
    assert!(vo.contains("0.2.0") && vo.contains("latest"), "{vo}");

    // config path / get / set（API 可达 → PUT /api/config 写盘）
    let out = run_cli(&["config", "path"], &config_path);
    assert!(out.status.success());
    assert!(
        String::from_utf8_lossy(&out.stdout)
            .trim()
            .ends_with("config.json")
    );
    let out = run_cli(&["config", "get", "windowMode"], &config_path);
    assert!(out.status.success());
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "app");
    let out = run_cli(
        &[
            "config",
            "set",
            "windowMode",
            "browser",
            "--api-port",
            &port_s,
        ],
        &config_path,
    );
    assert!(
        out.status.success(),
        "err={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let got = get_json(port, "/api/config").await;
    assert_eq!(got["windowMode"], "browser");
    let saved: Config =
        serde_json::from_str(&std::fs::read_to_string(&config_path).unwrap()).unwrap();
    assert_eq!(saved.window_mode, "browser");
    // 无效配置 → 退出码非 0，不写盘
    let out = run_cli(
        &["config", "set", "port", "70000", "--api-port", &port_s],
        &config_path,
    );
    assert!(!out.status.success());
    let saved: Config =
        serde_json::from_str(&std::fs::read_to_string(&config_path).unwrap()).unwrap();
    assert_eq!(saved.port, None);

    // 离线 config set（API 不可达 → 本地写盘）
    let out = run_cli(
        &["config", "set", "autoStart", "true", "--api-port", &dead_s],
        &config_path,
    );
    assert!(
        out.status.success(),
        "err={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let saved: Config =
        serde_json::from_str(&std::fs::read_to_string(&config_path).unwrap()).unwrap();
    assert!(saved.auto_start);

    // upgrade CLI：--no-restart，轮询到 done，退出码 0
    let out = run_cli_async(
        &["upgrade", "0.2.0", "--no-restart", "--api-port", &port_s],
        &config_path,
    )
    .await;
    let so = String::from_utf8_lossy(&out.stdout).to_string();
    let se = String::from_utf8_lossy(&out.stderr).to_string();
    assert!(out.status.success(), "stdout={so} stderr={se}");
    assert!(so.contains("升级成功"), "stdout={so}");
    // 升级失败 → 退出码 1
    std::fs::write(npm_dir().join("npm-fail.flag"), "1").unwrap();
    let out = run_cli_async(
        &["upgrade", "8.8.8", "--no-restart", "--api-port", &port_s],
        &config_path,
    )
    .await;
    assert!(!out.status.success());
    let so = String::from_utf8_lossy(&out.stdout).to_string();
    let se = String::from_utf8_lossy(&out.stderr).to_string();
    assert!(
        so.contains("升级失败") || se.contains("升级失败"),
        "stdout={so} stderr={se}"
    );
    std::fs::remove_file(npm_dir().join("npm-fail.flag")).unwrap();

    // role=open：无 URL 场景这里 dsh 在跑，所以只验证 HTTP 409 场景由 api 测试覆盖；
    // stop CLI
    let out = run_cli_async(&["stop", "--api-port", &port_s], &config_path).await;
    assert!(
        out.status.success(),
        "err={}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(String::from_utf8_lossy(&out.stdout).contains("state: stopped"));
    // restart CLI（从 stopped 启动）
    let out = run_cli_async(&["restart", "--api-port", &port_s], &config_path).await;
    assert!(
        out.status.success(),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(String::from_utf8_lossy(&out.stdout).contains("state: running"));
    let _ = run_cli_async(&["stop", "--api-port", &port_s], &config_path).await;

    // serve：端口已有本程序实例 + --no-window → 打印提示并以 0 退出
    let out = run_cli_async(
        &["serve", "--api-port", &port_s, "--no-window"],
        &config_path,
    )
    .await;
    assert!(
        out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(String::from_utf8_lossy(&out.stdout).contains("检测到启动器已在运行"));
}

// ==================== 第三方插件管理集成测试（黑盒 HTTP） ====================
// 隔离：DSH_LAUNCHER_DSH_HOME 指向每个用例自己的 dsh-home；DSH_LAUNCHER_PNPM 指向用例内假 pnpm.cmd。
// fake dsh 的 plugin 子命令由 new_case 写入的 fake-dsh-plugin.cjs 模拟（remove / add）。
// 所有测试沿用 SERIAL 串行锁，退出（含 panic unwind）时由 EnvRestore 恢复环境变量。

const SAMPLE_MANIFEST: &str = r#"{
  "name": "dsh-profile-web",
  "version": "1.0.0",
  "private": true,
  "description": "保留字段-示例清单",
  "dependencies": {
    "@deepseek-ai/dsh-official": "^1.0.0",
    "dsh-alpha": "^1.2.3",
    "dsh-beta": "latest",
    "dsh-local": "file:../dsh-local-1.0.0.tgz",
    "dsh-link": "link:../dsh-link",
    "dsh-git": "github:chensir5173/dsh-git",
    "dsh-url": "https://example.com/dsh-url-1.0.0.tgz"
  },
  "bundles": ["dsh-legacy-bundle", "dsh-beta"],
  "dsh": {
    "profile": {
      "bundles": ["dsh-alpha", "@deepseek-ai/dsh-official", "dsh-bundle-only"],
      "extra": "keep-me"
    },
    "other": 42
  },
  "customField": {"a": [1, 2, 3]}
}
"#;

const REMOVE_MANIFEST: &str = r#"{
  "name": "dsh-profile-web",
  "version": "1.0.0",
  "private": true,
  "description": "删除测试保留字段",
  "dependencies": {
    "@deepseek-ai/dsh-official": "^1.0.0",
    "dsh-alpha": "^1.2.3",
    "dsh-local": "file:../dsh-local-1.0.0.tgz",
    "dsh-keep": "~2.0.0"
  },
  "dsh": {
    "profile": {
      "bundles": ["dsh-alpha", "dsh-local", "@deepseek-ai/dsh-official", "dsh-keep", "dsh-manual-only"],
      "extra": "keep-me"
    }
  }
}
"#;

const UPGRADE_MANIFEST: &str = r#"{
  "name": "dsh-profile-web",
  "version": "1.0.0",
  "private": true,
  "description": "升级测试保留字段",
  "dependencies": {
    "@deepseek-ai/dsh-official": "^1.0.0",
    "dsh-alpha": "^1.2.3",
    "dsh-beta": "latest",
    "dsh-local": "file:../dsh-local-1.0.0.tgz"
  },
  "dsh": {
    "profile": {
      "bundles": ["dsh-alpha", "@deepseek-ai/dsh-official", "dsh-manual-only"],
      "extra": "upgrade-keep"
    }
  }
}
"#;

/// 记录并临时覆盖环境变量；Drop 时逐个恢复（None = 原本不存在则移除）。
struct EnvRestore {
    saved: Vec<(&'static str, Option<std::ffi::OsString>)>,
}

impl EnvRestore {
    fn set(pairs: &[(&'static str, String)]) -> Self {
        let mut saved = Vec::new();
        for (key, value) in pairs {
            saved.push((*key, std::env::var_os(key)));
            unsafe {
                std::env::set_var(key, value.as_str());
            }
        }
        Self { saved }
    }
}

impl Drop for EnvRestore {
    fn drop(&mut self) {
        for (key, old) in self.saved.drain(..) {
            unsafe {
                match old {
                    Some(v) => std::env::set_var(key, v),
                    None => std::env::remove_var(key),
                }
            }
        }
    }
}

fn fake_pnpm_cmd() -> String {
    [
        "@echo off",
        "setlocal",
        ">>\"%~dp0pnpm-calls.txt\" echo [%CD%] %*",
        "if exist \"%~dp0pnpm-fail.flag\" (",
        "  echo pnpm error code E404 fake 1>&2",
        "  exit /b 1",
        ")",
        "echo {\"versions\":[\"1.2.3\",\"1.0.0\",\"1.4.0\",\"1.3.0\"],\"dist-tags\":{\"latest\":\"1.4.0\",\"beta\":\"1.3.0\"}}",
        "exit /b 0",
    ]
    .join("\r\n")
        + "\r\n"
}

/// 为用例写入假 pnpm.cmd 并设置 DSH_LAUNCHER_DSH_HOME / DSH_LAUNCHER_PNPM，返回 (Drop guard, home, pnpm 路径)。
fn enter_plugin_sandbox(dir: &Path) -> (EnvRestore, PathBuf, PathBuf) {
    let home = dir.join("dsh-home");
    let pnpm_dir = dir.join("pnpm-bin");
    std::fs::create_dir_all(&pnpm_dir).unwrap();
    let pnpm = pnpm_dir.join("pnpm.cmd");
    std::fs::write(&pnpm, fake_pnpm_cmd()).unwrap();
    let env = EnvRestore::set(&[
        ("DSH_LAUNCHER_DSH_HOME", home.to_string_lossy().into_owned()),
        ("DSH_LAUNCHER_PNPM", pnpm.to_string_lossy().into_owned()),
    ]);
    (env, home, pnpm)
}

fn profile_dir(home: &Path, profile: &str) -> PathBuf {
    home.join("profiles").join(profile)
}

fn write_text(path: &Path, text: &str) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(path, text).unwrap();
}

fn write_profile_manifest(dir: &Path, text: &str) -> PathBuf {
    std::fs::create_dir_all(dir).unwrap();
    let path = dir.join("package.json");
    std::fs::write(&path, text).unwrap();
    path
}

fn write_installed_version(dir: &Path, name: &str, version: &str) {
    let pkg_dir = dir.join("node_modules").join(name);
    std::fs::create_dir_all(&pkg_dir).unwrap();
    std::fs::write(
        pkg_dir.join("package.json"),
        format!("{{\"name\":\"{}\",\"version\":\"{}\"}}\n", name, version),
    )
    .unwrap();
}

fn read_json(path: &Path) -> serde_json::Value {
    let text = std::fs::read_to_string(path)
        .unwrap_or_else(|e| panic!("读取 {} 失败：{e}", path.display()));
    serde_json::from_str(&text)
        .unwrap_or_else(|e| panic!("解析 {} 失败：{e}；text={text}", path.display()))
}

fn pretty_manifest(value: &serde_json::Value) -> String {
    serde_json::to_string_pretty(value).unwrap() + "\n"
}

fn read_calls(path: &Path) -> Vec<String> {
    match std::fs::read_to_string(path) {
        Ok(text) => text
            .lines()
            .map(|l| l.trim().trim_start_matches('\u{feff}').to_string())
            .filter(|l| !l.is_empty())
            .collect(),
        Err(_) => Vec::new(),
    }
}

fn plugin_names(resp_plugins: &serde_json::Value) -> Vec<String> {
    resp_plugins
        .as_array()
        .unwrap_or_else(|| panic!("plugins 应为数组：{resp_plugins}"))
        .iter()
        .map(|p| p["name"].as_str().unwrap_or("").to_string())
        .collect()
}

fn find_plugin<'a>(resp_plugins: &'a serde_json::Value, name: &str) -> &'a serde_json::Value {
    resp_plugins
        .as_array()
        .unwrap_or_else(|| panic!("plugins 应为数组：{resp_plugins}"))
        .iter()
        .find(|p| p["name"].as_str() == Some(name))
        .unwrap_or_else(|| panic!("plugins 中未找到 {name}：{resp_plugins}"))
}

fn plugin_enabled(resp: &serde_json::Value, name: &str) -> bool {
    find_plugin(&resp["plugins"], name)["enabled"]
        .as_bool()
        .unwrap_or_else(|| panic!("{name} 缺少 enabled：{resp}"))
}

fn installed_version(dir: &Path, name: &str) -> String {
    let pkg = read_json(&dir.join("node_modules").join(name).join("package.json"));
    pkg["version"].as_str().unwrap_or("").to_string()
}

async fn post_raw(port: u16, path: &str, body: &str) -> (u16, serde_json::Value) {
    let resp = req(port, "POST", path, Some(body)).await;
    let value: serde_json::Value = serde_json::from_str(&resp.body).unwrap_or_else(|e| {
        panic!(
            "POST {path} 返回非 JSON（status {}）：{e}；body={}",
            resp.status, resp.body
        )
    });
    (resp.status, value)
}

async fn post_json_ok(port: u16, path: &str, body: &str) -> serde_json::Value {
    let (status, value) = post_raw(port, path, body).await;
    assert_eq!(status, 200, "POST {path} body={body} 应成功：{value}");
    value
}

async fn origin_post(port: u16, path: &str, origin: &str, body: &str) -> HttpResponse {
    let raw_req = format!(
        "POST {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nOrigin: {origin}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let raw = raw_http(port, &raw_req).await;
    http_client::parse_http_response(raw.as_bytes())
        .unwrap_or_else(|e| panic!("解析 HTTP 响应失败：{e}；raw={raw}"))
}

async fn origin_get(port: u16, path: &str, origin: &str) -> HttpResponse {
    let raw_req = format!(
        "GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nOrigin: {origin}\r\nConnection: close\r\n\r\n"
    );
    let raw = raw_http(port, &raw_req).await;
    http_client::parse_http_response(raw.as_bytes())
        .unwrap_or_else(|e| panic!("解析 HTTP 响应失败：{e}；raw={raw}"))
}

#[tokio::test]
async fn plugins_list_classifies_sources_excludes_official_and_reports_manifest_errors() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (dir, dsh) = new_case("plugins-list");
    let (_env, home, _pnpm) = enter_plugin_sandbox(&dir);
    let pdir = profile_dir(&home, "web");
    let cfg = base_config(&dir, &dsh);
    let config_path = dir.join("config.json");
    let (port, _inner) =
        spawn_with(|p| Inner::new(config_path.clone(), cfg.clone(), p, None)).await;

    // 1) 清单缺失：GET 仍 200，plugins 空数组，error 说明原因
    let v = get_json(port, "/api/plugins").await;
    assert_eq!(v["profile"], "web");
    assert_eq!(
        v["plugins"],
        serde_json::json!([]),
        "缺失清单应返回空 plugins：{v}"
    );
    assert_eq!(PathBuf::from(v["profileDir"].as_str().unwrap()), pdir);
    let err = v["error"]
        .as_str()
        .unwrap_or_else(|| panic!("缺失清单应带 error：{v}"));
    assert!(err.contains("未找到 profile 清单"), "err={err}");

    // 2) JSON 损坏：仍 200 + error
    write_profile_manifest(&pdir, "{ this is not json");
    let v = get_json(port, "/api/plugins").await;
    assert_eq!(
        v["plugins"],
        serde_json::json!([]),
        "损坏清单应返回空 plugins：{v}"
    );
    let err = v["error"]
        .as_str()
        .unwrap_or_else(|| panic!("损坏清单应带 error：{v}"));
    assert!(err.contains("解析 profile 清单失败"), "err={err}");

    // 3) 结构损坏（dependencies 不是对象）：仍 200 + error
    write_profile_manifest(&pdir, "{\"dependencies\":[\"not-an-object\"]}");
    let v = get_json(port, "/api/plugins").await;
    assert_eq!(v["plugins"], serde_json::json!([]), "{v}");
    let err = v["error"]
        .as_str()
        .unwrap_or_else(|| panic!("结构损坏应带 error：{v}"));
    assert!(err.contains("dependencies 必须是对象"), "err={err}");

    // 4) 正常清单：只取 dependencies，排除 @deepseek-ai/*，不并集 bundles；enabled 由 dsh.profile.bundles 决定
    write_profile_manifest(&pdir, SAMPLE_MANIFEST);
    write_installed_version(&pdir, "dsh-alpha", "1.2.3");
    write_installed_version(&pdir, "dsh-local", "1.0.0");
    // dsh-git 的已安装 package.json 损坏 -> version=null；dsh-beta/dsh-link/dsh-url 缺失 -> version=null
    write_text(
        &pdir
            .join("node_modules")
            .join("dsh-git")
            .join("package.json"),
        "{broken",
    );

    let v = get_json(port, "/api/plugins").await;
    assert_eq!(v["profile"], "web");
    assert_eq!(
        v["error"],
        serde_json::Value::Null,
        "正常清单 error 应为 null：{v}"
    );
    assert_eq!(PathBuf::from(v["profileDir"].as_str().unwrap()), pdir);
    let mut names = plugin_names(&v["plugins"]);
    names.sort();
    assert_eq!(
        names,
        vec![
            "dsh-alpha",
            "dsh-beta",
            "dsh-git",
            "dsh-link",
            "dsh-local",
            "dsh-url"
        ],
        "只列 dependencies 中非官方插件（不并集 bundles）：{v}"
    );

    let alpha = find_plugin(&v["plugins"], "dsh-alpha");
    assert_eq!(alpha["spec"], "^1.2.3");
    assert_eq!(alpha["source"], "registry");
    assert_eq!(alpha["upgradable"], true);
    assert_eq!(alpha["enabled"], true, "alpha 在 dsh.profile.bundles 中");
    assert_eq!(alpha["version"], "1.2.3");

    let beta = find_plugin(&v["plugins"], "dsh-beta");
    assert_eq!(beta["spec"], "latest");
    assert_eq!(beta["source"], "registry");
    assert_eq!(beta["upgradable"], true);
    assert_eq!(
        beta["enabled"], false,
        "只在顶层 bundles 而不在 dsh.profile.bundles 中应视为关闭"
    );
    assert!(
        beta["version"].is_null(),
        "node_modules 缺失时 version=null：{beta}"
    );

    let local = find_plugin(&v["plugins"], "dsh-local");
    assert_eq!(local["spec"], "file:../dsh-local-1.0.0.tgz");
    assert_eq!(local["source"], "local");
    assert_eq!(local["upgradable"], false);
    assert_eq!(local["enabled"], false);
    assert_eq!(local["version"], "1.0.0");

    let link = find_plugin(&v["plugins"], "dsh-link");
    assert_eq!(link["spec"], "link:../dsh-link");
    assert_eq!(link["source"], "local");
    assert_eq!(link["upgradable"], false);
    assert_eq!(link["enabled"], false);
    assert!(link["version"].is_null(), "{link}");

    let git = find_plugin(&v["plugins"], "dsh-git");
    assert_eq!(git["spec"], "github:chensir5173/dsh-git");
    assert_eq!(git["source"], "git");
    assert_eq!(git["upgradable"], false);
    assert_eq!(git["enabled"], false);
    assert!(
        git["version"].is_null(),
        "损坏的已安装 package.json 不应报错：{git}"
    );

    let url = find_plugin(&v["plugins"], "dsh-url");
    assert_eq!(url["spec"], "https://example.com/dsh-url-1.0.0.tgz");
    assert_eq!(url["source"], "url");
    assert_eq!(url["upgradable"], false);
    assert_eq!(url["enabled"], false);
    assert!(url["version"].is_null(), "{url}");

    // 官方与仅存在于 bundles 的名字均不出现
    assert!(
        !names.iter().any(|n| n.starts_with("@deepseek-ai/")),
        "{names:?}"
    );
    assert!(
        !names
            .iter()
            .any(|n| n == "dsh-bundle-only" || n == "dsh-legacy-bundle"),
        "{names:?}"
    );
}

#[tokio::test]
async fn plugins_disable_enable_batch_writes_pretty_manifest_and_is_idempotent() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (dir, dsh) = new_case("plugins-toggle");
    let (_env, home, _pnpm) = enter_plugin_sandbox(&dir);
    let pdir = profile_dir(&home, "web");
    let manifest_path = write_profile_manifest(&pdir, SAMPLE_MANIFEST);
    write_installed_version(&pdir, "dsh-alpha", "1.2.3");
    write_installed_version(&pdir, "dsh-local", "1.0.0");
    let cfg = base_config(&dir, &dsh);
    let config_path = dir.join("config.json");
    let (port, _inner) =
        spawn_with(|p| Inner::new(config_path.clone(), cfg.clone(), p, None)).await;
    let original: serde_json::Value = serde_json::from_str(SAMPLE_MANIFEST).unwrap();

    // 批量关闭：重复名去重；dsh-alpha 已开启 -> changed；dsh-local/dsh-beta 本就关闭 -> unchanged
    let v = post_json_ok(
        port,
        "/api/plugins/disable",
        "{\"names\":[\"dsh-alpha\",\"dsh-local\",\"dsh-beta\",\"dsh-alpha\"]}",
    )
    .await;
    assert_eq!(
        v["changed"],
        serde_json::json!(["dsh-alpha"]),
        "changed 按请求顺序：{v}"
    );
    assert_eq!(
        v["unchanged"],
        serde_json::json!(["dsh-local", "dsh-beta"]),
        "已是关闭状态进入 unchanged：{v}"
    );
    assert_eq!(v["restarted"], false);
    assert!(
        v["warning"].is_null(),
        "未运行 DSH 时 warning 应为 null：{v}"
    );
    assert_eq!(
        plugin_enabled(&v, "dsh-alpha"),
        false,
        "响应 plugins 应刷新：{v}"
    );
    assert_eq!(plugin_enabled(&v, "dsh-local"), false);
    assert_eq!(plugin_enabled(&v, "dsh-beta"), false);
    // 官方、其他未请求名保留在 bundles；非依赖名不出现
    let names = plugin_names(&v["plugins"]);
    assert_eq!(names.len(), 6, "plugins 只含 6 个第三方：{names:?}");

    let mut expected = original.clone();
    expected["dsh"]["profile"]["bundles"] =
        serde_json::json!(["@deepseek-ai/dsh-official", "dsh-bundle-only"]);
    let text = std::fs::read_to_string(&manifest_path).unwrap();
    assert_eq!(
        text,
        pretty_manifest(&expected),
        "清单应保留其它字段、dependencies 与兄弟 bundles，2 空格缩进 + 末尾换行"
    );
    assert!(
        text.ends_with('\n') && !text.ends_with("\r\n"),
        "写盘应以 LF 结尾"
    );
    assert!(!text.contains('\t'), "不应使用 tab 缩进");
    assert!(
        pdir.join("node_modules")
            .join("dsh-local")
            .join("package.json")
            .is_file(),
        "启停不应删除 node_modules"
    );

    // 批量启用：三个都从关闭 -> 开启，按请求顺序追加且不重复
    let v = post_json_ok(
        port,
        "/api/plugins/enable",
        "{\"names\":[\"dsh-alpha\",\"dsh-local\",\"dsh-alpha\",\"dsh-beta\"]}",
    )
    .await;
    assert_eq!(
        v["changed"],
        serde_json::json!(["dsh-alpha", "dsh-local", "dsh-beta"]),
        "{v}"
    );
    assert_eq!(v["unchanged"], serde_json::json!([]), "{v}");
    assert_eq!(v["restarted"], false);
    assert!(v["warning"].is_null());
    for name in ["dsh-alpha", "dsh-local", "dsh-beta"] {
        assert_eq!(plugin_enabled(&v, name), true, "{name} 应开启：{v}");
    }
    assert_eq!(find_plugin(&v["plugins"], "dsh-local")["version"], "1.0.0");
    let mut expected2 = original.clone();
    expected2["dsh"]["profile"]["bundles"] = serde_json::json!([
        "@deepseek-ai/dsh-official",
        "dsh-bundle-only",
        "dsh-alpha",
        "dsh-local",
        "dsh-beta"
    ]);
    let text2 = std::fs::read_to_string(&manifest_path).unwrap();
    assert_eq!(
        text2,
        pretty_manifest(&expected2),
        "启用应追加到 bundles 末尾且不重复"
    );

    // 已是目标状态再启用：全部 unchanged，且不写盘（内容与 mtime 均不变）
    let bytes_before = std::fs::read(&manifest_path).unwrap();
    let mtime_before = std::fs::metadata(&manifest_path)
        .unwrap()
        .modified()
        .unwrap();
    tokio::time::sleep(Duration::from_millis(60)).await;
    let v = post_json_ok(
        port,
        "/api/plugins/enable",
        "{\"names\":[\"dsh-alpha\",\"dsh-local\",\"dsh-beta\"]}",
    )
    .await;
    assert_eq!(v["changed"], serde_json::json!([]), "{v}");
    assert_eq!(
        v["unchanged"],
        serde_json::json!(["dsh-alpha", "dsh-local", "dsh-beta"])
    );
    assert_eq!(v["restarted"], false);
    assert_eq!(
        std::fs::read(&manifest_path).unwrap(),
        bytes_before,
        "无变化不应改写清单"
    );
    assert_eq!(
        std::fs::metadata(&manifest_path)
            .unwrap()
            .modified()
            .unwrap(),
        mtime_before,
        "无变化不应写盘（mtime 不变）"
    );

    // 启停写清单不走 dsh plugin / pnpm
    assert!(
        read_calls(&dir.join("dsh-plugin-calls.txt")).is_empty(),
        "启停不应调用 dsh plugin"
    );
    assert!(
        read_calls(&dir.join("pnpm-bin").join("pnpm-calls.txt")).is_empty(),
        "启停不应调用 pnpm"
    );
}

#[tokio::test]
async fn plugins_disable_enable_reject_invalid_requests_without_writing() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (dir, dsh) = new_case("plugins-toggle-invalid");
    let (_env, home, _pnpm) = enter_plugin_sandbox(&dir);
    let pdir = profile_dir(&home, "web");
    let manifest_path = write_profile_manifest(&pdir, SAMPLE_MANIFEST);
    write_installed_version(&pdir, "dsh-alpha", "1.2.3");
    write_installed_version(&pdir, "dsh-local", "1.0.0");
    let cfg = base_config(&dir, &dsh);
    let config_path = dir.join("config.json");
    let (port, _inner) =
        spawn_with(|p| Inner::new(config_path.clone(), cfg.clone(), p, None)).await;
    let original_bytes = std::fs::read(&manifest_path).unwrap();

    // 结构性非法 body：两路由都 400 + {error} 且不写盘
    for path in ["/api/plugins/disable", "/api/plugins/enable"] {
        for body in [
            "{not json",
            "{}",
            "{\"names\":null}",
            "{\"names\":\"dsh-alpha\"}",
            "{\"names\":[]}",
            "{\"names\":[\"dsh-alpha\",123]}",
            "{\"names\":[\"dsh-alpha\",\"\"]}",
        ] {
            let resp = req(port, "POST", path, Some(body)).await;
            assert_eq!(
                resp.status, 400,
                "{path} body={body} 应 400：status={} body={}",
                resp.status, resp.body
            );
            let err: serde_json::Value = serde_json::from_str(&resp.body)
                .unwrap_or_else(|e| panic!("非 JSON 错误：{e}：{}", resp.body));
            assert!(
                err["error"].as_str().is_some_and(|s| !s.is_empty()),
                "{path} {body}：{err}"
            );
            assert_eq!(
                std::fs::read(&manifest_path).unwrap(),
                original_bytes,
                "{path} {body} 不应写盘"
            );
        }
    }

    // 语义非法：未知插件 / 官方插件 / 非法包名 / 混合批量（一个非法使整批失败，原子不写盘）
    let semantic_cases: [(&str, &str, &str); 6] = [
        (
            "/api/plugins/disable",
            "{\"names\":[\"dsh-unknown\"]}",
            "插件不在当前清单中：dsh-unknown",
        ),
        (
            "/api/plugins/enable",
            "{\"names\":[\"@deepseek-ai/dsh-official\"]}",
            "官方插件不支持管理：@deepseek-ai/dsh-official",
        ),
        (
            "/api/plugins/disable",
            "{\"names\":[\"../evil\"]}",
            "插件包名无效：../evil",
        ),
        (
            "/api/plugins/enable",
            "{\"names\":[\"dsh-alpha\",\"dsh-unknown\"]}",
            "插件不在当前清单中：dsh-unknown",
        ),
        (
            "/api/plugins/disable",
            "{\"names\":[\"dsh-alpha\",\"@deepseek-ai/dsh-official\"]}",
            "官方插件不支持管理",
        ),
        (
            "/api/plugins/enable",
            "{\"names\":[\"dsh-bundle-only\"]}",
            "插件不在当前清单中：dsh-bundle-only",
        ),
    ];
    for (path, body, needle) in semantic_cases {
        let resp = req(port, "POST", path, Some(body)).await;
        assert_eq!(resp.status, 400, "{path} {body} 应 400：{}", resp.body);
        let err: serde_json::Value = serde_json::from_str(&resp.body).unwrap();
        let msg = err["error"].as_str().unwrap_or("");
        assert!(
            msg.contains(needle),
            "{path} {body} 错误应包含 {needle:?}：{msg}"
        );
        assert_eq!(
            std::fs::read(&manifest_path).unwrap(),
            original_bytes,
            "{path} {body} 不应写盘"
        );
    }

    // 状态未变：alpha 仍开启、beta/local 仍关闭；未调用 dsh plugin
    let v = get_json(port, "/api/plugins").await;
    assert_eq!(v["error"], serde_json::Value::Null);
    assert_eq!(plugin_enabled(&v, "dsh-alpha"), true);
    assert_eq!(plugin_enabled(&v, "dsh-beta"), false);
    assert_eq!(plugin_enabled(&v, "dsh-local"), false);
    assert!(read_calls(&dir.join("dsh-plugin-calls.txt")).is_empty());
}

#[tokio::test]
async fn plugins_remove_batch_calls_fake_dsh_updates_manifest_and_reports_errors() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (dir, dsh) = new_case("plugins-remove");
    let (_env, home, _pnpm) = enter_plugin_sandbox(&dir);
    let pdir = profile_dir(&home, "web");
    let manifest_path = write_profile_manifest(&pdir, REMOVE_MANIFEST);
    write_installed_version(&pdir, "dsh-alpha", "1.2.3");
    write_installed_version(&pdir, "dsh-local", "1.0.0");
    write_installed_version(&pdir, "dsh-keep", "2.0.1");
    let cfg = base_config(&dir, &dsh);
    let config_path = dir.join("config.json");
    let (port, _inner) =
        spawn_with(|p| Inner::new(config_path.clone(), cfg.clone(), p, None)).await;
    let calls_log = dir.join("dsh-plugin-calls.txt");
    let original_bytes = std::fs::read(&manifest_path).unwrap();

    // 非法请求不调用 dsh、不写盘
    for (body, needle) in [
        (
            "{\"names\":[\"dsh-unknown\"]}",
            "插件不在当前清单中：dsh-unknown",
        ),
        (
            "{\"names\":[\"@deepseek-ai/dsh-official\"]}",
            "官方插件不支持管理",
        ),
        ("{\"names\":[]}", "names 不能为空"),
        ("{not json", "请求 JSON 无效"),
    ] {
        let resp = req(port, "POST", "/api/plugins/remove", Some(body)).await;
        assert_eq!(resp.status, 400, "remove {body} 应 400：{}", resp.body);
        let err: serde_json::Value = serde_json::from_str(&resp.body).unwrap();
        let msg = err["error"].as_str().unwrap_or("");
        assert!(
            msg.contains(needle),
            "remove {body} 错误应包含 {needle:?}：{msg}"
        );
        assert_eq!(std::fs::read(&manifest_path).unwrap(), original_bytes);
        assert!(
            read_calls(&calls_log).is_empty(),
            "非法删除不应调用 dsh plugin"
        );
    }

    // 批量删除：registry 与本地来源都可删除；重复名去重并保持请求顺序
    let v = post_json_ok(
        port,
        "/api/plugins/remove",
        "{\"names\":[\"dsh-alpha\",\"dsh-local\",\"dsh-alpha\"]}",
    )
    .await;
    assert_eq!(
        v["removed"],
        serde_json::json!(["dsh-alpha", "dsh-local"]),
        "{v}"
    );
    assert_eq!(v["restarted"], false);
    assert!(v["warning"].is_null(), "{v}");
    assert_eq!(
        plugin_names(&v["plugins"]),
        vec!["dsh-keep"],
        "官方被过滤，仅剩 dsh-keep：{v}"
    );
    let keep = find_plugin(&v["plugins"], "dsh-keep");
    assert_eq!(keep["enabled"], true);
    assert_eq!(keep["version"], "2.0.1");
    assert_eq!(keep["source"], "registry");

    let calls = read_calls(&calls_log);
    assert_eq!(
        calls,
        vec!["plugin --profile web remove dsh-alpha dsh-local".to_string()],
        "dsh plugin 参数与批量顺序应正确"
    );
    assert!(
        read_calls(&dir.join("pnpm-bin").join("pnpm-calls.txt")).is_empty(),
        "删除不应调用 pnpm"
    );

    // fake dsh 模拟删除后的清单：dependencies 去除所选包、bundles 过滤所选名、保留其他字段与兄弟项
    let saved = read_json(&manifest_path);
    assert!(saved["dependencies"].get("dsh-alpha").is_none(), "{saved}");
    assert!(saved["dependencies"].get("dsh-local").is_none(), "{saved}");
    assert_eq!(saved["dependencies"]["@deepseek-ai/dsh-official"], "^1.0.0");
    assert_eq!(saved["dependencies"]["dsh-keep"], "~2.0.0");
    assert_eq!(saved["description"], "删除测试保留字段");
    assert_eq!(
        saved["dsh"]["profile"]["bundles"],
        serde_json::json!(["@deepseek-ai/dsh-official", "dsh-keep", "dsh-manual-only"]),
        "只移除所选名字，官方/其他名保留"
    );
    assert_eq!(saved["dsh"]["profile"]["extra"], "keep-me");
    let text = std::fs::read_to_string(&manifest_path).unwrap();
    assert!(
        text.ends_with('\n') && !text.contains('\t'),
        "fake dsh 写回应为 2 空格缩进 + 末尾换行：{text}"
    );
    assert!(text.contains("\n  \"name\""), "{text}");
    assert!(
        !pdir.join("node_modules").join("dsh-alpha").exists(),
        "node_modules/dsh-alpha 应被删除"
    );
    assert!(
        !pdir.join("node_modules").join("dsh-local").exists(),
        "node_modules/dsh-local 应被删除"
    );
    assert!(
        pdir.join("node_modules")
            .join("dsh-keep")
            .join("package.json")
            .is_file(),
        "未删除的包保留"
    );

    // dsh plugin 失败：500 + 中文错误（含退出码与 stderr 摘要），清单/node_modules 不变
    std::fs::write(dir.join("dsh-plugin-fail.flag"), "1").unwrap();
    let before_fail = std::fs::read(&manifest_path).unwrap();
    let resp = req(
        port,
        "POST",
        "/api/plugins/remove",
        Some("{\"names\":[\"dsh-keep\"]}"),
    )
    .await;
    assert_eq!(
        resp.status, 500,
        "dsh plugin 失败应 500：status={} body={}",
        resp.status, resp.body
    );
    let err: serde_json::Value = serde_json::from_str(&resp.body).unwrap();
    let msg = err["error"].as_str().unwrap_or("");
    assert!(
        msg.contains("删除插件失败") && msg.contains("退出码 1") && msg.contains("simulated error"),
        "msg={msg}"
    );
    assert_eq!(
        std::fs::read(&manifest_path).unwrap(),
        before_fail,
        "失败不应改动清单"
    );
    assert!(
        pdir.join("node_modules")
            .join("dsh-keep")
            .join("package.json")
            .is_file(),
        "失败不应删除包"
    );
    let after_fail_plugins = plugin_names(&get_json(port, "/api/plugins").await["plugins"]);
    assert_eq!(after_fail_plugins, vec!["dsh-keep"]);
    let calls = read_calls(&calls_log);
    assert_eq!(calls.len(), 2, "失败也是一次 dsh plugin 调用：{calls:?}");
    assert_eq!(calls[1], "plugin --profile web remove dsh-keep");
    std::fs::remove_file(dir.join("dsh-plugin-fail.flag")).unwrap();
}

#[tokio::test]
async fn plugins_versions_queries_fake_pnpm_and_rejects_unmanageable_sources() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (dir, dsh) = new_case("plugins-versions");
    let (_env, home, _pnpm) = enter_plugin_sandbox(&dir);
    let pdir = profile_dir(&home, "web");
    write_profile_manifest(&pdir, SAMPLE_MANIFEST);
    write_installed_version(&pdir, "dsh-alpha", "1.2.3");
    write_installed_version(&pdir, "dsh-local", "1.0.0");
    let cfg = base_config(&dir, &dsh);
    let config_path = dir.join("config.json");
    let (port, _inner) =
        spawn_with(|p| Inner::new(config_path.clone(), cfg.clone(), p, None)).await;
    let pnpm_log = dir.join("pnpm-bin").join("pnpm-calls.txt");

    // registry 插件：fake pnpm 返回 versions/dist-tags；响应按语义降序排序
    let v = get_json(port, "/api/plugins/versions?name=dsh-alpha").await;
    assert_eq!(v["name"], "dsh-alpha");
    assert_eq!(v["current"], "1.2.3");
    assert_eq!(v["latest"], "1.4.0");
    assert_eq!(v["tags"]["latest"], "1.4.0", "{v}");
    assert_eq!(v["tags"]["beta"], "1.3.0", "{v}");
    assert_eq!(v["tags"].as_object().unwrap().len(), 2, "{v}");
    assert_eq!(
        v["versions"],
        serde_json::json!(["1.4.0", "1.3.0", "1.2.3", "1.0.0"]),
        "版本应降序：{v}"
    );
    assert_eq!(v["error"], serde_json::Value::Null, "{v}");

    // 调用参数与 cwd：在 profile 目录下执行 view dsh-alpha versions dist-tags --json
    let expected_call = format!(
        "[{}] view dsh-alpha versions dist-tags --json",
        pdir.display()
    );
    let calls = read_calls(&pnpm_log);
    assert_eq!(calls.len(), 1, "应只调用一次 pnpm：{calls:?}");
    assert!(
        calls[0].eq_ignore_ascii_case(&expected_call),
        "pnpm 参数或 cwd 不符：got={} want={}",
        calls[0],
        expected_call
    );

    // 参数缺失 / 未知 / 官方 / 非法包名 / 非 registry 来源：全部 4xx 且不调用 fake pnpm
    let rejects: [(&str, &str); 8] = [
        ("/api/plugins/versions", "缺少插件名参数"),
        ("/api/plugins/versions?name=%20%20", "缺少插件名参数"),
        (
            "/api/plugins/versions?name=dsh-ghost",
            "插件不在当前清单中：dsh-ghost",
        ),
        (
            "/api/plugins/versions?name=%40deepseek-ai%2Fdsh-official",
            "官方插件不支持管理",
        ),
        ("/api/plugins/versions?name=..%2Fevil", "插件包名无效"),
        (
            "/api/plugins/versions?name=dsh-local",
            "非 npm registry 来源",
        ),
        ("/api/plugins/versions?name=dsh-git", "非 npm registry 来源"),
        ("/api/plugins/versions?name=dsh-url", "非 npm registry 来源"),
    ];
    for (path, needle) in rejects {
        let resp = req(port, "GET", path, None).await;
        assert_eq!(
            resp.status, 400,
            "GET {path} 应 400：status={} body={}",
            resp.status, resp.body
        );
        let err: serde_json::Value = serde_json::from_str(&resp.body).unwrap();
        let msg = err["error"].as_str().unwrap_or("");
        assert!(
            msg.contains(needle),
            "GET {path} 错误应包含 {needle:?}：{msg}"
        );
        assert_eq!(
            read_calls(&pnpm_log).len(),
            1,
            "GET {path} 不应调用 fake pnpm"
        );
    }
    assert!(
        read_calls(&dir.join("dsh-plugin-calls.txt")).is_empty(),
        "查询版本不应调用 dsh plugin"
    );
}

#[tokio::test]
async fn plugins_versions_pnpm_failure_returns_200_with_soft_error() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (dir, dsh) = new_case("plugins-versions-fail");
    let (_env, home, _pnpm) = enter_plugin_sandbox(&dir);
    let pdir = profile_dir(&home, "web");
    write_profile_manifest(&pdir, SAMPLE_MANIFEST);
    write_installed_version(&pdir, "dsh-alpha", "1.2.3");
    std::fs::write(dir.join("pnpm-bin").join("pnpm-fail.flag"), "1").unwrap();
    let cfg = base_config(&dir, &dsh);
    let config_path = dir.join("config.json");
    let (port, _inner) =
        spawn_with(|p| Inner::new(config_path.clone(), cfg.clone(), p, None)).await;

    let resp = req(port, "GET", "/api/plugins/versions?name=dsh-alpha", None).await;
    assert_eq!(
        resp.status, 200,
        "pnpm 失败应以 200 + error 软返回：status={} body={}",
        resp.status, resp.body
    );
    let v: serde_json::Value = serde_json::from_str(&resp.body).unwrap();
    assert_eq!(v["name"], "dsh-alpha");
    assert_eq!(v["current"], "1.2.3");
    assert!(v["latest"].is_null(), "{v}");
    assert_eq!(v["tags"], serde_json::json!({}), "{v}");
    assert_eq!(v["versions"], serde_json::json!([]), "{v}");
    let err = v["error"]
        .as_str()
        .unwrap_or_else(|| panic!("应返回 error 字段：{v}"));
    assert!(err.contains("获取插件版本失败"), "err={err}");
    assert!(
        err.contains("pnpm view 失败") && err.contains("退出码 1"),
        "err={err}"
    );
    assert!(err.contains("E404"), "错误应含 stderr 摘要：err={err}");
    assert_eq!(
        read_calls(&dir.join("pnpm-bin").join("pnpm-calls.txt")).len(),
        1
    );
    assert!(
        read_calls(&dir.join("dsh-plugin-calls.txt")).is_empty(),
        "查询版本不应调用 dsh plugin"
    );
}

#[tokio::test]
async fn plugins_upgrade_uses_fake_pnpm_and_fake_dsh_without_implicit_npm_install() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (dir, dsh) = new_case("plugins-upgrade");
    let (_env, home, _pnpm) = enter_plugin_sandbox(&dir);
    let pdir = profile_dir(&home, "web");
    let manifest_path = write_profile_manifest(&pdir, UPGRADE_MANIFEST);
    write_installed_version(&pdir, "dsh-alpha", "1.2.3");
    write_installed_version(&pdir, "dsh-beta", "1.0.0");
    write_installed_version(&pdir, "dsh-local", "1.0.0");
    let cfg = base_config(&dir, &dsh);
    let config_path = dir.join("config.json");
    let (port, _inner) =
        spawn_with(|p| Inner::new(config_path.clone(), cfg.clone(), p, None)).await;

    let npm_log = npm_dir().join("npm-calls.log");
    let pnpm_log = dir.join("pnpm-bin").join("pnpm-calls.txt");
    let dsh_log = dir.join("dsh-plugin-calls.txt");
    let npm_before = read_calls(&npm_log).len();
    let view_line = format!(
        "[{}] view dsh-alpha versions dist-tags --json",
        pdir.display()
    );

    // 1) 默认（不传 version）升级到 dist-tags.latest=1.4.0
    let v = post_json_ok(port, "/api/plugins/upgrade", "{\"name\":\"dsh-alpha\"}").await;
    assert_eq!(v["name"], "dsh-alpha");
    assert_eq!(v["from"], "1.2.3", "from 应为原已安装版本：{v}");
    assert_eq!(v["version"], "1.4.0", "缺省应使用 dist-tags.latest：{v}");
    assert_eq!(v["restarted"], false);
    assert!(v["warning"].is_null(), "{v}");
    let alpha = find_plugin(&v["plugins"], "dsh-alpha");
    assert_eq!(alpha["version"], "1.4.0", "响应 plugins 应刷新版本：{v}");
    assert_eq!(
        alpha["spec"], "1.4.0",
        "fake dsh 更新 dependencies 为 exact：{v}"
    );
    assert_eq!(alpha["enabled"], true, "升级不改 bundles 启用状态：{v}");
    assert_eq!(alpha["source"], "registry");
    assert_eq!(alpha["upgradable"], true);
    assert_eq!(plugin_names(&v["plugins"]).len(), 3, "official 被过滤：{v}");
    let saved = read_json(&manifest_path);
    assert_eq!(saved["dependencies"]["dsh-alpha"], "1.4.0");
    assert_eq!(saved["dependencies"]["dsh-beta"], "latest");
    assert_eq!(
        saved["dependencies"]["dsh-local"],
        "file:../dsh-local-1.0.0.tgz"
    );
    assert_eq!(
        saved["dsh"]["profile"]["bundles"],
        serde_json::json!(["dsh-alpha", "@deepseek-ai/dsh-official", "dsh-manual-only"])
    );
    assert_eq!(saved["description"], "升级测试保留字段");
    assert_eq!(installed_version(&pdir, "dsh-alpha"), "1.4.0");
    let calls = read_calls(&pnpm_log);
    assert_eq!(calls.len(), 1, "{calls:?}");
    assert!(
        calls[0].eq_ignore_ascii_case(&view_line),
        "pnpm 参数/cwd 不符：{} != {}",
        calls[0],
        view_line
    );
    assert_eq!(
        read_calls(&dsh_log),
        vec!["plugin --profile web add dsh-alpha@1.4.0 --save-exact".to_string()],
        "dsh plugin 必须带 @exact 与 --save-exact"
    );
    assert_eq!(
        read_calls(&npm_log).len(),
        npm_before,
        "升级不应隐式调用 npm 安装"
    );

    // 2) 显式合法版本 1.3.0
    let v = post_json_ok(
        port,
        "/api/plugins/upgrade",
        "{\"name\":\"dsh-alpha\",\"version\":\"1.3.0\"}",
    )
    .await;
    assert_eq!(v["name"], "dsh-alpha");
    assert_eq!(v["from"], "1.4.0", "from 应为上一次安装版本：{v}");
    assert_eq!(v["version"], "1.3.0", "{v}");
    assert_eq!(v["restarted"], false);
    assert!(v["warning"].is_null());
    assert_eq!(find_plugin(&v["plugins"], "dsh-alpha")["version"], "1.3.0");
    assert_eq!(
        read_json(&manifest_path)["dependencies"]["dsh-alpha"],
        "1.3.0"
    );
    assert_eq!(installed_version(&pdir, "dsh-alpha"), "1.3.0");
    let pnpm_calls = read_calls(&pnpm_log);
    assert_eq!(pnpm_calls.len(), 2, "{pnpm_calls:?}");
    assert!(
        pnpm_calls
            .iter()
            .all(|c| c.eq_ignore_ascii_case(&view_line)),
        "{pnpm_calls:?}"
    );
    let dsh_calls = read_calls(&dsh_log);
    assert_eq!(
        dsh_calls,
        vec![
            "plugin --profile web add dsh-alpha@1.4.0 --save-exact".to_string(),
            "plugin --profile web add dsh-alpha@1.3.0 --save-exact".to_string()
        ],
        "显式版本应传给 dsh plugin add"
    );
    assert_eq!(
        read_calls(&npm_log).len(),
        npm_before,
        "升级不应隐式调用 npm 安装"
    );

    // 3) 指定不存在的版本：4xx，且不调用 dsh plugin、不改已安装版本
    let manifest_before = std::fs::read(&manifest_path).unwrap();
    let (status, err) = post_raw(
        port,
        "/api/plugins/upgrade",
        "{\"name\":\"dsh-alpha\",\"version\":\"9.9.9\"}",
    )
    .await;
    assert_eq!(status, 400, "不存在的版本应 4xx：{err}");
    let msg = err["error"].as_str().unwrap_or("");
    assert!(msg.contains("版本不存在：9.9.9"), "msg={msg}");
    assert_eq!(
        read_calls(&dsh_log).len(),
        2,
        "不存在的版本不应调用 dsh plugin"
    );
    assert_eq!(installed_version(&pdir, "dsh-alpha"), "1.3.0");
    assert_eq!(
        read_json(&manifest_path)["dependencies"]["dsh-alpha"],
        "1.3.0"
    );
    assert_eq!(std::fs::read(&manifest_path).unwrap(), manifest_before);
    assert_eq!(
        read_calls(&pnpm_log).len(),
        3,
        "查询版本列表一次（成功解析后才判不存在）"
    );
    assert_eq!(read_calls(&npm_log).len(), npm_before);

    // 4) 非 registry 来源 / 未知 / 官方 / 非法包名 / 非法 body：4xx 且不再调用 pnpm 或 dsh plugin
    let rejects: [(&str, &str); 8] = [
        (
            "{\"name\":\"dsh-local\"}",
            "非 npm registry 来源，不支持升级",
        ),
        (
            "{\"name\":\"@deepseek-ai/dsh-official\"}",
            "官方插件不支持管理",
        ),
        ("{\"name\":\"dsh-ghost\"}", "插件不在当前清单中：dsh-ghost"),
        ("{\"name\":\"../evil\"}", "插件包名无效：../evil"),
        ("{}", "缺少 name 字段"),
        ("{\"name\":\"   \"}", "缺少 name 字段"),
        ("{\"name\":\"dsh-alpha\",\"version\":123}", "请求 JSON 无效"),
        ("{not json", "请求 JSON 无效"),
    ];
    for (body, needle) in rejects {
        let (status, err) = post_raw(port, "/api/plugins/upgrade", body).await;
        assert_eq!(status, 400, "upgrade {body} 应 4xx：{err}");
        let msg = err["error"].as_str().unwrap_or("");
        assert!(
            msg.contains(needle),
            "upgrade {body} 错误应包含 {needle:?}：{msg}"
        );
        assert_eq!(
            read_calls(&pnpm_log).len(),
            3,
            "upgrade {body} 不应再调用 pnpm（source 校验在查询之前）"
        );
        assert_eq!(
            read_calls(&dsh_log).len(),
            2,
            "upgrade {body} 不应调用 dsh plugin"
        );
        assert_eq!(
            read_calls(&npm_log).len(),
            npm_before,
            "upgrade {body} 不应调用 npm"
        );
        assert_eq!(std::fs::read(&manifest_path).unwrap(), manifest_before);
    }

    // 5) 非法版本格式：先查询 pnpm 解析目标，再被 validate_version 拒绝 -> 4xx，不调用 dsh plugin、不改盘
    let (status, err) = post_raw(
        port,
        "/api/plugins/upgrade",
        "{\"name\":\"dsh-alpha\",\"version\":\"1.2.3;bad\"}",
    )
    .await;
    assert_eq!(status, 400, "非法版本格式应 4xx：{err}");
    let msg = err["error"].as_str().unwrap_or("");
    assert!(msg.contains("版本号格式无效"), "msg={msg}");
    assert_eq!(
        read_calls(&pnpm_log).len(),
        4,
        "该分支在查询版本后才校验版本格式"
    );
    assert_eq!(
        read_calls(&dsh_log).len(),
        2,
        "非法版本格式不应调用 dsh plugin"
    );
    assert_eq!(
        read_calls(&npm_log).len(),
        npm_before,
        "非法版本格式不应调用 npm"
    );
    assert_eq!(std::fs::read(&manifest_path).unwrap(), manifest_before);
    assert_eq!(installed_version(&pdir, "dsh-alpha"), "1.3.0");
}

#[tokio::test]
async fn plugins_upgrade_failure_returns_500_and_preserves_installed_version() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (dir, dsh) = new_case("plugins-upgrade-fail");
    let (_env, home, _pnpm) = enter_plugin_sandbox(&dir);
    let pdir = profile_dir(&home, "web");
    let manifest_path = write_profile_manifest(&pdir, UPGRADE_MANIFEST);
    write_installed_version(&pdir, "dsh-alpha", "1.2.3");
    let cfg = base_config(&dir, &dsh);
    let config_path = dir.join("config.json");
    let (port, _inner) =
        spawn_with(|p| Inner::new(config_path.clone(), cfg.clone(), p, None)).await;
    let npm_log = npm_dir().join("npm-calls.log");
    let npm_before = read_calls(&npm_log).len();
    let before = std::fs::read(&manifest_path).unwrap();

    // fake dsh plugin add 失败 -> 500，已安装版本与清单不变
    std::fs::write(dir.join("dsh-plugin-fail.flag"), "1").unwrap();
    let (status, err) = post_raw(port, "/api/plugins/upgrade", "{\"name\":\"dsh-alpha\"}").await;
    assert_eq!(status, 500, "dsh plugin 失败应 500：{err}");
    let msg = err["error"].as_str().unwrap_or("");
    assert!(
        msg.contains("升级插件失败") && msg.contains("退出码 1") && msg.contains("simulated error"),
        "msg={msg}"
    );
    assert_eq!(
        std::fs::read(&manifest_path).unwrap(),
        before,
        "失败不应改清单"
    );
    assert_eq!(
        installed_version(&pdir, "dsh-alpha"),
        "1.2.3",
        "失败不应改 node_modules"
    );
    assert_eq!(
        read_json(&manifest_path)["dependencies"]["dsh-alpha"],
        "^1.2.3"
    );
    let v = get_json(port, "/api/plugins").await;
    assert_eq!(find_plugin(&v["plugins"], "dsh-alpha")["version"], "1.2.3");
    let dsh_calls = read_calls(&dir.join("dsh-plugin-calls.txt"));
    assert_eq!(
        dsh_calls,
        vec!["plugin --profile web add dsh-alpha@1.4.0 --save-exact".to_string()]
    );
    let pnpm_calls = read_calls(&dir.join("pnpm-bin").join("pnpm-calls.txt"));
    assert_eq!(pnpm_calls.len(), 1);
    let view_line = format!(
        "[{}] view dsh-alpha versions dist-tags --json",
        pdir.display()
    );
    assert!(
        pnpm_calls[0].eq_ignore_ascii_case(&view_line),
        "{pnpm_calls:?}"
    );
    assert_eq!(
        read_calls(&npm_log).len(),
        npm_before,
        "升级失败流程也不应调用 npm"
    );
    std::fs::remove_file(dir.join("dsh-plugin-fail.flag")).unwrap();
}

#[tokio::test]
async fn plugins_write_routes_reject_cross_origin_and_get_ignores_origin() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (dir, dsh) = new_case("plugins-origin");
    let (_env, home, _pnpm) = enter_plugin_sandbox(&dir);
    let pdir = profile_dir(&home, "web");
    let manifest_path = write_profile_manifest(&pdir, SAMPLE_MANIFEST);
    write_installed_version(&pdir, "dsh-alpha", "1.2.3");
    write_installed_version(&pdir, "dsh-local", "1.0.0");
    let cfg = base_config(&dir, &dsh);
    let config_path = dir.join("config.json");
    let (port, _inner) =
        spawn_with(|p| Inner::new(config_path.clone(), cfg.clone(), p, None)).await;
    let original_bytes = std::fs::read(&manifest_path).unwrap();
    let dsh_log = dir.join("dsh-plugin-calls.txt");
    let pnpm_log = dir.join("pnpm-bin").join("pnpm-calls.txt");

    // 四个写路由带跨源 Origin：403 + 中文错误，且无任何副作用（不写盘、不调用 dsh/pnpm）
    let write_cases: [(&str, &str); 4] = [
        ("/api/plugins/disable", "{\"names\":[\"dsh-alpha\"]}"),
        ("/api/plugins/enable", "{\"names\":[\"dsh-alpha\"]}"),
        ("/api/plugins/remove", "{\"names\":[\"dsh-alpha\"]}"),
        ("/api/plugins/upgrade", "{\"name\":\"dsh-alpha\"}"),
    ];
    for (path, body) in write_cases {
        let resp = origin_post(port, path, "https://evil.example", body).await;
        assert_eq!(
            resp.status, 403,
            "{path} 跨源应 403：status={} body={}",
            resp.status, resp.body
        );
        let err: serde_json::Value = serde_json::from_str(&resp.body)
            .unwrap_or_else(|e| panic!("403 非 JSON：{e}：{}", resp.body));
        assert_eq!(
            err["error"], "仅允许来自本机界面的操作",
            "{path} body={}",
            resp.body
        );
        assert_eq!(
            std::fs::read(&manifest_path).unwrap(),
            original_bytes,
            "{path} 跨源不应写盘"
        );
        assert!(
            read_calls(&dsh_log).is_empty(),
            "{path} 跨源不应调用 dsh plugin"
        );
        assert!(read_calls(&pnpm_log).is_empty(), "{path} 跨源不应调用 pnpm");
    }

    // 其它非法/可疑 Origin 同样 403
    let forbidden_origins = [
        "http://evil.example",
        "http://localhost.evil.example",
        "http://127.0.0.1.evil.example",
        "https://localhost:5173",
        "null",
        "http://localhost:5173/path",
    ];
    for origin in forbidden_origins {
        let resp = origin_post(
            port,
            "/api/plugins/disable",
            origin,
            "{\"names\":[\"dsh-alpha\"]}",
        )
        .await;
        assert_eq!(
            resp.status, 403,
            "Origin {origin} 应 403：body={}",
            resp.body
        );
    }
    assert_eq!(std::fs::read(&manifest_path).unwrap(), original_bytes);
    let v = get_json(port, "/api/plugins").await;
    assert_eq!(
        plugin_enabled(&v, "dsh-alpha"),
        true,
        "被拒写操作不应改变状态"
    );

    // GET 不受 Origin 限制：带恶意 Origin 仍 200
    let resp = origin_get(port, "/api/plugins", "https://evil.example").await;
    assert_eq!(
        resp.status, 200,
        "GET /api/plugins 不应受 Origin 限制：status={} body={}",
        resp.status, resp.body
    );
    let v: serde_json::Value = serde_json::from_str(&resp.body).unwrap();
    assert_eq!(v["error"], serde_json::Value::Null);
    assert_eq!(plugin_enabled(&v, "dsh-alpha"), true);
    let resp = origin_get(
        port,
        "/api/plugins/versions?name=dsh-alpha",
        "https://evil.example",
    )
    .await;
    assert_eq!(
        resp.status, 200,
        "GET /api/plugins/versions 不应受 Origin 限制：status={} body={}",
        resp.status, resp.body
    );
    let v: serde_json::Value = serde_json::from_str(&resp.body).unwrap();
    assert_eq!(v["name"], "dsh-alpha");
    assert_eq!(v["latest"], "1.4.0");
    assert_eq!(read_calls(&pnpm_log).len(), 1);

    // 带本机界面 Origin：放行（disable 真正写盘）
    let resp = origin_post(
        port,
        "/api/plugins/disable",
        "http://localhost:5173",
        "{\"names\":[\"dsh-alpha\"]}",
    )
    .await;
    assert_eq!(
        resp.status, 200,
        "本机 Origin 应放行：status={} body={}",
        resp.status, resp.body
    );
    let v: serde_json::Value = serde_json::from_str(&resp.body).unwrap();
    assert_eq!(v["changed"], serde_json::json!(["dsh-alpha"]), "{v}");
    assert_eq!(v["unchanged"], serde_json::json!([]));
    assert_eq!(v["restarted"], false);
    assert_eq!(plugin_enabled(&v, "dsh-alpha"), false);
    let saved = read_json(&manifest_path);
    assert_eq!(
        saved["dsh"]["profile"]["bundles"],
        serde_json::json!(["@deepseek-ai/dsh-official", "dsh-bundle-only"])
    );
    assert_ne!(std::fs::read(&manifest_path).unwrap(), original_bytes);

    // 另一本机回环来源 127.0.0.1:3080 也放行（enable 恢复）
    let resp = origin_post(
        port,
        "/api/plugins/enable",
        "http://127.0.0.1:3080",
        "{\"names\":[\"dsh-alpha\"]}",
    )
    .await;
    assert_eq!(
        resp.status, 200,
        "127.0.0.1 本机 Origin 应放行：status={} body={}",
        resp.status, resp.body
    );
    let v: serde_json::Value = serde_json::from_str(&resp.body).unwrap();
    assert_eq!(v["changed"], serde_json::json!(["dsh-alpha"]), "{v}");
    assert_eq!(plugin_enabled(&v, "dsh-alpha"), true);
    let saved = read_json(&manifest_path);
    assert_eq!(
        saved["dsh"]["profile"]["bundles"],
        serde_json::json!(["@deepseek-ai/dsh-official", "dsh-bundle-only", "dsh-alpha"])
    );
    assert!(
        read_calls(&dsh_log).is_empty(),
        "启停写路由不调用 dsh plugin"
    );
}

#[tokio::test]
async fn plugins_runtime_active_operations_stop_and_restart_dsh() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (dir, dsh) = new_case("plugins-runtime");
    let (_env, home, _pnpm) = enter_plugin_sandbox(&dir);
    let pdir = profile_dir(&home, "web");
    let manifest_path = write_profile_manifest(&pdir, UPGRADE_MANIFEST);
    write_installed_version(&pdir, "dsh-alpha", "1.2.3");
    write_installed_version(&pdir, "dsh-local", "1.0.0");
    write_installed_version(&pdir, "dsh-beta", "1.0.0");
    let cfg = base_config(&dir, &dsh);
    let config_path = dir.join("config.json");
    let (port, _inner) =
        spawn_with(|p| Inner::new(config_path.clone(), cfg.clone(), p, None)).await;
    let npm_log = npm_dir().join("npm-calls.log");
    let npm_before = read_calls(&npm_log).len();
    let dsh_log = dir.join("dsh-plugin-calls.txt");
    let pnpm_log = dir.join("pnpm-bin").join("pnpm-calls.txt");

    // 启动 fake dsh 至 Running
    let resp = req(port, "POST", "/api/start", Some("{}")).await;
    assert_eq!(
        resp.status, 200,
        "POST /api/start：status={} body={}",
        resp.status, resp.body
    );
    let st = wait_status(
        port,
        |s| s.state == RunState::Running,
        Duration::from_secs(15),
    )
    .await;
    let pid0 = st.pid.expect("Running 时应有 pid");
    assert_eq!(st.url.as_deref(), Some(DSH_URL));

    // 1) 运行中批量关闭：先停止 dsh，写清单后重启，restarted=true 且换新 pid
    let v = post_json_ok(port, "/api/plugins/disable", "{\"names\":[\"dsh-alpha\"]}").await;
    assert_eq!(v["changed"], serde_json::json!(["dsh-alpha"]), "{v}");
    assert_eq!(v["unchanged"], serde_json::json!([]));
    assert_eq!(v["restarted"], true, "运行中写操作应重启 dsh：{v}");
    assert!(v["warning"].is_null(), "重启成功不应有 warning：{v}");
    assert_eq!(plugin_enabled(&v, "dsh-alpha"), false);
    let st = wait_status(
        port,
        |s| s.state == RunState::Running && s.pid != Some(pid0),
        Duration::from_secs(20),
    )
    .await;
    let pid1 = st.pid.unwrap();
    assert_ne!(pid1, pid0);
    assert_eq!(st.url.as_deref(), Some(DSH_URL));

    // 2) 运行中批量启用：重启一次，pid 再次变化
    let v = post_json_ok(
        port,
        "/api/plugins/enable",
        "{\"names\":[\"dsh-alpha\",\"dsh-local\"]}",
    )
    .await;
    assert_eq!(
        v["changed"],
        serde_json::json!(["dsh-alpha", "dsh-local"]),
        "{v}"
    );
    assert_eq!(v["unchanged"], serde_json::json!([]));
    assert_eq!(v["restarted"], true, "{v}");
    assert!(v["warning"].is_null(), "{v}");
    assert_eq!(plugin_enabled(&v, "dsh-alpha"), true);
    assert_eq!(plugin_enabled(&v, "dsh-local"), true);
    let st = wait_status(
        port,
        |s| s.state == RunState::Running && s.pid != Some(pid1),
        Duration::from_secs(20),
    )
    .await;
    let pid2 = st.pid.unwrap();
    assert_ne!(pid2, pid1);

    // 3) 运行中升级：查 fake pnpm -> 停 dsh -> fake dsh add -> 重启；from/version/plugins 正确
    let v = post_json_ok(port, "/api/plugins/upgrade", "{\"name\":\"dsh-alpha\"}").await;
    assert_eq!(v["name"], "dsh-alpha");
    assert_eq!(v["from"], "1.2.3", "{v}");
    assert_eq!(v["version"], "1.4.0", "{v}");
    assert_eq!(v["restarted"], true, "运行中升级应重启 dsh：{v}");
    assert!(v["warning"].is_null(), "{v}");
    let alpha = find_plugin(&v["plugins"], "dsh-alpha");
    assert_eq!(alpha["version"], "1.4.0");
    assert_eq!(alpha["enabled"], true);
    let st = wait_status(
        port,
        |s| s.state == RunState::Running && s.pid != Some(pid2),
        Duration::from_secs(20),
    )
    .await;
    let pid3 = st.pid.unwrap();
    assert_ne!(pid3, pid2);

    // 4) 运行中删除本地来源插件：停 dsh -> fake dsh remove -> 重启；pid 再变化
    let v = post_json_ok(port, "/api/plugins/remove", "{\"names\":[\"dsh-local\"]}").await;
    assert_eq!(v["removed"], serde_json::json!(["dsh-local"]), "{v}");
    assert_eq!(v["restarted"], true, "运行中删除应重启 dsh：{v}");
    assert!(v["warning"].is_null(), "{v}");
    assert_eq!(
        plugin_names(&v["plugins"]),
        vec!["dsh-alpha", "dsh-beta"],
        "{v}"
    );
    assert_eq!(find_plugin(&v["plugins"], "dsh-alpha")["version"], "1.4.0");
    assert_eq!(find_plugin(&v["plugins"], "dsh-alpha")["enabled"], true);
    let st = wait_status(
        port,
        |s| s.state == RunState::Running && s.pid != Some(pid3),
        Duration::from_secs(20),
    )
    .await;
    let pid4 = st.pid.unwrap();
    assert_ne!(pid4, pid3);
    assert_eq!(st.url.as_deref(), Some(DSH_URL));

    // 最终清单与调用记录
    let saved = read_json(&manifest_path);
    assert_eq!(
        saved["dsh"]["profile"]["bundles"],
        serde_json::json!(["@deepseek-ai/dsh-official", "dsh-manual-only", "dsh-alpha"]),
        "关闭移除 alpha；启用追加 alpha/local；删除 local 后剩 alpha：{saved}"
    );
    assert_eq!(saved["dependencies"]["dsh-alpha"], "1.4.0");
    assert!(saved["dependencies"].get("dsh-local").is_none(), "{saved}");
    assert_eq!(saved["dependencies"]["dsh-beta"], "latest");
    assert_eq!(installed_version(&pdir, "dsh-alpha"), "1.4.0");
    assert!(!pdir.join("node_modules").join("dsh-local").exists());
    let dsh_calls = read_calls(&dsh_log);
    assert_eq!(
        dsh_calls,
        vec![
            "plugin --profile web add dsh-alpha@1.4.0 --save-exact".to_string(),
            "plugin --profile web remove dsh-local".to_string()
        ],
        "{dsh_calls:?}"
    );
    let pnpm_calls = read_calls(&pnpm_log);
    assert_eq!(pnpm_calls.len(), 1, "{pnpm_calls:?}");
    let view_line = format!(
        "[{}] view dsh-alpha versions dist-tags --json",
        pdir.display()
    );
    assert!(
        pnpm_calls[0].eq_ignore_ascii_case(&view_line),
        "{pnpm_calls:?}"
    );
    assert_eq!(
        read_calls(&npm_log).len(),
        npm_before,
        "全流程不应隐式调用 npm"
    );

    // 收尾：停止 fake dsh，确认状态 cleaned
    let resp = req(port, "POST", "/api/stop", Some("{}")).await;
    assert_eq!(
        resp.status, 200,
        "POST /api/stop：status={} body={}",
        resp.status, resp.body
    );
    let st = wait_status(
        port,
        |s| s.state == RunState::Stopped,
        Duration::from_secs(10),
    )
    .await;
    assert!(st.pid.is_none());
}
