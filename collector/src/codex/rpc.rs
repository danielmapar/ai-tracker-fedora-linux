//! Codex app-server JSON-RPC transport: `SO_PEERCRED`-verified Unix WebSocket and bounded
//! stdio fallback under a single absolute monotonic deadline, with typed error classification.

use crate::system::{home, tool, RPC_READ};
use crate::unix_socket::{connect_unix_nonblocking, ws_config, DeadlineStream};
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::Instant;

/// Cap WebSocket messages and stdio RPC lines (2 MiB).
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

/// JSON-RPC client to a Codex app-server: background service control socket (WebSocket) or
/// private short-lived `codex app-server` over stdio.
pub(crate) enum Rpc {
    Ws(Box<tungstenite::WebSocket<DeadlineStream>>),
    Stdio {
        child: Child,
        stdin: ChildStdin,
        rx: mpsc::Receiver<Result<String, RpcError>>,
    },
}

impl Rpc {
    pub(crate) fn daemon_at(path: &Path, deadline: Instant) -> Result<Rpc, RpcError> {
        let inner = connect_unix_nonblocking(path, deadline).map_err(|e| {
            if e.kind() == std::io::ErrorKind::TimedOut {
                RpcError::TimedOut
            } else {
                RpcError::Unavailable
            }
        })?;
        let stream = DeadlineStream::new(inner, deadline);
        let (ws, _) = tungstenite::client::client_with_config(
            "ws://localhost/rpc",
            stream,
            Some(ws_config(MAX_CODEX_MSG)),
        )
        .map_err(|e| match e {
            tungstenite::HandshakeError::Failure(tungstenite::Error::Io(ref io_e))
                if io_e.kind() == std::io::ErrorKind::TimedOut =>
            {
                RpcError::TimedOut
            }
            _ => RpcError::Unavailable,
        })?;
        Ok(Rpc::Ws(Box::new(ws)))
    }

    pub(crate) fn daemon(deadline: Instant) -> Result<Rpc, RpcError> {
        let path = home().join(".codex/app-server-control/app-server-control.sock");
        Self::daemon_at(&path, deadline)
    }

    pub(crate) fn private(deadline: Instant) -> Result<Rpc, RpcError> {
        if Instant::now() >= deadline {
            return Err(RpcError::TimedOut);
        }
        let mut child = Command::new(tool("codex"))
            .arg("app-server")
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
        Ok(Rpc::Stdio { child, stdin, rx })
    }

    pub(crate) fn send(&mut self, msg: &Value, deadline: Instant) -> Result<(), RpcError> {
        if Instant::now() >= deadline {
            return Err(RpcError::TimedOut);
        }
        let s = msg.to_string();
        match self {
            Rpc::Ws(ws) => {
                ws.get_mut().set_deadline(deadline);
                ws.send(tungstenite::Message::Text(s)).map_err(|e| match e {
                    tungstenite::Error::Io(ref io_e)
                        if io_e.kind() == std::io::ErrorKind::TimedOut =>
                    {
                        RpcError::TimedOut
                    }
                    _ => RpcError::Unavailable,
                })
            }
            Rpc::Stdio { stdin, .. } => stdin
                .write_all(s.as_bytes())
                .and_then(|_| stdin.write_all(b"\n"))
                .and_then(|_| stdin.flush())
                .map_err(|_| RpcError::Unavailable),
        }
    }

    fn recv(&mut self, deadline: Instant) -> Result<Value, RpcError> {
        let step_deadline = deadline.min(Instant::now() + RPC_READ);
        match self {
            Rpc::Ws(ws) => loop {
                let now_i = Instant::now();
                if now_i >= deadline || now_i >= step_deadline {
                    return Err(RpcError::TimedOut);
                }
                ws.get_mut().set_deadline(step_deadline);
                match ws.read() {
                    Ok(tungstenite::Message::Text(t)) => {
                        return serde_json::from_str(&t).map_err(|_| RpcError::Failed);
                    }
                    Ok(tungstenite::Message::Close(_)) => return Err(RpcError::Unavailable),
                    Ok(_) => continue,
                    Err(tungstenite::Error::Io(ref io_e))
                        if io_e.kind() == std::io::ErrorKind::TimedOut =>
                    {
                        return Err(RpcError::TimedOut);
                    }
                    Err(_) => return Err(RpcError::Unavailable),
                }
            },
            Rpc::Stdio { rx, .. } => {
                let left = step_deadline.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    return Err(RpcError::TimedOut);
                }
                match rx.recv_timeout(left) {
                    Ok(Ok(line)) => serde_json::from_str(&line).map_err(|_| RpcError::Failed),
                    Ok(Err(e)) => Err(e),
                    Err(mpsc::RecvTimeoutError::Timeout) => Err(RpcError::TimedOut),
                    Err(mpsc::RecvTimeoutError::Disconnected) => Err(RpcError::Unavailable),
                }
            }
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
            let m = self.recv(deadline)?;
            if m["id"].as_u64() == Some(id) {
                if let Some(err) = m.get("error") {
                    return Err(classify_rpc_error(
                        err["code"].as_i64(),
                        err["message"].as_str().unwrap_or(""),
                    ));
                }
                let Some(result) = m.get("result") else {
                    return Err(RpcError::Unavailable);
                };
                return Ok(result.clone());
            }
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
        if let Rpc::Stdio { child, .. } = self {
            let _ = child.kill();
            let _ = child.wait();
        }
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
    use crate::cache::unique_test_dir;
    use std::fs;
    use std::os::unix::net::UnixListener;
    use std::time::Duration;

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
    fn stalled_codex_socket_honors_single_absolute_deadline() {
        let dir = unique_test_dir("au-codex-stall");
        let sock = dir.join("stall.sock");
        let _listener = UnixListener::bind(&sock).unwrap();
        let t0 = Instant::now();
        let deadline = t0 + Duration::from_millis(50);
        let res = Rpc::daemon_at(&sock, deadline);
        let elapsed = t0.elapsed();
        assert!(matches!(res, Err(RpcError::TimedOut)));
        assert!(
            elapsed < Duration::from_millis(160),
            "stalled Codex connect/upgrade took {elapsed:?}"
        );
        let _ = fs::remove_dir_all(&dir);
    }
}
