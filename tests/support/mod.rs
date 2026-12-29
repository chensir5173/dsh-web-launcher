//! 集成测试共享夹具（CB-03）。
//!
//! 用法：在集成测试 crate 顶部写
//! ```ignore
//! #[allow(dead_code)]
//! #[path = "support/mod.rs"]
//! mod support;
//! ```
//!
//! 约定：
//! - 临时目录：`DSH_TEST_TMP_ROOT`（设置时）或 `<std::env::temp_dir()>/dsh-web-launcher-tests`。
//!   `TestDir` 用唯一名字创建子目录，Drop 时递归删除（`DSH_TEST_KEEP_TMP=1` 可保留现场）。
//!   为防止误把测试产物写进仓库根，若目录落在仓库内，只允许 `0-AI-WorkSpace/tests/` 之下。
//! - `ChildGuard::spawn` 把 stdout/stderr 接成 pipe，由后台线程收集为逐行日志；stdin 固定为 null。
//!   Drop 时若进程仍存活先 kill 再 wait，避免残留。需要优雅结束时显式 `terminate()` 后
//!   `wait_timeout()`，并自行确认子孙进程也已退出（本模块不猜进程树）。
//! - 时间相关 API 都轮询（20ms），带明确超时，绝不无限等待。
//!
//! 本模块只用 std + serde_json，不依赖 crate 内部模块，其他测试文件可按同一路径复用它。

use serde_json::Value;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// 轮询间隔。
pub const POLL_INTERVAL: Duration = Duration::from_millis(20);
/// 默认等待上限：真跑的 macOS CI 上足够宽裕，同时不会让失败测试挂住。
pub const DEFAULT_WAIT: Duration = Duration::from_secs(15);

pub fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

/// 读取形如 `1` / `true` / `yes` 的环境开关（空串和 `0` 视为 false）。
pub fn env_flag(name: &str) -> bool {
    match std::env::var(name) {
        Ok(v) => {
            let v = v.trim().to_ascii_lowercase();
            !(v.is_empty() || v == "0" || v == "false" || v == "no")
        }
        Err(_) => false,
    }
}

/// 测试临时目录的根：`DSH_TEST_TMP_ROOT` 优先，否则系统临时目录下的 `dsh-web-launcher-tests`。
pub fn test_tmp_root() -> PathBuf {
    if let Some(p) = std::env::var_os("DSH_TEST_TMP_ROOT")
        && !p.is_empty()
    {
        return PathBuf::from(p);
    }
    std::env::temp_dir().join("dsh-web-launcher-tests")
}

/// 防止临时目录落进仓库根：仓库内的路径只允许在 `0-AI-WorkSpace/tests/` 之下。
pub fn is_allowed_test_tmp_location(path: &Path) -> bool {
    let root = repo_root();
    if !path.starts_with(&root) {
        return true;
    }
    path.starts_with(root.join("0-AI-WorkSpace").join("tests"))
}

fn sanitize_label(label: &str) -> String {
    let cleaned: String = label
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .collect();
    if cleaned.is_empty() {
        "test".to_string()
    } else {
        cleaned
    }
}

/// 隔离的测试临时目录。Drop 时递归删除；`DSH_TEST_KEEP_TMP=1` 时保留现场。
pub struct TestDir {
    path: PathBuf,
    keep: bool,
}

impl TestDir {
    pub fn new(label: &str) -> TestDir {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let seq = NEXT.fetch_add(1, Ordering::SeqCst);
        let millis = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0);
        let path = test_tmp_root().join(format!(
            "{}-{}-{}-{}",
            sanitize_label(label),
            std::process::id(),
            millis,
            seq
        ));
        assert!(
            is_allowed_test_tmp_location(&path),
            "拒绝创建临时目录 {}：它落在仓库内但不在 0-AI-WorkSpace/tests/ 之下；请把 TMPDIR 指到系统临时目录或 0-AI-WorkSpace/tests/<task-slug>/",
            path.display()
        );
        fs::create_dir_all(&path)
            .unwrap_or_else(|e| panic!("创建临时目录 {} 失败: {e}", path.display()));
        TestDir {
            path,
            keep: env_flag("DSH_TEST_KEEP_TMP"),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn join(&self, rel: &str) -> PathBuf {
        self.path.join(rel)
    }

    /// 在临时目录内写文件（自动创建父目录），返回绝对路径。
    pub fn write(&self, rel: &str, contents: &str) -> PathBuf {
        let p = self.join(rel);
        if let Some(parent) = p.parent() {
            fs::create_dir_all(parent)
                .unwrap_or_else(|e| panic!("创建 {} 失败: {e}", parent.display()));
        }
        fs::write(&p, contents).unwrap_or_else(|e| panic!("写 {} 失败: {e}", p.display()));
        p
    }

    pub fn read(&self, rel: &str) -> String {
        let p = self.join(rel);
        fs::read_to_string(&p).unwrap_or_else(|e| panic!("读 {} 失败: {e}", p.display()))
    }

    /// 调试完成后保留目录（等价于设置 DSH_TEST_KEEP_TMP=1）。
    pub fn keep(&mut self) {
        self.keep = true;
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        if self.keep || env_flag("DSH_TEST_KEEP_TMP") {
            eprintln!("TestDir 保留: {}", self.path.display());
            return;
        }
        if self.path.exists()
            && let Err(e) = fs::remove_dir_all(&self.path)
        {
            eprintln!("警告: 清理 {} 失败: {e}", self.path.display());
        }
    }
}

/// 取一个当前空闲的 127.0.0.1 端口（绑定 :0 后立即释放）。
///
/// 释放与子进程重新绑定之间有极小的 TOCTOU 窗口；真并行测试时如果子进程报 EADDRINUSE，
/// 换一个 `free_port()` 重试即可。
pub fn free_port() -> u16 {
    let listener = TcpListener::bind(("127.0.0.1", 0)).expect("绑定 127.0.0.1:0 找空闲端口");
    listener.local_addr().expect("local_addr").port()
}

/// 一次取 n 个互不相同的空闲端口（同时保持全部绑定直到取完，避免拿到相同端口）。
pub fn free_ports(n: usize) -> Vec<u16> {
    let mut listeners = Vec::with_capacity(n);
    for _ in 0..n {
        listeners.push(TcpListener::bind(("127.0.0.1", 0)).expect("绑定 127.0.0.1:0 找空闲端口"));
    }
    let ports = listeners
        .iter()
        .map(|l| l.local_addr().expect("local_addr").port())
        .collect();
    drop(listeners);
    ports
}

/// 轮询 `cond` 直到为 true 或超时（返回是否满足）。
pub fn wait_until<F: FnMut() -> bool>(timeout: Duration, mut cond: F) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if cond() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        thread::sleep(POLL_INTERVAL);
    }
}

/// 轮询 `probe` 直到返回 Some 或超时（返回 None）。
pub fn wait_for<T, F: FnMut() -> Option<T>>(timeout: Duration, mut probe: F) -> Option<T> {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(v) = probe() {
            return Some(v);
        }
        if Instant::now() >= deadline {
            return None;
        }
        thread::sleep(POLL_INTERVAL);
    }
}

/// 后台线程逐行收集一个子进程的 stdout/stderr 管道。
pub struct LogCollector {
    lines: Arc<Mutex<Vec<String>>>,
    handle: Option<JoinHandle<()>>,
}

impl LogCollector {
    pub fn spawn<R: Read + Send + 'static>(reader: R) -> LogCollector {
        let lines = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&lines);
        let handle = thread::spawn(move || {
            for line in BufReader::new(reader).lines() {
                match line {
                    Ok(line) => sink.lock().expect("log mutex").push(line),
                    Err(_) => break,
                }
            }
        });
        LogCollector {
            lines,
            handle: Some(handle),
        }
    }

    pub fn lines(&self) -> Vec<String> {
        self.lines.lock().expect("log mutex").clone()
    }

    pub fn text(&self) -> String {
        self.lines().join("\n")
    }

    pub fn contains(&self, needle: &str) -> bool {
        self.lines().iter().any(|l| l.contains(needle))
    }

    pub fn wait_for_line(&self, needle: &str, timeout: Duration) -> Option<String> {
        self.wait_for_line_where(timeout, |line| line.contains(needle))
    }

    pub fn wait_for_line_where<F: FnMut(&str) -> bool>(
        &self,
        timeout: Duration,
        mut pred: F,
    ) -> Option<String> {
        wait_for(timeout, || {
            let lines = self.lines.lock().expect("log mutex");
            lines.iter().find(|l| pred(l)).cloned()
        })
    }
}

impl Drop for LogCollector {
    fn drop(&mut self) {
        if let Some(handle) = self.handle.take()
            && handle.is_finished()
        {
            let _ = handle.join();
        }
        // 未结束就 detach：通常是子进程还没被结束；ChildGuard 的 Drop 会先 kill。
    }
}

/// 一个带日志收集与兜底清理的子进程。stdout/stderr 固定为 pipe，stdin 固定为 null。
pub struct ChildGuard {
    child: Option<Child>,
    pid: u32,
    label: String,
    stdout: LogCollector,
    stderr: LogCollector,
}

impl ChildGuard {
    pub fn spawn(mut command: Command, label: impl Into<String>) -> ChildGuard {
        let label = label.into();
        let program = command.get_program().to_string_lossy().into_owned();
        let args: Vec<String> = command
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = command
            .spawn()
            .unwrap_or_else(|e| panic!("无法启动子进程 {label}（{program} {args:?}）: {e}"));
        let pid = child.id();
        let stdout = LogCollector::spawn(child.stdout.take().expect("stdout 已设 piped"));
        let stderr = LogCollector::spawn(child.stderr.take().expect("stderr 已设 piped"));
        ChildGuard {
            child: Some(child),
            pid,
            label,
            stdout,
            stderr,
        }
    }

    pub fn pid(&self) -> u32 {
        self.pid
    }

    pub fn label(&self) -> &str {
        &self.label
    }

    pub fn stdout(&self) -> &LogCollector {
        &self.stdout
    }

    pub fn stderr(&self) -> &LogCollector {
        &self.stderr
    }

    pub fn wait_for_stdout(&self, needle: &str, timeout: Duration) -> Option<String> {
        self.stdout.wait_for_line(needle, timeout)
    }

    pub fn wait_for_stderr(&self, needle: &str, timeout: Duration) -> Option<String> {
        self.stderr.wait_for_line(needle, timeout)
    }

    /// 非阻塞检查：已退出返回 Some(status)，仍在运行返回 None。
    pub fn try_wait(&mut self) -> Option<ExitStatus> {
        self.child
            .as_mut()
            .expect("ChildGuard 持有 child")
            .try_wait()
            .expect("try_wait 失败")
    }

    pub fn is_running(&mut self) -> bool {
        self.try_wait().is_none()
    }

    /// 轮询等待退出，最多 `timeout`；超时返回 None（进程仍然活着，Drop 会兜底 kill）。
    pub fn wait_timeout(&mut self, timeout: Duration) -> Option<ExitStatus> {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(status) = self.try_wait() {
                return Some(status);
            }
            if Instant::now() >= deadline {
                return None;
            }
            thread::sleep(POLL_INTERVAL);
        }
    }

    /// 请求优雅结束：Unix 发 SIGTERM，Windows 走 Child::kill。
    pub fn terminate(&mut self) {
        #[cfg(unix)]
        {
            send_signal(self.pid, SIGTERM);
        }
        #[cfg(windows)]
        {
            self.kill();
        }
    }

    /// 强制结束（SIGKILL / TerminateProcess），不等待。
    pub fn kill(&mut self) {
        if let Some(child) = self.child.as_mut() {
            let _ = child.kill();
        }
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            match child.try_wait() {
                Ok(Some(_)) => {}
                _ => {
                    let _ = child.kill();
                    let _ = child.wait();
                }
            }
        }
    }
}

#[cfg(unix)]
unsafe extern "C" {
    fn kill(pid: i32, sig: i32) -> i32;
}

#[cfg(unix)]
pub const SIGINT: i32 = 2;
#[cfg(unix)]
pub const SIGTERM: i32 = 15;
#[cfg(unix)]
pub const SIGKILL: i32 = 9;

/// Unix 上发信号；返回 kill(2) 是否成功（ESRCH 等会返回 false）。
#[cfg(unix)]
pub fn send_signal(pid: u32, sig: i32) -> bool {
    // SAFETY: kill(2) 只影响 pid 指定的进程，不读写本进程内存。
    unsafe { kill(pid as i32, sig) == 0 }
}

/// 进程是否活着：Unix 用 kill(pid, 0)（EPERM 说明存在但无权），Windows 用 tasklist 文本解析。
#[cfg(unix)]
pub fn pid_alive(pid: u32) -> bool {
    // SAFETY: 同上，信号 0 只做存在性检查。
    let rc = unsafe { kill(pid as i32, 0) };
    if rc == 0 {
        return true;
    }
    std::io::Error::last_os_error().raw_os_error() == Some(1) // EPERM
}

#[cfg(windows)]
pub fn pid_alive(pid: u32) -> bool {
    // tasklist 在受限令牌下会返回 Access denied，不能作为进程存活判据。
    // 直接查询内核进程对象：WAIT_TIMEOUT(258) 表示仍存活，WAIT_OBJECT_0 表示已退出。
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{
        OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE, WaitForSingleObject,
    };
    if pid == 0 {
        return false;
    }
    // SAFETY: 只查询进程存活，成功取得的句柄在所有路径关闭。
    unsafe {
        let handle = OpenProcess(
            PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
            0,
            pid,
        );
        if handle.is_null() {
            return false;
        }
        let wait = WaitForSingleObject(handle, 0);
        CloseHandle(handle);
        wait == 258
    }
}

/// 读 JSONL 文件为 Value 列表；文件不存在/空行/尚未写完整的尾行会被忽略。
pub fn read_jsonl(path: &Path) -> Vec<Value> {
    let Ok(text) = fs::read_to_string(path) else {
        return Vec::new();
    };
    text.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .collect()
}

pub fn events_named(path: &Path, event: &str) -> Vec<Value> {
    read_jsonl(path)
        .into_iter()
        .filter(|v| v.get("event").and_then(Value::as_str) == Some(event))
        .collect()
}

/// 轮询直到 JSONL 中出现 `event` 事件（取第一条）。
pub fn wait_for_event(path: &Path, event: &str, timeout: Duration) -> Option<Value> {
    wait_for(timeout, || events_named(path, event).into_iter().next())
}

/// 轮询直到 `event` 事件累计至少 `min` 条，返回当时的全部该事件。
pub fn wait_for_event_count(
    path: &Path,
    event: &str,
    min: usize,
    timeout: Duration,
) -> Option<Vec<Value>> {
    wait_for(timeout, || {
        let all = events_named(path, event);
        (all.len() >= min).then_some(all)
    })
}

#[derive(Debug, Clone)]
pub struct HttpReply {
    pub status: u16,
    pub body: String,
}

fn invalid_input(message: String) -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::InvalidInput, message)
}

/// 用 std TcpStream 发一个最简 GET 请求并读取完整响应（`Connection: close`）。
pub fn http_get(host: &str, port: u16, path: &str) -> std::io::Result<HttpReply> {
    let addr = (host, port)
        .to_socket_addrs()?
        .next()
        .ok_or_else(|| invalid_input(format!("无法解析 {host}:{port}")))?;
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(3))?;
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    stream.set_write_timeout(Some(Duration::from_secs(5)))?;
    let request = format!(
        "GET {path} HTTP/1.1\r\nHost: {host}:{port}\r\nAccept: */*\r\nConnection: close\r\n\r\n"
    );
    stream.write_all(request.as_bytes())?;
    stream.flush()?;
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw)?;
    let text = String::from_utf8_lossy(&raw).into_owned();
    let (head, body) = text
        .split_once("\r\n\r\n")
        .ok_or_else(|| invalid_input(format!("HTTP 响应缺少头部分隔: {host}:{port}{path}")))?;
    let status = head
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse::<u16>().ok())
        .unwrap_or(0);
    let body_text = if head.lines().any(|line| {
        let lower = line.to_ascii_lowercase();
        lower.starts_with("transfer-encoding:") && lower.contains("chunked")
    }) {
        decode_chunked(body).unwrap_or_else(|| body.to_string())
    } else {
        body.to_string()
    };
    Ok(HttpReply {
        status,
        body: body_text,
    })
}

/// 解码 HTTP/1.1 `Transfer-Encoding: chunked` 响应体（Node 的 http 服务默认用 chunked）。
fn decode_chunked(body: &str) -> Option<String> {
    let bytes = body.as_bytes();
    let mut pos = 0usize;
    let mut out: Vec<u8> = Vec::new();
    loop {
        let line_end = body[pos..].find("\r\n")? + pos;
        let size_text = body[pos..line_end].split(';').next()?.trim();
        let size = usize::from_str_radix(size_text, 16).ok()?;
        pos = line_end + 2;
        if size == 0 {
            break;
        }
        if pos + size > bytes.len() {
            return None;
        }
        out.extend_from_slice(&bytes[pos..pos + size]);
        pos += size;
        if bytes.get(pos..pos + 2) == Some(&b"\r\n"[..]) {
            pos += 2;
        } else {
            return None;
        }
    }
    Some(String::from_utf8_lossy(&out).into_owned())
}

/// 解析只含 `http://host:port/path?query` 的 URL 并发 GET（不引入 url crate）。
pub fn http_get_url(url: &str) -> std::io::Result<HttpReply> {
    let rest = url
        .strip_prefix("http://")
        .ok_or_else(|| invalid_input(format!("只支持 http:// URL，收到: {url}")))?;
    let (authority, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    };
    let (host, port) = match authority.rsplit_once(':') {
        Some((h, p)) => (
            h,
            p.parse::<u16>()
                .map_err(|_| invalid_input(format!("端口不合法: {url}")))?,
        ),
        None => (authority, 80),
    };
    http_get(host, port, path)
}

/// 轮询 URL 直到返回 HTTP 200。
pub fn wait_for_http_ok(url: &str, timeout: Duration) -> Option<HttpReply> {
    wait_for(timeout, || {
        http_get_url(url).ok().filter(|reply| reply.status == 200)
    })
}

/// `tests/fake-dsh/fake-dsh.mjs` 的绝对路径。
pub fn fake_dsh_script() -> PathBuf {
    repo_root()
        .join("tests")
        .join("fake-dsh")
        .join("fake-dsh.mjs")
}

/// 平台可直接当 `dshPath` 用的 fake-dsh 入口：Unix 是 chmod +x 的 .mjs（shebang），Windows 是 .cmd。
pub fn fake_dsh_entry() -> PathBuf {
    #[cfg(windows)]
    {
        repo_root()
            .join("tests")
            .join("fake-dsh")
            .join("fake-dsh.cmd")
    }
    #[cfg(not(windows))]
    {
        fake_dsh_script()
    }
}

/// 用当前 PATH 上的 node 显式跑 fake-dsh.mjs 的 Command（跨平台，无 shell 转义问题）。
pub fn fake_dsh_command(args: &[&str]) -> Command {
    let mut cmd = Command::new("node");
    cmd.arg(fake_dsh_script());
    cmd.args(args);
    cmd
}
