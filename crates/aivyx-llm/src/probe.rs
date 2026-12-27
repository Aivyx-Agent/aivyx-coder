//! Best-effort startup probe of the server's *actually served* context
//! window, so a mismatch with `backend.context_tokens` becomes a loud
//! warning instead of silent mid-response truncation.
//!
//! Born from a live diagnosis (see ROADMAP.md Phase 2/10): Ollama serves a
//! 4096-token default regardless of configuration unless the model or
//! service says otherwise, the `/v1` API cannot change it per-call, and a
//! reasoning model's thinking phase burns through the remainder invisibly.
//!
//! Three provider-specific endpoints are tried (llama-server, Ollama,
//! Lemonade Server); a server exposing none is simply `Unknown` — this is
//! advisory, never a gate.

use std::time::Duration;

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
    let origin = base_url.trim_end_matches('/').trim_end_matches("/v1");
    let client = crate::model_client_builder_with_key(api_key).timeout(PROBE_TIMEOUT).build();
    let client = match client {
        Ok(client) => client,
        Err(_) => return ServedContext::Unknown,
    };

    // Whether any request got an HTTP response at all.
    let mut reached = false;

    // llama-server: GET /props carries default_generation_settings.n_ctx.
    let Some(props_url) = crate::props_url(base_url, model) else {
        return ServedContext::Unknown;
    };
    let props = client.get(props_url).send().await;
    reached |= props.is_ok();
    if let Ok(response) = props
        && response.status().is_success()
        && let Ok(json) = response.json::<serde_json::Value>().await
        && let Some(n_ctx) = parse_llama_props(&json)
    {
        return ServedContext::Known(n_ctx);
    }

    // Ollama: POST /api/show returns the model's parameters (num_ctx only
    // if the Modelfile sets one).
    let show = client
        .post(format!("{origin}/api/show"))
        .json(&serde_json::json!({ "model": model }))
        .send()
        .await;
    reached |= show.is_ok();
    if let Ok(response) = show
        && response.status().is_success()
        && let Ok(json) = response.json::<serde_json::Value>().await
    {
        return match parse_ollama_show(&json) {
            Some(num_ctx) => ServedContext::Known(num_ctx),
            None => ServedContext::OllamaDefaultUnknown,
        };
    }

    // Lemonade Server: GET <base>/health lists each loaded model with the
    // context size it was launched with. Only a loaded model is listed.
    let health = client
        .get(format!("{}/health", base_url.trim_end_matches('/')))
        .send()
        .await;
    reached |= health.is_ok();
    if let Ok(response) = health
        && response.status().is_success()
        && let Ok(json) = response.json::<serde_json::Value>().await
        && let Some(n_ctx) = parse_lemonade_health(&json, model)
    {
        return ServedContext::Known(n_ctx);
    }

    if reached { ServedContext::Unknown } else { ServedContext::Unreachable }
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

/// The context size Lemonade Server launched `model` with, from its
/// `/health` body: `recipe_options.ctx_size`, else the `--ctx-size` in its
/// launch command. `None` when `model` isn't loaded.
fn parse_lemonade_health(json: &serde_json::Value, model: &str) -> Option<u32> {
    let entry = json
        .get("all_models_loaded")?
        .as_array()?
        .iter()
        .find(|m| m.get("model_name").and_then(|n| n.as_str()) == Some(model))?;
    let from_options = entry
        .get("recipe_options")
        .and_then(|o| o.get("ctx_size"))
        .and_then(|n| n.as_u64());
    let from_command = || {
        let args = entry.get("launch_command")?.as_array()?;
        let flag = args.iter().position(|a| a.as_str() == Some("--ctx-size"))?;
        args.get(flag + 1)?.as_str()?.parse::<u64>().ok()
    };
    from_options.or_else(from_command).map(|n| n as u32)
}

/// `None` for a window of 0, which a router reports for no model.
fn parse_llama_props(json: &serde_json::Value) -> Option<u32> {
    json.get("default_generation_settings")?
        .get("n_ctx")?
        .as_u64()
        .map(|n| n as u32)
        .filter(|n| *n > 0)
}

/// `total_slots` + `build_info` from a real llama-server `/props`
/// response -- the same JSON body `probe_served_context` already fetches
/// for context-window detection, so a caller wanting both should parse
/// the one response with both this function and `parse_llama_props`
/// rather than fetching `/props` twice.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LlamaSlotsInfo {
    pub total_slots: u32,
    pub build_info: String,
}

pub fn parse_llama_slots_info(json: &serde_json::Value) -> Option<LlamaSlotsInfo> {
    let total_slots = json.get("total_slots")?.as_u64()? as u32;
    let build_info = json.get("build_info")?.as_str()?.to_string();
    Some(LlamaSlotsInfo { total_slots, build_info })
}

/// The `parameters` field is the Modelfile parameter block as plain text,
/// one `key value` pair per line.
fn parse_ollama_show(json: &serde_json::Value) -> Option<u32> {
    let parameters = json.get("parameters")?.as_str()?;
    for line in parameters.lines() {
        let mut parts = line.split_whitespace();
        if parts.next() == Some("num_ctx") {
            return parts.next()?.parse().ok();
        }
    }
    None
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
    fn parses_llama_server_props() {
        let json = serde_json::json!({
            "default_generation_settings": { "n_ctx": 16384, "seed": -1 },
            "model_path": "/x/y.gguf"
        });
        assert_eq!(parse_llama_props(&json), Some(16384));
        assert_eq!(parse_llama_props(&serde_json::json!({})), None);
    }

    /// Trimmed from a real Lemonade Server 11.9 `/api/v1/health` with one
    /// model loaded.
    fn lemonade_health() -> serde_json::Value {
        serde_json::json!({
            "all_models_loaded": [{
                "backend_url": "http://127.0.0.1:8001/v1",
                "launch_command": ["llama-server", "-m", "m.gguf", "--ctx-size", "217162", "--port", "8001"],
                "loaded": true,
                "max_context_window": 262144,
                "model_name": "Qwen3-4B-Instruct-2507-GGUF",
                "recipe": "llamacpp",
                "recipe_options": { "ctx_size": 217162, "llamacpp_args": "--temp 0.6" },
                "type": "llm"
            }],
            "model_loaded": null,
            "status": "ok",
            "version": "11.9.0"
        })
    }

    #[test]
    fn parses_the_served_window_from_lemonade_health() {
        let json = lemonade_health();
        assert_eq!(
            parse_lemonade_health(&json, "Qwen3-4B-Instruct-2507-GGUF"),
            Some(217162)
        );
        // Another model, or none loaded: no claim.
        assert_eq!(parse_lemonade_health(&json, "Qwen3.5-9B-GGUF"), None);
        let empty = serde_json::json!({ "all_models_loaded": [], "status": "ok" });
        assert_eq!(parse_lemonade_health(&empty, "Qwen3-4B-Instruct-2507-GGUF"), None);
    }

    #[test]
    fn lemonade_health_falls_back_to_the_launch_command() {
        let mut json = lemonade_health();
        json["all_models_loaded"][0]
            .as_object_mut()
            .unwrap()
            .remove("recipe_options");
        assert_eq!(
            parse_lemonade_health(&json, "Qwen3-4B-Instruct-2507-GGUF"),
            Some(217162)
        );
    }

    #[test]
    fn parses_ollama_show_with_and_without_num_ctx() {
        let with = serde_json::json!({
            "parameters": "temperature 1\nnum_ctx 8192\ntop_k 20"
        });
        assert_eq!(parse_ollama_show(&with), Some(8192));

        let without = serde_json::json!({ "parameters": "temperature 1\ntop_k 20" });
        assert_eq!(parse_ollama_show(&without), None);
        assert_eq!(parse_ollama_show(&serde_json::json!({})), None);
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

    #[test]
    fn parses_llama_slots_info_from_real_props_shape() {
        // Real /props response shape, confirmed against a live llama-server
        // on the GPU test rig (2026-08-21) -- trimmed to the fields this
        // parser reads plus enough surrounding structure to be realistic.
        let json = serde_json::json!({
            "default_generation_settings": {"params": {}},
            "total_slots": 4,
            "model_path": "/home/julian/models/Qwen3.5-9B-Q4_K_M.gguf",
            "build_info": "b10107-3121043"
        });
        let info = parse_llama_slots_info(&json).expect("must parse a real llama-server /props body");
        assert_eq!(info.total_slots, 4);
        assert_eq!(info.build_info, "b10107-3121043");
    }

    #[test]
    fn parse_llama_slots_info_returns_none_when_fields_are_absent() {
        let json = serde_json::json!({"some_other_server": true});
        assert!(parse_llama_slots_info(&json).is_none());
    }
}
