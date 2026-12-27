//! JSON-RPC-over-stdio framing and request/response correlation, generic
//! over already-open reader/writer halves so it can be driven by either a
//! real child process's stdin/stdout (production) or a `tokio::io::duplex()`
//! pair (tests) with no subprocess involved.

use std::sync::Arc;
use std::sync::atomic::{AtomicI64, AtomicU8, Ordering};
use std::time::Duration;

use serde_json::Value;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, BufReader};

use crate::ToolError;
use crate::rpc::{Outbox, Pending};

pub(crate) struct Connection {
    outbox: Outbox,
    pending: Pending,
    next_id: AtomicI64,
    reader_task: tokio::task::JoinHandle<()>,
    writer_task: tokio::task::JoinHandle<()>,
    /// Net count of open `$/progress` tokens (incremented on `kind:
    /// "begin"`, decremented on `kind: "end"`) — rust-analyzer answers
    /// requests immediately even while its initial workspace load/index is
    /// still in flight, silently returning empty results until it's
    /// actually ready. This is the readiness signal `ensure_started` waits
    /// on after a fresh spawn, closing the gap between what `[lsp]
    /// timeout_secs`'s doc comments always claimed ("cold indexing can be
    /// slow") and what the implementation actually waited for (previously:
    /// nothing — only the `initialize` handshake, which returns long
    /// before indexing finishes). Found via live testing against a real
    /// rust-analyzer: an immediate post-spawn query returned `[]`, the
    /// identical query 10s later returned the correct result.
    open_progress_tokens: Arc<AtomicI64>,
    /// rust-analyzer's own readiness report (`experimental/serverStatus`,
    /// which `initialize` asks for): `STATUS_UNKNOWN` until the first one
    /// arrives, then whether the workspace is fully loaded. Preferred over
    /// the progress count — without it, a query right after start-up came
    /// back empty ("no definition found").
    status: Arc<AtomicU8>,
}

const STATUS_UNKNOWN: u8 = 0;
const STATUS_BUSY: u8 = 1;
const STATUS_QUIESCENT: u8 = 2;

impl Connection {
    pub(crate) fn new(
        reader: impl AsyncRead + Unpin + Send + 'static,
        writer: impl AsyncWrite + Unpin + Send + 'static,
    ) -> Self {
        let pending = Pending::new();
        let pending_for_task = pending.clone();
        let (outbox, writer_task) = Outbox::spawn(writer, pending.clone());
        let open_progress_tokens = Arc::new(AtomicI64::new(0));
        let progress_for_task = open_progress_tokens.clone();
        let status = Arc::new(AtomicU8::new(STATUS_UNKNOWN));
        let reader_task = tokio::spawn(read_loop(
            reader,
            pending_for_task,
            progress_for_task,
            Arc::clone(&status),
        ));
        Self {
            outbox,
            pending,
            next_id: AtomicI64::new(1),
            reader_task,
            writer_task,
            open_progress_tokens,
            status,
        }
    }

    /// True once the background reader task has exited — the read side
    /// only exits on EOF (child died / pipe closed) or an unrecoverable
    /// framing error, so this is the liveness signal callers use to decide
    /// whether to respawn.
    pub(crate) fn is_dead(&self) -> bool {
        self.reader_task.is_finished() || self.writer_task.is_finished()
    }

    /// Blocks until no `$/progress` token has been open for a short
    /// debounce window (rust-analyzer's startup emits several back-to-back
    /// begin/end cycles — e.g. "Fetching", "Building CrateGraph", "Roots
    /// Scanned", "Indexing", "cargo check" — with the counter briefly
    /// touching zero *between* phases, not just once at the very end; the
    /// debounce avoids mistaking that gap for real completion), or until
    /// `timeout` elapses, whichever comes first. A server that never emits
    /// any progress notification at all (small workspace, or a
    /// non-rust-analyzer LSP server in principle) starts with the counter
    /// already at zero, so this returns after just one `DEBOUNCE` window
    /// (~400ms) rather than waiting the full `timeout` — only a server
    /// that opens a token and never closes it (`begin` with no matching
    /// `end`) blocks for the entire `timeout`. Either way this is a
    /// best-effort wait, not a guarantee: a `begin` that arrives more than
    /// `DEBOUNCE` after the previous phase's `end` (a slow phase transition
    /// on a large/loaded workspace) can still let this return before the
    /// server is genuinely ready, yielding an empty-but-safe result rather
    /// than a wrong one.
    pub(crate) async fn wait_until_idle(&self, timeout: Duration) {
        const POLL_INTERVAL: Duration = Duration::from_millis(100);
        const DEBOUNCE: Duration = Duration::from_millis(400);

        // How long to wait for a first `experimental/serverStatus` before
        // treating the server as one that doesn't send it.
        const STATUS_GRACE: Duration = Duration::from_secs(5);

        let start = tokio::time::Instant::now();
        let deadline = start + timeout;
        let mut idle_since: Option<tokio::time::Instant> = None;

        loop {
            let now = tokio::time::Instant::now();
            if now >= deadline {
                return;
            }
            match self.status.load(Ordering::Relaxed) {
                STATUS_QUIESCENT => return,
                STATUS_BUSY => {}
                _ if now.duration_since(start) < STATUS_GRACE => {}
                // No status report: fall back to the progress count.
                _ if self.open_progress_tokens.load(Ordering::Relaxed) <= 0 => {
                    let since = *idle_since.get_or_insert(now);
                    if now.duration_since(since) >= DEBOUNCE {
                        return;
                    }
                }
                _ => idle_since = None,
            }
            tokio::time::sleep(POLL_INTERVAL.min(deadline.saturating_duration_since(now))).await;
        }
    }

    /// Whether the server says it is still loading or indexing the project,
    /// so that what it doesn't find may be there.
    pub(crate) fn is_busy(&self) -> bool {
        match self.status.load(Ordering::Relaxed) {
            STATUS_QUIESCENT => false,
            STATUS_BUSY => true,
            _ => self.open_progress_tokens.load(Ordering::Relaxed) > 0,
        }
    }

    #[cfg(test)]
    pub(crate) fn set_busy_for_test(&self) {
        self.status.store(STATUS_BUSY, Ordering::Relaxed);
    }

    pub(crate) async fn request(&self, method: &str, params: Value) -> Result<Value, ToolError> {
        // "The content changed" and "the server gave this one up": both
        // mean ask again, which a fresh edit or a build going on causes.
        const PASSING: [i64; 2] = [-32801, -32802];
        const TRIES: u32 = 10;
        let mut tries = 0;
        loop {
            tries += 1;
            let mut reply = self.request_once(method, params.clone()).await?;
            let Some(error) = reply.get("error") else {
                return Ok(reply["result"].take());
            };
            let code = error.get("code").and_then(Value::as_i64).unwrap_or_default();
            if PASSING.contains(&code) && tries < TRIES {
                tokio::time::sleep(Duration::from_millis(200)).await;
                continue;
            }
            let message = error.get("message").and_then(Value::as_str).unwrap_or("<no message>");
            return Err(ToolError::ExecutionFailed(format!(
                "the language server returned an error (code {code}): {message}"
            )));
        }
    }

    /// The whole reply, error or result.
    async fn request_once(&self, method: &str, params: Value) -> Result<Value, ToolError> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let closed = || {
            ToolError::ExecutionFailed("LSP server closed the connection before responding".to_string())
        };
        let rx = self.pending.register(id).ok_or_else(closed)?;
        // Dropped before the reply (a timeout, Ctrl+C): the server is told.
        let _waiting = Waiting { connection: self, id };
        let message = serde_json::json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        if !self.outbox.send(framed(&message)) {
            return Err(closed());
        }
        rx.await.map_err(|_| closed())
    }

    pub(crate) async fn notify(&self, method: &str, params: Value) -> Result<(), ToolError> {
        let message = serde_json::json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
        });
        if self.outbox.send(framed(&message)) {
            Ok(())
        } else {
            Err(ToolError::ExecutionFailed("failed to write LSP notification: the server is gone".to_string()))
        }
    }
}

/// One request waiting for its reply (see `request_once`).
struct Waiting<'a> {
    connection: &'a Connection,
    id: i64,
}

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        if self.connection.pending.remove(self.id) {
            self.connection.outbox.send(framed(&serde_json::json!({
                "jsonrpc": "2.0",
                "method": "$/cancelRequest",
                "params": { "id": self.id },
            })));
        }
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        self.reader_task.abort();
        self.writer_task.abort();
    }
}

fn framed(message: &Value) -> Vec<u8> {
    let body = serde_json::to_vec(message).expect("Value always serializes");
    let mut framed = format!("Content-Length: {}\r\n\r\n", body.len()).into_bytes();
    framed.extend(body);
    framed
}

async fn read_loop(
    reader: impl AsyncRead + Unpin,
    pending: Pending,
    progress: Arc<AtomicI64>,
    status: Arc<AtomicU8>,
) {
    let mut reader = BufReader::new(reader);
    loop {
        match read_one_message(&mut reader).await {
            Ok(Some(value)) => {
                if value.get("method").and_then(Value::as_str) == Some("experimental/serverStatus")
                    && let Some(quiescent) = value
                        .get("params")
                        .and_then(|p| p.get("quiescent"))
                        .and_then(Value::as_bool)
                {
                    let next = if quiescent { STATUS_QUIESCENT } else { STATUS_BUSY };
                    status.store(next, Ordering::Relaxed);
                }
                if value.get("method").and_then(Value::as_str) == Some("$/progress")
                    && let Some(kind) = value
                        .get("params")
                        .and_then(|p| p.get("value"))
                        .and_then(|v| v.get("kind"))
                        .and_then(Value::as_str)
                {
                    match kind {
                        "begin" => {
                            progress.fetch_add(1, Ordering::Relaxed);
                        }
                        "end" => {
                            progress.fetch_sub(1, Ordering::Relaxed);
                        }
                        _ => {} // "report" carries no open/close signal
                    }
                }
                // Only a genuine *response* to one of our own requests may
                // resolve a pending sender. JSON-RPC's "id" field is not
                // exclusive to responses — a server-initiated request (e.g.
                // rust-analyzer's own `window/workDoneProgress/create`,
                // sent unprompted throughout startup) also carries an "id",
                // and critically runs its own independent id counter that
                // collides with ours (both commonly start at 0/1/2...).
                // Matching on "id" presence alone lets a server request
                // masquerade as the response to one of our own requests,
                // silently resolving it with a bogus `Null` payload instead
                // of the real result — found via live testing against a
                // real rust-analyzer; no hand-rolled test double in this
                // crate's unit tests ever sent a server-initiated request,
                // so this was invisible to every test that existed before
                // this fix. A real response never carries "method"; a
                // server request or notification always does.
                let is_response = value.get("method").is_none()
                    && (value.get("result").is_some() || value.get("error").is_some());
                if is_response
                    && let Some(id) = value.get("id").and_then(Value::as_i64)
                {
                    pending.resolve(id, value);
                }
                // Anything else — a server-initiated request (has "id" AND
                // "method") or a server notification (has "method", no
                // "id") — is intentionally left unanswered: this project
                // only ever issues requests it awaits, and rust-analyzer
                // tolerates an unanswered `window/workDoneProgress/create`
                // or similar capability-negotiation request without it
                // affecting go_to_definition/find_references correctness.
            }
            Ok(None) => break, // EOF: child exited or pipe closed
            Err(_) => break,   // malformed framing: treat as dead, matching EOF
        }
    }
    // Nothing will answer now: fail whoever is waiting rather than leaving
    // them to their timeout (a server that dies at start-up otherwise
    // reads as a handshake that never came).
    pending.close();
}

/// The largest message body accepted from the language server.
const MAX_MESSAGE_BYTES: usize = 64 * 1024 * 1024;

/// Header lines are short (`Content-Length: n`); this bounds one that isn't.
const MAX_HEADER_LINE_BYTES: u64 = 8 * 1024;

pub(crate) async fn read_one_message<R>(reader: &mut R) -> std::io::Result<Option<Value>>
where
    R: tokio::io::AsyncBufRead + Unpin,
{
    use tokio::io::AsyncBufReadExt;

    let mut content_length: Option<usize> = None;
    loop {
        let mut line = String::new();
        let n = (&mut *reader).take(MAX_HEADER_LINE_BYTES + 1).read_line(&mut line).await?;
        if n == 0 {
            return Ok(None); // EOF before a full header block
        }
        if n as u64 > MAX_HEADER_LINE_BYTES {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "LSP header line too long",
            ));
        }
        let text = line.trim_end_matches(['\r', '\n']);
        if text.is_empty() {
            break; // blank line ends the header block
        }
        if let Some(value) = text.strip_prefix("Content-Length:") {
            content_length = value.trim().parse::<usize>().ok();
        }
    }
    let Some(length) = content_length else {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "LSP message missing Content-Length header",
        ));
    };
    // The buffer is allocated up front, so a bogus length mustn't size it.
    if length > MAX_MESSAGE_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("LSP message of {length} bytes is over the {MAX_MESSAGE_BYTES}-byte limit"),
        ));
    }
    let mut body = vec![0u8; length];
    reader.read_exact(&mut body).await?;
    let value: Value = serde_json::from_slice(&body)
        .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))?;
    Ok(Some(value))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncWriteExt;

    #[tokio::test]
    async fn a_huge_content_length_is_refused_before_allocating() {
        let mut reader =
            tokio::io::BufReader::new(&b"Content-Length: 18446744073709551615\r\n\r\n{}"[..]);
        let err = read_one_message(&mut reader).await.unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
        assert!(err.to_string().contains("limit"), "{err}");
    }

    /// Writes one framed JSON-RPC message directly to a raw writer — the
    /// same wire format `Connection` itself produces, used here to drive
    /// the read side independently of `Connection::request`/`notify`.
    async fn write_raw_frame(writer: &mut (impl AsyncWrite + Unpin), message: Value) {
        let body = serde_json::to_vec(&message).unwrap();
        let header = format!("Content-Length: {}\r\n\r\n", body.len());
        writer.write_all(header.as_bytes()).await.unwrap();
        writer.write_all(&body).await.unwrap();
        writer.flush().await.unwrap();
    }

    #[tokio::test]
    async fn a_request_fails_at_once_when_the_server_exits() {
        // A server that dies at start-up (rustup with no toolchain, say)
        // must not leave the handshake waiting out the whole timeout.
        let (client_reader, server_writer) = tokio::io::duplex(4096);
        let (_server_reader, client_writer) = tokio::io::duplex(4096);
        let connection = Connection::new(client_reader, client_writer);
        drop(server_writer);

        let result =
            tokio::time::timeout(Duration::from_secs(5), connection.request("initialize", Value::Null))
                .await
                .expect("the request must fail promptly, not wait for a reply");
        assert!(result.unwrap_err().to_string().contains("closed the connection"));
    }

    #[tokio::test]
    async fn wait_until_idle_waits_for_the_servers_ready_report() {
        let (client_reader, mut server_writer) = tokio::io::duplex(4096);
        let (_server_reader, client_writer) = tokio::io::duplex(4096);
        let connection = Connection::new(client_reader, client_writer);

        let status = |quiescent: bool| {
            serde_json::json!({
                "jsonrpc": "2.0",
                "method": "experimental/serverStatus",
                "params": { "health": "ok", "quiescent": quiescent },
            })
        };
        write_raw_frame(&mut server_writer, status(false)).await;
        let server = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(300)).await;
            write_raw_frame(&mut server_writer, status(true)).await;
            server_writer
        });

        let started = std::time::Instant::now();
        connection.wait_until_idle(Duration::from_secs(10)).await;
        let waited = started.elapsed();
        assert!(waited >= Duration::from_millis(250), "returned while busy: {waited:?}");
        assert!(waited < Duration::from_secs(3), "missed the ready report: {waited:?}");
        drop(server.await.unwrap());
    }

    #[tokio::test]
    async fn request_resolves_when_a_matching_response_arrives() {
        let (client_reader, mut server_writer) = tokio::io::duplex(4096);
        let (server_reader, client_writer) = tokio::io::duplex(4096);
        let connection = Connection::new(client_reader, client_writer);

        // Drain what the connection wrote (the request) so the duplex
        // buffer doesn't fill, then reply with a canned response.
        let drain_task = tokio::spawn(async move {
            let mut server_reader = server_reader;
            let mut buf = [0u8; 4096];
            let _ = tokio::io::AsyncReadExt::read(&mut server_reader, &mut buf).await;
        });

        let request_fut = connection.request("textDocument/definition", serde_json::json!({}));
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        write_raw_frame(
            &mut server_writer,
            serde_json::json!({"jsonrpc": "2.0", "id": 1, "result": {"ok": true}}),
        )
        .await;

        let result = request_fut.await.unwrap();
        assert_eq!(result, serde_json::json!({"ok": true}));
        drain_task.await.unwrap();
    }

    #[tokio::test]
    async fn is_dead_becomes_true_once_the_reader_hits_eof() {
        let (client_reader, server_writer) = tokio::io::duplex(4096);
        let (_server_reader, client_writer) = tokio::io::duplex(4096);
        let connection = Connection::new(client_reader, client_writer);

        assert!(!connection.is_dead());
        drop(server_writer); // closes the write half -> reader sees EOF

        // The reader task's exit is async; poll briefly rather than assert
        // instantly, since `is_finished()` only flips after the task is
        // actually scheduled and observes EOF.
        for _ in 0..50 {
            if connection.is_dead() {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        panic!("connection did not report dead after EOF within 500ms");
    }

    #[tokio::test]
    async fn notify_writes_a_well_framed_message_with_no_id() {
        let (_client_reader, mut server_writer_unused) = tokio::io::duplex(4096);
        let (server_reader, client_writer) = tokio::io::duplex(4096);
        let (client_reader, _) = tokio::io::duplex(4096);
        let connection = Connection::new(client_reader, client_writer);
        let _ = &mut server_writer_unused; // keep the pair alive

        let read_task = tokio::spawn(async move {
            let mut reader = BufReader::new(server_reader);
            read_one_message(&mut reader).await.unwrap().unwrap()
        });

        connection
            .notify("textDocument/didOpen", serde_json::json!({"uri": "file:///a.rs"}))
            .await
            .unwrap();

        let received = read_task.await.unwrap();
        assert_eq!(received["method"], "textDocument/didOpen");
        assert!(received.get("id").is_none());
        assert_eq!(received["params"]["uri"], "file:///a.rs");
    }
}
