//! MCP stdio transport: newline-delimited JSON-RPC 2.0 framing and
//! request/response correlation, generic over already-open reader/writer
//! halves so it can be driven by either a real child process's
//! stdin/stdout (production) or a `tokio::io::duplex()` pair (tests) with
//! no subprocess involved. Mirrors `crate::lsp::transport::Connection`'s
//! shape (pending-map correlation, background read loop, `is_dead`
//! liveness, `Drop`-based cleanup) — MCP's wire framing differs from LSP's
//! `Content-Length` header block: one complete JSON-RPC message per line,
//! newline-terminated, no header.

use std::sync::atomic::{AtomicI64, Ordering};

use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, BufReader};

use crate::ToolError;
use crate::rpc::{Outbox, Pending};

pub(crate) struct McpConnection {
    outbox: Outbox,
    pending: Pending,
    next_id: AtomicI64,
    reader_task: tokio::task::JoinHandle<()>,
    writer_task: tokio::task::JoinHandle<()>,
}

impl McpConnection {
    pub(crate) fn new(
        reader: impl AsyncRead + Unpin + Send + 'static,
        writer: impl AsyncWrite + Unpin + Send + 'static,
    ) -> Self {
        let pending = Pending::new();
        let (outbox, writer_task) = Outbox::spawn(writer, pending.clone());
        let reader_task = tokio::spawn(read_loop(reader, pending.clone(), outbox.clone()));
        Self {
            outbox,
            pending,
            next_id: AtomicI64::new(1),
            reader_task,
            writer_task,
        }
    }

    /// True once the background reader task has exited — the read side
    /// only exits on EOF (child died / pipe closed) or an unrecoverable
    /// framing error, so this is the liveness signal callers use to decide
    /// whether to respawn.
    pub(crate) fn is_dead(&self) -> bool {
        self.reader_task.is_finished() || self.writer_task.is_finished()
    }

    pub(crate) async fn request(&self, method: &str, params: Value) -> Result<Value, ToolError> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let closed = || {
            ToolError::ExecutionFailed("MCP server closed the connection before responding".to_string())
        };
        let rx = self.pending.register(id).ok_or_else(closed)?;
        // Dropped before the reply (a timeout, Ctrl+C): the server is told,
        // so that it can stop too. Never for `initialize`, per the protocol.
        let _waiting = Waiting { connection: self, id, announce: method != "initialize" };
        let message = serde_json::json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        if !self.outbox.send(framed(&message)) {
            return Err(closed());
        }

        match rx.await {
            // `value` is the full raw JSON-RPC response envelope (see
            // `read_loop`), not just its `result` field — so an
            // error-shaped response can be told apart from a genuine
            // (possibly empty/null) success result instead of both
            // collapsing to `Value::Null`.
            Ok(value) => match value.get("error") {
                Some(error) => {
                    let message = error
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or("<no message>");
                    let code = error.get("code").and_then(Value::as_i64);
                    let described = match code {
                        Some(code) => format!("MCP server returned an error (code {code}): {message}"),
                        None => format!("MCP server returned an error: {message}"),
                    };
                    Err(ToolError::ExecutionFailed(described))
                }
                None => Ok(value.get("result").cloned().unwrap_or(Value::Null)),
            },
            Err(_) => Err(closed()),
        }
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
            Err(ToolError::ExecutionFailed("failed to write MCP notification: the server is gone".to_string()))
        }
    }
}

/// One request waiting for its reply (see `request`).
struct Waiting<'a> {
    connection: &'a McpConnection,
    id: i64,
    announce: bool,
}

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        if self.connection.pending.remove(self.id) && self.announce {
            self.connection.outbox.send(framed(&serde_json::json!({
                "jsonrpc": "2.0",
                "method": "notifications/cancelled",
                "params": { "requestId": self.id, "reason": "the user stopped it" },
            })));
        }
    }
}

impl Drop for McpConnection {
    fn drop(&mut self) {
        self.reader_task.abort();
        self.writer_task.abort();
    }
}

fn framed(message: &Value) -> Vec<u8> {
    let mut body = serde_json::to_vec(message).expect("Value always serializes");
    body.push(b'\n');
    body
}

async fn read_loop(reader: impl AsyncRead + Unpin, pending: Pending, outbox: Outbox) {
    let mut reader = BufReader::new(reader);
    loop {
        match read_one_message(&mut reader).await {
            Ok(Some(value)) => {
                // A server's own request has a "method" and an "id" of its own
                // numbering. A ping is answered; anything else is refused by
                // the code for a method we don't have (we announce no
                // capabilities), so that the server isn't left waiting. A
                // notification ("method", no "id") needs no answer: resources
                // and prompts are listed again on demand.
                if value.get("method").is_some() {
                    if let Some(id) = value.get("id").filter(|id| !id.is_null()) {
                        let mut reply = serde_json::json!({ "jsonrpc": "2.0", "id": id });
                        if value["method"] == "ping" {
                            reply["result"] = serde_json::json!({});
                        } else {
                            reply["error"] = serde_json::json!({ "code": -32601, "message": "Method not found" });
                        }
                        outbox.send(framed(&reply));
                    }
                } else if (value.get("result").is_some() || value.get("error").is_some())
                    && let Some(id) = value.get("id").and_then(Value::as_i64)
                {
                    // The whole envelope, so that `request` can tell an error
                    // from an empty result.
                    pending.resolve(id, value);
                }
            }
            Ok(None) => break, // EOF: child exited or pipe closed
            Err(_) => break,   // too long, or not readable: as good as gone
        }
    }
    // Nothing will answer now: whoever waits is told.
    pending.close();
}

/// The largest message accepted from a server: a line that never ends
/// would otherwise grow without limit.
const MAX_MESSAGE_BYTES: u64 = 64 * 1024 * 1024;

pub(crate) async fn read_one_message<R>(reader: &mut R) -> std::io::Result<Option<Value>>
where
    R: tokio::io::AsyncBufRead + Unpin,
{
    read_one_message_capped(reader, MAX_MESSAGE_BYTES).await
}

async fn read_one_message_capped<R>(reader: &mut R, limit: u64) -> std::io::Result<Option<Value>>
where
    R: tokio::io::AsyncBufRead + Unpin,
{
    use tokio::io::AsyncReadExt;

    loop {
        let mut line = Vec::new();
        let n = (&mut *reader).take(limit + 1).read_until(b'\n', &mut line).await?;
        if n as u64 > limit {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("MCP message over {limit} bytes"),
            ));
        }
        if n == 0 {
            return Ok(None); // EOF before a full line
        }
        // Anything but a message is skipped: a blank line, or a server (or
        // the `npx` that starts it) printing a word of its own.
        match serde_json::from_slice::<Value>(&line) {
            Ok(value) if value.is_object() => return Ok(Some(value)),
            _ => tracing::debug!("skipped a line from an MCP server that is no message"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncWriteExt;

    #[tokio::test]
    async fn a_message_over_the_limit_is_refused_not_buffered() {
        let mut reader = tokio::io::BufReader::new(&b"{\"ok\":1}\n0123456789012345678901234567890123456789\n"[..]);
        let first = read_one_message_capped(&mut reader, 32).await.unwrap();
        assert_eq!(first, Some(serde_json::json!({"ok": 1})));
        let err = read_one_message_capped(&mut reader, 32).await.unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
    }

    async fn write_raw_line(writer: &mut (impl AsyncWrite + Unpin), message: Value) {
        let mut body = serde_json::to_vec(&message).unwrap();
        body.push(b'\n');
        writer.write_all(&body).await.unwrap();
        writer.flush().await.unwrap();
    }

    #[tokio::test]
    async fn request_resolves_when_a_matching_response_arrives() {
        let (client_reader, mut server_writer) = tokio::io::duplex(4096);
        let (server_reader, client_writer) = tokio::io::duplex(4096);
        let connection = McpConnection::new(client_reader, client_writer);

        let drain_task = tokio::spawn(async move {
            let mut server_reader = server_reader;
            let mut buf = [0u8; 4096];
            let _ = tokio::io::AsyncReadExt::read(&mut server_reader, &mut buf).await;
        });

        let request_fut = connection.request("tools/list", serde_json::json!({}));
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        write_raw_line(
            &mut server_writer,
            serde_json::json!({"jsonrpc": "2.0", "id": 1, "result": {"tools": []}}),
        )
        .await;

        let result = request_fut.await.unwrap();
        assert_eq!(result, serde_json::json!({"tools": []}));
        drain_task.await.unwrap();
    }

    #[tokio::test]
    async fn request_resolves_to_an_error_when_the_response_has_an_error_field() {
        // Regression test for the final-review finding: a JSON-RPC error
        // response used to be silently discarded and resolved as
        // `Ok(Value::Null)`, indistinguishable from a genuine empty
        // success. It must now surface as an `Err` carrying the server's
        // error message.
        let (client_reader, mut server_writer) = tokio::io::duplex(4096);
        let (server_reader, client_writer) = tokio::io::duplex(4096);
        let connection = McpConnection::new(client_reader, client_writer);

        let drain_task = tokio::spawn(async move {
            let mut server_reader = server_reader;
            let mut buf = [0u8; 4096];
            let _ = tokio::io::AsyncReadExt::read(&mut server_reader, &mut buf).await;
        });

        let request_fut = connection.request("tools/call", serde_json::json!({}));
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        write_raw_line(
            &mut server_writer,
            serde_json::json!({
                "jsonrpc": "2.0",
                "id": 1,
                "error": {"code": -32601, "message": "Method not found"}
            }),
        )
        .await;

        let err = request_fut.await.expect_err("expected an Err, got Ok");
        let message = err.to_string();
        assert!(
            message.contains("Method not found"),
            "error text missing the server's message: {message}"
        );
        drain_task.await.unwrap();
    }

    #[tokio::test]
    async fn is_dead_becomes_true_once_the_reader_hits_eof() {
        let (client_reader, server_writer) = tokio::io::duplex(4096);
        let (_server_reader, client_writer) = tokio::io::duplex(4096);
        let connection = McpConnection::new(client_reader, client_writer);

        assert!(!connection.is_dead());
        drop(server_writer);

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
        let connection = McpConnection::new(client_reader, client_writer);
        let _ = &mut server_writer_unused;

        let read_task = tokio::spawn(async move {
            let mut reader = BufReader::new(server_reader);
            read_one_message(&mut reader).await.unwrap().unwrap()
        });

        connection
            .notify(
                "notifications/initialized",
                serde_json::json!({}),
            )
            .await
            .unwrap();

        let received = read_task.await.unwrap();
        assert_eq!(received["method"], "notifications/initialized");
        assert!(received.get("id").is_none());
    }

    #[tokio::test]
    async fn a_server_that_dies_fails_the_call_that_waits() {
        let (client_reader, server_writer) = tokio::io::duplex(4096);
        let (mut server_reader, client_writer) = tokio::io::duplex(4096);
        let connection = McpConnection::new(client_reader, client_writer);
        tokio::spawn(async move {
            use tokio::io::AsyncReadExt;
            let _ = server_reader.read(&mut [0u8; 1024]).await;
            drop(server_writer);
        });
        let within = std::time::Duration::from_secs(3);
        let err = tokio::time::timeout(within, connection.request("tools/call", Value::Null))
            .await
            .expect("the call hung")
            .unwrap_err();
        assert!(err.to_string().contains("closed the connection"), "{err}");
        // And one made after that.
        assert!(tokio::time::timeout(within, connection.request("x", Value::Null)).await.expect("hung").is_err());
    }

    /// The protocol lets a server ping the client, and ask for things; one
    /// that waits for the answer would stall or hang up.
    #[tokio::test]
    async fn a_servers_own_requests_are_answered_and_a_stray_line_is_skipped() {
        let (client_reader, mut server_writer) = tokio::io::duplex(4096);
        let (server_reader, client_writer) = tokio::io::duplex(4096);
        let _connection = McpConnection::new(client_reader, client_writer);
        server_writer
            .write_all(b"Server listening...\n{\"jsonrpc\":\"2.0\",\"id\":\"p1\",\"method\":\"ping\"}\n{\"jsonrpc\":\"2.0\",\"id\":7,\"method\":\"roots/list\"}\n")
            .await
            .unwrap();
        let mut reader = BufReader::new(server_reader);
        let within = std::time::Duration::from_secs(3);
        let mut next = async || {
            tokio::time::timeout(within, read_one_message(&mut reader)).await.expect("no answer").unwrap().unwrap()
        };
        let ping = next().await;
        assert_eq!((&ping["id"], &ping["result"]), (&serde_json::json!("p1"), &serde_json::json!({})));
        let roots = next().await;
        assert_eq!((&roots["id"], &roots["error"]["code"]), (&serde_json::json!(7), &serde_json::json!(-32601)));
    }

    /// A call the user stops is told to the server, which can stop too.
    #[tokio::test]
    async fn a_dropped_call_is_cancelled_at_the_server() {
        let (client_reader, _server_writer) = tokio::io::duplex(4096);
        let (server_reader, client_writer) = tokio::io::duplex(4096);
        let connection = McpConnection::new(client_reader, client_writer);
        let short = std::time::Duration::from_millis(100);
        assert!(tokio::time::timeout(short, connection.request("tools/call", Value::Null)).await.is_err());
        let mut reader = BufReader::new(server_reader);
        let call = read_one_message(&mut reader).await.unwrap().unwrap();
        let cancel = tokio::time::timeout(std::time::Duration::from_secs(3), read_one_message(&mut reader))
            .await
            .expect("nothing sent")
            .unwrap()
            .unwrap();
        assert_eq!(cancel["method"], "notifications/cancelled");
        assert_eq!(cancel["params"]["requestId"], call["id"]);
        assert!(!connection.pending.remove(1), "still waiting");
    }
}
