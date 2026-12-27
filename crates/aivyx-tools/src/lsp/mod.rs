mod protocol;
mod transport;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use aivyx_sandbox::{ActionKind, ExecutionConfiner, PermissionRequest, PermissionTarget};
use tokio::sync::Mutex;

use crate::ToolError;
use transport::Connection;

struct Started {
    connection: Arc<Connection>,
    child: Option<tokio::process::Child>,
    /// The server's process group, killed when this session is replaced
    /// (respawn) or dropped, so helpers the server started go with it.
    /// `None` for a test-wired session with no process behind it.
    _group: Option<crate::process::ProcessGroup>,
    /// Ends the group's parent-death watcher when this session is dropped.
    _watch: Option<crate::process::ParentDeathGuard>,
    /// The files the server holds a copy of, with the text it was last sent.
    opened: HashMap<String, (PathBuf, String)>,
    next_doc_version: i32,
}

impl Started {
    /// `didOpen` the first time, `didChange` after that.
    async fn send_text(&mut self, uri: &str, path: PathBuf, text: String) -> Result<(), ToolError> {
        let version = self.next_doc_version;
        self.next_doc_version += 1;
        let (method, params) = if self.opened.contains_key(uri) {
            ("textDocument/didChange", serde_json::json!({
                "textDocument": { "uri": uri, "version": version },
                "contentChanges": [{ "text": text }],
            }))
        } else {
            ("textDocument/didOpen", serde_json::json!({
                "textDocument": { "uri": uri, "languageId": "rust", "version": version, "text": text },
            }))
        };
        self.opened.insert(uri.to_string(), (path, text));
        self.connection.notify(method, params).await
    }
}

/// Owns a lazily-spawned `rust-analyzer` subprocess (or, in tests, an
/// in-memory transport wired directly) and the LSP session state built on
/// top of it. Constructed once and shared via `Arc` between
/// `GoToDefinitionTool` and `FindReferencesTool` so both query the same
/// running server.
pub struct LspClient {
    program: String,
    timeout: Duration,
    state: Mutex<Option<Started>>,
    /// Set once a start was allowed (`ensure_started` only runs after the
    /// permission gate said yes): a failed start or a respawn after a crash
    /// isn't asked about again this session.
    start_approved: std::sync::atomic::AtomicBool,
}

impl LspClient {
    /// Production constructor — spawns `rust-analyzer` on first use.
    /// `timeout` bounds each JSON-RPC request (see `[lsp] timeout_secs`).
    pub fn new(timeout: Duration) -> Self {
        Self {
            program: "rust-analyzer".to_string(),
            timeout,
            state: Mutex::new(None),
            start_approved: std::sync::atomic::AtomicBool::new(false),
        }
    }

    /// Test-only: same lazy-spawn behavior, but spawns `program` instead
    /// of `rust-analyzer` — lets tests exercise the real
    /// process-spawn/confiner/error path with a program name chosen by
    /// the test (e.g. one that doesn't exist, to deterministically test
    /// the "not found" error) without requiring rust-analyzer installed.
    #[cfg(test)]
    pub(crate) fn with_program(program: &str, timeout: Duration) -> Self {
        Self {
            program: program.to_string(),
            timeout,
            state: Mutex::new(None),
            start_approved: std::sync::atomic::AtomicBool::new(false),
        }
    }

    /// Test-only: directly wires a session onto an already-open transport
    /// (e.g. a `tokio::io::duplex()` pair driven by a fake server task),
    /// bypassing the real spawn/confiner/initialize path entirely.
    #[cfg(test)]
    pub(crate) async fn wire_for_test(
        &self,
        reader: impl tokio::io::AsyncRead + Unpin + Send + 'static,
        writer: impl tokio::io::AsyncWrite + Unpin + Send + 'static,
    ) {
        *self.state.lock().await = Some(Started {
            connection: Arc::new(Connection::new(reader, writer)),
            child: None,
            _group: None,
            _watch: None,
            opened: HashMap::new(),
            next_doc_version: 1,
        });
    }

    /// What `go_to_definition`/`find_references` ask before running. The
    /// server's first start is approved like a command: rust-analyzer
    /// builds the project, running its build scripts and proc macros
    /// (repo code), so it's asked once a session; after that (running, or
    /// restarting after a failure) a query is only a read of `path`.
    pub(crate) fn permission_request(
        &self,
        tool_name: &str,
        path: PathBuf,
        arguments_preview: serde_json::Value,
    ) -> PermissionRequest {
        let approved = self.start_approved.load(std::sync::atomic::Ordering::Relaxed);
        let (action, target, preview) = if approved || self.is_running() {
            (ActionKind::Read, PermissionTarget::Path(path), None)
        } else {
            (
                ActionKind::Execute,
                PermissionTarget::Command { program: self.program.clone(), args: Vec::new() },
                Some(format!(
                    "Start {} for this project. It builds the project, which runs its build \
                     scripts and proc macros (sandboxed). Asked once: it keeps running for this \
                     session.",
                    self.program
                )),
            )
        };
        PermissionRequest {
            tool_name: tool_name.to_string(),
            action,
            target,
            arguments_preview,
            preview,
            diff: None,
        }
    }

    /// Whether a server is up. A held lock means a query or an (already
    /// approved) start is in progress, so that counts as running.
    fn is_running(&self) -> bool {
        match self.state.try_lock() {
            Ok(guard) => guard.as_ref().is_some_and(|started| !started.connection.is_dead()),
            Err(_) => true,
        }
    }

    /// Ensures a live, initialized LSP session exists for `cwd`, spawning
    /// (or respawning, if the previous process died) as needed. Cheap to
    /// call on every request — does nothing beyond a liveness check once a
    /// session is already running.
    pub(crate) async fn ensure_started(
        &self,
        cwd: &Path,
        confiner: &Arc<dyn ExecutionConfiner>,
    ) -> Result<(), ToolError> {
        self.start_approved.store(true, std::sync::atomic::Ordering::Relaxed);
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

        let mut command = build_command(&self.program, cwd);
        command = confiner.confine(command);
        command
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true)
            .process_group(0);
        let watch = crate::process::die_with_parent(&mut command, true);

        let mut child = command.spawn().map_err(|err| {
            ToolError::ExecutionFailed(if err.kind() == std::io::ErrorKind::NotFound {
                format!(
                    "{} not found on PATH — install it to use go_to_definition/find_references \
                     ({err})",
                    self.program
                )
            } else {
                // It exists but didn't start: installing it again won't help.
                format!(
                    "could not start {} ({err}) — check it is executable to use \
                     go_to_definition/find_references",
                    self.program
                )
            })
        })?;
        let group = crate::process::ProcessGroup::of(&child);
        let stdin = child.stdin.take().expect("stdin was piped");
        let stdout = child.stdout.take().expect("stdout was piped");
        let connection = Connection::new(stdout, stdin);

        initialize(&connection, cwd, self.timeout).await?;
        // rust-analyzer answers requests immediately even while its
        // initial workspace load/index is still running, silently
        // returning empty results rather than blocking — found via live
        // testing: a query issued right after `initialize` returned no
        // results, the identical query 10s later returned the correct
        // one. `wait_until_idle` gives real workspace-load latency a
        // chance to finish before this session is handed out for queries,
        // bounded by the same budget `[lsp] timeout_secs` already exists
        // to accommodate ("cold indexing can be slow"). Best-effort only:
        // it returns once the budget is exhausted regardless of whether
        // the server ever signals readiness. `self.state`'s lock is
        // deliberately still held across this wait (it was already held
        // across `initialize` above) — spawning only happens once per
        // session, so serializing a concurrent caller behind the *entire*
        // first-spawn-to-ready sequence is the correct trade-off: it
        // guarantees whoever gets the lock next sees an already-ready
        // session, rather than needing its own readiness wait too. This is
        // unrelated to `request()`'s per-query lock, which only clones the
        // `Arc<Connection>` before releasing the lock — that fix targets
        // steady-state query concurrency, not first-spawn setup.
        connection.wait_until_idle(self.timeout).await;

        *guard = Some(Started {
            connection: Arc::new(connection),
            child: Some(child),
            _group: Some(group),
            _watch: watch,
            opened: HashMap::new(),
            next_doc_version: 1,
        });
        Ok(())
    }

    /// Resolves the symbol at `path:line:column` (1-indexed) to its
    /// definition site via `rust-analyzer`. Returns `path:line:text` for
    /// each location found, or a clear "no definition found" message.
    pub async fn go_to_definition(
        &self,
        cwd: &Path,
        confiner: &Arc<dyn ExecutionConfiner>,
        path: &str,
        line: u32,
        column: u32,
    ) -> Result<String, ToolError> {
        self.ensure_started(cwd, confiner).await?;
        let abs_path = crate::path_resolve::resolve(cwd, path);
        let uri = path_to_uri(&abs_path);
        self.sync_document(&uri, &abs_path).await?;

        let params = serde_json::json!({
            "textDocument": { "uri": uri },
            "position": { "line": line.saturating_sub(1), "character": column.saturating_sub(1) },
        });
        let result = self.request("textDocument/definition", params).await?;
        self.report(cwd, &result, "definition").await
    }

    /// Finds every reference to the symbol at `path:line:column`
    /// (1-indexed) across the workspace via `rust-analyzer`. Returns
    /// `path:line:text` per reference site, or a clear "no references
    /// found" message.
    pub async fn find_references(
        &self,
        cwd: &Path,
        confiner: &Arc<dyn ExecutionConfiner>,
        path: &str,
        line: u32,
        column: u32,
    ) -> Result<String, ToolError> {
        self.ensure_started(cwd, confiner).await?;
        let abs_path = crate::path_resolve::resolve(cwd, path);
        let uri = path_to_uri(&abs_path);
        self.sync_document(&uri, &abs_path).await?;

        let params = serde_json::json!({
            "textDocument": { "uri": uri },
            "position": { "line": line.saturating_sub(1), "character": column.saturating_sub(1) },
            "context": { "includeDeclaration": true },
        });
        let result = self.request("textDocument/references", params).await?;
        self.report(cwd, &result, "references").await
    }

    /// The model's answer for `result`: a server still indexing hasn't seen
    /// everything, so it can't say that there is nothing.
    async fn report(
        &self,
        cwd: &Path,
        result: &serde_json::Value,
        what: &str,
    ) -> Result<String, ToolError> {
        let locations = parse_locations(result)?;
        let busy = self.state.lock().await.as_ref().is_some_and(|s| s.connection.is_busy());
        if locations.is_empty() {
            return Ok(if busy {
                format!(
                    "couldn't tell: rust-analyzer is still indexing the project and has found no \
                     {what} so far; ask again in a while, or use grep"
                )
            } else {
                format!("no {what} found")
            });
        }
        let mut found = format_locations(cwd, &locations).await?;
        if busy {
            found.push_str(
                "\n(rust-analyzer is still indexing the project: some may be missing)",
            );
        }
        Ok(found)
    }

    /// Sends `request`, bounded by `self.timeout` — cold `rust-analyzer`
    /// indexing on the first call can take a long time, so this is a
    /// per-request ceiling, not a per-session one.
    async fn request(
        &self,
        method: &str,
        params: serde_json::Value,
    ) -> Result<serde_json::Value, ToolError> {
        // Clone the `Arc<Connection>` under a short-lived lock and drop the
        // guard before awaiting the round trip — `Connection` has its own
        // internal synchronization (a writer `Mutex`, an `Arc<Mutex<HashMap>>`
        // of pending requests) and is safe to call concurrently, so holding
        // `self.state`'s lock for the whole in-flight request would
        // needlessly serialize concurrent `go_to_definition`/`find_references`
        // calls against each other and block `ensure_started`'s liveness
        // check while a slow query is outstanding.
        let connection = {
            let guard = self.state.lock().await;
            let started = guard.as_ref().expect("ensure_started just succeeded");
            started.connection.clone()
        };
        tokio::time::timeout(self.timeout, connection.request(method, params))
            .await
            .map_err(|_| {
                ToolError::ExecutionFailed(format!(
                    "rust-analyzer did not respond within {}s (cold indexing on a large \
                     workspace can be slow — increase [lsp] timeout_secs if needed)",
                    self.timeout.as_secs()
                ))
            })?
    }

    /// Keeps `rust-analyzer`'s view of `uri` current against a project
    /// with no persistent open-buffer concept: reads the file fresh from
    /// disk and sends `didOpen` (first time) or `didChange` (every
    /// subsequent time) immediately before every query, so an edit made
    /// via `write_file`/`edit_file` between two LSP calls is always
    /// reflected.
    async fn sync_document(&self, uri: &str, abs_path: &Path) -> Result<(), ToolError> {
        let content = tokio::fs::read_to_string(abs_path).await.map_err(|err| {
            ToolError::ExecutionFailed(format!("failed to read {}: {err}", abs_path.display()))
        })?;

        let mut guard = self.state.lock().await;
        let started = guard.as_mut().expect("ensure_started just succeeded");

        // The server takes its copy of an open file over the disk, so one
        // asked about earlier and edited since has to be sent again too.
        let others: Vec<(String, PathBuf)> = started
            .opened
            .iter()
            .filter(|(other, _)| *other != uri)
            .map(|(other, (path, _))| (other.clone(), path.clone()))
            .collect();
        for (other, path) in others {
            match tokio::fs::read_to_string(&path).await {
                Ok(text) if started.opened[&other].1 == text => {}
                Ok(text) => started.send_text(&other, path, text).await?,
                Err(_) => {
                    started.opened.remove(&other);
                    let params = serde_json::json!({ "textDocument": { "uri": other } });
                    started.connection.notify("textDocument/didClose", params).await?;
                }
            }
        }
        started.send_text(uri, abs_path.to_path_buf(), content).await
    }
}

fn build_command(program: &str, cwd: &Path) -> tokio::process::Command {
    let mut command = tokio::process::Command::new(program);
    command.current_dir(cwd);
    command
}

fn path_to_uri(path: &Path) -> String {
    // Escapes what a URI can't hold as it is (a space, `#`, `%`, `é`).
    reqwest::Url::from_file_path(path)
        .map_or_else(|()| format!("file://{}", path.display()), String::from)
}

/// `timeout` bounds the `initialize` round trip the same way
/// `LspClient::request` bounds every later query — without this, a
/// server that never answers the handshake hangs `ensure_started`
/// forever while holding `self.state`'s lock, which then blocks every
/// subsequent `go_to_definition`/`find_references` call too (found via a
/// real CI hang: this call site was the one path in the whole module
/// with no timeout at all).
async fn initialize(
    connection: &Connection,
    cwd: &Path,
    timeout: Duration,
) -> Result<(), ToolError> {
    let root_uri = path_to_uri(cwd);
    let params = serde_json::json!({
        "processId": std::process::id(),
        "rootUri": root_uri,
        // Without asking, rust-analyzer reports neither its progress nor
        // when it's ready, and `wait_until_idle` can't tell.
        "capabilities": {
            "window": { "workDoneProgress": true },
            "experimental": { "serverStatusNotification": true },
        },
        "workspaceFolders": [{ "uri": root_uri, "name": "workspace" }],
    });
    tokio::time::timeout(timeout, connection.request("initialize", params))
        .await
        .map_err(|_| {
            ToolError::ExecutionFailed(format!(
                "rust-analyzer did not respond to the initialize handshake within {}s",
                timeout.as_secs()
            ))
        })?
        .map_err(|_| {
            ToolError::ExecutionFailed(
                "rust-analyzer exited while starting — check that `rust-analyzer --version` works \
                 in this project (with rustup, a toolchain must be installed)"
                    .to_string(),
            )
        })?;
    connection.notify("initialized", serde_json::json!({})).await?;
    Ok(())
}

fn parse_locations(result: &serde_json::Value) -> Result<Vec<protocol::Location>, ToolError> {
    match result {
        serde_json::Value::Null => Ok(Vec::new()),
        serde_json::Value::Array(_) => serde_json::from_value(result.clone()),
        _ => serde_json::from_value(result.clone()).map(|location| vec![location]),
    }
    .map_err(|err| {
        ToolError::ExecutionFailed(format!("rust-analyzer's answer couldn't be read: {err}"))
    })
}

async fn format_locations(
    cwd: &Path,
    locations: &[protocol::Location],
) -> Result<String, ToolError> {
    const MAX_SHOWN: usize = 200;
    let mut lines = Vec::new();
    let mut files: HashMap<PathBuf, Vec<String>> = HashMap::new();
    for location in locations.iter().take(MAX_SHOWN) {
        let path = uri_to_path(&location.uri);
        let display_path = path.strip_prefix(cwd).unwrap_or(&path).display().to_string();
        let line_number = location.range.start.line + 1; // back to 1-indexed
        if !files.contains_key(&path) {
            let text = tokio::fs::read_to_string(&path).await.unwrap_or_default();
            files.insert(path.clone(), text.lines().map(str::to_string).collect());
        }
        let line = files[&path].get(location.range.start.line as usize).map_or("", |l| l.trim());
        let text = crate::bounded_read::clip_line(line, location.range.start.character as usize);
        lines.push(format!("{display_path}:{line_number}:{text}"));
    }
    if locations.len() > MAX_SHOWN {
        lines.push(format!("... {} in all, showing the first {MAX_SHOWN}", locations.len()));
    }
    Ok(lines.join("\n"))
}

fn uri_to_path(uri: &str) -> std::path::PathBuf {
    reqwest::Url::parse(uri)
        .ok()
        .and_then(|url| url.to_file_path().ok())
        .unwrap_or_else(|| PathBuf::from(uri.strip_prefix("file://").unwrap_or(uri)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use aivyx_sandbox::NoopConfiner;
    use std::sync::atomic::{AtomicBool, Ordering};

    #[tokio::test]
    async fn an_approved_start_isnt_asked_again_after_it_fails() {
        // The user allowed rust-analyzer once; a failed start (or a crash
        // and respawn) must not turn every later call into a new question.
        let client =
            LspClient::with_program("definitely-not-a-real-binary-xyz", Duration::from_secs(5));
        let ask = |client: &LspClient| {
            client.permission_request("go_to_definition", PathBuf::from("/p/src/lib.rs"), serde_json::json!({}))
        };
        assert_eq!(ask(&client).action, ActionKind::Execute);

        let confiner: Arc<dyn ExecutionConfiner> = Arc::new(aivyx_sandbox::NoopConfiner);
        let dir = tempfile::tempdir().unwrap();
        assert!(client.go_to_definition(dir.path(), &confiner, "lib.rs", 1, 1).await.is_err());

        assert_eq!(ask(&client).action, ActionKind::Read);
    }

    /// Records whether `confine()` was invoked, without altering the
    /// command — lets a test assert the confiner was actually consulted.
    struct SpyConfiner {
        called: AtomicBool,
    }

    impl SpyConfiner {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                called: AtomicBool::new(false),
            })
        }
    }

    impl ExecutionConfiner for SpyConfiner {
        fn confine(&self, command: tokio::process::Command) -> tokio::process::Command {
            self.called.store(true, Ordering::SeqCst);
            command
        }
    }

    #[test]
    fn build_command_and_confine_together_produce_a_confined_command() {
        // Exercises exactly the two calls `ensure_started` makes before
        // spawning — without actually spawning anything, so it needs no
        // real binary at all.
        let spy = SpyConfiner::new();
        let confiner: Arc<dyn ExecutionConfiner> = spy.clone();
        let command = build_command("rust-analyzer", Path::new("."));
        let _confined = confiner.confine(command);
        assert!(spy.called.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn ensure_started_reports_a_clear_error_when_the_program_is_missing() {
        let client = LspClient::with_program(
            "definitely-not-a-real-binary-xyz",
            Duration::from_secs(5),
        );
        let confiner: Arc<dyn ExecutionConfiner> = Arc::new(NoopConfiner);

        let err = client
            .ensure_started(Path::new("."), &confiner)
            .await
            .unwrap_err();
        let ToolError::ExecutionFailed(msg) = err else {
            panic!("expected ExecutionFailed")
        };
        assert!(msg.contains("not found on PATH"));
        assert!(msg.contains("definitely-not-a-real-binary-xyz"));
    }

    /// A server binary that exists but can't be started (here: not
    /// executable) is not reported as missing from PATH.
    #[tokio::test]
    async fn a_server_that_cannot_start_is_not_reported_as_missing() {
        let dir = tempfile::tempdir().unwrap();
        let program = dir.path().join("rust-analyzer");
        std::fs::write(&program, "#!/bin/sh\nexit 0\n").unwrap(); // mode 0644
        let client = LspClient::with_program(program.to_str().unwrap(), Duration::from_secs(5));
        let confiner: Arc<dyn ExecutionConfiner> = Arc::new(NoopConfiner);
        let err = client
            .ensure_started(Path::new("."), &confiner)
            .await
            .unwrap_err();
        let ToolError::ExecutionFailed(msg) = err else {
            panic!("expected ExecutionFailed")
        };
        assert!(!msg.contains("not found"), "{msg}");
        assert!(msg.contains("could not start"), "{msg}");
    }

    #[tokio::test]
    async fn ensure_started_respawns_when_the_existing_connection_is_dead() {
        // Wire a session whose connection is already dead (server half
        // dropped immediately), then call `ensure_started` pointed at a
        // nonexistent program — the resulting "not found" error proves a
        // *fresh* spawn was actually attempted rather than the dead state
        // being silently reused as if it were still live.
        let client =
            LspClient::with_program("definitely-not-a-real-binary-xyz", Duration::from_secs(5));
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
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        let confiner: Arc<dyn ExecutionConfiner> = Arc::new(NoopConfiner);
        let err = client
            .ensure_started(Path::new("."), &confiner)
            .await
            .unwrap_err();
        let ToolError::ExecutionFailed(msg) = err else {
            panic!("expected ExecutionFailed")
        };
        assert!(
            msg.contains("not found on PATH"),
            "expected a fresh spawn attempt (and its failure) after detecting the dead \
             connection, got: {msg}"
        );
    }

    #[tokio::test]
    async fn ensure_started_reuses_an_already_healthy_session_without_respawning() {
        // Wire a *live* session (both duplex halves stay open) pointed at a
        // program that can never exist. If either call to `ensure_started`
        // incorrectly decided the session was dead and tried to respawn, it
        // would immediately fail trying to spawn the nonexistent binary —
        // so two `Ok(())`s prove the healthy session was reused both times,
        // not respawned.
        let client =
            LspClient::with_program("definitely-not-a-real-binary-xyz", Duration::from_secs(5));
        let (client_reader, _server_writer) = tokio::io::duplex(4096);
        let (_server_reader, client_writer) = tokio::io::duplex(4096);
        client.wire_for_test(client_reader, client_writer).await;

        let confiner: Arc<dyn ExecutionConfiner> = Arc::new(NoopConfiner);

        client
            .ensure_started(Path::new("."), &confiner)
            .await
            .expect("first call should reuse the already-healthy wired session");
        client
            .ensure_started(Path::new("."), &confiner)
            .await
            .expect("second call should also reuse the already-healthy wired session");
    }

    /// Drives a fake LSP server against one half of a duplex pair: reads
    /// exactly one framed request, asserts its method, and writes back a
    /// canned response — enough to test `go_to_definition`/`find_references`
    /// end-to-end (including the didOpen/didChange it sends first) without
    /// a real rust-analyzer.
    /// Returns the full request value it responded to (not just its
    /// method) so callers can assert on `params` — in particular the
    /// `position` field, to verify 1-indexed-input-to-0-indexed-request
    /// conversion happened correctly on the way out.
    async fn fake_server_respond_once(
        mut reader: impl tokio::io::AsyncBufRead + Unpin,
        mut writer: impl tokio::io::AsyncWrite + Unpin,
        expected_method: &str,
        result: serde_json::Value,
    ) -> serde_json::Value {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        // Read frames until we see one carrying "id" (a request, not a
        // notification like didOpen/didChange) — that's the one this
        // helper responds to.
        loop {
            let mut header = String::new();
            let mut content_length = None;
            loop {
                header.clear();
                tokio::io::AsyncBufReadExt::read_line(&mut reader, &mut header)
                    .await
                    .unwrap();
                let text = header.trim_end_matches(['\r', '\n']);
                if text.is_empty() {
                    break;
                }
                if let Some(value) = text.strip_prefix("Content-Length:") {
                    content_length = value.trim().parse::<usize>().ok();
                }
            }
            let mut body = vec![0u8; content_length.unwrap()];
            reader.read_exact(&mut body).await.unwrap();
            let value: serde_json::Value = serde_json::from_slice(&body).unwrap();

            if let Some(id) = value.get("id") {
                assert_eq!(value["method"], expected_method);
                let response = serde_json::json!({"jsonrpc": "2.0", "id": id, "result": result});
                let response_body = serde_json::to_vec(&response).unwrap();
                let header = format!("Content-Length: {}\r\n\r\n", response_body.len());
                writer.write_all(header.as_bytes()).await.unwrap();
                writer.write_all(&response_body).await.unwrap();
                writer.flush().await.unwrap();
                return value;
            }
            // else: a notification (didOpen/didChange) — keep reading.
        }
    }

    #[tokio::test]
    async fn go_to_definition_formats_a_single_location_as_path_line_text() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("lib.rs"), "fn fib(n: u64) -> u64 {\n    n\n}\n").unwrap();
        let uri = format!("file://{}", dir.path().join("lib.rs").display());

        let client = LspClient::new(Duration::from_secs(5));
        let (client_reader, server_writer) = tokio::io::duplex(8192);
        let (server_reader, client_writer) = tokio::io::duplex(8192);
        client.wire_for_test(client_reader, client_writer).await;

        let server = tokio::spawn(async move {
            fake_server_respond_once(
                tokio::io::BufReader::new(server_reader),
                server_writer,
                "textDocument/definition",
                serde_json::json!({
                    "uri": uri,
                    "range": {"start": {"line": 0, "character": 3}, "end": {"line": 0, "character": 6}},
                }),
            )
            .await;
        });

        let confiner: Arc<dyn ExecutionConfiner> = Arc::new(NoopConfiner);
        let result = client
            .go_to_definition(dir.path(), &confiner, "lib.rs", 2, 5)
            .await
            .unwrap();

        assert_eq!(result, "lib.rs:1:fn fib(n: u64) -> u64 {");
        server.await.unwrap();
    }

    #[tokio::test]
    async fn go_to_definition_converts_one_indexed_input_to_zero_indexed_request_position() {
        // Response-side conversion (0-indexed -> 1-indexed) is covered by
        // `go_to_definition_formats_a_single_location_as_path_line_text`
        // above; this test covers the other direction — the *outgoing*
        // request must carry LSP's 0-indexed position even though the
        // tool's own arguments are 1-indexed.
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("lib.rs"), "fn fib(n: u64) -> u64 { n }\n").unwrap();

        let client = LspClient::new(Duration::from_secs(5));
        let (client_reader, server_writer) = tokio::io::duplex(8192);
        let (server_reader, client_writer) = tokio::io::duplex(8192);
        client.wire_for_test(client_reader, client_writer).await;

        let server = tokio::spawn(async move {
            fake_server_respond_once(
                tokio::io::BufReader::new(server_reader),
                server_writer,
                "textDocument/definition",
                serde_json::Value::Null,
            )
            .await
        });

        let confiner: Arc<dyn ExecutionConfiner> = Arc::new(NoopConfiner);
        // 1-indexed line 7, column 12 -> must arrive at the server as
        // 0-indexed line 6, character 11.
        let _ = client
            .go_to_definition(dir.path(), &confiner, "lib.rs", 7, 12)
            .await
            .unwrap();

        let request = server.await.unwrap();
        assert_eq!(request["params"]["position"]["line"], 6);
        assert_eq!(request["params"]["position"]["character"], 11);
    }

    #[tokio::test]
    async fn find_references_reports_no_references_found_on_null_result() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("lib.rs"), "fn fib(n: u64) -> u64 { n }\n").unwrap();

        let client = LspClient::new(Duration::from_secs(5));
        let (client_reader, server_writer) = tokio::io::duplex(8192);
        let (server_reader, client_writer) = tokio::io::duplex(8192);
        client.wire_for_test(client_reader, client_writer).await;

        let server = tokio::spawn(async move {
            let _ = fake_server_respond_once(
                tokio::io::BufReader::new(server_reader),
                server_writer,
                "textDocument/references",
                serde_json::Value::Null,
            )
            .await;
        });

        let confiner: Arc<dyn ExecutionConfiner> = Arc::new(NoopConfiner);
        let result = client
            .find_references(dir.path(), &confiner, "lib.rs", 1, 4)
            .await
            .unwrap();

        assert_eq!(result, "no references found");
        server.await.unwrap();
    }

    /// Before the project is indexed, "found nothing" is no answer.
    #[tokio::test]
    async fn an_answer_from_a_server_still_indexing_says_so() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.rs"), "fn a() {}\n").unwrap();
        let confiner: Arc<dyn ExecutionConfiner> = Arc::new(NoopConfiner);
        let uri = path_to_uri(&dir.path().join("a.rs"));
        let at = serde_json::json!({ "line": 0, "character": 3 });
        let found = serde_json::json!([{ "uri": uri, "range": { "start": at, "end": at } }]);
        for (answer, expected) in [(serde_json::Value::Null, "couldn't tell"), (found, "may be missing")] {
            let (client, _) =
                recording_client(move |_| serde_json::json!({ "result": answer })).await;
            client.state.lock().await.as_ref().unwrap().connection.set_busy_for_test();
            let out = client.find_references(dir.path(), &confiner, "a.rs", 1, 4).await.unwrap();
            assert!(out.contains(expected) && out.contains("indexing"), "{out}");
            assert!(!out.contains("no references found"), "{out}");
        }
    }

    #[tokio::test]
    async fn an_answer_that_cant_be_read_is_not_nothing_found() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.rs"), "fn a() {}\n").unwrap();
        let confiner: Arc<dyn ExecutionConfiner> = Arc::new(NoopConfiner);
        let (client, _) =
            recording_client(|_| serde_json::json!({ "result": [{ "targetUri": "file:///a.rs" }] })).await;
        let err = client.go_to_definition(dir.path(), &confiner, "a.rs", 1, 4).await.unwrap_err();
        assert!(err.to_string().contains("couldn't be read"), "{err}");
    }

    #[tokio::test]
    async fn go_to_definition_sends_did_open_before_the_definition_request() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("lib.rs"), "fn fib(n: u64) -> u64 { n }\n").unwrap();

        let client = LspClient::new(Duration::from_secs(5));
        let (client_reader, server_writer) = tokio::io::duplex(8192);
        let (server_reader, client_writer) = tokio::io::duplex(8192);
        client.wire_for_test(client_reader, client_writer).await;

        let server = tokio::spawn(async move {
            let mut reader = tokio::io::BufReader::new(server_reader);
            // First frame must be the didOpen notification (no "id").
            // `read_one_message` is `pub(crate)` in `transport` (Task 1) —
            // referenced here via the sibling module path, not a bare
            // name, since this test lives in `lsp::tests`, not
            // `transport::tests`.
            let first = transport::read_one_message(&mut reader).await.unwrap().unwrap();
            assert_eq!(first["method"], "textDocument/didOpen");
            assert!(first.get("id").is_none());
            assert_eq!(first["params"]["textDocument"]["text"], "fn fib(n: u64) -> u64 { n }\n");

            // Then respond to the actual request.
            let _ = fake_server_respond_once(
                &mut reader,
                server_writer,
                "textDocument/definition",
                serde_json::Value::Null,
            )
            .await;
        });

        let confiner: Arc<dyn ExecutionConfiner> = Arc::new(NoopConfiner);
        let _ = client
            .go_to_definition(dir.path(), &confiner, "lib.rs", 1, 4)
            .await
            .unwrap();
        server.await.unwrap();
    }

    #[tokio::test]
    async fn find_references_formats_multiple_locations_as_one_line_each_in_order() {
        // `parse_locations`'s `Value::Array` branch has no other coverage —
        // every other test in this file responds with either `null` or a
        // single `Location` object, but `find_references` hits the array
        // shape constantly in practice (multiple reference sites).
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("lib.rs"),
            "fn fib(n: u64) -> u64 { n }\nfn call_fib() { fib(1); }\nfn call_fib_again() { fib(2); }\n",
        )
        .unwrap();
        let uri = format!("file://{}", dir.path().join("lib.rs").display());

        let client = LspClient::new(Duration::from_secs(5));
        let (client_reader, server_writer) = tokio::io::duplex(8192);
        let (server_reader, client_writer) = tokio::io::duplex(8192);
        client.wire_for_test(client_reader, client_writer).await;

        let server = tokio::spawn(async move {
            fake_server_respond_once(
                tokio::io::BufReader::new(server_reader),
                server_writer,
                "textDocument/references",
                serde_json::json!([
                    {
                        "uri": uri,
                        "range": {"start": {"line": 1, "character": 16}, "end": {"line": 1, "character": 19}},
                    },
                    {
                        "uri": uri,
                        "range": {"start": {"line": 2, "character": 22}, "end": {"line": 2, "character": 25}},
                    },
                ]),
            )
            .await;
        });

        let confiner: Arc<dyn ExecutionConfiner> = Arc::new(NoopConfiner);
        let result = client
            .find_references(dir.path(), &confiner, "lib.rs", 1, 4)
            .await
            .unwrap();

        assert_eq!(
            result,
            "lib.rs:2:fn call_fib() { fib(1); }\nlib.rs:3:fn call_fib_again() { fib(2); }"
        );
        server.await.unwrap();
    }

    #[tokio::test]
    async fn sync_document_sends_did_change_not_did_open_on_the_second_query() {
        // Only the *first*-query-sends-`didOpen` path had coverage before
        // this test — querying the same URI a second time in one session
        // must send `didChange`, not `didOpen` again.
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("lib.rs"), "fn fib(n: u64) -> u64 { n }\n").unwrap();

        let client = LspClient::new(Duration::from_secs(5));
        let (client_reader, server_writer) = tokio::io::duplex(8192);
        let (server_reader, client_writer) = tokio::io::duplex(8192);
        client.wire_for_test(client_reader, client_writer).await;

        let server = tokio::spawn(async move {
            let mut reader = tokio::io::BufReader::new(server_reader);
            let mut writer = server_writer;

            let first_sync = transport::read_one_message(&mut reader).await.unwrap().unwrap();
            assert_eq!(first_sync["method"], "textDocument/didOpen");
            assert!(first_sync.get("id").is_none());
            let _ = fake_server_respond_once(
                &mut reader,
                &mut writer,
                "textDocument/definition",
                serde_json::Value::Null,
            )
            .await;

            let second_sync = transport::read_one_message(&mut reader).await.unwrap().unwrap();
            assert_eq!(second_sync["method"], "textDocument/didChange");
            assert!(second_sync.get("id").is_none());
            let _ = fake_server_respond_once(
                &mut reader,
                &mut writer,
                "textDocument/definition",
                serde_json::Value::Null,
            )
            .await;
        });

        let confiner: Arc<dyn ExecutionConfiner> = Arc::new(NoopConfiner);
        client
            .go_to_definition(dir.path(), &confiner, "lib.rs", 1, 4)
            .await
            .unwrap();
        client
            .go_to_definition(dir.path(), &confiner, "lib.rs", 1, 4)
            .await
            .unwrap();

        server.await.unwrap();
    }

    #[tokio::test]
    async fn request_times_out_and_returns_a_clear_error_when_the_server_never_responds() {
        // Proves `request()`'s `tokio::time::timeout` wrapping actually
        // fires — a fake server that reads the request but never answers
        // must cause a bounded `Err`, not a hang.
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("lib.rs"), "fn fib(n: u64) -> u64 { n }\n").unwrap();

        let client = LspClient::new(Duration::from_millis(100));
        let (client_reader, server_writer) = tokio::io::duplex(8192);
        let (server_reader, client_writer) = tokio::io::duplex(8192);
        client.wire_for_test(client_reader, client_writer).await;

        let server = tokio::spawn(async move {
            let mut reader = tokio::io::BufReader::new(server_reader);
            let _ = transport::read_one_message(&mut reader).await; // didOpen
            let _ = transport::read_one_message(&mut reader).await; // definition request
            let _server_writer = server_writer; // keep the pipe open; never respond
            tokio::time::sleep(Duration::from_secs(10)).await;
        });

        let confiner: Arc<dyn ExecutionConfiner> = Arc::new(NoopConfiner);
        let started = std::time::Instant::now();
        let err = client
            .go_to_definition(dir.path(), &confiner, "lib.rs", 1, 4)
            .await
            .unwrap_err();
        let elapsed = started.elapsed();

        let ToolError::ExecutionFailed(msg) = err else {
            panic!("expected ExecutionFailed")
        };
        assert!(
            msg.contains("did not respond within"),
            "expected a timeout-specific message, got: {msg}"
        );
        assert!(
            elapsed < Duration::from_secs(1),
            "request() should have timed out quickly (timeout was 100ms), took {elapsed:?} instead"
        );

        server.abort();
    }

    /// A client wired to a server that records every message and answers
    /// each request with what `reply` makes of it.
    async fn recording_client(
        reply: impl Fn(&serde_json::Value) -> serde_json::Value + Send + 'static,
    ) -> (LspClient, Arc<std::sync::Mutex<Vec<serde_json::Value>>>) {
        use tokio::io::AsyncWriteExt;
        let client = LspClient::with_program("unused", Duration::from_secs(5));
        let (client_reader, mut server_writer) = tokio::io::duplex(1 << 20);
        let (server_reader, client_writer) = tokio::io::duplex(1 << 20);
        client.wire_for_test(client_reader, client_writer).await;
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let record = Arc::clone(&seen);
        tokio::spawn(async move {
            let mut reader = tokio::io::BufReader::new(server_reader);
            while let Ok(Some(message)) = transport::read_one_message(&mut reader).await {
                record.lock().unwrap().push(message.clone());
                if let Some(id) = message.get("id") {
                    let mut body = reply(&message);
                    body["jsonrpc"] = "2.0".into();
                    body["id"] = id.clone();
                    let body = body.to_string();
                    let framed = format!("Content-Length: {}\r\n\r\n{body}", body.len());
                    server_writer.write_all(framed.as_bytes()).await.unwrap();
                }
            }
        });
        (client, seen)
    }

    #[tokio::test]
    async fn a_path_with_a_space_or_a_hash_goes_and_comes_back() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().canonicalize().unwrap();
        std::fs::write(cwd.join("my #1 é.rs"), "fn a() {}\n").unwrap();
        let (client, seen) = recording_client(|m| {
            serde_json::json!({ "result": [{
                "uri": m["params"]["textDocument"]["uri"],
                "range": { "start": { "line": 0, "character": 3 } },
            }]})
        })
        .await;
        let confiner: Arc<dyn ExecutionConfiner> = Arc::new(NoopConfiner);
        let out = client.go_to_definition(&cwd, &confiner, "my #1 é.rs", 1, 4).await.unwrap();
        assert_eq!(out, "my #1 é.rs:1:fn a() {}");
        let uri = seen.lock().unwrap()[0]["params"]["textDocument"]["uri"].as_str().unwrap().to_string();
        assert!(uri.ends_with("/my%20%231%20%C3%A9.rs"), "{uri}");
    }

    #[tokio::test]
    async fn an_error_is_not_no_definition_and_a_passing_one_is_retried() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.rs"), "fn a() {}\n").unwrap();
        let confiner: Arc<dyn ExecutionConfiner> = Arc::new(NoopConfiner);
        let (client, _) =
            recording_client(|_| serde_json::json!({ "error": { "code": -32603, "message": "it broke" } })).await;
        let err = client.go_to_definition(dir.path(), &confiner, "a.rs", 1, 4).await.unwrap_err();
        assert!(err.to_string().contains("it broke"), "{err}");
        // -32801: the file changed while it was looking.
        let tries = AtomicBool::new(false);
        let (client, _) = recording_client(move |_| {
            if tries.swap(true, Ordering::SeqCst) {
                serde_json::json!({ "result": null })
            } else {
                serde_json::json!({ "error": { "code": -32801, "message": "content modified" } })
            }
        })
        .await;
        let out = client.go_to_definition(dir.path(), &confiner, "a.rs", 1, 4).await.unwrap();
        assert_eq!(out, "no definition found");
    }

    /// The server trusts its copy of an opened file over the disk, so an
    /// edit to one asked about earlier has to reach it too.
    #[tokio::test]
    async fn a_file_opened_earlier_is_brought_up_to_date() {
        let dir = tempfile::tempdir().unwrap();
        for f in ["a.rs", "b.rs", "gone.rs"] {
            std::fs::write(dir.path().join(f), "fn a() {}\n").unwrap();
        }
        let confiner: Arc<dyn ExecutionConfiner> = Arc::new(NoopConfiner);
        let (client, seen) = recording_client(|_| serde_json::json!({ "result": null })).await;
        for f in ["a.rs", "gone.rs"] {
            client.go_to_definition(dir.path(), &confiner, f, 1, 4).await.unwrap();
        }
        std::fs::write(dir.path().join("a.rs"), "fn renamed() {}\n").unwrap();
        std::fs::remove_file(dir.path().join("gone.rs")).unwrap();
        seen.lock().unwrap().clear();
        client.go_to_definition(dir.path(), &confiner, "b.rs", 1, 4).await.unwrap();
        let seen = seen.lock().unwrap();
        let sent = |method: &str, file: &str| {
            seen.iter().any(|m| {
                m["method"] == method && m["params"]["textDocument"]["uri"].as_str().unwrap().ends_with(file)
            })
        };
        assert!(sent("textDocument/didChange", "/a.rs"), "{seen:?}");
        assert!(sent("textDocument/didClose", "/gone.rs") && sent("textDocument/didOpen", "/b.rs"), "{seen:?}");
    }

    #[tokio::test]
    async fn very_many_references_are_cut() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.rs"), "fn a() {}\n").unwrap();
        let (client, _) = recording_client(|m| {
            let one = serde_json::json!({
                "uri": m["params"]["textDocument"]["uri"],
                "range": { "start": { "line": 0, "character": 3 } },
            });
            serde_json::json!({ "result": vec![one; 1000] })
        })
        .await;
        let confiner: Arc<dyn ExecutionConfiner> = Arc::new(NoopConfiner);
        let out = client.find_references(dir.path(), &confiner, "a.rs", 1, 4).await.unwrap();
        assert!(out.lines().count() <= 201, "{} lines", out.lines().count());
        assert!(out.contains("1000"), "says how many there are");
    }

    /// Against the real rust-analyzer: a folder with a space, and an edit to
    /// a file asked about earlier. Run with `--ignored`.
    #[tokio::test]
    #[ignore = "needs rust-analyzer"]
    async fn the_real_server_follows_edits_in_a_folder_with_a_space() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap().join("my project #1");
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("Cargo.toml"), "[package]\nname = \"x\"\nversion = \"0.1.0\"\nedition = \"2021\"\n").unwrap();
        std::fs::write(root.join("src/a.rs"), "pub fn target() {}\n").unwrap();
        std::fs::write(root.join("src/lib.rs"), "mod a;\npub fn go() {\n    a::target();\n}\n").unwrap();
        let client = LspClient::new(Duration::from_secs(60));
        let confiner: Arc<dyn ExecutionConfiner> = Arc::new(NoopConfiner);
        let refs = client.find_references(&root, &confiner, "src/a.rs", 1, 8).await.unwrap();
        assert!(refs.contains("src/lib.rs:3:a::target();"), "{refs}");
        std::fs::write(root.join("src/a.rs"), "// moved\n// down\npub fn target() {}\n").unwrap();
        let def = client.go_to_definition(&root, &confiner, "src/lib.rs", 3, 8).await.unwrap();
        assert_eq!(def, "src/a.rs:3:pub fn target() {}");
    }
}
