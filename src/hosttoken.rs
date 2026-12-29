//! 宿主凭据：进程启动时生成的 128 位随机 token（小写 hex），仅注入主 WebView，
//! 并在窗口控制请求的 `X-Launcher-Host-Token` 头中做常量时间校验。

use std::fmt;
use std::io;

/// 窗口控制请求必须携带的 HTTP 头名称（HTTP 头名不区分大小写，服务端取头时用小写）。
pub const HOST_TOKEN_HEADER: &str = "X-Launcher-Host-Token";
/// 注入到主 WebView 页面全局的变量名。
pub const HOST_TOKEN_GLOBAL: &str = "__LAUNCHER_HOST_TOKEN__";
/// 随机字节数（128 bit）。
pub const HOST_TOKEN_BYTES: usize = 16;
/// hex 编码后的长度。
pub const HOST_TOKEN_HEX_LEN: usize = HOST_TOKEN_BYTES * 2;

/// 启动器宿主凭据。
/// 故意不实现 Display / Serialize，Debug 脱敏，避免误入日志、配置或 API 输出。
#[derive(Clone, PartialEq, Eq)]
pub struct HostToken {
    hex: String,
}

impl HostToken {
    /// 用操作系统密码学随机源生成新的宿主凭据。
    pub fn generate() -> io::Result<Self> {
        let mut bytes = [0u8; HOST_TOKEN_BYTES];
        fill_random(&mut bytes)?;
        Ok(Self::from_bytes(bytes))
    }

    /// 从 16 个随机字节构造（小写 hex）；单测与固定向量使用。
    pub fn from_bytes(bytes: [u8; HOST_TOKEN_BYTES]) -> Self {
        const HEX: &[u8; 16] = b"0123456789abcdef";
        let mut hex = String::with_capacity(HOST_TOKEN_HEX_LEN);
        for b in bytes {
            hex.push(HEX[(b >> 4) as usize] as char);
            hex.push(HEX[(b & 0x0f) as usize] as char);
        }
        Self { hex }
    }

    /// hex 文本（32 个小写十六进制字符）。
    pub fn as_str(&self) -> &str {
        &self.hex
    }

    /// 常量时间比较候选值；长度或任一字节不同都返回 false。
    /// 只比较内容，不判断请求来源。
    pub fn verify(&self, candidate: &str) -> bool {
        constant_time_eq(self.hex.as_bytes(), candidate.as_bytes())
    }

    /// 校验请求头值：缺失一律失败。
    pub fn verify_header(&self, header_value: Option<&str>) -> bool {
        match header_value {
            Some(value) => self.verify(value),
            None => false,
        }
    }

    /// 主 WebView 文档开始时的初始化脚本（只由宿主注入主页面）。
    /// hex 仅含 `[0-9a-f]`，可直接放进字符串字面量。
    pub fn initialization_script(&self) -> String {
        format!("window.{HOST_TOKEN_GLOBAL} = \"{}\";", self.hex)
    }
}

impl fmt::Debug for HostToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("HostToken(<redacted>)")
    }
}

/// 常量时间字节比较：始终遍历两输入较长者的全部字节，再合并长度差。
pub fn constant_time_eq(expected: &[u8], candidate: &[u8]) -> bool {
    let mut diff = expected.len() ^ candidate.len();
    let n = expected.len().max(candidate.len());
    for i in 0..n {
        let a = expected.get(i).copied().unwrap_or(0);
        let b = candidate.get(i).copied().unwrap_or(0);
        diff |= (a ^ b) as usize;
    }
    std::hint::black_box(diff) == 0
}

#[cfg(unix)]
fn fill_random(buf: &mut [u8]) -> io::Result<()> {
    use std::io::Read;
    let mut source = std::fs::File::open("/dev/urandom")?;
    source.read_exact(buf)
}

#[cfg(windows)]
fn fill_random(buf: &mut [u8]) -> io::Result<()> {
    // 直接用系统 bcrypt 的 BCryptGenRandom，避免为随机数新增 Cargo feature/依赖。
    #[link(name = "bcrypt")]
    unsafe extern "system" {
        fn BCryptGenRandom(
            h_algorithm: *mut core::ffi::c_void,
            pb_buffer: *mut u8,
            cb_buffer: u32,
            dw_flags: u32,
        ) -> i32;
    }
    const BCRYPT_USE_SYSTEM_PREFERRED_RNG: u32 = 0x0000_0002;
    let len = u32::try_from(buf.len())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "随机缓冲过大"))?;
    // SAFETY: buf 是可写切片，长度已按 u32 传入；空算法句柄 + 系统首选 RNG 是文档允许的用法。
    let status = unsafe {
        BCryptGenRandom(
            core::ptr::null_mut(),
            buf.as_mut_ptr(),
            len,
            BCRYPT_USE_SYSTEM_PREFERRED_RNG,
        )
    };
    if status >= 0 {
        Ok(())
    } else {
        Err(io::Error::other(format!(
            "BCryptGenRandom 失败（NTSTATUS 0x{:08x}）",
            status as u32
        )))
    }
}

#[cfg(not(any(unix, windows)))]
fn fill_random(_buf: &mut [u8]) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "当前平台没有可用的系统随机源",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn from_bytes_encodes_lowercase_hex() {
        let zero = HostToken::from_bytes([0u8; 16]);
        assert_eq!(zero.as_str(), "00000000000000000000000000000000");
        let mixed = HostToken::from_bytes([
            0x0f, 0xf0, 0x12, 0x34, 0x56, 0x78, 0x9a, 0xbc, 0xde, 0xde, 0xad, 0xbe, 0xef, 0x00,
            0xff, 0x7f,
        ]);
        assert_eq!(mixed.as_str(), "0ff0123456789abcdedeadbeef00ff7f");
        assert_eq!(mixed.as_str().len(), HOST_TOKEN_HEX_LEN);
    }

    #[test]
    fn generate_returns_32_hex_chars_and_differs_each_time() {
        let a = HostToken::generate().expect("系统随机源应可用");
        let b = HostToken::generate().expect("系统随机源应可用");
        assert_eq!(a.as_str().len(), 32);
        assert!(
            a.as_str()
                .bytes()
                .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
        );
        assert_ne!(a, b);
    }

    #[test]
    fn verify_accepts_only_exact_token() {
        let token = HostToken::generate().expect("系统随机源应可用");
        let hex = token.as_str().to_string();
        assert!(token.verify(&hex));
        assert!(!token.verify(""));
        assert!(!token.verify(&hex.to_uppercase()));
        assert!(!token.verify(&format!("{hex}0")));
        assert!(!token.verify(&hex[..31]));
        let mut wrong = hex.clone();
        wrong.replace_range(31..32, if hex.ends_with('0') { "1" } else { "0" });
        assert!(!token.verify(&wrong));
    }

    #[test]
    fn verify_header_requires_present_valid_value() {
        let token = HostToken::from_bytes([0xab; 16]);
        assert!(token.verify_header(Some(token.as_str())));
        assert!(!token.verify_header(None));
        assert!(!token.verify_header(Some("")));
        assert!(!token.verify_header(Some("not-the-token")));
    }

    #[test]
    fn constant_time_eq_handles_length_and_content_mismatch() {
        assert!(constant_time_eq(b"", b""));
        assert!(constant_time_eq(b"abc", b"abc"));
        assert!(!constant_time_eq(b"abc", b"abd"));
        assert!(!constant_time_eq(b"abc", b"ab"));
        assert!(!constant_time_eq(b"ab", b"abc"));
        assert!(!constant_time_eq(b"\0", b""));
    }

    #[test]
    fn header_name_and_global_match_host_contract() {
        assert_eq!(HOST_TOKEN_HEADER, "X-Launcher-Host-Token");
        assert_eq!(HOST_TOKEN_GLOBAL, "__LAUNCHER_HOST_TOKEN__");
    }

    #[test]
    fn initialization_script_injects_token_global() {
        let token = HostToken::from_bytes([0x5a; 16]);
        let script = token.initialization_script();
        assert_eq!(
            script,
            "window.__LAUNCHER_HOST_TOKEN__ = \"5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a\";"
        );
    }

    #[test]
    fn debug_does_not_leak_token() {
        let token = HostToken::from_bytes([0xcd; 16]);
        let debug = format!("{token:?}");
        assert_eq!(debug, "HostToken(<redacted>)");
        assert!(!debug.contains(token.as_str()));
    }
}
