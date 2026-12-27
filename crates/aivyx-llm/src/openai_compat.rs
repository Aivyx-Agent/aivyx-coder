use std::io::Write;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use aivyx_modelserver::{Event, ReplyReader, SseLines};
use aivyx_types::{
    ContentBlock, Message, Role, ToolCall, ToolCallId, ToolCallSource, ToolDefinition, ToolOutput,
};
use async_trait::async_trait;
use futures::stream::{self, BoxStream, Stream, StreamExt};
use serde::Serialize;

use crate::backend::{
    ChatRequest, FinishReason, LlmBackend, LlmError, SlotHint, StreamEvent, ToolChoice, root_cause,
};
use crate::local::{NotLocal, Resolve, SystemResolver};

/// How long to wait for a TCP+TLS handshake before giving up — this is
/// deliberately NOT a whole-request timeout, since a legitimately long
/// local-model generation can run far longer than any reasonable connect
/// window without anything being wrong.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// How long to tolerate silence between SSE chunks before treating the
/// backend as hung. Generous on purpose — large local models can be slow
/// between tokens — but bounded, since nothing else in this codebase can
/// currently interrupt a `stream_chat` call that just never produces
/// another byte.
const IDLE_TIMEOUT: Duration = Duration::from_secs(60);

/// How much of an error answer is kept: enough for any server's message,
/// not a whole error page.
const MAX_ERROR_BODY_BYTES: usize = 8 * 1024;

/// Talks to any server exposing an OpenAI-compatible `/chat/completions`
/// endpoint with SSE streaming — this covers Ollama (`/v1`), vLLM, and
/// llama.cpp's `--server` mode without backend-specific code.
///
/// Local-only: the constructors refuse a `base_url` that fails
/// `aivyx_route::require_local`, and every request checks it again (a
/// name's addresses can change), so nothing is ever sent to a server off
/// this machine or the operator's own network.
pub struct OpenAiCompatBackend {
    base_url: String,
    model: String,
    api_key: Option<String>,
    http: reqwest::Client,
    idle_timeout: Duration,
    debug_log: Option<Arc<Mutex<std::fs::File>>>,
    reasoning_effort: Option<String>,
    resolver: Arc<dyn Resolve>,
}

impl OpenAiCompatBackend {
    /// Fails when `base_url` isn't local. Blocking DNS: never call from
    /// async code; use [`connect`](Self::connect) there.
    pub fn new(
        base_url: impl Into<String>,
        model: impl Into<String>,
        api_key: Option<String>,
    ) -> Result<Self, NotLocal> {
        Self::with_idle_timeout(base_url, model, api_key, IDLE_TIMEOUT)
    }

    /// Like `new`, but with a caller-chosen silence tolerance. Council
    /// seats use this: a swapped-in Ollama model that has to cold-load
    /// tens of GB (possibly partially into CPU RAM) can legitimately take
    /// past the interactive default before its first token. Blocking DNS:
    /// never call from async code; use
    /// [`connect_with_idle_timeout`](Self::connect_with_idle_timeout) there.
    pub fn with_idle_timeout(
        base_url: impl Into<String>,
        model: impl Into<String>,
        api_key: Option<String>,
        idle_timeout: Duration,
    ) -> Result<Self, NotLocal> {
        Self::with_resolver(base_url, model, api_key, idle_timeout, Arc::new(SystemResolver))
    }

    /// Like `with_idle_timeout`, resolving `base_url`'s host through
    /// `resolver`, here and before every request (a seam for tests).
    /// Blocking DNS: never call from async code; use
    /// [`connect_with_resolver`](Self::connect_with_resolver) there.
    pub fn with_resolver(
        base_url: impl Into<String>,
        model: impl Into<String>,
        api_key: Option<String>,
        idle_timeout: Duration,
        resolver: Arc<dyn Resolve>,
    ) -> Result<Self, NotLocal> {
        let base_url = base_url.into();
        aivyx_route::require_local_with(&base_url, &*resolver)?;
        Ok(Self::checked(base_url, model.into(), api_key, idle_timeout, resolver))
    }

    /// [`new`](Self::new) for async code: the local-only check runs on the
    /// blocking pool (`crate::local::require_local`).
    pub async fn connect(
        base_url: impl Into<String>,
        model: impl Into<String>,
        api_key: Option<String>,
    ) -> Result<Self, NotLocal> {
        Self::connect_with_idle_timeout(base_url, model, api_key, IDLE_TIMEOUT).await
    }

    /// [`with_idle_timeout`](Self::with_idle_timeout) for async code.
    pub async fn connect_with_idle_timeout(
        base_url: impl Into<String>,
        model: impl Into<String>,
        api_key: Option<String>,
        idle_timeout: Duration,
    ) -> Result<Self, NotLocal> {
        let resolver = Arc::new(SystemResolver);
        Self::connect_with_resolver(base_url, model, api_key, idle_timeout, resolver).await
    }

    /// [`with_resolver`](Self::with_resolver) for async code.
    pub async fn connect_with_resolver(
        base_url: impl Into<String>,
        model: impl Into<String>,
        api_key: Option<String>,
        idle_timeout: Duration,
        resolver: Arc<dyn Resolve>,
    ) -> Result<Self, NotLocal> {
        let base_url = base_url.into();
        crate::local::require_local_with(&base_url, Arc::clone(&resolver)).await?;
        Ok(Self::checked(base_url, model.into(), api_key, idle_timeout, resolver))
    }

    /// The backend for a `base_url` that passed the local-only check.
    fn checked(
        base_url: String,
        model: String,
        api_key: Option<String>,
        idle_timeout: Duration,
        resolver: Arc<dyn Resolve>,
    ) -> Self {
        let http = crate::model_client_builder()
            .connect_timeout(CONNECT_TIMEOUT)
            // Bounds the gap `connect_timeout` and the SSE idle-timeout
            // wrapper both miss: a backend that accepts the TCP connection
            // but never sends so much as a status line. Resets on every
            // successful read, so it never caps a legitimately long
            // generation — only true silence.
            .read_timeout(idle_timeout)
            .build()
            .expect("failed to build the HTTP client");

        Self {
            base_url,
            model,
            api_key,
            http,
            idle_timeout,
            debug_log: debug_log_from_env(),
            reasoning_effort: None,
            resolver,
        }
    }

    /// The local-only check, again, before a request.
    async fn require_local(&self) -> Result<(), NotLocal> {
        crate::local::require_local_with(&self.base_url, Arc::clone(&self.resolver)).await
    }

    /// Sends `effort` with every request (`[backend] reasoning_effort`).
    pub fn with_reasoning_effort(mut self, effort: Option<String>) -> Self {
        self.reasoning_effort = effort;
        self
    }
}

/// Opt-in raw request/response capture for diagnosing local-model quirks —
/// e.g. malformed history assembly, or any wire field a future backend
/// sends that `aivyx_modelserver::ReplyReader` doesn't know and so silently
/// drops (a reasoning-capable model's `delta.reasoning_content` used to be
/// exactly this case — see `docs/superpowers/specs/
/// 2026-07-19-reasoning-visibility-design.md`). Set `AIVYX_DEBUG_LOG=<path>`
/// to capture raw wire traffic there; unset by default, so this has zero
/// cost for normal use.
fn debug_log_from_env() -> Option<Arc<Mutex<std::fs::File>>> {
    let path = std::env::var_os("AIVYX_DEBUG_LOG")?;
    open_debug_log(std::path::Path::new(&path))
}

/// Opens (creating if absent) the debug log at `path`, owner-only. Split
/// out from `debug_log_from_env` so it's testable without mutating the
/// process-global `AIVYX_DEBUG_LOG` env var (a real race with any other
/// test touching it under `cargo test`'s default multi-threaded runner).
///
/// A *fresh* file is created with mode `0600` directly via
/// `OpenOptionsExt::mode` (`cfg(unix)`) rather than `create(true)` +
/// `set_permissions` after the fact — the two-step version left a real
/// window, between the file coming into existence and the follow-up
/// `chmod`, where it had the process umask's default mode (typically
/// world-readable, `0644`) instead. `set_permissions` still runs
/// unconditionally afterward (not just "when freshly created") for a
/// pre-existing file from before this fix existed, which might still have
/// looser permissions.
fn open_debug_log(path: &std::path::Path) -> Option<Arc<Mutex<std::fs::File>>> {
    let mut options = std::fs::OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let file = match options.open(path) {
        Ok(file) => file,
        Err(err) => {
            tracing::warn!(path = %path.display(), %err, "AIVYX_DEBUG_LOG can't be opened; nothing is captured");
            return None;
        }
    };

    // This file can accumulate whatever the agent reads or runs — file
    // contents, command output, potentially secrets — across the whole
    // session, indefinitely. Restrict it to owner-only, same as
    // `config.toml`. Set unconditionally (not just on fresh creation) in
    // case a file from before this existed with looser permissions.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }

    Some(Arc::new(Mutex::new(file)))
}

fn log_line(log: &Arc<Mutex<std::fs::File>>, line: &str) {
    // Best-effort: a logging failure (disk full, lock poisoned by a panic
    // elsewhere) must never take down the actual chat turn.
    if let Ok(mut file) = log.lock() {
        let _ = writeln!(file, "{line}\n");
    }
}

#[async_trait]
impl LlmBackend for OpenAiCompatBackend {
    /// llama.cpp's `llama-server` says in `GET /props` (at the server root,
    /// beside `/v1`): `modalities.vision` is true when it was started with
    /// `--mmproj`. Other servers don't have that endpoint, so can't tell.
    async fn sees_images(&self) -> Option<bool> {
        self.require_local().await.ok()?;
        let url = aivyx_modelserver::props_url(&self.base_url, &self.model);
        let mut request = self.http.get(url).timeout(Duration::from_secs(5));
        if let Some(key) = &self.api_key {
            request = request.bearer_auth(key);
        }
        let response = request.send().await.ok()?;
        if !response.status().is_success() {
            return None;
        }
        let props: serde_json::Value = response.json().await.ok()?;
        aivyx_modelserver::sees_images(&props)
    }

    fn model_id(&self) -> &str {
        &self.model
    }

    async fn stream_chat(
        &self,
        request: ChatRequest,
    ) -> Result<BoxStream<'static, Result<StreamEvent, LlmError>>, LlmError> {
        self.require_local().await?;
        let wire_request = request_body(&self.model, &request, self.reasoning_effort.as_deref())?;
        let url = format!("{}/chat/completions", self.base_url.trim_end_matches('/'));

        if let Some(log) = &self.debug_log {
            let body = serde_json::to_string_pretty(&wire_request)
                .unwrap_or_else(|err| format!("<failed to serialize wire_request: {err}>"));
            log_line(log, &format!("=== request ===\n{body}"));
        }

        let mut http_request = self.http.post(url).json(&wire_request);
        if let Some(key) = &self.api_key {
            http_request = http_request.bearer_auth(key);
        }

        let response = http_request.send().await.map_err(|err| {
            // Silence while the server reads the prompt; a connection that
            // never opened is its own error.
            if err.is_timeout() && !err.is_connect() {
                LlmError::Timeout
            } else {
                LlmError::Request(err)
            }
        })?;
        if !response.status().is_success() {
            let status = response.status().as_u16();
            let body = error_body(response).await;
            if let Some(log) = &self.debug_log {
                log_line(log, &format!("=== error {status} ===\n{body}"));
            }
            return Err(LlmError::BackendError { status, body });
        }

        // Wrapping with an idle timeout here (rather than a blanket
        // `reqwest::Client::timeout`) means a slow-but-alive local model
        // can stream for as long as it needs to, while a truly hung
        // connection still gets caught.
        let bytes =
            tokio_stream::StreamExt::timeout(response.bytes_stream(), self.idle_timeout).boxed();

        // The stream ends at the first error and at `[DONE]`, whatever the
        // connection does next: a caller that drains it must never wait on a
        // server that hung.
        let state = Reading {
            bytes,
            lines: SseLines::default(),
            reader: ReplyReader::default(),
            log: self.debug_log.clone(),
        };
        let stream = stream::unfold(Some(state), |state| async move {
            let mut state = state?;
            let mut events = Vec::new();
            let result = state.next(&mut events).await;
            let ended = result.is_err() || state.reader.ended();
            let events = events.into_iter().map(Ok).chain(result.err().map(Err));
            Some((stream::iter(events.collect::<Vec<_>>()), (!ended).then_some(state)))
        })
        .flatten();

        Ok(stream.boxed())
    }
}

/// A reply being received.
struct Reading<S> {
    bytes: S,
    lines: SseLines,
    reader: ReplyReader,
    log: Option<Arc<Mutex<std::fs::File>>>,
}

impl<S, B> Reading<S>
where
    S: Stream<Item = Result<Result<B, reqwest::Error>, tokio_stream::Elapsed>> + Unpin,
    B: AsRef<[u8]>,
{
    /// Waits for more of the reply and adds what is in it to `events`; those
    /// before an error count.
    async fn next(&mut self, events: &mut Vec<StreamEvent>) -> Result<(), LlmError> {
        let lines = match self.bytes.next().await {
            Some(Ok(Ok(bytes))) => self.lines.feed(bytes.as_ref())?,
            // The reply is complete; only the goodbye went missing.
            _ if self.reader.finished() => return Ok(self.reader.connection_ended()?),
            None => {
                if let Some(line) = self.lines.end() {
                    self.read(&line, events)?;
                }
                return Ok(self.reader.connection_ended()?);
            }
            Some(Err(_elapsed)) => return Err(LlmError::Timeout),
            Some(Ok(Err(err))) if err.is_timeout() => return Err(LlmError::Timeout),
            Some(Ok(Err(err))) => {
                return Err(LlmError::Interrupted(format!(": {}", root_cause(&err))));
            }
        };
        for line in lines {
            self.read(&line, events)?;
        }
        Ok(())
    }

    fn read(&mut self, line: &str, events: &mut Vec<StreamEvent>) -> Result<(), LlmError> {
        // Logged before it is read, so fields the reader doesn't know still
        // show up in the capture.
        if let Some(log) = &self.log {
            log_line(log, &format!("=== event ===\n{line}"));
        }
        events.extend(self.reader.read(line)?.into_iter().map(stream_event));
        Ok(())
    }
}

/// The first [`MAX_ERROR_BODY_BYTES`] of an error answer.
async fn error_body(mut response: reqwest::Response) -> String {
    let mut body = Vec::new();
    while body.len() < MAX_ERROR_BODY_BYTES
        && let Ok(Some(chunk)) = response.chunk().await
    {
        body.extend_from_slice(&chunk);
    }
    body.truncate(MAX_ERROR_BODY_BYTES);
    String::from_utf8_lossy(&body).into_owned()
}

/// The reader's events as the agent's. The call a cut-off reply was writing
/// isn't among them; the agent learns of the cut from the finish reason.
fn stream_event(event: Event) -> StreamEvent {
    match event {
        Event::Text(text) => StreamEvent::TextDelta(text),
        Event::Reasoning(text) => StreamEvent::ReasoningDelta(text),
        Event::Call(call) => StreamEvent::ToolCallComplete(ToolCall {
            id: ToolCallId(call.id),
            name: call.name,
            arguments: call.arguments,
            source: ToolCallSource::Native,
        }),
        Event::Usage { prompt_tokens, completion_tokens } => {
            StreamEvent::Usage { prompt_tokens, completion_tokens }
        }
        Event::Done { reason, .. } => StreamEvent::Done {
            finish_reason: match reason {
                aivyx_modelserver::FinishReason::Stop => FinishReason::Stop,
                aivyx_modelserver::FinishReason::ToolCalls => FinishReason::ToolCalls,
                aivyx_modelserver::FinishReason::Length => FinishReason::Length,
                aivyx_modelserver::FinishReason::Other(_) => FinishReason::Error,
            },
        },
    }
}

// ---- wire format (request) ----

#[derive(Serialize)]
struct WireRequest {
    model: String,
    messages: Vec<WireMessage>,
    stream: bool,
    stream_options: WireStreamOptions,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    tools: Vec<WireToolDefinition>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_choice: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    temperature: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_tokens: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    id_slot: Option<u32>,
    #[serde(rename = "aivyx_slot_hint", skip_serializing_if = "Option::is_none")]
    slot_hint: Option<WireSlotHint>,
}

/// The request as sent.
fn request_body(
    model: &str,
    request: &ChatRequest,
    reasoning_effort: Option<&str>,
) -> Result<serde_json::Value, LlmError> {
    let mut body = serde_json::to_value(WireRequest::from_chat_request(model, request))
        .map_err(|err| LlmError::Parse(format!("the request can't be written: {err}")))?;
    if let Some(messages) = body["messages"].as_array_mut() {
        aivyx_modelserver::merge_user_messages(messages);
    }
    if let Some(effort) = reasoning_effort {
        aivyx_modelserver::apply_reasoning_effort(&mut body, effort);
    }
    Ok(body)
}

#[derive(Serialize)]
struct WireStreamOptions {
    include_usage: bool,
}

#[derive(Serialize)]
struct WireSlotHint {
    prefix_hash: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    preferred_slot: Option<u32>,
}

impl From<&SlotHint> for WireSlotHint {
    fn from(hint: &SlotHint) -> Self {
        Self { prefix_hash: hint.prefix_hash.clone(), preferred_slot: hint.preferred_slot }
    }
}

impl WireRequest {
    fn from_chat_request(model: &str, request: &ChatRequest) -> Self {
        let tool_choice = if request.tools.is_empty() {
            None
        } else {
            Some(match request.tool_choice {
                ToolChoice::Auto => "auto",
                ToolChoice::None => "none",
                ToolChoice::Required => "required",
            })
        };

        Self {
            model: model.to_string(),
            messages: request.messages.iter().map(WireMessage::from).collect(),
            stream: true,
            stream_options: WireStreamOptions {
                include_usage: true,
            },
            tools: request.tools.iter().map(WireToolDefinition::from).collect(),
            tool_choice,
            temperature: request.temperature,
            max_tokens: request.max_tokens,
            id_slot: request.id_slot,
            slot_hint: request.slot_hint.as_ref().map(WireSlotHint::from),
        }
    }
}

#[derive(Serialize)]
struct WireMessage {
    role: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    content: Option<WireContent>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    tool_calls: Vec<WireToolCall>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_call_id: Option<String>,
}

impl From<&Message> for WireMessage {
    fn from(message: &Message) -> Self {
        let role = match message.role {
            Role::System => "system",
            Role::User => "user",
            Role::Assistant => "assistant",
            Role::Tool => "tool",
        };

        let mut text = String::new();
        let mut tool_calls = Vec::new();
        let mut tool_result_text: Option<String> = None;
        let mut images = Vec::new();

        for block in &message.content {
            match block {
                ContentBlock::Text(t) => text.push_str(t),
                ContentBlock::ToolCall(call) => tool_calls.push(WireToolCall::from(call)),
                ContentBlock::ToolResult(result) => {
                    tool_result_text = Some(match &result.output {
                        ToolOutput::Ok(s) => s.clone(),
                        ToolOutput::Error(s) => format!("Error: {s}"),
                        ToolOutput::Denied(s) => format!("Denied: {s}"),
                    });
                }
                ContentBlock::Image(image) => images.push(image),
            }
        }

        let content = if images.is_empty() {
            tool_result_text
                .or(if text.is_empty() && !tool_calls.is_empty() {
                    None
                } else {
                    Some(text)
                })
                .map(WireContent::Text)
        } else {
            // OpenAI's multimodal form, which llama-server (with --mmproj),
            // Ollama and vLLM accept: text first, then each image as a
            // data URL.
            let mut parts = vec![serde_json::json!({"type": "text", "text": text})];
            parts.extend(images.iter().map(|image| {
                serde_json::json!({
                    "type": "image_url",
                    "image_url": {"url": format!("data:{};base64,{}", image.media_type, image.data)},
                })
            }));
            Some(WireContent::Parts(parts))
        };

        Self {
            role,
            content,
            tool_calls,
            tool_call_id: message.tool_call_id.as_ref().map(|id| id.0.clone()),
        }
    }
}

/// A message's `content`: plain text, or the parts of a message with
/// images.
#[derive(Serialize, Debug, PartialEq)]
#[serde(untagged)]
enum WireContent {
    Text(String),
    Parts(Vec<serde_json::Value>),
}

#[derive(Serialize)]
struct WireToolCall {
    id: String,
    #[serde(rename = "type")]
    call_type: &'static str,
    function: WireFunctionCall,
}

#[derive(Serialize)]
struct WireFunctionCall {
    name: String,
    arguments: String,
}

impl From<&ToolCall> for WireToolCall {
    fn from(call: &ToolCall) -> Self {
        Self {
            id: call.id.0.clone(),
            call_type: "function",
            function: WireFunctionCall {
                name: call.name.clone(),
                arguments: aivyx_modelserver::arguments_to_send(&call.arguments),
            },
        }
    }
}

#[derive(Serialize)]
struct WireToolDefinition {
    #[serde(rename = "type")]
    tool_type: &'static str,
    function: WireFunctionDefinition,
}

#[derive(Serialize)]
struct WireFunctionDefinition {
    name: String,
    description: String,
    parameters: serde_json::Value,
}

impl From<&ToolDefinition> for WireToolDefinition {
    fn from(def: &ToolDefinition) -> Self {
        Self {
            tool_type: "function",
            function: WireFunctionDefinition {
                name: def.name.clone(),
                description: def.description.clone(),
                parameters: def.parameters_schema.clone(),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A message with images goes out in OpenAI's multimodal form, which
    /// llama-server with --mmproj accepted in the 2026-11-12 live run.
    #[test]
    fn a_message_with_images_is_sent_as_text_and_image_parts() {
        let message = Message {
            role: Role::User,
            content: vec![
                ContentBlock::Text("look at this".to_string()),
                ContentBlock::Image(aivyx_types::ImageData {
                    media_type: "image/jpeg".to_string(),
                    data: "/9j/".to_string(),
                }),
            ],
            tool_call_id: None,
        };
        let wire = serde_json::to_value(WireMessage::from(&message)).unwrap();
        assert_eq!(
            wire["content"],
            serde_json::json!([
                {"type": "text", "text": "look at this"},
                {"type": "image_url", "image_url": {"url": "data:image/jpeg;base64,/9j/"}},
            ])
        );
        let plain = serde_json::to_value(WireMessage::from(&Message::text(Role::User, "hi"))).unwrap();
        assert_eq!(plain["content"], "hi");
    }

    #[test]
    fn wire_message_omits_content_for_tool_call_only_assistant_message() {
        let message = Message {
            role: Role::Assistant,
            content: vec![ContentBlock::ToolCall(ToolCall {
                id: ToolCallId("call_1".to_string()),
                name: "read_file".to_string(),
                arguments: serde_json::json!({"path": "src/main.rs"}),
                source: ToolCallSource::Native,
            })],
            tool_call_id: None,
        };

        let wire = WireMessage::from(&message);
        assert_eq!(wire.role, "assistant");
        assert!(wire.content.is_none());
        assert_eq!(wire.tool_calls.len(), 1);
        assert_eq!(wire.tool_calls[0].function.name, "read_file");
    }

    #[test]
    fn wire_message_carries_tool_result_text_and_call_id() {
        let message = Message {
            role: Role::Tool,
            content: vec![ContentBlock::ToolResult(aivyx_types::ToolResult {
                call_id: ToolCallId("call_1".to_string()),
                output: ToolOutput::Ok("file contents".to_string()),
            })],
            tool_call_id: Some(ToolCallId("call_1".to_string())),
        };

        let wire = WireMessage::from(&message);
        assert_eq!(wire.role, "tool");
        assert_eq!(wire.content, Some(WireContent::Text("file contents".to_string())));
        assert_eq!(wire.tool_call_id.as_deref(), Some("call_1"));
    }

    #[test]
    fn wire_request_omits_reasoning_effort_when_unset() {
        let json = request_body("test-model", &ChatRequest::new(vec![]), None).unwrap();
        assert!(json.get("reasoning_effort").is_none());
        assert!(json.get("chat_template_kwargs").is_none());
    }

    #[test]
    fn wire_request_sends_reasoning_effort_both_ways() {
        // Live-test finding (2026-10-20): Qwen3.8-27B at its default
        // `xhigh` effort spent a 90-minute run thinking (3/13 hidden
        // tests); at `medium` it passed 13/13 in 26 minutes. llama-server
        // only honours the value inside chat_template_kwargs, Ollama only
        // as the top-level field.
        let json = request_body("test-model", &ChatRequest::new(vec![]), Some("medium")).unwrap();
        assert_eq!(json["reasoning_effort"], "medium");
        assert_eq!(json["chat_template_kwargs"], serde_json::json!({"reasoning_effort": "medium"}));
    }

    #[test]
    fn wire_request_omits_id_slot_when_none() {
        let mut request = ChatRequest::new(vec![]);
        request.id_slot = None;
        let wire = WireRequest::from_chat_request("test-model", &request);
        let json = serde_json::to_value(&wire).unwrap();
        assert!(json.get("id_slot").is_none(), "id_slot must be omitted entirely when None");
    }

    #[test]
    fn wire_request_includes_id_slot_when_set() {
        let mut request = ChatRequest::new(vec![]);
        request.id_slot = Some(2);
        let wire = WireRequest::from_chat_request("test-model", &request);
        let json = serde_json::to_value(&wire).unwrap();
        assert_eq!(json.get("id_slot"), Some(&serde_json::json!(2)));
    }

    #[test]
    fn wire_request_omits_aivyx_slot_hint_when_none() {
        let mut request = ChatRequest::new(vec![]);
        request.slot_hint = None;
        let wire = WireRequest::from_chat_request("test-model", &request);
        let json = serde_json::to_value(&wire).unwrap();
        assert!(
            json.get("aivyx_slot_hint").is_none(),
            "aivyx_slot_hint must be omitted entirely when None"
        );
    }

    #[test]
    fn wire_request_includes_aivyx_slot_hint_when_set() {
        let mut request = ChatRequest::new(vec![]);
        request.slot_hint =
            Some(SlotHint { prefix_hash: "abc123".to_string(), preferred_slot: Some(2) });
        let wire = WireRequest::from_chat_request("test-model", &request);
        let json = serde_json::to_value(&wire).unwrap();
        assert_eq!(
            json.get("aivyx_slot_hint"),
            Some(&serde_json::json!({"prefix_hash": "abc123", "preferred_slot": 2}))
        );
    }

    #[test]
    fn wire_request_aivyx_slot_hint_omits_preferred_slot_when_none() {
        // A session's first request has no preferred slot yet -- the
        // broker's own occupancy tracking is what makes subsequent
        // same-session requests fast, not this client remembering a slot
        // id (see BackendKind::LlamaServerBroker's doc comment).
        let mut request = ChatRequest::new(vec![]);
        request.slot_hint =
            Some(SlotHint { prefix_hash: "abc123".to_string(), preferred_slot: None });
        let wire = WireRequest::from_chat_request("test-model", &request);
        let json = serde_json::to_value(&wire).unwrap();
        assert_eq!(
            json.get("aivyx_slot_hint"),
            Some(&serde_json::json!({"prefix_hash": "abc123"}))
        );
    }

    // --- open_debug_log (audit finding L1) ---

    #[test]
    #[cfg(unix)]
    fn a_freshly_created_debug_log_is_owner_only() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("debug.log");

        let log = open_debug_log(&path).expect("open_debug_log should succeed");
        drop(log);

        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(
            mode, 0o600,
            "a freshly created debug log must be mode 0600, got {mode:o}"
        );
    }

    /// Resolves to a LAN address on the first lookup and a public one on
    /// every later one: a name whose DNS answer changes after start-up.
    struct Rebinding(std::sync::atomic::AtomicUsize);

    impl Resolve for Rebinding {
        fn resolve(&self, _host: &str, _port: u16) -> std::io::Result<Vec<std::net::IpAddr>> {
            let n = self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(vec![if n == 0 { "192.168.1.5" } else { "93.184.216.34" }.parse().unwrap()])
        }
    }

    #[tokio::test]
    async fn each_request_checks_the_address_again() {
        let backend = OpenAiCompatBackend::with_resolver(
            "http://gpu.example.com:8080/v1",
            "m",
            None,
            IDLE_TIMEOUT,
            Arc::new(Rebinding(Default::default())),
        )
        .expect("local at construction");
        let err = match backend.stream_chat(ChatRequest::new(Vec::new())).await {
            Err(err) => err,
            Ok(_) => panic!("the request must be refused"),
        };
        assert!(matches!(err, LlmError::NotLocal(_)), "{err:?}");
        assert_eq!(
            err.to_string(),
            "http://gpu.example.com:8080/v1 is not local (resolves to a public address \
             93.184.216.34) — aivyx is local-only; point it at a model server on this machine \
             or your own network"
        );
        assert_eq!(backend.sees_images().await, None);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn the_async_constructor_checks_off_the_runtime_thread() {
        use crate::local::detector::{SlowLan, URL, ticks_during};
        let (backend, ticks) = ticks_during(OpenAiCompatBackend::connect_with_resolver(
            URL,
            "m",
            None,
            IDLE_TIMEOUT,
            Arc::new(SlowLan),
        ))
        .await;
        assert!(backend.is_ok());
        assert!(ticks >= 5, "the ticker advanced {ticks} times during the check");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn the_per_request_check_runs_off_the_runtime_thread() {
        use crate::local::detector::{SlowLan, URL, ticks_during};
        // Built with a resolver that answers at once, then checked through
        // the slow one, as a request checks it.
        let mut backend = OpenAiCompatBackend::with_resolver(
            URL,
            "m",
            None,
            IDLE_TIMEOUT,
            Arc::new(Rebinding(Default::default())),
        )
        .expect("local at construction");
        backend.resolver = Arc::new(SlowLan);
        let (result, ticks) = ticks_during(backend.require_local()).await;
        assert!(result.is_ok());
        assert!(ticks >= 5, "the ticker advanced {ticks} times during the check");
    }

    #[test]
    fn a_cloud_base_url_is_refused_at_construction() {
        let err = match OpenAiCompatBackend::new("https://api.openai.com/v1", "gpt", None) {
            Err(err) => err,
            Ok(_) => panic!("a cloud host must be refused"),
        };
        assert_eq!(
            err.to_string(),
            "https://api.openai.com/v1 is not local (cloud host) — aivyx is local-only; point \
             it at a model server on this machine or your own network"
        );
        assert!(OpenAiCompatBackend::new("http://192.168.1.40:8080/v1", "m", None).is_ok());
    }
}
