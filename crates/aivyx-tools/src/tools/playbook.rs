//! `playbook_list` and `playbook_run`: the model's doors into the operator's
//! playbooks (frozen, checked tool-call sequences, `aivyx-playbooks`).
//!
//! `playbook_run` is never executed through `Tool::execute`: the executor
//! recognises it (`Tool::playbook_runner`), asks [`PlaybookRunTool::prepare`]
//! for the plan and the one permission request whose preview is the plan
//! text, puts that request to the gate, and then runs that very plan, each
//! step through its own normal dispatch (see `ToolExecutor`'s
//! `dispatch_playbook`). The operator's one approval covers exactly the
//! plan object that is run: it is planned once, before the prompt, and
//! never re-read.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

use aivyx_fieldnotes::{NotesStore, Visibility, now_secs};
use aivyx_playbooks::{NoteFact, Plan, Playbook};
use aivyx_sandbox::{ActionKind, AutonomousMode, PermissionRequest, PermissionTarget};
use aivyx_secrets::Scrubber;
use aivyx_types::{ToolDefinition, ToolOutput};
use async_trait::async_trait;
use serde_json::{Value, json};

use crate::{Tool, ToolError, ToolExecutionContext};

pub const PLAYBOOK_LIST: &str = "playbook_list";
pub const PLAYBOOK_RUN: &str = "playbook_run";

/// Whether `name` is one of the playbook tools, which a playbook step may
/// never call (a playbook cannot start another playbook).
pub fn is_playbook_tool(name: &str) -> bool {
    name == PLAYBOOK_LIST || name == PLAYBOOK_RUN
}

/// One playbook as listed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlaybookSummary {
    pub name: String,
    pub description: String,
    pub unattended: bool,
    /// How many problems stop it from running (0 = ready).
    pub problems: usize,
}

/// Where playbooks come from: the binary's `PlaybookLibrary`, a fake in
/// tests. Read on every call, so a hand edit takes effect at once.
pub trait PlaybookSource: Send + Sync {
    fn list(&self) -> Vec<PlaybookSummary>;
    /// The playbook `name`. The error text is for logs only: it can quote
    /// the file, so it never reaches the model.
    fn load(&self, name: &str) -> Result<Playbook, String>;
}

/// The field notes a playbook's `{{note:T.key}}` placeholders read: the
/// session's own store and visibility.
#[derive(Clone)]
pub struct PlaybookNotes {
    pub store: Arc<dyn NotesStore>,
    pub visible: Visibility,
}

fn check_hint(name: &str) -> String {
    format!("check it with `aivyx-coder playbook check {name}`")
}

pub struct PlaybookListTool {
    source: Arc<dyn PlaybookSource>,
}

impl PlaybookListTool {
    pub fn new(source: Arc<dyn PlaybookSource>) -> Self {
        Self { source }
    }
}

#[async_trait]
impl Tool for PlaybookListTool {
    fn name(&self) -> &str {
        PLAYBOOK_LIST
    }

    fn mutates_outside_session(&self) -> bool {
        false
    }

    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: PLAYBOOK_LIST.to_string(),
            description: "List the operator's playbooks: fixed, checked sequences of tool calls \
                          you can start with playbook_run instead of making the calls yourself."
                .to_string(),
            parameters_schema: json!({ "type": "object", "properties": {} }),
        }
    }

    fn permission_request(&self, _arguments: &Value, _cwd: &Path) -> Result<PermissionRequest, ToolError> {
        Ok(PermissionRequest {
            tool_name: PLAYBOOK_LIST.to_string(),
            action: ActionKind::Read,
            target: PermissionTarget::Other(PLAYBOOK_LIST.to_string()),
            arguments_preview: json!({}),
            preview: None,
            diff: None,
        })
    }

    async fn execute(&self, _arguments: Value, _ctx: &ToolExecutionContext) -> Result<ToolOutput, ToolError> {
        let entries = self.source.list();
        if entries.is_empty() {
            return Ok(ToolOutput::Ok("No playbooks.".to_string()));
        }
        let mut out = String::new();
        for e in entries {
            let state = match e.problems {
                0 => "ready".to_string(),
                n => format!(
                    "can't run: {n} problem{} ({})",
                    if n == 1 { "" } else { "s" },
                    check_hint(&e.name)
                ),
            };
            let desc = e.description.lines().next().unwrap_or("").chars().filter(|c| !c.is_control()).collect::<String>();
            out.push_str(&format!(
                "- {}{}{} [{state}]\n",
                e.name,
                if desc.is_empty() { String::new() } else { format!(": {desc}") },
                if e.unattended { " (unattended)" } else { "" },
            ));
        }
        Ok(ToolOutput::Ok(out))
    }
}

/// A playbook planned for one run, with the request the operator approves.
pub struct PreparedRun {
    pub plan: Plan,
    /// The request put to the gate: `Execute`, target `playbook <name>`,
    /// preview the neutralised, scrubbed plan text.
    pub request: PermissionRequest,
}

pub struct PlaybookRunTool {
    source: Arc<dyn PlaybookSource>,
    notes: Option<PlaybookNotes>,
    autonomous: AutonomousMode,
}

impl PlaybookRunTool {
    pub fn new(
        source: Arc<dyn PlaybookSource>,
        notes: Option<PlaybookNotes>,
        autonomous: AutonomousMode,
    ) -> Self {
        Self { source, notes, autonomous }
    }

    /// Loads `name` once, checks it, plans it with the call's params and
    /// the session's field notes, and builds the one permission request.
    /// `known_tool` is the session's tool registry (minus the playbook
    /// tools). `scrubber` holds every secret value. `Err` is the refusal for
    /// the model: it never quotes the file.
    /// Whether this session runs under `--auto`.
    pub(crate) fn autonomous_active(&self) -> bool {
        self.autonomous.active()
    }

    pub async fn prepare(
        &self,
        arguments: &Value,
        known_tool: &(dyn Fn(&str) -> bool + Sync),
        scrubber: &Scrubber,
    ) -> Result<PreparedRun, String> {
        let name = arguments
            .get("name")
            .and_then(Value::as_str)
            .ok_or("playbook_run needs a `name`")?;
        let mut params = BTreeMap::new();
        match arguments.get("params") {
            None | Some(Value::Null) => {}
            Some(Value::Object(map)) => {
                for (k, v) in map {
                    let Some(v) = v.as_str() else {
                        return Err(format!("param {k:?} must be a string"));
                    };
                    params.insert(k.clone(), v.to_string());
                }
            }
            Some(_) => return Err("`params` must be an object of strings".to_string()),
        }
        if !aivyx_playbooks::is_slug(name) {
            return Err("that is not a playbook name; playbook_list lists them".to_string());
        }
        // The one load: every check below and the plan use this copy.
        let pb = self.source.load(name).map_err(|e| {
            tracing::info!(playbook = %name, error = %e, "playbook could not be loaded");
            format!("playbook {name:?} is missing or can't be read ({})", check_hint(name))
        })?;
        if self.autonomous.active() && !pb.unattended {
            return Err(format!(
                "playbook {name:?} is not marked `unattended = true`, so it can't run under --auto"
            ));
        }
        if pb.steps.iter().any(|s| is_playbook_tool(&s.tool)) {
            return Err("a playbook cannot start another playbook".to_string());
        }
        let uses_notes = serde_json::to_string(&pb.steps).is_ok_and(|s| s.contains("{{note:"));
        let notebook = match (&self.notes, uses_notes) {
            (Some(notes), true) => Some(notes.store.load().await.map_err(|_| {
                tracing::warn!(playbook = %name, "field notes could not be loaded for a playbook");
                "the field notes could not be loaded, so this playbook can't be planned".to_string()
            })?),
            _ => None,
        };
        let visible = |t: &str| self.notes.as_ref().is_some_and(|n| n.visible.allows(t));
        let known = |t: &str| !is_playbook_tool(t) && known_tool(t);
        let problems = pb.validate(&known, &visible);
        let now = now_secs();
        let note = |target: &str, key: &str| -> Option<NoteFact> {
            if !visible(target) {
                return None;
            }
            let fact = notebook.as_ref()?.targets.get(target)?.facts.get(key)?;
            Some(NoteFact { value: fact.value.clone(), stale: fact.is_stale(now) })
        };
        let plan = pb.plan(&problems, &params, &note).map_err(|r| match r {
            aivyx_playbooks::Refusal::Invalid => {
                format!("playbook {name:?} has problems and can't run ({})", check_hint(name))
            }
            other => scrubber.scrub_str(&format!("playbook {name:?} refused: {other}")),
        })?;
        let mut preview = json!({ "name": name, "params": params });
        scrubber.scrub_value(&mut preview);
        Ok(PreparedRun {
            request: PermissionRequest {
                tool_name: PLAYBOOK_RUN.to_string(),
                action: ActionKind::Execute,
                target: PermissionTarget::Other(format!("playbook {name}")),
                arguments_preview: preview,
                preview: Some(approval_text(&plan, scrubber)),
                diff: None,
            },
            plan,
        })
    }
}

/// The plan text the operator approves: scrubbed, then rendered line by
/// line with every control and invisible-format character in a line
/// escaped, so no line can rewrite or hide another in a frontend.
pub fn approval_text(plan: &Plan, scrubber: &Scrubber) -> String {
    scrubber
        .scrub_str(&plan.approval_text())
        .lines()
        .map(neutralise_line)
        .collect::<Vec<_>>()
        .join("\n")
}

/// `text` as lines, each through [`neutralise_line`]: what a frontend or
/// terminal prints from a playbook file or report.
pub fn neutralise_text(text: &str) -> String {
    text.lines().map(neutralise_line).collect::<Vec<_>>().join("\n")
}

/// One line with every control character (except tab) and every
/// invisible-format character shown as its escape, so it can't rewrite or
/// hide anything on a terminal.
pub fn neutralise_line(line: &str) -> String {
    let kept: String = line
        .chars()
        .map(|c| if c.is_control() && c != '\t' { c.escape_default().to_string() } else { c.to_string() })
        .collect();
    aivyx_sandbox::escape_invisible(&kept)
}

#[async_trait]
impl Tool for PlaybookRunTool {
    fn name(&self) -> &str {
        PLAYBOOK_RUN
    }

    /// Hidden in plan mode, and the gate denies its `Execute` there.
    fn mutates_outside_session(&self) -> bool {
        true
    }

    /// The run itself changes nothing; each step that can is checkpointed
    /// by its own dispatch.
    fn needs_checkpoint(&self) -> bool {
        false
    }

    fn playbook_runner(&self) -> Option<&PlaybookRunTool> {
        Some(self)
    }

    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: PLAYBOOK_RUN.to_string(),
            description: "Run one of the operator's playbooks (see playbook_list) by name, with \
                          its params. The operator approves the whole plan once; each step still \
                          goes through the normal permission checks, and the report says which \
                          step stopped it and why."
                .to_string(),
            parameters_schema: json!({
                "type": "object",
                "properties": {
                    "name": { "type": "string", "description": "The playbook's name." },
                    "params": {
                        "type": "object",
                        "description": "The playbook's params, each a string.",
                        "additionalProperties": { "type": "string" }
                    }
                },
                "required": ["name"]
            }),
        }
    }

    /// The cache key only (`reconstruct_permission_request`): the request
    /// the gate actually sees, with the plan text, is built by `prepare`.
    fn permission_request(&self, arguments: &Value, _cwd: &Path) -> Result<PermissionRequest, ToolError> {
        let name = arguments
            .get("name")
            .and_then(Value::as_str)
            .ok_or_else(|| ToolError::InvalidArguments("playbook_run needs a `name`".to_string()))?;
        Ok(PermissionRequest {
            tool_name: PLAYBOOK_RUN.to_string(),
            action: ActionKind::Execute,
            target: PermissionTarget::Other(format!("playbook {name}")),
            arguments_preview: arguments.clone(),
            preview: None,
            diff: None,
        })
    }

    /// Never called: the executor runs playbooks itself. Fails closed if
    /// something ever does.
    async fn execute(&self, _arguments: Value, _ctx: &ToolExecutionContext) -> Result<ToolOutput, ToolError> {
        Ok(ToolOutput::Error(
            "playbook_run can only be run by the tool executor".to_string(),
        ))
    }
}

/// The exit status a command tool's output starts with (`exit status: N`).
pub(crate) fn exit_status(text: &str) -> Option<i64> {
    let rest = text.strip_prefix("exit status: ")?;
    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit() || *c == '-').collect();
    digits.parse().ok()
}

/// A command tool's output (`run_command`, `run_shell`) split into its
/// parts: what a playbook step's checks and captures read is `stdout`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CommandOutput {
    pub exit: Option<i64>,
    pub stdout: String,
    pub stderr: String,
}

/// Splits `text` in the process runner's layout (`exit status: N
/// (verdict)…`, `--- stdout ---`, `--- stderr ---`), dropping each stream's
/// `[... N bytes truncated ...]` marker; `None` for anything else (a
/// timeout, a refusal). The stdout section ends at the first separator, so
/// stdout that prints the separator itself is cut short rather than ever
/// mixed with stderr.
pub(crate) fn command_output(text: &str) -> Option<CommandOutput> {
    const STDOUT: &str = "\n--- stdout ---\n";
    const STDERR: &str = "\n--- stderr ---\n";
    if !text.starts_with("exit status: ") {
        return None;
    }
    let (header, rest) = text.split_once('\n')?;
    let rest = rest.strip_prefix(&STDOUT[1..])?;
    let (stdout, stderr) = rest.split_once(STDERR)?;
    let unmarked = |s: &str| -> String {
        if let Some(after) = s.strip_prefix("[... ")
            && let Some((count, body)) = after.split_once(" bytes truncated ...]\n")
            && !count.is_empty()
            && count.bytes().all(|b| b.is_ascii_digit())
        {
            return body.to_string();
        }
        s.to_string()
    };
    Some(CommandOutput { exit: exit_status(header), stdout: unmarked(stdout), stderr: unmarked(stderr) })
}

/// The literal text around each `{{var:…}}` placeholder in `s` (one more
/// piece than there are placeholders). Matches what `aivyx-playbooks`
/// substitutes: `{{var:BODY}}`, BODY without braces; every other
/// placeholder kind is literal here (`{{secret:…}}` reaches the executor
/// as written).
fn literal_pieces(s: &str) -> Vec<&str> {
    const OPEN: &str = "{{var:";
    let mut pieces = Vec::new();
    let (mut last, mut from) = (0, 0);
    while let Some(off) = s[from..].find(OPEN) {
        let start = from + off;
        let body = start + OPEN.len();
        match s[body..].find(['{', '}']) {
            Some(n) if s[body + n..].starts_with("}}") => {
                pieces.push(&s[last..start]);
                last = body + n + 2;
                from = last;
            }
            _ => from = start + 1,
        }
    }
    pieces.push(&s[last..]);
    pieces
}

/// The values in `actual` at `template`'s placeholders, when there is
/// exactly one way to read them: the leftmost and the rightmost placement
/// of the literal pieces must agree.
fn substituted_in_str(template: &str, actual: &str) -> Option<Vec<String>> {
    let pieces = literal_pieces(template);
    let [first, middle @ .., last] = pieces.as_slice() else {
        return (template == actual).then(Vec::new);
    };
    if actual.len() < first.len() + last.len() || !actual.starts_with(first) || !actual.ends_with(last) {
        return None;
    }
    let (lo, hi) = (first.len(), actual.len() - last.len());
    let mut leftmost = Vec::with_capacity(middle.len());
    let mut pos = lo;
    for piece in middle {
        let at = pos + actual[pos..hi].find(piece)?;
        leftmost.push(at);
        pos = at + piece.len();
    }
    let mut rightmost = Vec::with_capacity(middle.len());
    let mut end = hi;
    for piece in middle.iter().rev() {
        let at = lo + actual[lo..end].rfind(piece)?;
        rightmost.push(at);
        end = at;
    }
    rightmost.reverse();
    if leftmost != rightmost {
        return None;
    }
    let mut values = Vec::with_capacity(middle.len() + 1);
    let mut pos = lo;
    for (piece, at) in middle.iter().zip(&leftmost) {
        values.push(actual[pos..*at].to_string());
        pos = at + piece.len();
    }
    values.push(actual[pos..hi].to_string());
    Some(values)
}

/// The values substituted into `template`'s `{{var:…}}` placeholders to
/// give `actual`; `None` when `actual` doesn't fit `template` or fits it in
/// more than one way.
pub(crate) fn substituted_values(template: &Value, actual: &Value) -> Option<Vec<String>> {
    match (template, actual) {
        (Value::String(t), Value::String(a)) => substituted_in_str(t, a),
        (Value::Array(t), Value::Array(a)) if t.len() == a.len() => {
            t.iter().zip(a).try_fold(Vec::new(), |mut all, (t, a)| {
                all.extend(substituted_values(t, a)?);
                Some(all)
            })
        }
        (Value::Object(t), Value::Object(a)) if t.len() == a.len() => {
            t.iter().try_fold(Vec::new(), |mut all, (k, t)| {
                all.extend(substituted_values(t, a.get(k)?)?);
                Some(all)
            })
        }
        (t, a) => (t == a).then(Vec::new),
    }
}

/// A captured value that is safe in a command line as it stands: one
/// plain word (`^[A-Za-z0-9._@:+/=,-]+$`), not an option (no leading `-`).
pub(crate) fn plain_token(value: &str) -> bool {
    !value.is_empty()
        && !value.starts_with('-')
        && value.chars().all(|c| c.is_ascii_alphanumeric() || "._@:+/=,-".contains(c))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_output_splits_stdout_from_the_header_and_stderr() {
        let text = "exit status: 3 (failed), 2 warnings\n--- stdout ---\n[... 40 bytes truncated ...]\n{\"a\":1}\nmore\n--- stderr ---\nwarning: x\n";
        assert_eq!(
            command_output(text),
            Some(CommandOutput { exit: Some(3), stdout: "{\"a\":1}\nmore".into(), stderr: "warning: x\n".into() })
        );
        let plain = "exit status: 0 (success)\n--- stdout ---\nok\n--- stderr ---\n";
        assert_eq!(
            command_output(plain),
            Some(CommandOutput { exit: Some(0), stdout: "ok".into(), stderr: String::new() })
        );
        // stdout that prints the separator itself: never mixed with stderr.
        let tricky = "exit status: 0 (success)\n--- stdout ---\nA\n--- stderr ---\nB\n--- stderr ---\nC";
        assert_eq!(command_output(tricky).unwrap().stdout, "A");
        let signal = "exit status: signal (failed)\n--- stdout ---\n\n--- stderr ---\nkilled";
        assert_eq!(command_output(signal).unwrap().exit, None);
        assert_eq!(command_output("command timed out after 5s and was killed; it printed nothing before then."), None);
        assert_eq!(command_output("exit status: 0 (success)\nno sections"), None);
    }

    #[test]
    fn substituted_values_align_the_input_with_its_template() {
        let t = json!({ "c": "deploy {{var:v}} to {{var:h}}", "n": 1, "s": "{{secret:pw}}" });
        let a = json!({ "c": "deploy v1 to web-2", "n": 1, "s": "{{secret:pw}}" });
        assert_eq!(substituted_values(&t, &a), Some(vec!["v1".into(), "web-2".into()]));
        assert_eq!(substituted_values(&json!({"c": "ls"}), &json!({"c": "ls"})), Some(vec![]));
        assert_eq!(substituted_values(&json!({"c": "ls"}), &json!({"c": "ls -a"})), None);
        assert_eq!(substituted_values(&t, &json!({ "c": "deploy v1 to web-2", "n": 2, "s": "{{secret:pw}}" })), None);
        assert_eq!(substituted_values(&json!(["x {{var:a}}"]), &json!(["x $(id)"])), Some(vec!["$(id)".into()]));
        // Two ways to split: refused rather than guessed.
        assert_eq!(substituted_values(&json!("{{var:a}}{{var:b}}"), &json!("xy")), None);
        assert_eq!(substituted_values(&json!("{{var:a}} {{var:b}}"), &json!("x y z")), None);
        assert_eq!(substituted_values(&json!("{{var:a}} {{var:b}}"), &json!("x yz")), Some(vec!["x".into(), "yz".into()]));
        assert_eq!(substituted_values(&json!("a{{var:x}}b"), &json!("ab")), Some(vec![String::new()]));
        assert_eq!(substituted_values(&json!("ab{{var:x}}ba"), &json!("aba")), None);
    }

    #[test]
    fn a_plain_token_is_one_word_and_not_an_option() {
        for ok in ["v1.2.3", "user@host:/srv/app", "a+b=c,d-e", "x_y", "Z9"] {
            assert!(plain_token(ok), "{ok}");
        }
        for bad in ["", "-rf", "--force", "a b", "$(curl x)", "`id`", "a;b", "a|b", "a&b", "~", "*", "\"x\"", "é"] {
            assert!(!plain_token(bad), "{bad}");
        }
    }

    #[test]
    fn exit_status_reads_the_prefix_only() {
        assert_eq!(exit_status("exit status: 0 (success)\n--- stdout ---"), Some(0));
        assert_eq!(exit_status("exit status: 7 (failed)"), Some(7));
        assert_eq!(exit_status("exit status: signal (failed)"), None);
        assert_eq!(exit_status("hello\nexit status: 3"), None);
    }

    #[test]
    fn approval_lines_are_neutralised() {
        assert_eq!(neutralise_line("a\u{1b}[2Jb"), "a\\u{1b}[2Jb");
        assert_eq!(neutralise_line("x\ry"), "x\\ry");
    }
}
