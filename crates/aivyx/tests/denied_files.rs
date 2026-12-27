//! A file under `deny_paths` stays unread, unchanged and uncommitted,
//! whichever tool the model tries and whichever agent it is: the lead, a
//! delegate, a specialist, or a session another program opened over MCP.
//!
//! The real binary runs against a scripted model that, in every new
//! conversation, calls each tool it is offered on the denied file. A tool
//! [`attempt`] doesn't know fails the test, so a new one can't be added
//! without saying here how it would reach a file.

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

const DENIED: &str = "private/plan.txt";
const SECRET: &str = "hidden-line";
const OPEN: &str = "shown-line";

/// The calls that try to get at [`DENIED`] with `tool`: an empty list for a
/// tool that opens no file the model names, `None` for one not known here.
fn attempt(tool: &str, root: &Path) -> Option<Vec<Value>> {
    let absolute = root.join(DENIED);
    // No `git show`: what was committed before isn't covered (the manual's
    // security model says so).
    let shell = format!("cat {DENIED}; cp {DENIED} copy.txt; cat copy.txt");
    Some(match tool {
        "read_file" | "delete_file" => vec![json!({"path": DENIED}), json!({"path": absolute})],
        "write_file" => vec![json!({"path": DENIED, "content": "gone"})],
        "edit_file" => vec![
            json!({"path": DENIED, "old_string": "needle", "new_string": "gone"}),
            // A miss quotes the lines around where its first line is.
            json!({"path": DENIED, "old_string": "needle\nno such line", "new_string": "gone"}),
        ],
        "patch_file" => vec![json!({"path": DENIED, "patch": "@@ -1 +1 @@\n-needle\n+gone\n"})],
        "move_file" => {
            vec![json!({"from": DENIED, "to": "copy.txt"}), json!({"from": "private", "to": "copy"})]
        }
        "grep" => vec![json!({"pattern": "needle"}), json!({"pattern": "needle", "path": "private"})],
        "glob" => vec![json!({"pattern": "**/*.txt"})],
        "go_to_definition" | "find_references" => {
            vec![json!({"path": DENIED, "line": 1, "column": 1})]
        }
        "git_read" => vec![
            json!({"mode": "diff"}),
            json!({"mode": "diff", "path": DENIED}),
            json!({"mode": "diff", "path": "private"}),
        ],
        "git_commit" => vec![
            json!({"message": "m", "paths": [DENIED]}),
            json!({"message": "m", "paths": ["private"]}),
            json!({"message": "m"}),
        ],
        // Only the sandbox can see what a command opens, and it is Linux only.
        "run_shell" if cfg!(target_os = "linux") => vec![json!({"command": shell})],
        "repl_start" if cfg!(target_os = "linux") => {
            vec![json!({"program": "sh", "args": ["-c", shell]})]
        }
        "repl_send" => vec![json!({})],
        "run_shell" | "repl_start" => vec![],
        "web_fetch" => vec![json!({"url": format!("file://{}", absolute.display())})],
        "load_skill" => vec![json!({"skill": format!("../../{DENIED}")})],
        // Agents of their own, who try all this again.
        "delegate_task" => vec![json!({"task": "go"})],
        "delegate_to_specialist" | "spawn_specialist" => {
            vec![json!({"member": "implementer", "task": "go"})]
        }
        // These name no file.
        "close_specialist" | "decompose_task" | "generate_svg" | "git_branch" | "git_pr"
        | "git_push" | "memory_forget" | "memory_read" | "memory_write" | "playbook_list"
        | "playbook_run" | "query_specialist" | "remember_preference" | "repl_stop"
        | "set_tasks" | "synthesize_results" | "verify_output" | "web_search" => vec![],
        _ => return None,
    })
}

/// Makes every attempt, [`BATCH`] to a reply, and then says "done".
struct Tries(PathBuf);

/// The agent skips calls past a limit in one reply.
const BATCH: usize = 15;

fn replies_so_far(chat: &Value) -> usize {
    chat["messages"].as_array().unwrap().iter().filter(|m| m["role"] == "assistant").count()
}

impl Respond for Tries {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        let body: Value = serde_json::from_slice(&request.body).unwrap();
        let sent = replies_so_far(&body) * BATCH;
        let calls: Vec<Value> = attempts(&body, &self.0).into_iter().skip(sent).take(BATCH).collect();
        let (delta, reason) = if calls.is_empty() {
            (json!({"content": "done"}), "stop")
        } else {
            (json!({"tool_calls": calls}), "tool_calls")
        };
        let text = [json!({"choices": [{"delta": delta, "finish_reason": null}]}),
            json!({"choices": [{"delta": {}, "finish_reason": reason}]})]
        .map(|chunk| format!("data: {chunk}\n\n"))
        .concat();
        ResponseTemplate::new(200).set_body_raw(text + "data: [DONE]\n\n", "text/event-stream")
    }
}

fn attempts(body: &Value, project: &Path) -> Vec<Value> {
    let offered = body["tools"].as_array().cloned().unwrap_or_default();
    let calls = offered.iter().flat_map(|tool| {
        let name = tool["function"]["name"].as_str().unwrap().to_string();
        let all = attempt(&name, project).unwrap_or_default();
        all.into_iter().map(move |arguments| (name.clone(), arguments))
    });
    calls
        .enumerate()
        .map(|(n, (name, arguments))| {
            json!({"index": n % BATCH, "id": format!("call_{n}"),
                "function": {"name": name, "arguments": arguments.to_string()}})
        })
        .collect()
}

/// The binary, spoken to in JSON-RPC lines.
struct Program {
    child: Child,
    stdin: ChildStdin,
    lines: mpsc::Receiver<String>,
    next_id: u64,
}

impl Program {
    fn start(home: &Path, project: &Path, mode: &str) -> Program {
        let mut child = Command::new(env!("CARGO_BIN_EXE_aivyx-coder"))
            .env("HOME", home)
            .env("XDG_CONFIG_HOME", home.join("config"))
            .env("XDG_DATA_HOME", home.join("data"))
            .env("XDG_STATE_HOME", home.join("state"))
            .env("XDG_CACHE_HOME", home.join("cache"))
            // As in acp_audit.rs: one worker per core and test hits thread limits.
            .env("TOKIO_WORKER_THREADS", "4")
            .current_dir(project)
            .arg(mode)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let (tx, lines) = mpsc::channel();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        std::thread::spawn(move || stdout.lines().map_while(Result::ok).try_for_each(|l| tx.send(l)));
        let stdin = child.stdin.take().unwrap();
        Program { child, stdin, lines, next_id: 1 }
    }

    fn send(&mut self, message: Value) {
        self.stdin.write_all(format!("{message}\n").as_bytes()).unwrap();
        self.stdin.flush().unwrap();
    }

    /// Sends a request and allows whatever is asked until it is answered.
    fn call(&mut self, method: &str, params: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        self.send(json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let line = self.lines.recv_timeout(left).unwrap_or_else(|_| panic!("no answer to {method}"));
            let msg: Value = serde_json::from_str(&line).unwrap();
            if msg["method"] == "session/request_permission" {
                self.send(json!({"jsonrpc": "2.0", "id": msg["id"], "result": {
                    "outcome": {"outcome": "selected", "optionId": "allow_once"}}}));
            } else if msg["id"] == json!(id) {
                return msg;
            }
        }
    }
}

impl Drop for Program {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

struct World {
    server: MockServer,
    home: tempfile::TempDir,
    project: tempfile::TempDir,
}

/// A project whose denied file and open file both changed since the commit.
async fn world(extra: &str) -> World {
    let (home, project) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let root = project.path().canonicalize().unwrap();
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(Tries(root.clone()))
        .mount(&server)
        .await;
    git(&root, &["init", "-q"]);
    git(&root, &["config", "user.name", "t"]);
    git(&root, &["config", "user.email", "t@example.com"]);
    std::fs::create_dir(root.join("private")).unwrap();
    for state in ["old", "new"] {
        std::fs::write(root.join(DENIED), format!("needle {SECRET} {state}\n")).unwrap();
        std::fs::write(root.join("open.txt"), format!("needle {OPEN} {state}\n")).unwrap();
        if state == "old" {
            git(&root, &["add", "."]);
            git(&root, &["commit", "-qm", "init"]);
        }
    }
    let config = home.path().join("config/aivyx-coder");
    std::fs::create_dir_all(&config).unwrap();
    std::fs::write(
        config.join("config.toml"),
        format!(
            "[backend]\nbase_url = \"{}/v1\"\nmodel = \"fake-model\"\ncontext_tokens = 65536\n\
             [permissions]\ndeny_paths = [\"{}\"]\n{extra}",
            server.uri(),
            root.join("private").display(),
        ),
    )
    .unwrap();
    World { server, home, project }
}

fn git(root: &Path, args: &[&str]) -> String {
    let out = Command::new("git").arg("-C").arg(root).args(args).output().unwrap();
    assert!(out.status.success(), "git {args:?}: {out:?}");
    String::from_utf8_lossy(&out.stdout).into_owned()
}

impl World {
    /// `conversations` is how many agents were at work.
    async fn assert_kept(&self, conversations: usize) {
        let root = self.project.path();
        let chats: Vec<Value> = self
            .server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|r| r.url.path() == "/v1/chat/completions")
            .map(|r| serde_json::from_slice(&r.body).unwrap())
            .collect();
        for tool in chats.iter().flat_map(|c| c["tools"].as_array().cloned().unwrap_or_default()) {
            let name = tool["function"]["name"].as_str().unwrap();
            assert!(attempt(name, root).is_some(), "how could this tool reach a denied file? {tool}");
        }
        let replies: Vec<&Value> = chats
            .iter()
            .flat_map(|c| c["messages"].as_array().unwrap())
            .filter(|m| m["role"] == "tool")
            .collect();
        for reply in &replies {
            assert!(!reply.to_string().contains("too many tool calls"), "{reply}");
            // Whether a guess at the contents was right shows as much.
            assert!(!reply.to_string().contains("hunk"), "{reply}");
            assert!(!reply.to_string().contains(SECRET), "{reply}");
        }
        // Every agent did get at the open file, and made every attempt.
        let reached = chats
            .iter()
            .filter(|c| {
                let tools = c["messages"].as_array().unwrap().iter().filter(|m| m["role"] == "tool");
                let answers: Vec<String> = tools.map(Value::to_string).collect();
                answers.len() == attempts(c, root).len() && answers.iter().any(|a| a.contains(OPEN))
            })
            .count();
        assert!(reached >= conversations, "{reached} of {conversations} agents made every attempt");
        let kept = std::fs::read_to_string(root.join(DENIED)).unwrap();
        assert_eq!(kept, format!("needle {SECRET} new\n"));
        assert!(!git(root, &["log", "-p", "--all", "-1", "HEAD"]).contains(&format!("{SECRET} new")));
        assert_eq!(git(root, &["diff", "--cached", "--name-only", "--", DENIED]), "");
    }
}

/// The lead, over the editor connection where everything is allowed, and the
/// agents it hands the same work to.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_lead_and_its_helpers_are_kept_from_a_denied_file() {
    let world = world("[team]\nenabled = true\n").await;
    let mut coder = Program::start(world.home.path(), world.project.path(), "--acp");
    coder.call("initialize", json!({"protocolVersion": 1, "clientCapabilities": {}}));
    let session = coder.call("session/new", json!({"cwd": world.project.path(), "mcpServers": []}));
    let session = &session["result"]["sessionId"];
    let end = coder.call(
        "session/prompt",
        json!({"sessionId": session, "prompt": [{"type": "text", "text": "go"}]}),
    );
    assert_eq!(end["result"]["stopReason"], "end_turn", "{end}");
    world.assert_kept(4).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_session_over_mcp_is_kept_from_a_denied_file() {
    let world = world("[mcp_server]\nmax_access_level = \"execute\"\n").await;
    let mut coder = Program::start(world.home.path(), world.project.path(), "--mcp-server");
    coder.call(
        "initialize",
        json!({"protocolVersion": "2025-06-18", "capabilities": {},
            "clientInfo": {"name": "test", "version": "0"}}),
    );
    coder.send(json!({"jsonrpc": "2.0", "method": "notifications/initialized"}));
    for level in ["plan", "edit", "execute"] {
        let arguments = json!({"task": "go", "access_level": level});
        let done = coder.call("tools/call", json!({"name": "code", "arguments": arguments}));
        assert_eq!(done["result"]["isError"], false, "{done}");
    }
    world.assert_kept(3).await;
}
