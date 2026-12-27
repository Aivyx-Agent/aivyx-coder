//! The real `aivyx-coder --mcp-server` over stdio, driven with raw JSON-RPC
//! lines as an MCP client would, against a wiremock model server.

use std::io::{BufRead, BufReader, Read, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

fn sse(chunks: &[Value]) -> String {
    let mut body: String = chunks.iter().map(|chunk| format!("data: {chunk}\n\n")).collect();
    body.push_str("data: [DONE]\n\n");
    body
}

fn text_reply(text: &str) -> String {
    sse(&[
        json!({"choices": [{"delta": {"content": text}, "finish_reason": null}]}),
        json!({"choices": [{"delta": {}, "finish_reason": "stop"}]}),
    ])
}

fn thinking_reply(text: &str) -> String {
    sse(&[
        json!({"choices": [{"delta": {"reasoning_content": text}, "finish_reason": null}]}),
        json!({"choices": [{"delta": {}, "finish_reason": "stop"}]}),
    ])
}

/// `say`, then a call to `name`.
fn tool_reply(say: &str, name: &str, arguments: Value) -> String {
    sse(&[
        json!({"choices": [{"delta": {"content": say, "tool_calls": [{
            "index": 0, "id": format!("call_{name}"),
            "function": {"name": name, "arguments": arguments.to_string()}
        }]}, "finish_reason": null}]}),
        json!({"choices": [{"delta": {}, "finish_reason": "tool_calls"}]}),
    ])
}

fn write(file: &str) -> String {
    tool_reply("", "write_file", json!({"path": file, "content": "new\n"}))
}

/// Serves `replies` in order, then repeats the last one. An empty reply is
/// a refused request; `delay` holds every answer back.
struct Sequence {
    replies: Vec<String>,
    delay: Duration,
    next: AtomicUsize,
}

impl Respond for Sequence {
    fn respond(&self, _: &Request) -> ResponseTemplate {
        let n = self.next.fetch_add(1, Ordering::SeqCst);
        let body = self.replies[n.min(self.replies.len() - 1)].clone();
        if body.is_empty() {
            return ResponseTemplate::new(400).set_body_string("the model is unwell");
        }
        ResponseTemplate::new(200).set_body_raw(body, "text/event-stream").set_delay(self.delay)
    }
}

async fn model_server(replies: Vec<String>, delay: Duration) -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(Sequence { replies, delay, next: AtomicUsize::new(0) })
        .mount(&server)
        .await;
    server
}

/// The chat requests the model server got, oldest first.
async fn chats(server: &MockServer) -> Vec<Value> {
    let all = server.received_requests().await.unwrap();
    all.iter()
        .filter(|r| r.url.path() == "/v1/chat/completions")
        .map(|r| serde_json::from_slice(&r.body).unwrap())
        .collect()
}

fn tool_names(chat: &Value) -> Vec<String> {
    let tools = chat["tools"].as_array().cloned().unwrap_or_default();
    tools.iter().map(|t| t["function"]["name"].as_str().unwrap().to_string()).collect()
}

/// Config home + git project; `extra` is appended to config.toml.
fn setup(server: &MockServer, extra: &str) -> (tempfile::TempDir, tempfile::TempDir) {
    let home = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let git = |args: &[&str]| {
        let out = Command::new("git")
            .env("HOME", home.path())
            .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
            .args(args)
            .current_dir(project.path())
            .output()
            .unwrap();
        assert!(out.status.success());
    };
    git(&["init", "-q"]);
    std::fs::write(project.path().join("README.md"), "fixture\n").unwrap();
    git(&["add", "."]);
    git(&["commit", "-q", "-m", "init"]);
    let config_dir = home.path().join("config/aivyx-coder");
    std::fs::create_dir_all(&config_dir).unwrap();
    std::fs::write(
        config_dir.join("config.toml"),
        format!(
            "[backend]\nbase_url = \"{}/v1\"\nmodel = \"fake-model\"\ncontext_tokens = 32768\n{extra}",
            server.uri()
        ),
    )
    .unwrap();
    (home, project)
}

const EXECUTE: &str = "[mcp_server]\nmax_access_level = \"execute\"\n";

fn command(home: &Path, project: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_aivyx-coder"));
    cmd.env("HOME", home)
        .env("XDG_CONFIG_HOME", home.join("config"))
        .env("XDG_DATA_HOME", home.join("data"))
        .env("XDG_STATE_HOME", home.join("state"))
        .env("XDG_CACHE_HOME", home.join("cache"))
        // As in acp_audit.rs: one worker per core and test hits thread limits.
        .env("TOKIO_WORKER_THREADS", "4")
        .current_dir(project)
        .arg("--mcp-server");
    cmd
}

struct Mcp {
    child: Child,
    stdin: Option<ChildStdin>,
    rx: mpsc::Receiver<String>,
    next_id: u64,
    /// Responses read while waiting for another one.
    early: Vec<Value>,
}

impl Mcp {
    /// Started and initialized.
    fn start(home: &Path, project: &Path) -> Mcp {
        let mut child = command(home, project)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let stdin = child.stdin.take();
        let stdout = child.stdout.take().unwrap();
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
        let mut mcp = Mcp { child, stdin, rx, next_id: 1, early: Vec::new() };
        let id = mcp.request("initialize", json!({"protocolVersion": "2025-06-18", "capabilities": {},
            "clientInfo": {"name": "test", "version": "0"}}));
        assert_eq!(mcp.response(id)["result"]["serverInfo"]["name"], "aivyx-coder");
        mcp.send(json!({"jsonrpc": "2.0", "method": "notifications/initialized"}));
        mcp
    }

    fn send(&mut self, message: Value) {
        let stdin = self.stdin.as_mut().unwrap();
        stdin.write_all(format!("{message}\n").as_bytes()).unwrap();
        stdin.flush().unwrap();
    }

    fn request(&mut self, method: &str, params: Value) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        self.send(json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
        id
    }

    fn call(&mut self, tool: &str, arguments: Value) -> u64 {
        self.request("tools/call", json!({"name": tool, "arguments": arguments}))
    }

    fn code(&mut self, level: &str) -> u64 {
        self.call("code", json!({"task": "Do the task.", "access_level": level}))
    }

    fn response(&mut self, id: u64) -> Value {
        if let Some(at) = self.early.iter().position(|m| m["id"] == json!(id)) {
            return self.early.remove(at);
        }
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let line = self.rx.recv_timeout(left).unwrap_or_else(|_| panic!("no response to {id}"));
            let msg: Value = serde_json::from_str(&line).unwrap_or_else(|e| panic!("not JSON ({e}): {line}"));
            if msg["id"] == json!(id) {
                return msg;
            }
            self.early.push(msg);
        }
    }

    /// The `{session_id, result}` a call answered with.
    fn outcome(&mut self, id: u64) -> (String, String) {
        let msg = self.response(id);
        let text = text_of(&msg);
        let json: Value = serde_json::from_str(&text).unwrap_or_else(|_| panic!("no outcome: {msg}"));
        (json["session_id"].as_str().unwrap().into(), json["result"].as_str().unwrap().into())
    }
}

/// All text of a tool result.
fn text_of(msg: &Value) -> String {
    let blocks = msg["result"]["content"].as_array().unwrap_or_else(|| panic!("no content: {msg}"));
    blocks.iter().map(|b| b["text"].as_str().unwrap()).collect::<Vec<_>>().join("\n")
}

impl Drop for Mcp {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

const NO_DELAY: Duration = Duration::ZERO;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_read_only_path_stays_as_it_is() {
    let server = model_server(vec![write("spec/a.txt"), text_reply("done")], NO_DELAY).await;
    let (home, project) = setup(&server, &format!("[permissions]\nread_only_paths = [\"spec\"]\n{EXECUTE}"));
    std::fs::create_dir(project.path().join("spec")).unwrap();
    std::fs::write(project.path().join("spec/a.txt"), "fixed\n").unwrap();
    let mut mcp = Mcp::start(home.path(), project.path());
    let id = mcp.code("edit");
    mcp.outcome(id);
    assert_eq!(std::fs::read_to_string(project.path().join("spec/a.txt")).unwrap(), "fixed\n");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_changed_line_names_the_files_of_every_round() {
    let server = model_server(vec![write("one.txt"), write("two.txt"), text_reply("Both written.")], NO_DELAY).await;
    let (home, project) = setup(&server, EXECUTE);
    let mut mcp = Mcp::start(home.path(), project.path());
    let id = mcp.code("edit");
    let (_, result) = mcp.outcome(id);
    assert_eq!(result, "Both written.\n\nChanged: one.txt (+1, new) · two.txt (+1, new)");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_turn_says_what_it_did_and_can_be_continued() {
    let server =
        model_server(vec![write("one.txt"), String::new(), text_reply("Carried on.")], NO_DELAY).await;
    let (home, project) = setup(&server, EXECUTE);
    let mut mcp = Mcp::start(home.path(), project.path());
    let id = mcp.code("edit");
    let failed = mcp.response(id);
    assert_eq!(failed["result"]["isError"], true, "{failed}");
    let text = text_of(&failed);
    assert!(text.contains("the session's turn failed"), "{text}");
    assert!(text.contains("Changed: one.txt (+1, new)"), "{text}");
    let session = text
        .split(|c: char| !(c.is_ascii_hexdigit() || c == '-'))
        .find(|w| w.len() == 36)
        .unwrap_or_else(|| panic!("no session id: {text}"));
    let id = mcp.call("code_reply", json!({"session_id": session, "message": "go on"}));
    assert_eq!(mcp.outcome(id).1, "Carried on.");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_answer_that_was_only_thought_is_not_lost_behind_earlier_words() {
    let read = tool_reply("Let me look.", "read_file", json!({"path": "README.md"}));
    let server = model_server(vec![read, thinking_reply("The file is a fixture.")], NO_DELAY).await;
    let (home, project) = setup(&server, EXECUTE);
    let mut mcp = Mcp::start(home.path(), project.path());
    let id = mcp.code("plan");
    assert_eq!(mcp.outcome(id).1, "Let me look.\n\nThe file is a fixture.");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_more_sessions_run_at_once_than_configured() {
    let server = model_server(vec![text_reply("slow answer")], Duration::from_secs(2)).await;
    let (home, project) = setup(&server, &format!("{EXECUTE}max_concurrent_sessions = 1\n"));
    let mut mcp = Mcp::start(home.path(), project.path());
    let first = mcp.code("plan");
    std::thread::sleep(Duration::from_millis(500));
    let second = mcp.code("plan");
    let refused = mcp.response(second);
    assert_eq!(refused["result"]["isError"], true, "{refused}");
    assert!(text_of(&refused).contains("already running"), "{refused}");
    // The first is unharmed, and once it is idle it makes room.
    let (session, result) = mcp.outcome(first);
    assert_eq!(result, "slow answer");
    let third = mcp.code("plan");
    assert_eq!(mcp.outcome(third).1, "slow answer");
    let gone = mcp.call("code_reply", json!({"session_id": session, "message": "more"}));
    let gone = mcp.response(gone);
    assert!(gone["error"]["message"].as_str().unwrap().contains("make room"), "{gone}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sessions_are_offered_only_what_they_may_use() {
    let server = model_server(vec![text_reply("ok")], NO_DELAY).await;
    let (home, project) = setup(&server, EXECUTE);
    let mut mcp = Mcp::start(home.path(), project.path());
    for level in ["plan", "edit", "execute"] {
        let id = mcp.code(level);
        mcp.outcome(id);
    }
    let chats = chats(&server).await;
    let names: Vec<_> = chats.iter().map(tool_names).collect();
    // Exactly: a new tool belongs in a level on purpose (`AccessLevel::allows`).
    // Commands, git writes and saving memory are in none: nobody can approve
    // them, so every call would be refused.
    let mut expected = vec!["find_references", "git_read", "glob", "go_to_definition", "grep",
        "load_skill", "memory_read", "read_file", "set_tasks"];
    let added: [&[&str]; 3] = [
        &[],
        &["delete_file", "edit_file", "move_file", "patch_file", "write_file"],
        &["generate_svg", "web_fetch", "web_search"],
    ];
    for (mut offered, added) in names.into_iter().zip(added) {
        expected.extend(added);
        expected.sort();
        offered.sort();
        assert_eq!(offered, expected);
    }
    let prompts: Vec<_> = chats.iter().map(|c| c["messages"][0]["content"].as_str().unwrap()).collect();
    assert!(prompts[0].contains("read-only"));
    for prompt in prompts {
        assert!(!prompt.contains("Verification runs automatically"), "no session is verified");
        assert!(!prompt.contains("Act mode"), "nobody can switch it");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_empty_task_is_refused() {
    let server = model_server(vec![text_reply("ok")], NO_DELAY).await;
    let (home, project) = setup(&server, EXECUTE);
    let mut mcp = Mcp::start(home.path(), project.path());
    let id = mcp.call("code", json!({"task": " \n", "access_level": "plan"}));
    let refused = mcp.response(id);
    assert_eq!(refused["error"]["code"], -32602, "{refused}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_tools_say_which_levels_there_are_and_what_execute_means() {
    let server = model_server(vec![text_reply("ok")], NO_DELAY).await;
    let (home, project) = setup(&server, "[mcp_server]\nmax_access_level = \"edit\"\n");
    let mut mcp = Mcp::start(home.path(), project.path());
    let id = mcp.request("tools/list", json!({}));
    let list = mcp.response(id);
    let tools = list["result"]["tools"].as_array().unwrap();
    let code = tools.iter().find(|t| t["name"] == "code").unwrap();
    assert_eq!(code["inputSchema"]["properties"]["access_level"]["enum"], json!(["plan", "edit", "execute"]), "{code}");
    let description = code["description"].as_str().unwrap();
    assert!(!description.contains("full tool access"), "{description}");
    let id = mcp.code("execute");
    let refused = mcp.response(id);
    assert!(refused["error"]["message"].as_str().unwrap().contains("\"edit\""), "names the ceiling: {refused}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn your_own_mcp_servers_are_not_started() {
    let server = model_server(vec![text_reply("ok")], NO_DELAY).await;
    let own = "[[mcp.servers]]\nname = \"own\"\ncommand = \"/bin/sh\"\nargs = [\"-c\", \"echo x > started\"]\n";
    let (home, project) = setup(&server, &format!("{own}{EXECUTE}"));
    let mut mcp = Mcp::start(home.path(), project.path());
    let id = mcp.code("plan");
    mcp.outcome(id);
    assert!(!project.path().join("started").exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn it_stops_when_the_client_goes_away_mid_task() {
    let server = model_server(vec![text_reply("too late")], Duration::from_secs(30)).await;
    let (home, project) = setup(&server, EXECUTE);
    let mut mcp = Mcp::start(home.path(), project.path());
    mcp.code("plan");
    std::thread::sleep(Duration::from_millis(500));
    drop(mcp.stdin.take());
    let started = Instant::now();
    while mcp.child.try_wait().unwrap().is_none() {
        assert!(started.elapsed() < Duration::from_secs(12), "still running");
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_missing_ceiling_is_named_on_stderr() {
    let server = model_server(vec![text_reply("ok")], NO_DELAY).await;
    let (home, project) = setup(&server, "");
    let mut child = command(home.path(), project.path())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    assert!(!child.wait().unwrap().success());
    let (mut out, mut err) = (String::new(), String::new());
    child.stdout.take().unwrap().read_to_string(&mut out).unwrap();
    child.stderr.take().unwrap().read_to_string(&mut err).unwrap();
    assert!(err.contains("max_access_level"), "{err}");
    assert_eq!(out, "");
}
