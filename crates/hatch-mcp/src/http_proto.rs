//! Low-level HTTP/1.1 pieces for the MCP streamable-HTTP server:
//! request parsing, response writing, bearer-token comparison and
//! session-id generation. Nothing here knows about MCP or the tool
//! registry — see [`crate::http_server`] and [`crate::http_routes`].

use std::io::{BufRead, Read, Write};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::SystemTime;

use serde_json::Value;

/// A bidirectional byte stream (plain TCP or a rustls-wrapped one).
/// A trait object can only have one non-auto trait, so `dyn Read +
/// Write` is not expressible — this single trait is the combination.
pub trait IoStream: Read + Write {}

impl<T: Read + Write> IoStream for T {}

/// Largest request body accepted (1 MiB). Larger bodies get 413.
pub const MAX_BODY_BYTES: usize = 1024 * 1024;

/// One parsed HTTP request (request line + headers + body).
pub struct HttpRequest {
    pub method: String,
    pub path: String,
    /// Raw query string (after the `?`), without the leading `?`.
    /// Empty when the request line carries no query.
    pub query: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl HttpRequest {
    /// Case-insensitive header lookup.
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    /// One query parameter, percent-decoded (`+` reads as a space).
    /// Returns the first value when the parameter repeats.
    pub fn query_param(&self, name: &str) -> Option<String> {
        self.query.split('&').find_map(|pair| {
            let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
            if k == name {
                Some(percent_decode(v))
            } else {
                None
            }
        })
    }

    pub fn session_id(&self) -> Option<&str> {
        self.header("mcp-session-id")
    }

    /// First 8 chars of the session id, for logs (never the full id).
    pub fn session_short(&self) -> String {
        self.session_id()
            .map(|s| s.chars().take(8).collect())
            .unwrap_or_default()
    }
}

/// Parse one HTTP/1.1 request from `reader`. Bodies are read by
/// `Content-Length` only (no chunked encoding); a missing length means
/// an empty body. Bodies over [`MAX_BODY_BYTES`] are rejected.
pub fn parse_request(reader: &mut impl BufRead) -> std::io::Result<HttpRequest> {
    let mut line = String::new();
    reader.read_line(&mut line)?;
    if line.trim().is_empty() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "empty request line",
        ));
    }
    let mut parts = line.split_whitespace();
    let method = parts.next().unwrap_or("").to_string();
    let raw_path = parts.next().unwrap_or("").to_string();
    if method.is_empty() || raw_path.is_empty() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "malformed request line",
        ));
    }
    let (path, query) = match raw_path.split_once('?') {
        Some((p, q)) => (p.to_string(), q.to_string()),
        None => (raw_path.clone(), String::new()),
    };
    let mut headers = Vec::new();
    loop {
        line.clear();
        reader.read_line(&mut line)?;
        let trimmed = line.trim_end();
        if trimmed.is_empty() {
            break;
        }
        if let Some((k, v)) = trimmed.split_once(':') {
            headers.push((k.trim().to_string(), v.trim().to_string()));
        }
    }
    let len: usize = headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("content-length"))
        .and_then(|(_, v)| v.parse().ok())
        .unwrap_or(0);
    if len > MAX_BODY_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "request body too large",
        ));
    }
    let mut body = vec![0u8; len];
    reader.read_exact(&mut body)?;
    Ok(HttpRequest {
        method,
        path,
        query,
        headers,
        body,
    })
}

/// Minimal percent-decoding for query values: `%XX` hex escapes and
/// `+` as a space. Malformed escapes are left as-is.
fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                let hex = |b: u8| match b {
                    b'0'..=b'9' => Some(b - b'0'),
                    b'a'..=b'f' => Some(b - b'a' + 10),
                    b'A'..=b'F' => Some(b - b'A' + 10),
                    _ => None,
                };
                match (hex(bytes[i + 1]), hex(bytes[i + 2])) {
                    (Some(h), Some(l)) => {
                        out.push(h * 16 + l);
                        i += 3;
                    }
                    _ => {
                        out.push(bytes[i]);
                        i += 1;
                    }
                }
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Generate a random session id: 16 bytes from `/dev/urandom`, hex.
/// Falls back to time + pid + counter when urandom is unavailable.
pub fn new_session_id() -> String {
    let mut bytes = [0u8; 16];
    if let Ok(mut f) = std::fs::File::open("/dev/urandom") {
        if f.read_exact(&mut bytes).is_ok() {
            return bytes.iter().map(|b| format!("{b:02x}")).collect();
        }
    }
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let t = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("{t:x}-{n:x}-{}", std::process::id())
}

/// Constant-time bearer-token comparison (no early exit on the first
/// differing byte; the length check happens before comparing).
pub fn bearer_ok(req: &HttpRequest, token: &str) -> bool {
    let Some(auth) = req.header("authorization") else {
        return false;
    };
    let Some(given) = auth.strip_prefix("Bearer ") else {
        return false;
    };
    let (a, b) = (given.as_bytes(), token.as_bytes());
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// Write one HTTP/1.1 response (headers + body, `Connection: close`).
/// Generic over the writer so the MCP HTTP server can serve plain TCP
/// and rustls-wrapped connections through the same code (and the daemon
/// API server reuses this for its own `TcpStream`). Takes `&mut dyn
/// Write` so both concrete streams and trait objects pass.
pub fn write_response(
    stream: &mut dyn Write,
    status: u16,
    reason: &str,
    headers: &[(&str, &str)],
    body: &[u8],
) -> std::io::Result<()> {
    let mut head = format!("HTTP/1.1 {status} {reason}\r\n");
    for (k, v) in headers {
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    head.push_str(&format!(
        "Content-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    ));
    stream.write_all(head.as_bytes())?;
    stream.write_all(body)?;
    stream.flush()
}

/// Write a JSON body with the given status.
pub fn write_json(
    stream: &mut dyn Write,
    status: u16,
    reason: &str,
    extra: &[(&str, &str)],
    body: &str,
) -> std::io::Result<()> {
    let mut headers: Vec<(&str, &str)> = vec![("Content-Type", "application/json")];
    headers.extend_from_slice(extra);
    write_response(stream, status, reason, &headers, body.as_bytes())
}

/// One JSON-RPC error object, serialized.
pub fn rpc_error(id: &Value, code: i64, message: &str) -> String {
    serde_json::json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
        .to_string()
}

#[cfg(test)]
#[path = "../tests/unit/http_proto.rs"]
mod tests;
