//! SSE streaming for chat turns.
//!
//! One event is `event: <name>\ndata: <json>\n\n`. All writes go through
//! a single mutex so a heartbeat thread can share the socket with the
//! turn thread without interleaving frames. The stream has no
//! `Content-Length`; the client reads until the connection closes.

use super::ApiError;
use hatch_mcp::http_proto::write_json;
use std::io::Write;
use std::net::TcpStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// The header that names a request, in every reply and in the log line.
pub const REQUEST_ID: &str = "X-Request-Id";

/// The reason phrase for each status the API answers with.
pub fn reason(status: u16) -> &'static str {
    match status {
        201 => "Created",
        202 => "Accepted",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        409 => "Conflict",
        429 => "Too Many Requests",
        499 => "Client Closed Request",
        500 => "Internal Server Error",
        503 => "Service Unavailable",
        _ => "OK",
    }
}

/// Answer with an error body; returns the status for the log line. A
/// failed write is swallowed (the client is gone).
pub fn write_error(stream: &mut TcpStream, e: &ApiError, request_id: &str) -> u16 {
    let mut headers = vec![(REQUEST_ID, request_id)];
    match e.status {
        401 => headers.push(("WWW-Authenticate", "Bearer")),
        429 => headers.push(("Retry-After", "1")),
        _ => {}
    }
    let body = e.to_json(request_id).to_string();
    let _ = write_json(stream, e.status, reason(e.status), &headers, &body);
    e.status
}

/// `: ping` heartbeat interval for SSE streams.
const HEARTBEAT_SECS: u64 = 15;

/// An SSE stream over a socket. Cloneable: the heartbeat thread holds
/// a clone while the turn thread writes events.
#[derive(Clone)]
pub struct SseWriter {
    stream: Arc<Mutex<TcpStream>>,
    last_write: Arc<Mutex<Instant>>,
}

impl SseWriter {
    /// Write the SSE response headers on `stream` and take ownership of
    /// a clone for event writes.
    pub fn start(stream: &mut TcpStream, request_id: &str) -> std::io::Result<Self> {
        let head = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\n{REQUEST_ID}: {request_id}\r\nConnection: close\r\n\r\n"
        );
        stream.write_all(head.as_bytes())?;
        stream.flush()?;
        let clone = stream.try_clone()?;
        Ok(SseWriter {
            stream: Arc::new(Mutex::new(clone)),
            last_write: Arc::new(Mutex::new(Instant::now())),
        })
    }

    /// One `event: <name>` frame with a JSON payload.
    pub fn event(&self, name: &str, data: &str) -> std::io::Result<()> {
        let frame = format!("event: {name}\ndata: {data}\n\n");
        let mut stream = self.stream.lock().unwrap();
        stream.write_all(frame.as_bytes())?;
        stream.flush()?;
        *self.last_write.lock().unwrap() = Instant::now();
        Ok(())
    }

    /// One `event: <name>` frame with a JSON payload and an SSE `id`,
    /// so a reconnecting client resumes after it (task 5): the id is
    /// the event's sequence, and the client replays from it.
    pub fn event_with_id(&self, id: i64, name: &str, data: &str) -> std::io::Result<()> {
        let frame = format!("id: {id}\nevent: {name}\ndata: {data}\n\n");
        let mut stream = self.stream.lock().unwrap();
        stream.write_all(frame.as_bytes())?;
        stream.flush()?;
        *self.last_write.lock().unwrap() = Instant::now();
        Ok(())
    }

    /// One SSE comment line (used for the `: connected` opener).
    pub fn comment(&self, text: &str) -> std::io::Result<()> {
        let frame = format!(": {text}\n\n");
        let mut stream = self.stream.lock().unwrap();
        stream.write_all(frame.as_bytes())?;
        stream.flush()?;
        *self.last_write.lock().unwrap() = Instant::now();
        Ok(())
    }

    /// Spawn a heartbeat thread: `: ping` whenever no event has been
    /// written for [`HEARTBEAT_SECS`]. The thread exits when `stop` is
    /// set; a failed write (client gone) also ends it.
    pub fn heartbeat(&self, stop: Arc<AtomicBool>) -> JoinHandle<()> {
        let writer = self.clone();
        std::thread::spawn(move || {
            while !stop.load(Ordering::SeqCst) {
                std::thread::sleep(Duration::from_secs(1));
                if stop.load(Ordering::SeqCst) {
                    break;
                }
                let idle = writer.last_write.lock().unwrap().elapsed();
                if idle >= Duration::from_secs(HEARTBEAT_SECS) {
                    let mut stream = writer.stream.lock().unwrap();
                    if stream.write_all(b": ping\n\n").is_err() {
                        break;
                    }
                    if stream.flush().is_err() {
                        break;
                    }
                    *writer.last_write.lock().unwrap() = Instant::now();
                }
            }
        })
    }
}
