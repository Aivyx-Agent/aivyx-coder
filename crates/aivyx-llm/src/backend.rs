use aivyx_types::{ContentBlock, Message, Role, ToolCall, ToolDefinition};
use async_trait::async_trait;
use futures::stream::BoxStream;
use serde_json::Value;
use thiserror::Error;

/// Abstracts over any local inference server that speaks (a close enough
/// dialect of) the OpenAI chat-completions protocol — Ollama, vLLM, and
/// llama.cpp's server all qualify via one implementation, `OpenAiCompatBackend`.
#[async_trait]
pub trait LlmBackend: Send + Sync {
    fn model_id(&self) -> &str;

    async fn stream_chat(
        &self,
        request: ChatRequest,
    ) -> Result<BoxStream<'static, Result<StreamEvent, LlmError>>, LlmError>;

    /// Whether the model takes images as input: `Some(true)`/`Some(false)`
    /// when the backend knows, `None` when it can't tell. The agent only
    /// sends images (tool results, for example) on `Some(true)`, so the
    /// default, `None`, is the safe answer. Asked about once per agent.
    async fn sees_images(&self) -> Option<bool> {
        None
    }
}

#[derive(Debug, Clone)]
pub struct ChatRequest {
    pub messages: Vec<Message>,
    pub tools: Vec<ToolDefinition>,
    pub tool_choice: ToolChoice,
    pub temperature: Option<f32>,
    pub max_tokens: Option<u32>,
    /// llama-server-only: pins this request to a specific `/slots` id
    /// (an extension beyond the OpenAI spec, but honored by llama-server
    /// on `/v1/chat/completions` — verified empirically against a real
    /// server, not documented in llama-server's own API reference). Only
    /// ever set when `[backend] kind = "llama_server"` and a slot has
    /// been checked out (see `aivyx-core::Agent`); `None` for every other
    /// backend and every llama-server request before checkout.
    pub id_slot: Option<u32>,
    /// `aivyx-broker`-only: an additive hint the broker uses for its own
    /// slot admission/restore/warm/save lifecycle -- serialized under the
    /// `aivyx_slot_hint` key, a field a plain OpenAI-compatible server
    /// simply ignores. Only ever set when `[backend] kind =
    /// "llama_server_broker"` (see `aivyx-core::Agent`); `None` for every
    /// other backend. Unlike `id_slot`, this process never picks the
    /// slot itself -- the broker, not this client, owns that decision.
    pub slot_hint: Option<SlotHint>,
    /// Routing metadata for `RoutedBackend` (`routed.rs`); every other
    /// backend ignores it. `None` (an untagged call site) means a
    /// `RoutedBackend` forwards the request to the configured `[backend]`
    /// model unchanged.
    pub route: Option<RouteHint>,
}

/// See `ChatRequest::slot_hint`'s doc comment.
#[derive(Debug, Clone, serde::Serialize)]
pub struct SlotHint {
    pub prefix_hash: String,
    pub preferred_slot: Option<u32>,
}

/// See `ChatRequest::route`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RouteHint {
    pub task: aivyx_route::TaskKind,
    /// Stickiness key: calls sharing a session with a sticky task kind
    /// (`Chat`/`CodeEdit`) stay on one model. `None` for side calls.
    pub session: Option<String>,
    /// The caller's prompt-size estimate; becomes the minimum context
    /// window. `0` = no requirement.
    pub estimated_prompt_tokens: u32,
}

impl ChatRequest {
    /// The messages as sent: user messages in a row become one, a blank
    /// line apart. The history holds such pairs after a failed turn or a
    /// tool's image, and strict chat templates (Gemma, Mistral) refuse them.
    pub(crate) fn messages_to_send(&self) -> Vec<Message> {
        let mut out: Vec<Message> = Vec::with_capacity(self.messages.len());
        for message in &self.messages {
            match out.last_mut() {
                Some(last) if last.role == Role::User && message.role == Role::User => {
                    if !last.text_content().is_empty() && !message.text_content().is_empty() {
                        last.content.push(ContentBlock::Text("\n\n".to_string()));
                    }
                    last.content.extend(message.content.iter().cloned());
                }
                _ => out.push(message.clone()),
            }
        }
        out
    }

    pub fn new(messages: Vec<Message>) -> Self {
        Self {
            messages,
            tools: Vec::new(),
            tool_choice: ToolChoice::Auto,
            temperature: None,
            max_tokens: None,
            id_slot: None,
            slot_hint: None,
            route: None,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ToolChoice {
    #[default]
    Auto,
    None,
    Required,
}

#[derive(Debug, Clone)]
pub enum StreamEvent {
    TextDelta(String),
    /// A reasoning-capable model's chain-of-thought, streamed separately
    /// from its final answer — see `docs/superpowers/specs/
    /// 2026-07-19-reasoning-visibility-design.md`. Never accumulated into
    /// anything persisted; display-only.
    ReasoningDelta(String),
    /// Emitted once a native tool call's streamed argument fragments have
    /// been fully reassembled into valid JSON.
    ToolCallComplete(ToolCall),
    Usage {
        prompt_tokens: u32,
        completion_tokens: u32,
    },
    Done {
        finish_reason: FinishReason,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FinishReason {
    Stop,
    ToolCalls,
    Length,
    Error,
}

#[derive(Debug, Error)]
pub enum LlmError {
    #[error("{}", describe_request_error(.0))]
    Request(#[from] reqwest::Error),
    #[error("backend returned an error response ({status}): {body}")]
    BackendError { status: u16, body: String },
    #[error("failed to parse backend response: {0}")]
    Parse(String),
    #[error(
        "the model server sent nothing for too long -- it may be hung, or still reading a long \
         prompt. For a slow model, raise [backend] idle_timeout_secs in config.toml"
    )]
    Timeout,
    /// The connection ended mid-reply (`: why`, or nothing).
    #[error("the connection to the model server ended before the reply was finished{0}")]
    Interrupted(String),
    #[error("backend response exceeded the maximum allowed size and was aborted")]
    ResponseTooLarge,
    #[error("model routing: {0}")]
    Routing(String),
    /// The server's address isn't local (`aivyx_route::require_local`);
    /// nothing was sent.
    #[error("{0}")]
    NotLocal(#[from] aivyx_route::NotLocal),
}

/// The innermost error: reqwest's own text ("error sending request") leaves
/// out what happened.
pub(crate) fn root_cause(err: &dyn std::error::Error) -> String {
    let mut cause = err;
    while let Some(source) = cause.source() {
        cause = source;
    }
    cause.to_string()
}

/// A native call's arguments, read from the text the model wrote. Nothing at
/// all, or `null`, is no arguments; an object written as a JSON string is
/// that object. Anything else stays the text as written, which
/// `ToolExecutor` answers with an error the model can act on: failing here
/// would end the whole turn over one bad call.
pub(crate) fn read_arguments(text: &str) -> Value {
    if text.trim().is_empty() {
        return Value::Object(Default::default());
    }
    match serde_json::from_str(text) {
        Ok(Value::Null) => Value::Object(Default::default()),
        Ok(Value::String(inner)) => match serde_json::from_str(&inner) {
            Ok(Value::Object(object)) => Value::Object(object),
            _ => Value::String(inner),
        },
        Ok(value) => value,
        Err(_) => Value::String(text.to_string()),
    }
}

/// A past call's arguments as sent back to the model: always an object.
/// Chat templates walk them as one, so a bad call left in the history would
/// fail every later request; the error answering it says what was wrong.
pub(crate) fn arguments_to_send(arguments: &Value) -> String {
    if arguments.is_object() { arguments.to_string() } else { "{}".to_string() }
}

/// A request failure in plain words: a refused connection is the common
/// first-run case (the server isn't running, or the config points
/// elsewhere), so it names the server and what to check.
fn describe_request_error(err: &reqwest::Error) -> String {
    let cause = root_cause(err);
    if err.is_connect() {
        // `LocalOnlyDns` refused the name: nothing to do with running.
        if cause.contains("is not local") {
            return cause;
        }
        let server = err
            .url()
            .map(|u| format!("{}://{}", u.scheme(), u.authority()))
            .unwrap_or_else(|| "the configured base_url".to_string());
        return format!(
            "couldn't connect to the model server at {server} ({cause}) -- is it running? \
             Check [backend] base_url in config.toml, or run `aivyx-coder --setup`"
        );
    }
    format!("request to backend failed: {err} ({cause})")
}

#[cfg(test)]
mod tests {
    #[tokio::test]
    async fn an_unreachable_server_says_what_to_check() {
        // Port 1 on loopback: nothing listens there, so the connect fails.
        let err = reqwest::Client::new()
            .get("http://127.0.0.1:1/v1/chat/completions")
            .send()
            .await
            .unwrap_err();
        let text = LlmError::Request(err).to_string();
        assert!(text.contains("couldn't connect to the model server"), "{text}");
        assert!(text.contains("127.0.0.1:1"), "{text}");
        assert!(text.contains("is it running?"), "{text}");
        assert!(text.contains("aivyx-coder --setup"), "{text}");
    }

    use super::*;

    /// "Is it running?" is the wrong question when the connection was
    /// refused for another reason.
    #[tokio::test]
    async fn a_failed_connection_says_why() {
        let client = crate::model_client_builder().build().unwrap();
        let err = client.get("http://api.openai.com:9/v1").send().await.unwrap_err();
        let text = LlmError::Request(err).to_string();
        assert!(text.contains("is not local"), "{text}");
        let err = client.get("http://127.0.0.1:1/v1").send().await.unwrap_err();
        let text = LlmError::Request(err).to_string();
        assert!(text.to_lowercase().contains("connection refused"), "{text}");
    }

    #[test]
    fn new_requests_are_untagged() {
        assert!(ChatRequest::new(Vec::new()).route.is_none());
    }

    #[test]
    fn routing_errors_explain_themselves() {
        assert_eq!(
            LlmError::Routing("no model has tool calling".into()).to_string(),
            "model routing: no model has tool calling"
        );
    }
}
