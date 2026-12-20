//! 极简同步 HTTP 客户端（CLI 访问本地 API 用，不引入 reqwest）。

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::time::Duration;

#[derive(Clone, Debug)]
pub struct HttpResponse {
    pub status: u16,
    pub body: String,
}

/// 解析 HTTP 响应字节（支持 chunked）。返回 (status, body)。
pub fn parse_http_response(raw: &[u8]) -> Result<HttpResponse, String> {
    let header_end =
        find_subslice(raw, b"\r\n\r\n").ok_or_else(|| "HTTP 响应缺少头部结束标记".to_string())?;
    let head = String::from_utf8_lossy(&raw[..header_end]);
    let mut lines = head.split("\r\n");
    let status_line = lines.next().unwrap_or("");
    let status = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse::<u16>().ok())
        .ok_or_else(|| format!("无法解析 HTTP 状态行：{}", status_line))?;
    let mut chunked = false;
    let mut content_length: Option<usize> = None;
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            let k = k.trim().to_ascii_lowercase();
            let v = v.trim();
            match k.as_str() {
                "transfer-encoding" => {
                    if v.to_ascii_lowercase().contains("chunked") {
                        chunked = true;
                    }
                }
                "content-length" => {
                    content_length = v.parse::<usize>().ok();
                }
                _ => {}
            }
        }
    }
    let body_bytes = &raw[header_end + 4..];
    let body = if chunked {
        decode_chunked(body_bytes)?
    } else if let Some(len) = content_length {
        if body_bytes.len() >= len {
            body_bytes[..len].to_vec()
        } else {
            body_bytes.to_vec()
        }
    } else {
        body_bytes.to_vec()
    };
    Ok(HttpResponse {
        status,
        body: String::from_utf8_lossy(&body).to_string(),
    })
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn decode_chunked(mut data: &[u8]) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    loop {
        let line_end = find_subslice(data, b"\r\n")
            .ok_or_else(|| "chunked 响应格式错误（缺少长度行）".to_string())?;
        let size_line = String::from_utf8_lossy(&data[..line_end]);
        let size_hex = size_line.split(';').next().unwrap_or("").trim();
        let size = usize::from_str_radix(size_hex, 16)
            .map_err(|_| format!("chunked 块长度无效：{}", size_hex))?;
        data = &data[line_end + 2..];
        if size == 0 {
            break;
        }
        if data.len() < size {
            return Err("chunked 响应被截断".to_string());
        }
        out.extend_from_slice(&data[..size]);
        data = &data[size..];
        if data.starts_with(b"\r\n") {
            data = &data[2..];
        }
    }
    Ok(out)
}

/// 发送 HTTP 请求到 127.0.0.1:<port>，返回状态码与响应体。
/// 连接失败返回便于阅读的中文错误。
pub fn request(
    port: u16,
    method: &str,
    path: &str,
    body: Option<&str>,
    connect_timeout: Duration,
    read_timeout: Duration,
) -> Result<HttpResponse, String> {
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let mut stream = TcpStream::connect_timeout(&addr, connect_timeout)
        .map_err(|e| format!("无法连接启动器 API（http://127.0.0.1:{}）：{}", port, e))?;
    let _ = stream.set_read_timeout(Some(read_timeout));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(10)));
    let body_bytes = body.map(|b| b.as_bytes()).unwrap_or(&[]);
    let mut req = format!(
        "{} {} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nConnection: close\r\nAccept: application/json\r\n",
        method, path, port
    );
    if body.is_some() {
        req.push_str("Content-Type: application/json\r\n");
    }
    req.push_str(&format!("Content-Length: {}\r\n\r\n", body_bytes.len()));
    let mut full = req.into_bytes();
    full.extend_from_slice(body_bytes);
    stream
        .write_all(&full)
        .and_then(|_| stream.flush())
        .map_err(|e| format!("发送请求失败：{}", e))?;
    let mut raw = Vec::new();
    stream
        .read_to_end(&mut raw)
        .map_err(|e| format!("读取响应失败：{}", e))?;
    parse_http_response(&raw)
}

/// 从 API 错误响应体中提取 `{ "error": "..." }` 的 message。
pub fn error_message(body: &str) -> Option<String> {
    let v: serde_json::Value = serde_json::from_str(body).ok()?;
    v.get("error")
        .and_then(|e| e.as_str())
        .map(|s| s.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    #[test]
    fn parse_content_length_response() {
        let raw = b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 11\r\n\r\n{\"ok\":true}";
        let r = parse_http_response(raw).unwrap();
        assert_eq!(r.status, 200);
        assert_eq!(r.body, "{\"ok\":true}");
    }

    #[test]
    fn parse_chunked_response() {
        let raw = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n4\r\n{\"ok\r\n7\r\n\":true}\r\n0\r\n\r\n";
        let r = parse_http_response(raw).unwrap();
        assert_eq!(r.status, 200);
        assert_eq!(r.body, "{\"ok\":true}");
    }

    #[test]
    fn request_roundtrip_against_local_listener() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let handle = std::thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            let _ = sock.set_read_timeout(Some(Duration::from_secs(2)));
            let mut buf = [0u8; 4096];
            let mut raw = Vec::new();
            let mut content_length = 0usize;
            let mut header_end = None;
            loop {
                let n = sock.read(&mut buf).unwrap();
                if n == 0 {
                    break;
                }
                raw.extend_from_slice(&buf[..n]);
                if header_end.is_none() {
                    if let Some(pos) = find_subslice(&raw, b"\r\n\r\n") {
                        header_end = Some(pos);
                        let head = String::from_utf8_lossy(&raw[..pos]).to_ascii_lowercase();
                        for line in head.split("\r\n") {
                            if let Some(v) = line.strip_prefix("content-length:") {
                                content_length = v.trim().parse().unwrap_or(0);
                            }
                        }
                    }
                }
                if let Some(pos) = header_end {
                    if raw.len() >= pos + 4 + content_length {
                        break;
                    }
                }
            }
            let text = String::from_utf8_lossy(&raw).to_string();
            let body = if text.contains("POST /api/echo") {
                "{\"echo\":true}"
            } else {
                "{\"ok\":true}"
            };
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = sock.write_all(resp.as_bytes());
        });
        let r = request(
            port,
            "POST",
            "/api/echo",
            Some("{\"x\":1}"),
            Duration::from_secs(2),
            Duration::from_secs(2),
        )
        .unwrap();
        assert_eq!(r.status, 200);
        assert_eq!(r.body, "{\"echo\":true}");
        handle.join().unwrap();
    }

    #[test]
    fn error_message_extracts_json_error() {
        assert_eq!(
            error_message("{\"error\":\"坏了\"}").as_deref(),
            Some("坏了")
        );
        assert_eq!(error_message("not json"), None);
    }
}
