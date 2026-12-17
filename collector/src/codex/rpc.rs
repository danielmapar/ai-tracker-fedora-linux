//! Bounded, short-lived Codex JSON-RPC over standard input and output.
use crate::system::{tool, RPC_READ};
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::Instant;

/// Cap stdio RPC lines (2 MiB).
const MAX_CODEX_MSG: usize = 2 * 1024 * 1024;
/// Bound stdio RPC reader queue depth.
const MAX_STDIO_QUEUE: usize = 32;

/// Typed RPC error classification: raw peer messages NEVER escape into NDJSON or cached snapshots.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RpcError {
    Unavailable,
    TimedOut,
    Unauthorized,
    RateLimited,
    Failed,
}

impl RpcError {
    pub const fn code(self) -> &'static str {
        match self {
            RpcError::Unavailable => "unavailable",
            RpcError::TimedOut => "timed_out",
            RpcError::Unauthorized => "unauthorized",
            RpcError::RateLimited => "rate_limited",
            RpcError::Failed => "failed",
        }
    }

    pub fn limits_message(self) -> &'static str {
        match self {
            RpcError::Unavailable => "Codex is not reachable",
            RpcError::TimedOut => "Could not read limits: timed out",
            RpcError::Unauthorized => "Could not read limits: sign in to Codex",
            RpcError::RateLimited => "Could not read limits: rate limited",
            RpcError::Failed => "Could not read limits",
        }
    }

    pub fn tokens_message(self) -> &'static str {
        match self {
            RpcError::Unavailable => "Codex is not reachable",
            RpcError::TimedOut => "Codex token totals did not load: timed out",
            RpcError::Unauthorized => "Codex token totals did not load: sign in to Codex",
            RpcError::RateLimited => "Codex token totals did not load: rate limited",
            RpcError::Failed => "Codex token totals did not load",
        }
    }
}

pub(crate) fn classify_rpc_error(code: Option<i64>, message: &str) -> RpcError {
    let lower = message.to_ascii_lowercase();
    if code == Some(401)
        || code == Some(403)
        || lower.contains("unauthorized")
        || lower.contains("not signed in")
        || lower.contains("auth")
    {
        RpcError::Unauthorized
    } else if code == Some(429)
        || lower.contains("rate limit")
        || lower.contains("too many requests")
    {
        RpcError::RateLimited
    } else if lower.contains("timeout") || lower.contains("timed out") || lower.contains("deadline")
    {
        RpcError::TimedOut
    } else if lower.contains("unreachable")
        || lower.contains("connect")
        || lower.contains("offline")
    {
        RpcError::Unavailable
    } else {
        RpcError::Failed
    }
}

pub(crate) struct Rpc {
    child: Child,
    stdin: ChildStdin,
    rx: mpsc::Receiver<Result<String, RpcError>>,
}

impl Rpc {
    pub(crate) fn private(deadline: Instant) -> Result<Rpc, RpcError> {
        if Instant::now() >= deadline {
            return Err(RpcError::TimedOut);
        }
        let mut child = Command::new(tool("codex"))
            .args(["app-server", "--stdio"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|_| RpcError::Unavailable)?;
        let stdin = child.stdin.take().ok_or(RpcError::Unavailable)?;
        let stdout = child.stdout.take().ok_or(RpcError::Unavailable)?;
        let (tx, rx) = mpsc::sync_channel::<Result<String, RpcError>>(MAX_STDIO_QUEUE);
        thread::spawn(move || {
            let mut reader = BufReader::with_capacity(16 * 1024, stdout);
            let mut buf = Vec::with_capacity(4096);
            loop {
                buf.clear();
                match read_bounded_line(&mut reader, &mut buf, MAX_CODEX_MSG) {
                    Ok(true) => match String::from_utf8(std::mem::take(&mut buf)) {
                        Ok(line) => {
                            if tx.send(Ok(line)).is_err() {
                                break;
                            }
                        }
                        Err(_) => {
                            let _ = tx.send(Err(RpcError::Failed));
                            break;
                        }
                    },
                    Ok(false) => break,
                    Err(e) => {
                        let _ = tx.send(Err(e));
                        break;
                    }
                }
            }
        });
        Ok(Self { child, stdin, rx })
    }

    pub(crate) fn send(&mut self, msg: &Value, deadline: Instant) -> Result<(), RpcError> {
        if Instant::now() >= deadline {
            return Err(RpcError::TimedOut);
        }
        writeln!(self.stdin, "{msg}").map_err(|_| RpcError::Unavailable)
    }

    fn recv(&mut self, deadline: Instant) -> Result<Value, RpcError> {
        let step_deadline = deadline.min(Instant::now() + RPC_READ);
        let left = step_deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(RpcError::TimedOut);
        }
        match self.rx.recv_timeout(left) {
            Ok(Ok(line)) => serde_json::from_str(&line).map_err(|_| RpcError::Failed),
            Ok(Err(e)) => Err(e),
            Err(mpsc::RecvTimeoutError::Timeout) => Err(RpcError::TimedOut),
            Err(mpsc::RecvTimeoutError::Disconnected) => Err(RpcError::Unavailable),
        }
    }

    pub(crate) fn call(
        &mut self,
        id: u64,
        method: &str,
        params: Value,
        deadline: Instant,
    ) -> Result<Value, RpcError> {
        self.send(
            &json!({ "id": id, "method": method, "params": params }),
            deadline,
        )?;
        loop {
            let (reply_id, result) = self.response(deadline)?;
            if reply_id == id {
                return result;
            }
        }
    }

    /// Skip notifications without extending the request deadline.
    pub(crate) fn response(
        &mut self,
        deadline: Instant,
    ) -> Result<(u64, Result<Value, RpcError>), RpcError> {
        loop {
            let mut msg = self.recv(deadline)?;
            let Some(id) = msg["id"].as_u64() else {
                continue;
            };
            let result = if let Some(err) = msg.get("error") {
                Err(classify_rpc_error(
                    err["code"].as_i64(),
                    err["message"].as_str().unwrap_or(""),
                ))
            } else {
                msg.get_mut("result")
                    .map(Value::take)
                    .ok_or(RpcError::Unavailable)
            };
            return Ok((id, result));
        }
    }

    pub(crate) fn init(&mut self, deadline: Instant) -> Result<(), RpcError> {
        self.call(
            0,
            "initialize",
            json!({
                "clientInfo": { "name": "agent_usage", "version": env!("CARGO_PKG_VERSION") },
                "capabilities": { "experimentalApi": true },
            }),
            deadline,
        )?;
        self.send(&json!({ "method": "initialized" }), deadline)
    }
}

impl Drop for Rpc {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn read_bounded_line<R: BufRead>(
    r: &mut R,
    out: &mut Vec<u8>,
    max_bytes: usize,
) -> Result<bool, RpcError> {
    let mut read_any = false;
    loop {
        let buf = r.fill_buf().map_err(|_| RpcError::Unavailable)?;
        if buf.is_empty() {
            return Ok(read_any);
        }
        read_any = true;
        if let Some(nl) = memchr::memchr(b'\n', buf) {
            if out.len().saturating_add(nl) > max_bytes {
                return Err(RpcError::Failed);
            }
            out.extend_from_slice(&buf[..nl]);
            r.consume(nl + 1);
            if out.last() == Some(&b'\r') {
                out.pop();
            }
            return Ok(true);
        }
        if out.len().saturating_add(buf.len()) > max_bytes {
            return Err(RpcError::Failed);
        }
        out.extend_from_slice(buf);
        let n = buf.len();
        r.consume(n);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rpc_error_classification_never_echoes_raw_peer_text() {
        let e = classify_rpc_error(Some(-32000), "CANARY_SECRET sk-live-123 user@example.com");
        assert_eq!(e, RpcError::Failed);
        assert!(!e.limits_message().contains("CANARY_SECRET"));
        assert!(!e.tokens_message().contains("sk-live-123"));
        assert_eq!(
            classify_rpc_error(Some(429), "too many requests"),
            RpcError::RateLimited
        );
        assert_eq!(
            classify_rpc_error(Some(401), "unauthorized"),
            RpcError::Unauthorized
        );
    }

    #[test]
    fn stdio_limits_lines_and_accepts_crlf() {
        let mut buf = Vec::new();
        assert!(read_bounded_line(&mut &b"abc\r\n"[..], &mut buf, 4).unwrap());
        assert_eq!(buf, b"abc");
        buf.clear();
        assert_eq!(
            read_bounded_line(&mut &b"abcde"[..], &mut buf, 4),
            Err(RpcError::Failed)
        );
    }
}
