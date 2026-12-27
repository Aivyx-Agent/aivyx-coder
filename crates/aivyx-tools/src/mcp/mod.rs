mod protocol;
mod transport;

use std::path::Path;
use std::sync::Arc;

use aivyx_sandbox::ExecutionConfiner;
use tokio::sync::Mutex;

use crate::ToolError;
use transport::McpConnection;

pub use protocol::ToolInfo;

struct Started {
    connection: Arc<McpConnection>,
    child: Option<tokio::process::Child>,
    /// The server's process group, killed when this session is replaced
    /// (respawn) or dropped, so helpers the server started go with it.
    /// `None` for a test-wired session with no process behind it.
    _group: Option<crate::process::ProcessGroup>,
    /// Ends the group's parent-death watcher when this session is dropped.
    _watch: Option<crate::process::ParentDeathGuard>,
}

/// Owns one configured MCP server's spawned child process (or, in tests, an
/// in-memory transport wired directly) and its JSON-RPC session. One
/// `McpClient` per configured `[[mcp.servers]]` entry, shared via `Arc`
/// between every `McpToolAdapter`/meta-tool that talks to it.
pub struct McpClient {
    server_name: String,
    program: String,
    args: Vec<String>,
    env: Vec<(String, String)>,
    start_timeout: std::time::Duration,
    state: Mutex<Option<Started>>,
}

impl McpClient {
    pub fn new(server_name: String, program: String, args: Vec<String>, env: Vec<(String, String)>) -> Self {
        Self {
            server_name,
            program,
            args,
            env,
            start_timeout: std::time::Duration::from_secs(30),
            state: Mutex::new(None),
        }
    }

    /// How long the server may take to come up (`timeout_secs`), also when
    /// it is started again after a crash.
    #[must_use]
    pub fn with_start_timeout(mut self, timeout: std::time::Duration) -> Self {
        self.start_timeout = timeout;
        self
    }

    pub fn server_name(&self) -> &str {
        &self.server_name
    }

    #[cfg(test)]
    pub(crate) async fn wire_for_test(
        &self,
        reader: impl tokio::io::AsyncRead + Unpin + Send + 'static,
        writer: impl tokio::io::AsyncWrite + Unpin + Send + 'static,
    ) {
        *self.state.lock().await = Some(Started {
            connection: Arc::new(McpConnection::new(reader, writer)),
            child: None,
            _group: None,
            _watch: None,
        });
    }

    /// Ensures a live, initialized MCP session exists, spawning (or
    /// respawning, if the previous process died) as needed. A respawn only
    /// redoes the `initialize` handshake — never full rediscovery
    /// (`tools/list`/`resources/list`/`prompts/list` only ever run once, at
    /// startup, to populate the static `ToolRegistry`) — on the assumption
    /// a given server binary's capability set is stable across its own
    /// restarts.
    pub async fn ensure_started(
        &self,
        cwd: &Path,
        confiner: &Arc<dyn ExecutionConfiner>,
    ) -> Result<(), ToolError> {
        let mut guard = self.state.lock().await;

        if let Some(started) = guard.as_mut() {
            let dead = started.connection.is_dead()
                || started
                    .child
                    .as_mut()
                    .map(|child| matches!(child.try_wait(), Ok(Some(_))))
                    .unwrap_or(false);
            if !dead {
                return Ok(());
            }
        }

        let mut command = tokio::process::Command::new(&self.program);
        command
            .args(&self.args)
            .current_dir(cwd)
            .envs(self.env.iter().cloned());
        command = confiner.confine(command);
        command
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true)
            .process_group(0);
        let watch = crate::process::die_with_parent(&mut command, true);

        let mut child = command.spawn().map_err(|err| {
            ToolError::ExecutionFailed(format!(
                "MCP server \"{}\" ({}) not found or failed to start: {err}",
                self.server_name, self.program
            ))
        })?;
        let group = crate::process::ProcessGroup::of(&child);
        let stdin = child.stdin.take().expect("stdin was piped");
        let stdout = child.stdout.take().expect("stdout was piped");
        let connection = McpConnection::new(stdout, stdin);

        tokio::time::timeout(self.start_timeout, initialize(&connection, &self.server_name))
            .await
            .map_err(|_| {
                ToolError::ExecutionFailed(format!(
                    "MCP server \"{}\" didn't answer within {}s of starting",
                    self.server_name,
                    self.start_timeout.as_secs()
                ))
            })??;

        *guard = Some(Started {
            connection: Arc::new(connection),
            child: Some(child),
            _group: Some(group),
            _watch: watch,
        });
        Ok(())
    }

    async fn connection(&self) -> Result<Arc<McpConnection>, ToolError> {
        let guard = self.state.lock().await;
        guard
            .as_ref()
            .map(|s| Arc::clone(&s.connection))
            .ok_or_else(|| {
                ToolError::ExecutionFailed(format!(
                    "MCP server \"{}\" is not connected — call ensure_started first",
                    self.server_name
                ))
            })
    }

    /// Everything `method` lists under `key`, page by page.
    async fn list_all<T: serde::de::DeserializeOwned>(
        &self,
        method: &str,
        key: &str,
    ) -> Result<Vec<T>, ToolError> {
        /// For a server whose list never ends.
        const MAX_PAGES: usize = 100;
        let connection = self.connection().await?;
        let malformed =
            |err: serde_json::Error| ToolError::ExecutionFailed(format!("malformed {method} response: {err}"));
        let mut all = Vec::new();
        let mut params = serde_json::json!({});
        for _ in 0..MAX_PAGES {
            let mut page = connection.request(method, params).await?;
            if let Some(items) = page.get_mut(key).map(serde_json::Value::take) {
                all.append(&mut serde_json::from_value::<Vec<T>>(items).map_err(malformed)?);
            }
            match page.get("nextCursor").and_then(|c| c.as_str()) {
                Some(cursor) => params = serde_json::json!({ "cursor": cursor }),
                None => return Ok(all),
            }
        }
        tracing::warn!(server = %self.server_name, method, "the list didn't end; taking what came");
        Ok(all)
    }

    pub async fn list_tools(&self) -> Result<Vec<protocol::ToolInfo>, ToolError> {
        self.list_all("tools/list", "tools").await
    }

    pub async fn call_tool(
        &self,
        name: &str,
        arguments: serde_json::Value,
    ) -> Result<(String, bool), ToolError> {
        let connection = self.connection().await?;
        let params = serde_json::json!({ "name": name, "arguments": arguments });
        let result = connection.request("tools/call", params).await?;
        let parsed: protocol::ToolCallResult = serde_json::from_value(result).map_err(|err| {
            ToolError::ExecutionFailed(format!("malformed tools/call response: {err}"))
        })?;
        let mut text = render_content_blocks(&parsed.content);
        if parsed.content.is_empty()
            && let Some(data) = parsed.structured_content
        {
            text = data.to_string();
        }
        Ok((text, parsed.is_error))
    }

    pub async fn list_resources(&self) -> Result<Vec<protocol::ResourceInfo>, ToolError> {
        self.list_all("resources/list", "resources").await
    }

    pub async fn read_resource(&self, uri: &str) -> Result<String, ToolError> {
        let connection = self.connection().await?;
        let params = serde_json::json!({ "uri": uri });
        let result = connection.request("resources/read", params).await?;
        let parsed: protocol::ResourcesReadResult =
            serde_json::from_value(result).map_err(|err| {
                ToolError::ExecutionFailed(format!("malformed resources/read response: {err}"))
            })?;
        Ok(render_resource_contents(&parsed.contents))
    }

    pub async fn list_prompts(&self) -> Result<Vec<protocol::PromptInfo>, ToolError> {
        self.list_all("prompts/list", "prompts").await
    }

    pub async fn get_prompt(
        &self,
        name: &str,
        arguments: Option<serde_json::Value>,
    ) -> Result<String, ToolError> {
        let connection = self.connection().await?;
        let mut params = serde_json::json!({ "name": name });
        if let Some(arguments) = arguments {
            params["arguments"] = arguments;
        }
        let result = connection.request("prompts/get", params).await?;
        let parsed: protocol::PromptGetResult = serde_json::from_value(result).map_err(|err| {
            ToolError::ExecutionFailed(format!("malformed prompts/get response: {err}"))
        })?;
        Ok(render_prompt_messages(&parsed.messages))
    }
}

async fn initialize(connection: &McpConnection, server_name: &str) -> Result<(), ToolError> {
    let params = serde_json::json!({
        "protocolVersion": "2025-06-18",
        "capabilities": {},
        "clientInfo": { "name": "aivyx-coder", "version": env!("CARGO_PKG_VERSION") },
    });
    connection.request("initialize", params).await.map_err(|err| {
        ToolError::ExecutionFailed(format!(
            "MCP server \"{server_name}\" failed to initialize: {err}"
        ))
    })?;
    connection
        .notify("notifications/initialized", serde_json::json!({}))
        .await?;
    Ok(())
}

fn render_block(block: &protocol::ContentBlock) -> String {
    match (block.kind.as_str(), &block.resource, &block.uri) {
        ("text", ..) => block.text.clone().unwrap_or_default(),
        ("resource", Some(resource), _) => render_resource_contents(std::slice::from_ref(resource)),
        ("resource_link", _, Some(uri)) => format!("[resource: {uri}]"),
        (kind, ..) => format!("[non-text content of type \"{kind}\" omitted]"),
    }
}

fn render_content_blocks(blocks: &[protocol::ContentBlock]) -> String {
    let mut rendered = String::new();
    for block in blocks {
        if !rendered.is_empty() {
            rendered.push('\n');
        }
        rendered.push_str(&render_block(block));
    }
    rendered
}

fn render_resource_contents(contents: &[protocol::ResourceContent]) -> String {
    let mut rendered = String::new();
    for content in contents {
        if !rendered.is_empty() {
            rendered.push('\n');
        }
        if let Some(text) = &content.text {
            rendered.push_str(text);
        } else if content.blob.is_some() {
            rendered.push_str(&format!(
                "[binary resource content at {} omitted]",
                content.uri
            ));
        }
    }
    rendered
}

fn render_prompt_messages(messages: &[protocol::PromptMessage]) -> String {
    messages
        .iter()
        .map(|m| format!("{}: {}", m.role, render_block(&m.content)))
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn server_task(
        mut server_reader: tokio::io::DuplexStream,
        mut server_writer: tokio::io::DuplexStream,
        response_for: impl Fn(&str) -> serde_json::Value + Send + 'static,
    ) {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let mut reader = BufReader::new(&mut server_reader);
        loop {
            let mut line = String::new();
            let n = reader.read_line(&mut line).await.unwrap_or(0);
            if n == 0 {
                break;
            }
            let request: serde_json::Value = match serde_json::from_str(line.trim_end()) {
                Ok(v) => v,
                Err(_) => continue,
            };
            let Some(method) = request.get("method").and_then(|m| m.as_str()) else {
                continue;
            };
            if let Some(id) = request.get("id") {
                let result = response_for(method);
                let response = serde_json::json!({"jsonrpc": "2.0", "id": id, "result": result});
                let mut body = serde_json::to_vec(&response).unwrap();
                body.push(b'\n');
                let _ = server_writer.write_all(&body).await;
                let _ = server_writer.flush().await;
            }
        }
    }

    async fn wired_client(
        response_for: impl Fn(&str) -> serde_json::Value + Send + 'static,
    ) -> McpClient {
        let (client_reader, server_writer) = tokio::io::duplex(65536);
        let (server_reader, client_writer) = tokio::io::duplex(65536);
        tokio::spawn(server_task(server_reader, server_writer, response_for));
        let client = McpClient::new(
            "test-server".to_string(),
            "unused".to_string(),
            vec![],
            vec![],
        );
        client.wire_for_test(client_reader, client_writer).await;
        client
    }

    /// Not a test by itself: a stdio MCP server, run in a process of its own
    /// by the two tests below. It records in `unix.txt` whether it could
    /// create an `AF_UNIX` socket, starts a helper that would write
    /// `late.txt` a second later, and answers `initialize`.
    #[cfg(all(feature = "sandbox-backend", target_os = "linux"))]
    #[test]
    #[ignore = "run by other tests"]
    fn a_stdio_mcp_server() {
        use std::io::{BufRead, Write};
        let socket = std::os::unix::net::UnixDatagram::unbound();
        std::fs::write("unix.txt", if socket.is_ok() { "allowed" } else { "blocked" }).unwrap();
        let mut helper = std::process::Command::new("sh");
        helper.args(["-c", "(sleep 1; echo late > late.txt) &"]).status().unwrap();
        for line in std::io::stdin().lock().lines() {
            let message: serde_json::Value = serde_json::from_str(&line.unwrap()).unwrap();
            if let Some(id) = message.get("id") {
                let answer = serde_json::json!({ "jsonrpc": "2.0", "id": id, "result": {
                    "protocolVersion": "2025-06-18", "capabilities": {},
                    "serverInfo": { "name": "t", "version": "0" },
                } });
                // Not `println!`, which the test harness captures.
                writeln!(std::io::stdout(), "{answer}").unwrap();
            }
        }
    }

    /// This test binary, which confined commands must be allowed to run.
    #[cfg(all(feature = "sandbox-backend", target_os = "linux"))]
    fn own_program() -> std::path::PathBuf {
        std::env::current_exe().unwrap().canonicalize().unwrap()
    }

    #[cfg(all(feature = "sandbox-backend", target_os = "linux"))]
    fn stdio_mcp_server() -> McpClient {
        McpClient::new(
            "self".to_string(),
            own_program().to_string_lossy().into_owned(),
            ["--ignored", "--exact", "mcp::tests::a_stdio_mcp_server"].map(String::from).to_vec(),
            vec![],
        )
    }

    /// Confined MCP servers get the same policy as every other confined
    /// command — no `AF_UNIX` sockets unless `[sandbox] allow_unix_sockets`
    /// is set — since their stdio transport is a pair of pipes and needs
    /// none; dropping the client kills the server's whole process group.
    #[cfg(all(feature = "sandbox-backend", target_os = "linux"))]
    #[tokio::test]
    async fn a_confined_stdio_mcp_server_works_without_unix_sockets() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().canonicalize().unwrap();
        let confiner: Arc<dyn ExecutionConfiner> =
            Arc::new(aivyx_sandbox::LandlockConfiner::new(&cwd, &[own_program()], &[], true));
        let client = stdio_mcp_server();

        client.ensure_started(&cwd, &confiner).await.unwrap();
        assert_eq!(std::fs::read_to_string(cwd.join("unix.txt")).unwrap(), "blocked");

        drop(client);
        tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
        assert!(
            !cwd.join("late.txt").exists(),
            "the MCP server's helper outlived the client"
        );
    }

    #[cfg(all(feature = "sandbox-backend", target_os = "linux"))]
    #[tokio::test]
    async fn allow_unix_sockets_reaches_confined_mcp_servers() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().canonicalize().unwrap();
        let confiner: Arc<dyn ExecutionConfiner> =
            Arc::new(aivyx_sandbox::LandlockConfiner::with_options(
                &cwd,
                &[own_program()],
                &[],
                aivyx_sandbox::ConfineOptions::new().allow_unix_sockets(true),
            ));
        let client = stdio_mcp_server();

        client.ensure_started(&cwd, &confiner).await.unwrap();
        assert_eq!(std::fs::read_to_string(cwd.join("unix.txt")).unwrap(), "allowed");
    }

    #[tokio::test]
    async fn ensure_started_reports_a_clear_error_when_the_program_is_missing() {
        let client = McpClient::new(
            "broken".to_string(),
            "definitely-not-a-real-binary-xyz".to_string(),
            vec![],
            vec![],
        );
        let confiner: Arc<dyn ExecutionConfiner> = Arc::new(aivyx_sandbox::NoopConfiner);
        let err = client
            .ensure_started(Path::new("."), &confiner)
            .await
            .unwrap_err();
        let message = err.to_string();
        assert!(message.contains("broken"));
    }

    #[tokio::test]
    async fn ensure_started_reuses_an_already_healthy_session_without_respawning() {
        let client = wired_client(|_| serde_json::json!({})).await;
        let confiner: Arc<dyn ExecutionConfiner> = Arc::new(aivyx_sandbox::NoopConfiner);
        // The wired-for-test connection has no real child process behind
        // it, so a respawn attempt would try to spawn "unused" and fail —
        // two Ok(()) calls in a row prove the healthy session was reused,
        // not respawned.
        client.ensure_started(Path::new("."), &confiner).await.unwrap();
        client.ensure_started(Path::new("."), &confiner).await.unwrap();
    }

    #[tokio::test]
    async fn ensure_started_respawns_when_the_existing_connection_is_dead() {
        // Regression test for the final-review finding: nothing previously
        // proved that a *previously working* session, once its connection
        // died, actually gets a fresh spawn (and fresh `initialize`
        // handshake) on the next `ensure_started` call rather than the dead
        // state being silently reused. Mirrors
        // `lsp::tests::ensure_started_respawns_when_the_existing_connection_is_dead`:
        // wire a session whose connection is already dead, then call
        // `ensure_started` again — the resulting "not found" error (naming
        // the same program every retry would use) proves a fresh spawn was
        // genuinely attempted, not skipped. A respawn only ever redoes
        // `initialize`, never `tools/list`/`resources/list`/`prompts/list`
        // (see `ensure_started`'s doc comment) — a failed spawn never even
        // reaches `initialize`, so there is nothing further to observe here.
        let client = McpClient::new(
            "test-server".to_string(),
            "definitely-not-a-real-binary-xyz".to_string(),
            vec![],
            vec![],
        );
        let (client_reader, server_writer) = tokio::io::duplex(4096);
        let (_server_reader, client_writer) = tokio::io::duplex(4096);
        client.wire_for_test(client_reader, client_writer).await;
        drop(server_writer); // closes the write half -> reader sees EOF -> is_dead() becomes true

        for _ in 0..50 {
            let guard = client.state.lock().await;
            if guard.as_ref().unwrap().connection.is_dead() {
                break;
            }
            drop(guard);
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }

        let confiner: Arc<dyn ExecutionConfiner> = Arc::new(aivyx_sandbox::NoopConfiner);
        let err = client
            .ensure_started(Path::new("."), &confiner)
            .await
            .unwrap_err();
        let message = err.to_string();
        assert!(
            message.contains("definitely-not-a-real-binary-xyz"),
            "expected a fresh spawn attempt (and its failure) after detecting the dead \
             connection, got: {message}"
        );
    }

    #[tokio::test]
    async fn list_tools_parses_tools_from_a_scripted_response() {
        let client = wired_client(|method| {
            assert_eq!(method, "tools/list");
            serde_json::json!({
                "tools": [
                    {"name": "search_docs", "description": "search the docs", "inputSchema": {"type": "object"}}
                ]
            })
        })
        .await;
        let tools = client.list_tools().await.unwrap();
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].name, "search_docs");
        assert_eq!(tools[0].description, "search the docs");
    }

    #[tokio::test]
    async fn call_tool_concatenates_text_content_blocks_and_reports_is_error() {
        let client = wired_client(|method| {
            assert_eq!(method, "tools/call");
            serde_json::json!({
                "content": [
                    {"type": "text", "text": "first"},
                    {"type": "text", "text": "second"},
                    {"type": "image", "data": "base64stuff"}
                ],
                "isError": false
            })
        })
        .await;
        let (text, is_error) = client
            .call_tool("search_docs", serde_json::json!({"q": "rust"}))
            .await
            .unwrap();
        assert!(text.contains("first"));
        assert!(text.contains("second"));
        assert!(text.contains("[non-text content of type \"image\" omitted]"));
        assert!(!is_error);
    }

    #[tokio::test]
    async fn call_tool_reports_is_error_true_when_the_server_says_so() {
        let client = wired_client(|_| {
            serde_json::json!({
                "content": [{"type": "text", "text": "boom"}],
                "isError": true
            })
        })
        .await;
        let (text, is_error) = client
            .call_tool("search_docs", serde_json::json!({}))
            .await
            .unwrap();
        assert_eq!(text, "boom");
        assert!(is_error);
    }

    #[tokio::test]
    async fn list_resources_parses_resources_from_a_scripted_response() {
        let client = wired_client(|method| {
            assert_eq!(method, "resources/list");
            serde_json::json!({
                "resources": [
                    {"uri": "file:///a.txt", "name": "a.txt", "description": "a file"}
                ]
            })
        })
        .await;
        let resources = client.list_resources().await.unwrap();
        assert_eq!(resources.len(), 1);
        assert_eq!(resources[0].uri, "file:///a.txt");
    }

    #[tokio::test]
    async fn read_resource_renders_text_and_binary_placeholder_content() {
        let client = wired_client(|method| {
            assert_eq!(method, "resources/read");
            serde_json::json!({
                "contents": [
                    {"uri": "file:///a.txt", "text": "hello"},
                    {"uri": "file:///b.png", "blob": "base64stuff"}
                ]
            })
        })
        .await;
        let text = client.read_resource("file:///a.txt").await.unwrap();
        assert!(text.contains("hello"));
        assert!(text.contains("[binary resource content at file:///b.png omitted]"));
    }

    #[tokio::test]
    async fn list_prompts_parses_prompts_from_a_scripted_response() {
        let client = wired_client(|method| {
            assert_eq!(method, "prompts/list");
            serde_json::json!({
                "prompts": [
                    {"name": "summarize", "description": "summarize text", "arguments": [{"name": "text", "required": true}]}
                ]
            })
        })
        .await;
        let prompts = client.list_prompts().await.unwrap();
        assert_eq!(prompts.len(), 1);
        assert_eq!(prompts[0].name, "summarize");
        assert_eq!(prompts[0].arguments[0].name, "text");
        assert!(prompts[0].arguments[0].required);
    }

    #[tokio::test]
    async fn get_prompt_renders_expanded_messages_from_a_scripted_response() {
        let client = wired_client(|method| {
            assert_eq!(method, "prompts/get");
            serde_json::json!({
                "messages": [
                    {"role": "user", "content": {"type": "text", "text": "summarize this"}}
                ]
            })
        })
        .await;
        let text = client
            .get_prompt("summarize", Some(serde_json::json!({"text": "hi"})))
            .await
            .unwrap();
        assert!(text.contains("user"));
        assert!(text.contains("summarize this"));
    }

    #[tokio::test]
    async fn a_list_in_pages_is_read_to_its_end() {
        let page = std::sync::atomic::AtomicUsize::new(0);
        let client = wired_client(move |_| {
            let tool = |n: &str| serde_json::json!([{ "name": n, "inputSchema": {} }]);
            match page.fetch_add(1, std::sync::atomic::Ordering::Relaxed) {
                0 => serde_json::json!({ "tools": tool("one"), "nextCursor": "c1" }),
                _ => serde_json::json!({ "tools": tool("two") }),
            }
        })
        .await;
        let names: Vec<String> = client.list_tools().await.unwrap().into_iter().map(|t| t.name).collect();
        assert_eq!(names, ["one", "two"]);
        // A server that never ends its list doesn't hold the start-up.
        let client = wired_client(|_| serde_json::json!({ "tools": [], "nextCursor": "again" })).await;
        assert!(client.list_tools().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn text_inside_a_resource_block_and_a_link_are_shown() {
        let client = wired_client(|_| {
            serde_json::json!({ "content": [
                { "type": "resource", "resource": { "uri": "file:///a.txt", "text": "inside" } },
                { "type": "resource_link", "uri": "file:///b.txt", "name": "b" },
                { "type": "image", "data": "x", "mimeType": "image/png" },
            ]})
        })
        .await;
        let (text, _) = client.call_tool("t", serde_json::json!({})).await.unwrap();
        assert_eq!(text, "inside\n[resource: file:///b.txt]\n[non-text content of type \"image\" omitted]");
        let client = wired_client(|_| serde_json::json!({ "structuredContent": { "n": 3 } })).await;
        assert_eq!(client.call_tool("t", serde_json::json!({})).await.unwrap().0, "{\"n\":3}");
    }
}
