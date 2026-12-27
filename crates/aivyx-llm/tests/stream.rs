//! What a model server's reply turns into, over a real connection: the
//! dialects local servers speak, and every way a reply can break off.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use aivyx_llm::probe::ServedContext;
use aivyx_llm::{ChatRequest, FinishReason, LlmBackend, LlmError, OpenAiCompatBackend, StreamEvent};
use aivyx_types::{ContentBlock, ImageData, Message, Role, ToolCall, ToolCallId, ToolCallSource};
use futures::StreamExt;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

const SSE: &str = "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n";

/// The requests a [`serve`]d server read, head and body.
type Seen = Arc<Mutex<Vec<String>>>;

/// Answers each connection with `reply(request)`, then closes it, or keeps
/// it open and silent when `hold` is set. Returns the `/v1` URL.
async fn serve(
    hold: bool,
    reply: impl Fn(&str) -> String + Send + Sync + 'static,
) -> (String, Seen) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/v1", listener.local_addr().unwrap());
    let seen = Seen::default();
    let log = Arc::clone(&seen);
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let mut request = Vec::new();
            let mut buf = [0u8; 65536];
            loop {
                let n = socket.read(&mut buf).await.unwrap_or(0);
                request.extend_from_slice(&buf[..n]);
                let text = String::from_utf8_lossy(&request);
                let done = text.split_once("\r\n\r\n").is_some_and(|(head, body)| {
                    let length = head
                        .lines()
                        .filter_map(|l| l.to_ascii_lowercase().strip_prefix("content-length:")?.trim().parse().ok())
                        .next()
                        .unwrap_or(0usize);
                    body.len() >= length
                });
                if n == 0 || done {
                    break;
                }
            }
            let request = String::from_utf8_lossy(&request).into_owned();
            let _ = socket.write_all(reply(&request).as_bytes()).await;
            log.lock().unwrap().push(request);
            if hold {
                tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_secs(60)).await;
                    drop(socket);
                });
            }
        }
    });
    (url, seen)
}

/// An SSE reply made of `data` payloads.
fn sse(data: &[&str]) -> String {
    let mut out = SSE.to_string();
    for d in data {
        out.push_str(&format!("data: {d}\n\n"));
    }
    out
}

fn chunk(delta: serde_json::Value, finish: Option<&str>) -> String {
    serde_json::json!({"choices": [{"index": 0, "delta": delta, "finish_reason": finish}]}).to_string()
}

fn call(delta: serde_json::Value) -> String {
    chunk(serde_json::json!({"tool_calls": [delta]}), None)
}

async fn events_from(hold: bool, reply: String) -> Vec<Result<StreamEvent, LlmError>> {
    let (url, _) = serve(hold, move |_| reply.clone()).await;
    let backend =
        OpenAiCompatBackend::with_idle_timeout(url, "m", None, Duration::from_secs(1)).unwrap();
    let stream = backend.stream_chat(ChatRequest::new(vec![Message::text(Role::User, "hi")])).await;
    tokio::time::timeout(Duration::from_secs(5), stream.unwrap().collect())
        .await
        .expect("the stream must end")
}

async fn events(data: &[&str]) -> Vec<Result<StreamEvent, LlmError>> {
    events_from(false, sse(data)).await
}

fn calls(events: &[Result<StreamEvent, LlmError>]) -> Vec<ToolCall> {
    events
        .iter()
        .filter_map(|e| match e {
            Ok(StreamEvent::ToolCallComplete(call)) => Some(call.clone()),
            _ => None,
        })
        .collect()
}

fn finishes(events: &[Result<StreamEvent, LlmError>]) -> Vec<FinishReason> {
    events
        .iter()
        .filter_map(|e| match e {
            Ok(StreamEvent::Done { finish_reason }) => Some(*finish_reason),
            _ => None,
        })
        .collect()
}

fn last_error(events: &[Result<StreamEvent, LlmError>]) -> &LlmError {
    match events.last() {
        Some(Err(err)) => err,
        other => panic!("expected the stream to end in an error, got {other:?}"),
    }
}

// ---- thinking ----

/// Ollama and newer vLLM name the field `reasoning`; some servers send
/// both spellings of the same text.
#[tokio::test]
async fn thinking_is_read_under_either_name_and_once() {
    let events = events(&[
        &chunk(serde_json::json!({"content": "", "reasoning": "one"}), None),
        &chunk(serde_json::json!({"reasoning": "two", "reasoning_content": "two"}), None),
        &chunk(serde_json::json!({"content": "hi"}), Some("stop")),
        "[DONE]",
    ])
    .await;
    let thinking: Vec<&str> = events
        .iter()
        .filter_map(|e| match e {
            Ok(StreamEvent::ReasoningDelta(t)) => Some(t.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(thinking, ["one", "two"]);
}

// ---- replies that break off ----

#[tokio::test]
async fn an_error_sent_mid_stream_is_reported() {
    for error in [
        r#"{"error":{"message":"out of memory","type":"server_error","code":500}}"#,
        r#"{"error":"out of memory"}"#,
        r#"{"object":"error","message":"out of memory","code":500}"#,
    ] {
        let events =
            events(&[&chunk(serde_json::json!({"content": "so"}), None), error, "[DONE]"]).await;
        let text = last_error(&events).to_string();
        assert!(text.contains("out of memory"), "{text}");
    }
}

#[tokio::test]
async fn a_reply_that_stops_without_finishing_is_an_error() {
    let events = events(&[&chunk(serde_json::json!({"content": "half"}), None)]).await;
    let text = last_error(&events).to_string();
    assert!(text.contains("before the reply was finished"), "{text}");
}

/// Some servers never send a `finish_reason`, only the end marker.
#[tokio::test]
async fn the_end_marker_alone_finishes_a_reply() {
    let events = events(&[&chunk(serde_json::json!({"content": "hi"}), None), "[DONE]"]).await;
    assert_eq!(finishes(&events), [FinishReason::Stop], "{events:?}");
}

#[tokio::test]
async fn the_stream_ends_at_the_end_marker_even_if_the_connection_stays_open() {
    let reply = sse(&[&chunk(serde_json::json!({"content": "hi"}), Some("stop")), "[DONE]"]);
    let events = events_from(true, reply).await;
    assert!(events.iter().all(Result::is_ok), "{events:?}");
}

/// A caller that drains the stream (the cache warm-up) must not wait on a
/// server that hung.
#[tokio::test]
async fn silence_ends_the_stream_with_one_timeout_that_names_the_setting() {
    let events =
        events_from(true, sse(&[&chunk(serde_json::json!({"content": "hi"}), None)])).await;
    assert_eq!(events.iter().filter(|e| e.is_err()).count(), 1, "{events:?}");
    let err = last_error(&events);
    assert!(matches!(err, LlmError::Timeout), "{err:?}");
    assert!(err.to_string().contains("idle_timeout_secs"), "{err}");
}

/// A local server answers only once it has read the whole prompt.
#[tokio::test]
async fn silence_before_the_first_byte_is_a_timeout_too() {
    let (url, _) = serve(true, |_| String::new()).await;
    let backend =
        OpenAiCompatBackend::with_idle_timeout(url, "m", None, Duration::from_secs(1)).unwrap();
    let err = backend.stream_chat(ChatRequest::new(Vec::new())).await.err().unwrap();
    assert!(matches!(err, LlmError::Timeout), "{err:?}");
}

#[tokio::test]
async fn a_dropped_connection_is_not_called_a_parse_error() {
    let reply = format!(
        "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: 100000\r\n\r\ndata: {}\n\n",
        chunk(serde_json::json!({"content": "hi"}), None)
    );
    let events = events_from(false, reply).await;
    let text = last_error(&events).to_string();
    assert!(text.contains("before the reply was finished"), "{text}");
}

#[tokio::test]
async fn a_huge_error_page_is_cut() {
    let page = "x".repeat(3_000_000);
    let reply = format!(
        "HTTP/1.1 500 Oops\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{page}",
        page.len()
    );
    let (url, _) = serve(false, move |_| reply.clone()).await;
    let backend = OpenAiCompatBackend::new(url, "m", None).unwrap();
    match backend.stream_chat(ChatRequest::new(Vec::new())).await.err().unwrap() {
        LlmError::BackendError { status: 500, body } => {
            assert!(body.starts_with("xxx") && body.len() < 20_000, "{} bytes", body.len());
        }
        other => panic!("{other:?}"),
    }
}

// ---- tool calls ----

#[tokio::test]
async fn a_call_is_kept_whatever_ends_the_reply() {
    let args = serde_json::json!({"index": 0, "id": "a", "function": {"name": "f", "arguments": "{\"x\":1}"}});
    for end in [
        chunk(serde_json::json!({}), Some("stop")),
        chunk(serde_json::json!({}), Some("function_call")),
        "[DONE]".to_string(),
    ] {
        let events = events(&[&call(args.clone()), &end, "[DONE]"]).await;
        let calls = calls(&events);
        assert_eq!(calls.len(), 1, "after {end}: {events:?}");
        assert_eq!(calls[0].arguments, serde_json::json!({"x": 1}));
        assert_eq!(finishes(&events), [FinishReason::ToolCalls]);
    }
}

/// Cut off by the output limit, a call may be half written.
#[tokio::test]
async fn a_call_cut_off_by_the_output_limit_is_not_run() {
    let events = events(&[
        &call(serde_json::json!({"index": 0, "id": "a", "function": {"name": "f", "arguments": "{}"}})),
        &chunk(serde_json::json!({}), Some("length")),
        "[DONE]",
    ])
    .await;
    assert!(calls(&events).is_empty());
    assert_eq!(finishes(&events), [FinishReason::Length]);
}

#[tokio::test]
async fn calls_sharing_an_index_or_without_one_stay_apart() {
    for index in [Some(0), None] {
        let delta = |id: &str, args: &str| {
            let mut d = serde_json::json!({"id": id, "function": {"name": id, "arguments": args}});
            if let Some(i) = index {
                d["index"] = i.into();
            }
            call(d)
        };
        let events = events(&[
            &delta("a", "{\"x\":1}"),
            &delta("b", "{\"x\":"),
            &delta("b", "2}"),
            &chunk(serde_json::json!({}), Some("tool_calls")),
            "[DONE]",
        ])
        .await;
        let calls = calls(&events);
        assert_eq!(calls.len(), 2, "{events:?}");
        assert_eq!((calls[0].name.as_str(), &calls[0].arguments["x"]), ("a", &1.into()));
        assert_eq!((calls[1].name.as_str(), &calls[1].arguments["x"]), ("b", &2.into()));
    }
}

#[tokio::test]
async fn a_call_without_an_id_gets_its_own_and_blank_repeats_change_nothing() {
    let events = events(&[
        &call(serde_json::json!({"index": 0, "function": {"name": "f", "arguments": "{"}})),
        &call(serde_json::json!({"index": 0, "id": "", "function": {"name": "", "arguments": "}"}})),
        &call(serde_json::json!({"index": 1, "id": "", "function": {"name": "g", "arguments": "{}"}})),
        &chunk(serde_json::json!({}), Some("tool_calls")),
        "[DONE]",
    ])
    .await;
    let calls = calls(&events);
    assert_eq!(calls.len(), 2, "{events:?}");
    assert_eq!((calls[0].name.as_str(), calls[1].name.as_str()), ("f", "g"));
    assert!(!calls[0].id.0.is_empty() && calls[0].id != calls[1].id);
}

/// The executor answers a call whose arguments aren't an object with an
/// error the model can act on; failing here would end the whole turn.
#[tokio::test]
async fn unreadable_arguments_reach_the_executor_as_written() {
    for (sent, read) in [
        ("{\"x\": ", serde_json::json!("{\"x\": ")),
        ("null", serde_json::json!({})),
        ("\"{\\\"x\\\":1}\"", serde_json::json!({"x": 1})),
    ] {
        let events = events(&[
            &call(serde_json::json!({"index": 0, "id": "a", "function": {"name": "f", "arguments": sent}})),
            &chunk(serde_json::json!({}), Some("tool_calls")),
            "[DONE]",
        ])
        .await;
        let calls = calls(&events);
        assert_eq!(calls.len(), 1, "{events:?}");
        assert_eq!(calls[0].arguments, read);
    }
}

#[tokio::test]
async fn a_blank_finish_reason_and_partial_usage_are_harmless() {
    let mut first: serde_json::Value =
        serde_json::from_str(&chunk(serde_json::json!({"content": "a"}), Some(""))).unwrap();
    first["usage"] = serde_json::json!({"prompt_tokens": 7});
    let events = events(&[
        &first.to_string(),
        &chunk(serde_json::json!({"content": "b"}), Some("stop")),
        "[DONE]",
    ])
    .await;
    assert!(events.iter().all(Result::is_ok), "{events:?}");
    assert_eq!(finishes(&events), [FinishReason::Stop]);
}

// ---- what is sent ----

async fn sent(messages: Vec<Message>) -> serde_json::Value {
    let (url, seen) = serve(false, |_| sse(&["[DONE]"])).await;
    let backend = OpenAiCompatBackend::new(url, "m", None).unwrap();
    let _: Vec<_> = backend.stream_chat(ChatRequest::new(messages)).await.unwrap().collect().await;
    let request = seen.lock().unwrap()[0].clone();
    serde_json::from_str(request.split_once("\r\n\r\n").unwrap().1).unwrap()
}

/// Strict chat templates (Gemma, Mistral) refuse two user messages in a
/// row, which a failed turn or a tool's image leaves in the history.
#[tokio::test]
async fn user_messages_in_a_row_are_sent_as_one() {
    let image = Message {
        role: Role::User,
        content: vec![ContentBlock::Image(ImageData {
            media_type: "image/png".into(),
            data: "aGk=".into(),
        })],
        tool_call_id: None,
    };
    let body = sent(vec![
        Message::text(Role::System, "s"),
        Message::text(Role::User, "first"),
        Message::text(Role::User, "second"),
        Message::text(Role::Assistant, "ok"),
        Message::text(Role::User, "third"),
        image,
    ])
    .await;
    let messages = body["messages"].as_array().unwrap();
    let roles: Vec<&str> = messages.iter().map(|m| m["role"].as_str().unwrap()).collect();
    assert_eq!(roles, ["system", "user", "assistant", "user"]);
    assert_eq!(messages[1]["content"], "first\n\nsecond");
    assert_eq!(messages[3]["content"][0]["text"], "third");
    assert_eq!(messages[3]["content"][1]["type"], "image_url");
}

/// Templates walk the arguments as an object: one bad call in the history
/// would fail every later request.
#[tokio::test]
async fn unreadable_arguments_in_the_history_are_sent_as_an_empty_object() {
    let body = sent(vec![Message {
        role: Role::Assistant,
        content: vec![ContentBlock::ToolCall(ToolCall {
            id: ToolCallId("a".into()),
            name: "f".into(),
            arguments: serde_json::json!("{\"x\": "),
            source: ToolCallSource::Native,
        })],
        tool_call_id: None,
    }])
    .await;
    assert_eq!(body["messages"][0]["tool_calls"][0]["function"]["arguments"], "{}");
}

// ---- the questions asked about a server ----

fn json_reply(status: &str, body: serde_json::Value) -> String {
    let body = body.to_string();
    format!("HTTP/1.1 {status}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len())
}

/// llama-server's `--api-key` guards `/props` as well.
#[tokio::test]
async fn the_context_probe_sends_the_api_key() {
    let (url, _) = serve(false, |request| {
        if request.to_ascii_lowercase().contains("authorization: bearer k3y") {
            json_reply("200 OK", serde_json::json!({"default_generation_settings": {"n_ctx": 32768}}))
        } else {
            json_reply("401 Unauthorized", serde_json::json!({"error": {"message": "Invalid API Key"}}))
        }
    })
    .await;
    assert_eq!(
        aivyx_llm::probe_served_context(&url, "m", Some("k3y")).await,
        ServedContext::Known(32768)
    );
}

/// A llama-server router answers a plain `/props` with a stand-in whose
/// window is 0, and for one model when the query names it.
#[tokio::test]
async fn a_router_is_asked_about_the_model_in_use() {
    let (url, _) = serve(false, |request| {
        if request.starts_with("GET /props?model=org%2Fm%3AQ4") {
            json_reply(
                "200 OK",
                serde_json::json!({
                    "default_generation_settings": {"n_ctx": 40960},
                    "modalities": {"vision": true},
                }),
            )
        } else if request.starts_with("GET /props") {
            json_reply("200 OK", serde_json::json!({"default_generation_settings": {"n_ctx": 0}}))
        } else {
            json_reply("404 Not Found", serde_json::json!({}))
        }
    })
    .await;
    assert_eq!(
        aivyx_llm::probe_served_context(&url, "org/m:Q4", None).await,
        ServedContext::Known(40960)
    );
    let backend = OpenAiCompatBackend::new(url, "org/m:Q4", None).unwrap();
    assert_eq!(backend.sees_images().await, Some(true));
}

#[tokio::test]
async fn a_window_of_zero_is_no_answer() {
    let (url, _) = serve(false, |request| {
        if request.starts_with("GET /props") {
            json_reply("200 OK", serde_json::json!({"default_generation_settings": {"n_ctx": 0}}))
        } else {
            json_reply("404 Not Found", serde_json::json!({}))
        }
    })
    .await;
    assert_eq!(aivyx_llm::probe_served_context(&url, "m", None).await, ServedContext::Unknown);
}
