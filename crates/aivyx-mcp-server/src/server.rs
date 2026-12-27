//! The rmcp-facing layer: `code`/`code_reply` tool definitions, an
//! in-memory TTL-evicted session map, and the startup ceiling check.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use aivyx_core::Agent;
use rmcp::handler::server::tool::ToolRouter;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{
    CallToolResult, ContentBlock, Implementation, ProtocolVersion, ServerCapabilities, ServerConfig,
};
use rmcp::{ErrorData as McpError, ServerHandler, ServiceExt, tool, tool_handler, tool_router};
use serde::{Deserialize, Serialize};
use tokio::sync::{Mutex, OwnedSemaphorePermit, Semaphore};
use tokio_util::sync::CancellationToken;

use crate::session::{SessionConfig, build_session_agent, run_bounded_turn};
use crate::tiers::AccessLevel;

pub struct McpServerRunConfig {
    pub session_config: SessionConfig,
    pub max_access_level: AccessLevel,
    pub session_ttl: Duration,
    pub max_concurrent_sessions: usize,
    pub max_iterations: u32,
}

/// `events_rx` travels with its `Agent`: `Agent::run_turn` sends every
/// `AgentEvent` to whichever channel it was constructed with, baked in
/// once at `build_session_agent` (Task 3) time -- a `code_reply` call
/// must reuse the SAME receiver `code` first created, not a fresh,
/// disconnected one, or its accumulated text would always come back
/// empty. Storing them together is what makes that automatic.
struct StoredSession {
    agent: Agent,
    events_rx: tokio::sync::mpsc::UnboundedReceiver<aivyx_core::AgentEvent>,
    last_active: Instant,
}

/// Bounded, TTL-evicted in-memory session map -- the whole of "cleanup"
/// for v1 (Global Constraints: no `close_session` tool). `evict_stale`
/// and `begin` are separated from insertion so each is
/// independently testable.
struct SessionMap {
    sessions: HashMap<String, StoredSession>,
    ttl: Duration,
    max_concurrent: usize,
    /// One permit per session answering a call right now; those are not in
    /// `sessions`, but count towards `max_concurrent` as well.
    running: Arc<Semaphore>,
}

impl SessionMap {
    fn new(ttl: Duration, max_concurrent: usize) -> Self {
        Self {
            sessions: HashMap::new(),
            ttl,
            max_concurrent,
            running: Arc::new(Semaphore::new(max_concurrent)),
        }
    }

    /// Removes every session idle longer than `ttl`. Call before every
    /// insert/lookup so staleness is judged relative to "now", not to
    /// whenever the map was last touched.
    fn evict_stale(&mut self) {
        let ttl = self.ttl;
        self.sessions.retain(|_, s| s.last_active.elapsed() < ttl);
    }

    /// Makes room for a call: a permit to hold while its session runs, or
    /// `None` when as many as allowed already do. Closes the sessions idle
    /// longest when idle and running ones together would be too many.
    fn begin(&mut self) -> Option<OwnedSemaphorePermit> {
        self.evict_stale();
        let permit = Arc::clone(&self.running).try_acquire_owned().ok()?;
        let running = self.max_concurrent - self.running.available_permits();
        while self.sessions.len() + running > self.max_concurrent {
            let oldest = self.sessions.iter().min_by_key(|(_, s)| s.last_active);
            let Some(id) = oldest.map(|(id, _)| id.clone()) else { break };
            self.sessions.remove(&id);
        }
        Some(permit)
    }

    fn insert(
        &mut self,
        id: String,
        agent: Agent,
        events_rx: tokio::sync::mpsc::UnboundedReceiver<aivyx_core::AgentEvent>,
    ) {
        self.sessions.insert(
            id,
            StoredSession {
                agent,
                events_rx,
                last_active: Instant::now(),
            },
        );
    }

    /// Removes and returns the session, so its turn can run WITHOUT
    /// holding the map's lock -- the whole point of this method existing
    /// instead of a borrow-returning accessor. Returns None if the id
    /// doesn't exist, has expired, OR is already checked out by another
    /// in-flight code_reply call (this last case is intentional: two
    /// concurrent code_reply calls for the SAME session_id must not both
    /// get a copy of the same Agent).
    fn take(&mut self, id: &str) -> Option<StoredSession> {
        self.sessions.remove(id)
    }

    /// Re-inserts a session after its turn completes, refreshing
    /// last_active to now (not whenever it was originally checked out) --
    /// called regardless of whether the turn itself succeeded or errored,
    /// since a turn-level error (e.g. a backend network failure) does not
    /// mean the Agent's own internal state is unusable for a future retry.
    fn put_back(&mut self, id: String, mut session: StoredSession) {
        session.last_active = Instant::now();
        self.sessions.insert(id, session);
    }
}

#[cfg(test)]
mod session_map_tests {
    use super::*;
    use crate::session::SessionConfig;
    use aivyx_core::AgentEvent;
    use aivyx_llm::{ChatRequest, FinishReason, LlmBackend, LlmError, StreamEvent};
    use aivyx_sandbox::NoopConfiner;
    use aivyx_tools::ToolRegistry;
    use futures::StreamExt;
    use futures::stream::BoxStream;

    struct MockBackend;
    #[async_trait::async_trait]
    impl LlmBackend for MockBackend {
        fn model_id(&self) -> &str {
            "mock"
        }
        async fn stream_chat(
            &self,
            _r: ChatRequest,
        ) -> Result<BoxStream<'static, Result<StreamEvent, LlmError>>, LlmError> {
            Ok(futures::stream::iter([Ok(StreamEvent::Done {
                finish_reason: FinishReason::Stop,
            })])
            .boxed())
        }
    }

    /// A real, minimal `Agent` built via `build_session_agent` (Task 3's
    /// own function, already proven in `session.rs`'s own tests) plus its
    /// matching `events_rx` -- this module's tests only exercise map
    /// bookkeeping (eviction order, TTL, touch-refresh), never a real turn.
    async fn fake_session() -> (Agent, tokio::sync::mpsc::UnboundedReceiver<AgentEvent>) {
        let config = SessionConfig {
            llm: Arc::new(MockBackend),
            confiner: Arc::new(NoopConfiner),
            checkpointer: None,
            repo_map: None,
            kv_cache_handles: None,
            base_registry: ToolRegistry::new(),
            deny_paths: Vec::new(),
            read_only_paths: Vec::new(),
            cwd: std::env::temp_dir(),
            context_tokens: 8192,
            edit_format: aivyx_core::EditFormat::Native,
            broker_mode: false,
            generated_ignore: aivyx_tools::default_generated_patterns(),
        };
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<AgentEvent>();
        let agent = build_session_agent(&config, AccessLevel::Plan, tx).await;
        (agent, rx)
    }

    #[tokio::test]
    async fn running_and_idle_sessions_share_one_limit() {
        let mut map = SessionMap::new(Duration::from_secs(3600), 2);
        for id in ["a", "b"] {
            let (agent, rx) = fake_session().await;
            map.insert(id.to_string(), agent, rx);
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let first = map.begin().expect("room once the oldest idle one is closed");
        assert_eq!(map.sessions.keys().collect::<Vec<_>>(), ["b"]);
        let _second = map.begin().expect("room for a second");
        assert!(map.sessions.is_empty());
        assert!(map.begin().is_none(), "two are running");
        drop(first);
        assert!(map.begin().is_some());
    }

    #[tokio::test]
    async fn evict_stale_removes_only_sessions_past_the_ttl() {
        let mut map = SessionMap::new(Duration::from_millis(10), 8);
        let (stale, stale_rx) = fake_session().await;
        map.insert("stale".to_string(), stale, stale_rx);
        tokio::time::sleep(Duration::from_millis(20)).await;
        let (fresh, fresh_rx) = fake_session().await;
        map.insert("fresh".to_string(), fresh, fresh_rx);

        map.evict_stale();

        assert!(map.take("stale").is_none());
        assert!(map.take("fresh").is_some());
    }

    #[tokio::test]
    async fn take_then_put_back_refreshes_last_active_so_evict_stale_spares_it() {
        let mut map = SessionMap::new(Duration::from_millis(15), 8);
        let (s, s_rx) = fake_session().await;
        map.insert("s".to_string(), s, s_rx);
        tokio::time::sleep(Duration::from_millis(10)).await;
        // "touch" by taking it out and immediately putting it back --
        // put_back refreshes last_active, exactly like the old
        // touch_and_borrow did.
        let session = map.take("s").expect("touched before its TTL expires");
        map.put_back("s".to_string(), session);
        tokio::time::sleep(Duration::from_millis(10)).await;
        // 10ms since the touch above -- still under the 15ms TTL relative
        // to that touch, even though 20ms have passed since insertion.
        map.evict_stale();
        assert!(
            map.take("s").is_some(),
            "the touch above must have reset the TTL clock"
        );
    }

    #[tokio::test]
    async fn take_makes_a_session_unavailable_until_put_back() {
        let mut map = SessionMap::new(Duration::from_secs(3600), 8);
        let (s, s_rx) = fake_session().await;
        map.insert("s".to_string(), s, s_rx);

        let checked_out = map.take("s").expect("session exists");
        assert!(
            map.take("s").is_none(),
            "a session already checked out must not be handed to a second concurrent caller"
        );

        map.put_back("s".to_string(), checked_out);
        assert!(
            map.take("s").is_some(),
            "put_back must make the session available again"
        );
    }
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct CodeParams {
    /// A complete, self-contained description of the task -- the session
    /// starts with no context beyond this text.
    pub task: String,
    /// "plan": read and search only. "edit": also change files. "execute":
    /// also use the web. Refused above the level this server allows.
    #[schemars(extend("enum" = ["plan", "edit", "execute"]))]
    pub access_level: String,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct CodeReplyParams {
    pub session_id: String,
    pub message: String,
}

#[derive(Debug, Serialize)]
struct CodeOutcome {
    session_id: String,
    result: String,
}

fn mcp_error(detail: impl Into<String>) -> McpError {
    McpError::internal_error(detail.into(), None)
}

/// The caller asked for something this server won't do (an unknown or
/// over-ceiling access level, an unknown session): invalid params, not a
/// server fault.
fn caller_error(detail: impl Into<String>) -> McpError {
    McpError::invalid_params(detail.into(), None)
}

/// A turn that failed (e.g. the model server is down) is a tool result
/// marked as an error, so the calling model sees why, rather than a
/// protocol error. `done` is what the session said and changed before;
/// `session` is there to carry on with.
fn turn_failed(error: impl std::fmt::Display, done: &str, session: Option<&str>) -> CallToolResult {
    let mut text = format!("the session's turn failed: {error}");
    if !done.is_empty() {
        text.push_str(&format!("\n\nBefore that:\n{done}"));
    }
    if let Some(id) = session {
        text.push_str(&format!("\n\nTo carry on, call code_reply with session_id {id}"));
    }
    CallToolResult::error(vec![ContentBlock::text(text)])
}

/// `value`, unless it is blank: a blank message would only make the model
/// guess.
fn not_blank(value: String, name: &str) -> Result<String, McpError> {
    if value.trim().is_empty() {
        return Err(caller_error(format!("{name} is empty")));
    }
    Ok(value)
}

#[derive(Clone)]
pub struct AivyxCoderMcpServer {
    tool_router: ToolRouter<Self>,
    sessions: Arc<Mutex<SessionMap>>,
    session_config: Arc<SessionConfig>,
    max_access_level: AccessLevel,
    max_iterations: u32,
}

#[tool_router]
impl AivyxCoderMcpServer {
    fn new(config: McpServerRunConfig) -> Self {
        Self {
            tool_router: Self::tool_router(),
            sessions: Arc::new(Mutex::new(SessionMap::new(
                config.session_ttl,
                config.max_concurrent_sessions,
            ))),
            session_config: Arc::new(config.session_config),
            max_access_level: config.max_access_level,
            max_iterations: config.max_iterations,
        }
    }

    #[tool(
        description = "Delegate a bounded coding task to aivyx-coder. access_level is \
        \"plan\" (read and search), \"edit\" (also change files), or \"execute\" (also use the \
        web); no level runs commands or tests, so check the work yourself. \
        Returns a session_id for use with code_reply, plus the session's final answer."
    )]
    async fn code(
        &self,
        Parameters(params): Parameters<CodeParams>,
        cancellation: CancellationToken,
    ) -> Result<CallToolResult, McpError> {
        let level = AccessLevel::parse(&params.access_level).map_err(caller_error)?;
        if !level.at_most(&self.max_access_level) {
            return Err(caller_error(format!(
                "access_level {:?} is above this server's configured ceiling, {:?}",
                params.access_level,
                self.max_access_level.as_str()
            )));
        }
        let task = not_blank(params.task, "task")?;
        let Some(permit) = self.sessions.lock().await.begin() else {
            return Ok(CallToolResult::error(vec![ContentBlock::text(format!(
                "{} sessions are already running, the most this server allows; try again when \
                 one has answered",
                self.sessions.lock().await.max_concurrent
            ))]));
        };

        let (events_tx, mut events_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut agent = build_session_agent(&self.session_config, level, events_tx).await;
        let (result, text) = run_bounded_turn(
            &mut agent,
            &mut events_rx,
            task,
            &self.session_config.cwd,
            self.max_iterations,
            cancellation.clone(),
        )
        .await;
        // Kept unless nobody could use it: the answer to a cancelled call,
        // and the id in it, never reach the client, and a session that
        // failed before it did anything is no better than a new one (many
        // of those would push out sessions still in use).
        let keep = !cancellation.is_cancelled() && (result.is_ok() || !text.is_empty());
        let session_id = uuid::Uuid::new_v4().to_string();
        {
            let mut sessions = self.sessions.lock().await;
            if keep {
                sessions.insert(session_id.clone(), agent, events_rx);
            }
            // Idle from here on; counted once at every moment.
            drop(permit);
        }
        if let Err(e) = result {
            return Ok(turn_failed(e, &text, keep.then_some(session_id.as_str())));
        }

        let content = ContentBlock::json(CodeOutcome {
            session_id,
            result: text,
        })
        .map_err(|e| mcp_error(format!("failed to encode result: {e}")))?;
        Ok(CallToolResult::success(vec![content]))
    }

    #[tool(
        description = "Continue a session started by code, with a follow-up message. The \
        access level chosen at session start is not renegotiable here."
    )]
    async fn code_reply(
        &self,
        Parameters(params): Parameters<CodeReplyParams>,
        cancellation: CancellationToken,
    ) -> Result<CallToolResult, McpError> {
        let message = not_blank(params.message, "message")?;
        let (mut session, permit) = {
            let mut sessions = self.sessions.lock().await;
            sessions.evict_stale();
            let session = sessions.take(&params.session_id).ok_or_else(|| {
                caller_error(format!(
                    "no session {:?} -- it was idle too long, was closed to make room for a \
                     newer one, or is answering another message right now",
                    params.session_id
                ))
            })?;
            // It was idle, so it has its place among the running ones.
            (session, sessions.begin())
        }; // lock released here -- the turn below runs with no lock held

        // Reuses the SAME events_rx `code` first created (stored alongside
        // the Agent in StoredSession) -- Agent::run_turn sends to whatever
        // channel it was constructed with, baked in once at
        // build_session_agent time, so a fresh, disconnected channel here
        // would drain nothing and always return empty text.
        let (result, text) = run_bounded_turn(
            &mut session.agent,
            &mut session.events_rx,
            message,
            &self.session_config.cwd,
            self.max_iterations,
            cancellation,
        )
        .await;

        // Put back whatever the outcome: the caller has the id, and a model
        // server that failed once may be back.
        {
            let mut sessions = self.sessions.lock().await;
            sessions.put_back(params.session_id.clone(), session);
            drop(permit);
        }

        if let Err(e) = result {
            return Ok(turn_failed(e, &text, Some(&params.session_id)));
        }
        let content = ContentBlock::json(CodeOutcome {
            session_id: params.session_id,
            result: text,
        })
        .map_err(|e| mcp_error(format!("failed to encode result: {e}")))?;
        Ok(CallToolResult::success(vec![content]))
    }
}

// `router = self.tool_router` keeps rmcp 2.x's generated `call_tool`/
// `list_tools` dispatching through the instance's own stored router
// (built once in `new()`) rather than its new default of rebuilding a
// fresh `ToolRouter` via `Self::tool_router()` on every single call --
// same tool set either way (both routes are static), but this avoids a
// needless per-call router rebuild and keeps the `tool_router` field
// genuinely used instead of dead weight.
#[tool_handler(router = self.tool_router)]
impl ServerHandler for AivyxCoderMcpServer {
    fn get_info(&self) -> ServerConfig {
        // `ServerConfig` (rmcp 3.x's name for `ServerInfo`, == `InitializeResult`) is
        // `#[non_exhaustive]`, so it can't be built with a plain struct
        // literal -- `ServerConfig::new` + the `with_*` builder methods
        // replace that, keeping the exact same fields set as before.
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_protocol_version(ProtocolVersion::V_2025_06_18)
            // Not `Implementation::from_build_env()`: that is compiled
            // inside rmcp, so it reports rmcp's own name and version.
            .with_server_info(Implementation::new(
                "aivyx-coder",
                env!("CARGO_PKG_VERSION"),
            ))
            .with_instructions(format!(
                "Delegate bounded coding tasks to aivyx-coder via code/code_reply. The highest \
                 access_level allowed here is {:?}.",
                self.max_access_level.as_str()
            ))
    }
}

pub async fn run(config: McpServerRunConfig) -> anyhow::Result<()> {
    let server = AivyxCoderMcpServer::new(config);
    let service = server
        .serve(rmcp::transport::stdio())
        .await
        .inspect_err(|e| tracing::error!("aivyx-mcp-server: serving error: {e:?}"))?;
    service.waiting().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::SessionConfig;
    use aivyx_llm::{ChatRequest, FinishReason, LlmBackend, LlmError, StreamEvent};
    use aivyx_sandbox::NoopConfiner;
    use aivyx_tools::ToolRegistry;
    use futures::StreamExt;
    use futures::stream::BoxStream;
    use std::sync::Mutex as StdMutex;

    /// Scripted responses, one Vec<StreamEvent> per call -- proves
    /// code_reply's turn is a SECOND real call to the backend (not, e.g.,
    /// replaying the first response) and that its own TextDelta content
    /// makes it all the way back out, discriminating this test from one
    /// that would pass even with the events_rx bug the plan's fix note
    /// above describes (that bug makes code_reply's text always empty --
    /// this test's second assertion fails under it).
    struct ScriptedBackend {
        responses: StdMutex<std::collections::VecDeque<&'static str>>,
    }
    #[async_trait::async_trait]
    impl LlmBackend for ScriptedBackend {
        fn model_id(&self) -> &str {
            "scripted"
        }
        async fn stream_chat(
            &self,
            _r: ChatRequest,
        ) -> Result<BoxStream<'static, Result<StreamEvent, LlmError>>, LlmError> {
            let text = self.responses.lock().unwrap().pop_front().unwrap_or("");
            Ok(futures::stream::iter([
                Ok(StreamEvent::TextDelta(text.to_string())),
                Ok(StreamEvent::Done {
                    finish_reason: FinishReason::Stop,
                }),
            ])
            .boxed())
        }
    }

    fn server_with_ceiling(ceiling: AccessLevel) -> AivyxCoderMcpServer {
        let session_config = SessionConfig {
            llm: Arc::new(ScriptedBackend {
                responses: StdMutex::new(std::collections::VecDeque::from(vec![
                    "first answer",
                    "second answer",
                ])),
            }),
            confiner: Arc::new(NoopConfiner),
            checkpointer: None,
            repo_map: None,
            kv_cache_handles: None,
            base_registry: ToolRegistry::new(),
            deny_paths: Vec::new(),
            read_only_paths: Vec::new(),
            cwd: std::env::temp_dir(),
            context_tokens: 8192,
            edit_format: aivyx_core::EditFormat::Native,
            broker_mode: false,
            generated_ignore: aivyx_tools::default_generated_patterns(),
        };
        AivyxCoderMcpServer::new(McpServerRunConfig {
            session_config,
            max_access_level: ceiling,
            session_ttl: Duration::from_secs(3600),
            max_concurrent_sessions: 8,
            max_iterations: 10,
        })
    }

    /// `Implementation::from_build_env` is compiled inside rmcp, so it
    /// would report rmcp's own name and version.
    #[test]
    fn server_info_names_aivyx_coder() {
        let info = server_with_ceiling(AccessLevel::Plan).get_info();
        assert_eq!(info.server_info.name, "aivyx-coder");
        assert_eq!(info.server_info.version, env!("CARGO_PKG_VERSION"));
    }

    #[tokio::test]
    async fn code_then_code_reply_round_trips_real_conversation_state() {
        let server = server_with_ceiling(AccessLevel::Execute);
        let first = server
            .code(
                Parameters(CodeParams {
                    task: "start".to_string(),
                    access_level: "plan".to_string(),
                }),
                CancellationToken::new(),
            )
            .await
            .expect("code call should succeed");
        let CallToolResult { content, .. } = first;
        let first_json: serde_json::Value = content[0]
            .as_text()
            .unwrap()
            .text
            .parse()
            .unwrap_or_else(|_| serde_json::from_str(&content[0].as_text().unwrap().text).unwrap());
        let session_id = first_json["session_id"].as_str().unwrap().to_string();
        assert_eq!(first_json["result"], "first answer");

        let second = server
            .code_reply(
                Parameters(CodeReplyParams {
                    session_id: session_id.clone(),
                    message: "continue".to_string(),
                }),
                CancellationToken::new(),
            )
            .await
            .expect("code_reply should succeed");
        let second_json: serde_json::Value =
            serde_json::from_str(&second.content[0].as_text().unwrap().text).unwrap();
        assert_eq!(
            second_json["result"], "second answer",
            "code_reply must return its OWN turn's real text, not an empty string from a \
             disconnected events channel"
        );
        assert_eq!(second_json["session_id"], session_id);
    }

    #[tokio::test]
    async fn code_call_above_the_ceiling_is_rejected_before_any_agent_is_built() {
        let server = server_with_ceiling(AccessLevel::Plan);
        let outcome = server
            .code(
                Parameters(CodeParams {
                    task: "do something".to_string(),
                    access_level: "execute".to_string(),
                }),
                CancellationToken::new(),
            )
            .await;
        let err = outcome.expect_err("execute must be rejected when the ceiling is plan");
        assert_eq!(err.code, rmcp::model::ErrorCode::INVALID_PARAMS, "{err:?}");
    }

    #[tokio::test]
    async fn code_reply_against_an_unknown_session_id_fails_clearly() {
        let server = server_with_ceiling(AccessLevel::Execute);
        let outcome = server
            .code_reply(
                Parameters(CodeReplyParams {
                    session_id: "does-not-exist".to_string(),
                    message: "hi".to_string(),
                }),
                CancellationToken::new(),
            )
            .await;
        let err = outcome.expect_err("an unknown session is the caller's mistake");
        assert_eq!(err.code, rmcp::model::ErrorCode::INVALID_PARAMS, "{err:?}");
    }

    #[tokio::test]
    async fn a_cancelled_code_call_leaves_no_session_behind() {
        let server = server_with_ceiling(AccessLevel::Plan);
        let cancelled = CancellationToken::new();
        cancelled.cancel();
        let params = CodeParams { task: "start".into(), access_level: "plan".into() };
        server.code(Parameters(params), cancelled).await.unwrap();
        assert!(server.sessions.lock().await.sessions.is_empty());
    }
}
