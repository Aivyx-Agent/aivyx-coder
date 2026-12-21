//! `/playbook`: list the operator's playbooks, run one (`/playbook run
//! NAME k=v…`, one approval for the plan, every step through the normal
//! dispatch), or freeze this session's last tool calls into a draft
//! (`/playbook freeze N [NAME]`). The parsing, the call selection and the
//! draft are pure and shared with `aivyx-coder playbook freeze`.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use aivyx_playbooks::RecordedCall;
use aivyx_types::{ContentBlock, Message, Role, ToolCallSource, ToolOutput};

/// What the session needs for `/playbook`: the library to list, and where
/// a frozen draft is saved (`save_draft(name, toml)` → its path; never over
/// an existing file).
#[derive(Clone)]
pub struct PlaybookAccess {
    pub source: Arc<dyn aivyx_tools::PlaybookSource>,
    #[allow(clippy::type_complexity)]
    pub save_draft: Arc<dyn Fn(&str, &str) -> Result<PathBuf, String> + Send + Sync>,
}

/// How a `/playbook run` (or `aivyx-coder playbook run`) ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlaybookRunResult {
    /// The run's report, or why it didn't start: already scrubbed, and
    /// never a raw parse error (the executor keeps those out).
    pub text: String,
    pub succeeded: bool,
}

pub const USAGE: &str =
    "Usage: /playbook, /playbook run NAME [param=value ...], /playbook freeze N [NAME]";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlaybookCommand {
    List,
    Run { name: String, params: BTreeMap<String, String> },
    /// Draft from the last `n` tool calls; `name` defaults to a dated one.
    Freeze { n: usize, name: Option<String> },
    Usage,
}

/// `Some` when `user_input` is a `/playbook` command.
pub fn parse(user_input: &str) -> Option<PlaybookCommand> {
    let rest = crate::commands::parse_slash_command(user_input, "/playbook")?;
    let words: Vec<&str> = rest.split_whitespace().collect();
    Some(match words.as_slice() {
        [] => PlaybookCommand::List,
        ["run", name, pairs @ ..] => match params(pairs) {
            Ok(params) => PlaybookCommand::Run { name: name.to_string(), params },
            Err(_) => PlaybookCommand::Usage,
        },
        ["freeze", n, name @ ..] if name.len() <= 1 => match n.parse::<usize>() {
            Ok(n) if n > 0 => PlaybookCommand::Freeze { n, name: name.first().map(|s| s.to_string()) },
            _ => PlaybookCommand::Usage,
        },
        _ => PlaybookCommand::Usage,
    })
}

/// `key=value` words as params (a value may hold `=`; a key may not be
/// empty or given twice). `Err` names the offending word, neutralised.
pub fn params<S: AsRef<str>>(pairs: &[S]) -> Result<BTreeMap<String, String>, String> {
    let mut out = BTreeMap::new();
    for pair in pairs {
        let pair = pair.as_ref();
        let Some((k, v)) = pair.split_once('=').filter(|(k, _)| !k.is_empty()) else {
            return Err(format!(
                "`{}` is not a param: write <param>=<value>",
                aivyx_tools::neutralise_line(pair)
            ));
        };
        if out.insert(k.to_string(), v.to_string()).is_some() {
            return Err(format!("param `{}` is given twice", aivyx_tools::neutralise_line(k)));
        }
    }
    Ok(out)
}

/// The tool calls in `history` a playbook can be frozen from, oldest
/// first: as the model wrote them (secret handles kept), each one that
/// ran (it has a result, and the result isn't a refusal). Never a
/// playbook's own calls (`playbook_run`/`playbook_list`; a run's steps
/// never reach the history), nor a call the agent made itself (the
/// enforced verification command).
pub fn recorded_calls(history: &[Message]) -> Vec<RecordedCall> {
    let mut results: BTreeMap<&str, bool> = BTreeMap::new();
    for m in history.iter().filter(|m| m.role == Role::Tool) {
        for block in &m.content {
            if let ContentBlock::ToolResult(r) = block {
                results.insert(r.call_id.0.as_str(), !matches!(r.output, ToolOutput::Denied(_)));
            }
        }
    }
    history
        .iter()
        .filter(|m| m.role == Role::Assistant)
        .flat_map(|m| m.content.iter())
        .filter_map(|block| match block {
            ContentBlock::ToolCall(c) => Some(c),
            _ => None,
        })
        .filter(|c| c.source != ToolCallSource::AutoVerification)
        .filter(|c| !aivyx_tools::is_playbook_tool(&c.name))
        .filter(|c| results.get(c.id.0.as_str()).copied().unwrap_or(false))
        .map(|c| RecordedCall { tool: c.name.clone(), input: c.arguments.clone() })
        .collect()
}

/// Which recorded calls to freeze: the last `n`, or `from..=to` (numbered
/// from 1, oldest first).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FreezeRange {
    Last(usize),
    Span { from: usize, to: usize },
}

/// The 0-based, end-exclusive slice `range` picks from `len` calls, or why
/// it can't.
pub fn select(len: usize, range: FreezeRange) -> Result<std::ops::Range<usize>, String> {
    let s = |n: usize| if n == 1 { "" } else { "s" };
    if len == 0 {
        return Err("no tool calls to freeze: the session has none that ran".into());
    }
    match range {
        FreezeRange::Last(0) => Err("freeze at least 1 call".into()),
        FreezeRange::Last(n) if n > len => {
            Err(format!("the session has only {len} tool call{} that ran", s(len)))
        }
        FreezeRange::Last(n) => Ok(len - n..len),
        FreezeRange::Span { from, to } if from == 0 || from > to => {
            Err(format!("calls {from} to {to}: calls are numbered from 1, and from <= to"))
        }
        FreezeRange::Span { to, .. } if to > len => {
            Err(format!("the session has only {len} tool call{} that ran", s(len)))
        }
        FreezeRange::Span { from, to } => Ok(from - 1..to),
    }
}

/// A draft playbook `name` from `range` of `calls` (`aivyx_playbooks::
/// freeze`: every check `TODO`, never unattended). Every input is run
/// through `scrubber` first, so a secret value the model typed literally
/// becomes its `{{secret:NAME}}` handle and never reaches the draft.
pub fn freeze_draft(
    calls: &[RecordedCall],
    range: FreezeRange,
    name: &str,
    scrubber: &aivyx_secrets::Scrubber,
) -> Result<String, String> {
    if !aivyx_playbooks::is_slug(name) {
        return Err(format!(
            "{} is not a valid playbook name (a-z, 0-9, '.', '_', '-')",
            aivyx_tools::neutralise_line(name)
        ));
    }
    let picked = select(calls.len(), range)?;
    let description = format!("Frozen from tool calls {}-{} of a session", picked.start + 1, picked.end);
    let recorded: Vec<RecordedCall> = calls[picked]
        .iter()
        .map(|c| {
            let mut input = c.input.clone();
            scrubber.scrub_value(&mut input);
            RecordedCall { tool: c.tool.clone(), input }
        })
        .collect();
    let toml = aivyx_playbooks::freeze(name, &description, &recorded);
    if toml.len() > aivyx_playbooks::MAX_FILE_BYTES {
        return Err("the draft would be larger than 64 KB: freeze fewer calls".into());
    }
    Ok(toml)
}

/// The scrubber over every secret value, for a freeze. Fails closed: with
/// no store, or one that can't be read, a typed secret could reach the
/// draft unseen.
pub async fn freeze_scrubber(
    store: Option<&Arc<dyn aivyx_secrets::SecretStore>>,
) -> Result<aivyx_secrets::Scrubber, String> {
    const CANT: &str = "the secret store could not be read, so nothing was frozen \
         (a secret typed into a call could otherwise reach the draft)";
    let Some(store) = store else {
        return Err(CANT.into());
    };
    aivyx_fieldnotes::scrubber_from(store.as_ref()).await.map_err(|_| CANT.to_string())
}

/// What to say after a draft is saved at `path`, and what to do next.
pub fn saved_notice(path: &std::path::Path, name: &str) -> String {
    format!(
        "Draft saved to {}.\nEvery step's check is \"TODO\": replace each with a real check \
         (or \"none\"), turn fixed values into [[param]]s, then run \
         `aivyx-coder playbook check {}`.",
        aivyx_tools::neutralise_line(&path.display().to_string()),
        aivyx_tools::neutralise_line(name)
    )
}

/// The `/playbook` listing: name, `(unattended)`, the description's first
/// line, and "ready" or a problem count (the problems themselves are for
/// `aivyx-coder playbook check`).
pub fn render_list(entries: &[aivyx_tools::PlaybookSummary]) -> String {
    if entries.is_empty() {
        return "No playbooks yet: write one as NAME.toml in ~/.config/aivyx-coder/playbooks, \
                or freeze this session's calls with /playbook freeze N."
            .to_string();
    }
    let mut out = String::from("Playbooks (/playbook run NAME to run one):");
    for e in entries {
        out.push_str(&format!("\n{}", aivyx_tools::neutralise_line(&e.name)));
        if e.unattended {
            out.push_str("  (unattended)");
        }
        if let Some(first) = e.description.lines().next().filter(|l| !l.trim().is_empty()) {
            out.push_str(&format!("  {}", aivyx_tools::neutralise_line(first.trim())));
        }
        if e.problems == 0 {
            out.push_str("  ready");
        } else {
            out.push_str(&format!(
                "  {} problem{} (aivyx-coder playbook check {})",
                e.problems,
                if e.problems == 1 { "" } else { "s" },
                aivyx_tools::neutralise_line(&e.name)
            ));
        }
    }
    out
}

/// A draft name for `/playbook freeze N` without one: `frozen-YYYYMMDD-HHMMSS`.
pub fn default_draft_name(now: chrono::DateTime<chrono::Local>) -> String {
    format!("frozen-{}", now.format("%Y%m%d-%H%M%S"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use aivyx_types::{ToolCall, ToolCallId, ToolResult};
    use serde_json::json;

    fn call(id: &str, name: &str, args: serde_json::Value, source: ToolCallSource) -> Message {
        Message {
            role: Role::Assistant,
            content: vec![ContentBlock::ToolCall(ToolCall {
                id: ToolCallId(id.into()),
                name: name.into(),
                arguments: args,
                source,
            })],
            tool_call_id: None,
        }
    }

    fn result(id: &str, output: ToolOutput) -> Message {
        Message {
            role: Role::Tool,
            content: vec![ContentBlock::ToolResult(ToolResult { call_id: ToolCallId(id.into()), output })],
            tool_call_id: Some(ToolCallId(id.into())),
        }
    }

    /// A session as the history holds it: a write, a refused command, a
    /// playbook run, the enforced verification, a command with a handle
    /// and one with a typed secret value, and a call with no result yet.
    pub(crate) fn session_history() -> Vec<Message> {
        use ToolCallSource::*;
        vec![
            Message::text(Role::User, "deploy it"),
            call("1", "write_file", json!({"path": "deploy.sh", "content": "echo hi"}), Native),
            result("1", ToolOutput::Ok("wrote".into())),
            call("2", "run_shell", json!({"command": "rm -rf /"}), Native),
            result("2", ToolOutput::Denied("denied".into())),
            call("3", "playbook_run", json!({"name": "x", "params": {}}), Native),
            result("3", ToolOutput::Ok("Playbook x succeeded".into())),
            call("4", "run_command", json!({"command": "test"}), AutoVerification),
            result("4", ToolOutput::Ok("ok".into())),
            call("5", "run_shell", json!({"command": "curl -u admin:{{secret:pw}} http://nas"}), Native),
            result("5", ToolOutput::Error("exit status: 7".into())),
            call("6", "run_shell", json!({"command": "login --password hunter2-value"}), TextFallback),
            result("6", ToolOutput::Ok("ok".into())),
            call("7", "playbook_list", json!({}), Native),
            result("7", ToolOutput::Ok("none".into())),
            call("8", "read_file", json!({"path": "x"}), Native),
        ]
    }

    #[test]
    fn parses_list_run_and_freeze() {
        assert_eq!(parse("/playbook"), Some(PlaybookCommand::List));
        assert_eq!(
            parse("/playbook run deploy host=nas01 note=a=b empty="),
            Some(PlaybookCommand::Run {
                name: "deploy".into(),
                params: BTreeMap::from([
                    ("empty".into(), "".into()),
                    ("host".into(), "nas01".into()),
                    ("note".into(), "a=b".into()),
                ]),
            })
        );
        assert_eq!(parse("/playbook freeze 3"), Some(PlaybookCommand::Freeze { n: 3, name: None }));
        assert_eq!(
            parse("/playbook freeze 2 probe"),
            Some(PlaybookCommand::Freeze { n: 2, name: Some("probe".into()) })
        );
        for bad in [
            "/playbook run",
            "/playbook run x host",
            "/playbook run x =v",
            "/playbook run x a=1 a=2",
            "/playbook freeze",
            "/playbook freeze 0",
            "/playbook freeze x",
            "/playbook freeze 2 a b",
            "/playbook frob",
        ] {
            assert_eq!(parse(bad), Some(PlaybookCommand::Usage), "{bad}");
        }
        assert_eq!(parse("/playbooks"), None);
        assert_eq!(parse("run /playbook"), None);
    }

    #[test]
    fn recorded_calls_are_the_ones_that_ran_as_written_never_a_playbooks() {
        let calls = recorded_calls(&session_history());
        let tools: Vec<&str> = calls.iter().map(|c| c.tool.as_str()).collect();
        assert_eq!(tools, ["write_file", "run_shell", "run_shell"]);
        assert_eq!(calls[1].input, json!({"command": "curl -u admin:{{secret:pw}} http://nas"}));
    }

    fn scrubber() -> aivyx_secrets::Scrubber {
        aivyx_secrets::Scrubber::new(&[("pw", "hunter2-value")])
    }

    #[test]
    fn a_draft_keeps_handles_scrubs_typed_values_and_needs_checks() {
        let calls = recorded_calls(&session_history());
        let toml = freeze_draft(&calls, FreezeRange::Last(3), "deploy", &scrubber()).unwrap();
        assert!(!toml.contains("hunter2-value"), "{toml}");
        assert!(toml.contains("login --password {{secret:pw}}"), "{toml}");
        assert!(toml.contains("curl -u admin:{{secret:pw}} http://nas"), "{toml}");
        let pb = aivyx_playbooks::Playbook::from_toml(&toml, "deploy").unwrap();
        assert!(!pb.unattended);
        assert_eq!(pb.steps.len(), 3);
        assert!(pb.steps.iter().all(|s| s.check
            == aivyx_playbooks::Check::Word(aivyx_playbooks::CheckWord::Todo)));
        assert_eq!(pb.description, "Frozen from tool calls 1-3 of a session");
        // The draft can't run until each check is replaced.
        let problems = pb.validate(&|_| true, &|_| true);
        assert_eq!(problems.len(), 3, "{problems:?}");
    }

    #[test]
    fn select_picks_last_or_span_and_names_the_limits() {
        assert_eq!(select(5, FreezeRange::Last(2)), Ok(3..5));
        assert_eq!(select(5, FreezeRange::Span { from: 2, to: 4 }), Ok(1..4));
        assert!(select(0, FreezeRange::Last(1)).is_err());
        assert!(select(5, FreezeRange::Last(0)).is_err());
        assert!(select(2, FreezeRange::Last(3)).unwrap_err().contains("only 2"));
        assert!(select(5, FreezeRange::Span { from: 0, to: 1 }).is_err());
        assert!(select(5, FreezeRange::Span { from: 3, to: 2 }).is_err());
        assert!(select(5, FreezeRange::Span { from: 1, to: 6 }).is_err());
    }

    #[test]
    fn a_bad_draft_name_is_refused_and_neutralised() {
        let calls = recorded_calls(&session_history());
        let err = freeze_draft(&calls, FreezeRange::Last(1), "../x\u{1b}[2J", &scrubber()).unwrap_err();
        assert!(!err.contains('\u{1b}'), "{err:?}");
    }

    #[tokio::test]
    async fn freezing_fails_closed_without_a_readable_secret_store() {
        assert!(freeze_scrubber(None).await.is_err());
        let store: Arc<dyn aivyx_secrets::SecretStore> = Arc::new(Unreadable);
        assert!(freeze_scrubber(Some(&store)).await.is_err());
        use aivyx_secrets::{Binding, MemoryStore, SecretStore, SecretValue};
        let memory = MemoryStore::default();
        memory
            .set("pw", SecretValue::new("hunter2-value".into()).unwrap(), Binding {
                tools: vec!["run_shell".into()],
                ..Binding::default()
            })
            .await
            .unwrap();
        let store: Arc<dyn aivyx_secrets::SecretStore> = Arc::new(memory);
        let s = freeze_scrubber(Some(&store)).await.unwrap();
        assert_eq!(s.scrub_str("x hunter2-value"), "x {{secret:pw}}");
    }

    struct Unreadable;

    #[async_trait::async_trait]
    impl aivyx_secrets::SecretStore for Unreadable {
        async fn list(&self) -> Result<Vec<aivyx_secrets::SecretInfo>, aivyx_secrets::StoreError> {
            Err(aivyx_secrets::StoreError::Backend("locked".into()))
        }
        async fn get(
            &self,
            _name: &str,
        ) -> Result<Option<(aivyx_secrets::SecretInfo, aivyx_secrets::SecretValue)>, aivyx_secrets::StoreError>
        {
            Err(aivyx_secrets::StoreError::Backend("locked".into()))
        }
        async fn set(
            &self,
            _name: &str,
            _value: aivyx_secrets::SecretValue,
            _binding: aivyx_secrets::Binding,
        ) -> Result<(), aivyx_secrets::StoreError> {
            Err(aivyx_secrets::StoreError::Backend("locked".into()))
        }
        async fn bind(&self, _name: &str, _binding: aivyx_secrets::Binding) -> Result<(), aivyx_secrets::StoreError> {
            Err(aivyx_secrets::StoreError::Backend("locked".into()))
        }
        async fn remove(&self, _name: &str) -> Result<bool, aivyx_secrets::StoreError> {
            Err(aivyx_secrets::StoreError::Backend("locked".into()))
        }
        async fn touch(&self, _name: &str) -> Result<(), aivyx_secrets::StoreError> {
            Ok(())
        }
    }

    #[test]
    fn the_listing_neutralises_and_counts_problems() {
        let list = render_list(&[
            aivyx_tools::PlaybookSummary {
                name: "deploy".into(),
                description: "Deploy\u{1b}[2J it\nsecond line".into(),
                unattended: true,
                problems: 0,
            },
            aivyx_tools::PlaybookSummary {
                name: "draft".into(),
                description: String::new(),
                unattended: false,
                problems: 2,
            },
        ]);
        assert!(!list.contains('\u{1b}'), "{list:?}");
        assert!(list.contains("deploy  (unattended)  Deploy"), "{list}");
        assert!(!list.contains("second line"), "{list}");
        assert!(list.contains("draft  2 problems (aivyx-coder playbook check draft)"), "{list}");
        assert!(render_list(&[]).starts_with("No playbooks yet"));
    }

    #[test]
    fn a_default_draft_name_is_a_slug() {
        assert!(aivyx_playbooks::is_slug(&default_draft_name(chrono::Local::now())));
    }
}
