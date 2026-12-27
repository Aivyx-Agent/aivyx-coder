//! Best-effort startup probe of the server's *actually served* context
//! window, so a mismatch with `backend.context_tokens` becomes a loud
//! warning instead of silent mid-response truncation.
//!
//! Born from a live diagnosis (see ROADMAP.md Phase 2/10): Ollama serves a
//! 4096-token default regardless of configuration unless the model or
//! service says otherwise, the `/v1` API cannot change it per-call, and a
//! reasoning model's thinking phase burns through the remainder invisibly.
//!
//! `aivyx_modelserver::ContextProbe` knows what to ask each kind of server; one
//! that doesn't say is simply `Unknown` — this is advisory, never a gate.

use std::time::Duration;

use aivyx_modelserver::{Answer, ContextProbe, Question, Served};

pub const PROBE_TIMEOUT: Duration = Duration::from_secs(3);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ServedContext {
    /// The server reports serving this many tokens of context.
    Known(u32),
    /// An Ollama server whose model sets no `num_ctx`: the served window is
    /// the server's default (typically 4096, or `OLLAMA_CONTEXT_LENGTH`),
    /// which the API does not expose.
    OllamaDefaultUnknown,
    /// Something answered, but nothing recognizable; no claim either way.
    Unknown,
    /// No request got any HTTP response: the server isn't running, or the
    /// address is wrong.
    Unreachable,
    /// Not probed: the address isn't local (the `NotLocal` text).
    NotLocal(String),
}

/// Said at startup when the model server didn't answer the probe, so the
/// user finds out before typing a first message.
pub fn unreachable_notice(base_url: &str) -> String {
    format!(
        "couldn't reach the model server at {base_url} -- is it running? Check [backend] \
         base_url in config.toml, or run `aivyx-coder --setup`."
    )
}

/// Queries the server behind `base_url` (the same `.../v1` URL the backend
/// uses) for the context window it serves `model` with, sending `api_key`
/// when there is one.
pub async fn probe_served_context(
    base_url: &str,
    model: &str,
    api_key: Option<&str>,
) -> ServedContext {
    if let Err(e) = crate::local::require_local(base_url).await {
        return ServedContext::NotLocal(e.to_string());
    }
    let client = |key| crate::model_client_builder_with_key(key).timeout(PROBE_TIMEOUT).build();
    let (Ok(own), Ok(elsewhere)) = (client(api_key), client(None)) else {
        return ServedContext::Unknown;
    };
    let mut probe = ContextProbe::new(base_url, model);
    while let Some(question) = probe.next_question() {
        probe.answer(ask(if question.elsewhere { &elsewhere } else { &own }, question).await);
    }
    match probe.result() {
        Served::Tokens(n) => ServedContext::Known(n),
        Served::OllamaDefault => ServedContext::OllamaDefaultUnknown,
        Served::Unknown => ServedContext::Unknown,
        Served::Unreachable => ServedContext::Unreachable,
    }
}

async fn ask(client: &reqwest::Client, question: Question) -> Answer {
    // The address may be one a server named.
    if crate::local::require_local(&question.url).await.is_err() {
        return Answer::Nothing;
    }
    let request = match &question.body {
        Some(body) => client.post(&question.url).json(body),
        None => client.get(&question.url),
    };
    match request.send().await {
        Ok(response) if response.status().is_success() => {
            response.json().await.map_or(Answer::Refused, Answer::Json)
        }
        Ok(_) => Answer::Refused,
        Err(_) => Answer::Nothing,
    }
}

/// How long `verify_model_responds` waits: long enough for a server that
/// loads the model on first use (Lemonade, Ollama) to load it.
pub const VERIFY_TIMEOUT: Duration = Duration::from_secs(180);

/// Asks `model` for a one-token reply at `base_url` (the backend's `.../v1`
/// URL). Also loads the model on servers that load on first use, so a
/// following `probe_served_context` can see it.
pub async fn verify_model_responds(base_url: &str, model: &str) -> Result<(), String> {
    crate::local::require_local(base_url).await.map_err(|e| e.to_string())?;
    let base = base_url.trim_end_matches('/');
    let client = crate::model_client_builder()
        .timeout(VERIFY_TIMEOUT)
        .build()
        .map_err(|e| e.to_string())?;
    let response = client
        .post(format!("{base}/chat/completions"))
        .json(&serde_json::json!({
            "model": model,
            "messages": [{ "role": "user", "content": "Reply with OK." }],
            "max_tokens": 1,
            "stream": false,
        }))
        .send()
        .await
        .map_err(|e| {
            if e.is_timeout() {
                format!("no reply from {base} within {}s", VERIFY_TIMEOUT.as_secs())
            } else {
                format!("couldn't reach {base} -- is the server running?")
            }
        })?;
    let status = response.status();
    if status.is_success() {
        return Ok(());
    }
    let body = response.text().await.unwrap_or_default();
    let body: String = body.chars().take(200).collect();
    Err(format!("the server answered {status}: {}", body.trim()))
}

/// What `probe_tool_calling` learned about the model's tool calling.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToolProbe {
    /// The model called the offered tool.
    Called,
    /// The model answered without calling it, or the server refused the
    /// request's tools. The string says which, for the wizard to print.
    NoCall(String),
    /// The probe itself failed (timeout, unreachable, unreadable reply):
    /// nothing is known about the model.
    Unknown(String),
}

/// The one tool `probe_tool_calling` offers.
const PROBE_TOOL: &str = "read_file";

/// Asks `model` to call one offered tool, the way every aivyx-coder turn
/// does. A model too small to drive tools (Docker Model Runner's default
/// `smollm2:135M`, say) answers "ok" to `verify_model_responds` and then
/// fails every task, so the setup wizard runs this as well. Thinking is
/// turned off for the probe (`chat_template_kwargs`; servers that don't
/// know the field ignore it) so a thinking model isn't cut off mid-thought.
pub async fn probe_tool_calling(base_url: &str, model: &str) -> ToolProbe {
    if let Err(e) = crate::local::require_local(base_url).await {
        return ToolProbe::Unknown(e.to_string());
    }
    let base = base_url.trim_end_matches('/');
    let client = match crate::model_client_builder().timeout(VERIFY_TIMEOUT).build() {
        Ok(client) => client,
        Err(e) => return ToolProbe::Unknown(e.to_string()),
    };
    let response = client
        .post(format!("{base}/chat/completions"))
        .json(&serde_json::json!({
            "model": model,
            "messages": [{
                "role": "user",
                "content": "Use the read_file tool to read the file README.md. \
                            Call the tool; do not answer in text."
            }],
            "tools": [{
                "type": "function",
                "function": {
                    "name": PROBE_TOOL,
                    "description": "Read a text file and return its contents.",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "path": { "type": "string", "description": "The file's path." }
                        },
                        "required": ["path"]
                    }
                }
            }],
            "max_tokens": 256,
            "stream": false,
            "chat_template_kwargs": { "enable_thinking": false },
        }))
        .send()
        .await;
    let response = match response {
        Ok(response) => response,
        Err(e) if e.is_timeout() => {
            return ToolProbe::Unknown(format!(
                "no reply from {base} within {}s",
                VERIFY_TIMEOUT.as_secs()
            ));
        }
        Err(_) => return ToolProbe::Unknown(format!("couldn't reach {base}")),
    };
    let status = response.status();
    let body = response.text().await.unwrap_or_default();
    if !status.is_success() {
        let body: String = body.chars().take(200).collect();
        // A 4xx answer to a request with tools: this server or model
        // doesn't take tools. A 5xx says nothing about the model.
        return if status.is_client_error() {
            ToolProbe::NoCall(format!("the server refused tools ({status}: {})", body.trim()))
        } else {
            ToolProbe::Unknown(format!("the server answered {status}: {}", body.trim()))
        };
    }
    match serde_json::from_str::<serde_json::Value>(&body) {
        Ok(json) => parse_tool_probe_reply(&json),
        Err(_) => ToolProbe::Unknown("the server's reply wasn't JSON".to_string()),
    }
}

/// Reads a non-streamed chat completion: did the model call `read_file`?
fn parse_tool_probe_reply(json: &serde_json::Value) -> ToolProbe {
    let Some(message) = json.pointer("/choices/0/message") else {
        return ToolProbe::Unknown("the server's reply had no message".to_string());
    };
    let called = message
        .get("tool_calls")
        .and_then(|calls| calls.as_array())
        .is_some_and(|calls| {
            calls.iter().any(|call| {
                call.pointer("/function/name").and_then(|n| n.as_str()) == Some(PROBE_TOOL)
            })
        });
    if called {
        ToolProbe::Called
    } else {
        ToolProbe::NoCall("it answered in text instead of calling the tool".to_string())
    }
}

/// aivyx-coder's fixed prompt (instructions, tool definitions, repo map)
/// takes about 8k tokens, so a smaller window leaves almost no room for the
/// conversation itself.
pub const SMALL_CONTEXT_TOKENS: u32 = 16_384;

/// The setup wizard's advisory for a served window too small to work in.
/// `None` when the window is big enough or unknown.
pub fn small_context_warning(served: &ServedContext) -> Option<String> {
    match served {
        ServedContext::Known(n) if *n < SMALL_CONTEXT_TOKENS => Some(format!(
            "the server serves only a {n}-token context window. aivyx-coder's own prompt \
             takes about 8,000 tokens, so there is little room left for your files and the \
             conversation. Serve the model with 32768 tokens or more (llama-server: -c 32768)."
        )),
        _ => None,
    }
}

/// The advisory to surface when the served window is smaller than what the
/// agent budgets against, or unknowable. `None` means all is well (or
/// nothing useful can be said).
pub fn context_warning(configured: u32, served: &ServedContext) -> Option<String> {
    match served {
        ServedContext::Known(n) if *n < configured => Some(format!(
            "the server reports serving a {n}-token context window, but \
             backend.context_tokens is {configured} — responses will truncate before the \
             agent expects. Lower context_tokens or serve the model with a larger window."
        )),
        ServedContext::Known(_) => None,
        ServedContext::OllamaDefaultUnknown => Some(format!(
            "this Ollama model sets no num_ctx, so Ollama serves its own default window \
             (typically 4096) regardless of backend.context_tokens ({configured}) — and /v1 \
             cannot change it. If responses truncate mid-thought, create a derived model: \
             printf 'FROM <model>\\nPARAMETER num_ctx {configured}\\n' | ollama create <model>-ctx -f -"
        )),
        ServedContext::Unknown | ServedContext::Unreachable | ServedContext::NotLocal(_) => None,
    }
}

/// The context window to budget for: the server's own figure when it
/// reports a *larger* window than `backend.context_tokens` (the setting
/// means "the model's window", and the default 8192 is written into every
/// first-run config, so an unchanged default would otherwise leave most of
/// a bigger window unused — and aivyx-coder's fixed prompt alone is about
/// that size). A smaller served window keeps the configured value;
/// `context_warning` says so. Returns the notice to show when it differs.
/// llama-server reports the per-slot window, so `-np` is accounted for.
pub fn effective_context_tokens(configured: u32, served: &ServedContext) -> (u32, Option<String>) {
    match served {
        ServedContext::Known(n) if *n > configured => (
            *n,
            Some(format!(
                "using the server's {n}-token context window (backend.context_tokens is \
                 {configured})."
            )),
        ),
        _ => (configured, None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A public literal IP: refused before any request, with no lookup.
    const PUBLIC: &str = "http://8.8.8.8/v1";
    const NOT_LOCAL: &str = "http://8.8.8.8/v1 is not local (resolves to a public address \
                             8.8.8.8) — aivyx is local-only; point it at a model server on \
                             this machine or your own network";

    #[tokio::test]
    async fn the_probes_refuse_a_non_local_address() {
        assert_eq!(
            probe_served_context(PUBLIC, "m", None).await,
            ServedContext::NotLocal(NOT_LOCAL.to_string())
        );
        assert_eq!(verify_model_responds(PUBLIC, "m").await, Err(NOT_LOCAL.to_string()));
        assert_eq!(
            probe_tool_calling(PUBLIC, "m").await,
            ToolProbe::Unknown(NOT_LOCAL.to_string())
        );
    }

    #[test]
    fn effective_context_uses_a_larger_served_window() {
        let (tokens, notice) = effective_context_tokens(8192, &ServedContext::Known(32768));
        assert_eq!(tokens, 32768);
        let notice = notice.expect("says it's using the server's window");
        assert!(notice.contains("32768") && notice.contains("8192"), "{notice}");

        for served in [
            ServedContext::Known(8192),
            ServedContext::Known(4096),
            ServedContext::OllamaDefaultUnknown,
            ServedContext::Unknown,
        ] {
            assert_eq!(effective_context_tokens(8192, &served), (8192, None));
        }
    }

    /// Serves one HTTP request with `status` and `body`, returning the base
    /// URL to call.
    async fn answer_once(status: &'static str, body: String) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            // Read the whole request (headers, then the Content-Length body)
            // so the client never sees the connection close mid-send.
            let mut request = Vec::new();
            let mut buf = [0u8; 4096];
            loop {
                let n = socket.read(&mut buf).await.unwrap();
                if n == 0 {
                    break;
                }
                request.extend_from_slice(&buf[..n]);
                let text = String::from_utf8_lossy(&request);
                if let Some(end) = text.find("\r\n\r\n") {
                    let length = text[..end]
                        .lines()
                        .find_map(|l| {
                            let (k, v) = l.split_once(':')?;
                            k.eq_ignore_ascii_case("content-length")
                                .then(|| v.trim().parse::<usize>().ok())?
                        })
                        .unwrap_or(0);
                    if request.len() >= end + 4 + length {
                        break;
                    }
                }
            }
            let reply = format!(
                "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            socket.write_all(reply.as_bytes()).await.unwrap();
        });
        format!("http://{addr}/v1")
    }

    #[tokio::test]
    async fn a_model_that_calls_the_tool_passes_the_probe() {
        let body = serde_json::json!({
            "choices": [{ "message": {
                "role": "assistant",
                "content": null,
                "tool_calls": [{
                    "id": "c1",
                    "type": "function",
                    "function": { "name": "read_file", "arguments": "{\"path\":\"README.md\"}" }
                }]
            }}]
        });
        let url = answer_once("200 OK", body.to_string()).await;
        assert_eq!(probe_tool_calling(&url, "m").await, ToolProbe::Called);
    }

    #[tokio::test]
    async fn a_model_that_answers_in_text_fails_the_probe() {
        // What smollm2:135M on Docker Model Runner does (2026-11-13).
        let body = serde_json::json!({
            "choices": [{ "message": {
                "role": "assistant",
                "content": "Here's the updated code:\nuse crates::aivyx::*;"
            }}]
        });
        let url = answer_once("200 OK", body.to_string()).await;
        let ToolProbe::NoCall(why) = probe_tool_calling(&url, "m").await else {
            panic!("a text answer is a failed probe");
        };
        assert!(why.contains("text"), "{why}");
    }

    #[tokio::test]
    async fn a_server_that_refuses_tools_fails_the_probe_but_a_5xx_says_nothing() {
        let url = answer_once("400 Bad Request", r#"{"error":"tools not supported"}"#.into()).await;
        let ToolProbe::NoCall(why) = probe_tool_calling(&url, "m").await else {
            panic!("a 400 to a tools request means no tools");
        };
        assert!(why.contains("tools not supported"), "{why}");

        let url = answer_once("503 Service Unavailable", "{}".into()).await;
        assert!(matches!(probe_tool_calling(&url, "m").await, ToolProbe::Unknown(_)));
        assert!(matches!(
            probe_tool_calling("http://127.0.0.1:9/v1", "m").await,
            ToolProbe::Unknown(_)
        ));
    }

    #[test]
    fn a_small_served_window_is_warned_about() {
        let warning = small_context_warning(&ServedContext::Known(8192)).expect("8192 is small");
        assert!(warning.contains("8192") && warning.contains("32768"), "{warning}");
        assert!(small_context_warning(&ServedContext::Known(SMALL_CONTEXT_TOKENS)).is_none());
        assert!(small_context_warning(&ServedContext::Known(32768)).is_none());
        assert!(small_context_warning(&ServedContext::Unknown).is_none());
    }

    #[tokio::test]
    async fn a_server_that_does_not_answer_is_unreachable() {
        let served = probe_served_context("http://127.0.0.1:9/v1", "m", None).await;
        assert_eq!(served, ServedContext::Unreachable);
        assert_eq!(effective_context_tokens(8192, &served), (8192, None));
        assert!(context_warning(8192, &served).is_none());
        let notice = unreachable_notice("http://127.0.0.1:9/v1");
        assert!(notice.contains("http://127.0.0.1:9/v1") && notice.contains("--setup"), "{notice}");
    }

    #[test]
    fn warning_fires_only_when_it_should() {
        assert!(context_warning(8192, &ServedContext::Known(4096)).is_some());
        assert!(context_warning(8192, &ServedContext::Known(16384)).is_none());
        assert!(context_warning(8192, &ServedContext::Known(8192)).is_none());
        let ollama = context_warning(8192, &ServedContext::OllamaDefaultUnknown);
        assert!(ollama.is_some_and(|w| w.contains("num_ctx")));
        assert!(context_warning(8192, &ServedContext::Unknown).is_none());
    }
}
