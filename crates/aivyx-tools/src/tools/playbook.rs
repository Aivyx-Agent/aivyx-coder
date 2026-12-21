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

fn neutralise_line(line: &str) -> String {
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

#[cfg(test)]
mod tests {
    use super::*;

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
