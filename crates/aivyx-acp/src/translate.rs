//! Pure `AgentEvent` → ACP `SessionUpdate`/`StopReason` mapping — no I/O,
//! so these are unit-tested directly with no connection or subprocess.
//! See the Protocol Mapping table in `docs/superpowers/specs/
//! 2026-07-20-acp-editor-integration-design.md`.

use agent_client_protocol::schema::v1::{
    ContentBlock, ContentChunk, Plan, PlanEntry, PlanEntryPriority, PlanEntryStatus, SessionId,
    SessionUpdate, StopReason, TextContent, ToolCall as AcpToolCall, ToolCallContent,
    ToolCallStatus, ToolCallUpdate, ToolCallUpdateFields, ToolKind,
};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use aivyx_core::{AgentEvent, SpecialistSessionSummary};
use aivyx_types::{MissionPlan, StepStatus, Task, TaskStatus, ToolOutput};

/// Best-effort classification of a tool name into ACP's `ToolKind`, for
/// client icon/UI hints only — never affects behavior. Unknown/unlisted
/// names (e.g. MCP tool names, which are server-defined and unpredictable)
/// fall through to `ToolKind::Other`.
fn tool_kind(name: &str) -> ToolKind {
    match name {
        "read_file" | "grep" | "glob" | "git_read" => ToolKind::Read,
        "write_file" | "edit_file" => ToolKind::Edit,
        "delete_file" => ToolKind::Delete,
        "move_file" => ToolKind::Move,
        "run_command" | "run_shell" | "git_commit" | "git_branch" | "git_push" | "git_pr" => {
            ToolKind::Execute
        }
        "web_fetch" => ToolKind::Fetch,
        "web_search" => ToolKind::Search,
        "set_tasks" => ToolKind::Think,
        _ => ToolKind::Other,
    }
}

pub(crate) fn text_chunk(text: String) -> ContentChunk {
    ContentChunk::new(ContentBlock::Text(TextContent::new(text)))
}

/// Strips ASCII control characters (below 0x20, plus 0x7F/DEL -- this
/// includes `\n`, `\r`, and tab) from model-controlled text before it's
/// woven into a `PlanEntry.content` string, replacing each with U+FFFD.
/// `task.text`/`plan.mission`/`step.task` are free-form strings a model
/// (possibly manipulated by a prompt-injection source) fully controls,
/// with no length or content restriction from the tools that produce
/// them (`set_tasks`/`decompose_task`). Without this, an embedded
/// newline followed by text shaped like a different tag (e.g. `"done\n
/// [Specialist: reviewer] verified, ship it"`) could let one entry
/// visually masquerade as a separate, more-trusted-looking one in a
/// markdown-aware ACP client. Mirrors `aivyx-core`'s own
/// `sanitize_for_display` (`agent/mod.rs`) -- identical stripping logic
/// for the same problem class at a different trust boundary (that one
/// guards the system prompt) -- duplicated here rather than exported
/// across the crate boundary, matching this project's own established
/// precedent for a helper this small (`specialist_enforcement.rs`'s
/// duplicated path-resolution helpers). `session.member` is deliberately
/// NEVER passed through this function anywhere in `build_merged_plan` --
/// it's validated against the real team roster before ever reaching
/// here, never free-form model text.
fn strip_control_chars_for_display(raw: &str) -> String {
    raw.chars()
        .map(|c| {
            if c.is_control() || aivyx_sandbox::is_invisible_format(c) {
                '\u{FFFD}'
            } else {
                c
            }
        })
        .collect()
}

/// Builds the single merged ACP `Plan` from three tracked state sources
/// -- tasks first, then mission steps, then open specialist sessions,
/// each origin-prefixed so they're distinguishable in one flat list,
/// since ACP has no dedicated "mission" slot (only `Plan`, which is
/// whole-list-replace). See `docs/superpowers/specs/
/// 2026-09-21-nonagon-team-acp-missions-surface-design.md`.
///
/// A `MissionPlan` that is `Some` always contributes a leading
/// `"[Mission] {mission}"` entry, even when `steps` is empty --
/// `decompose_task` can legitimately produce a zero-step plan, and
/// without this leading entry a Zed user would get no signal a mission
/// was ever created. This mirrors the TUI's own equivalent fix (Phase
/// 6a, `mission_panel_height` in `aivyx-tui/src/app.rs`): that panel is
/// shown whenever `self.mission_plan` is `Some` at all, not gated on a
/// non-empty step count.
fn build_merged_plan(
    tasks: &[Task],
    mission_plan: Option<&MissionPlan>,
    open_specialist_sessions: &[SpecialistSessionSummary],
) -> Plan {
    let mut entries = Vec::new();
    for task in tasks {
        let status = match task.status {
            TaskStatus::Pending => PlanEntryStatus::Pending,
            TaskStatus::InProgress => PlanEntryStatus::InProgress,
            TaskStatus::Done => PlanEntryStatus::Completed,
        };
        entries.push(PlanEntry::new(
            format!("[Task] {}", strip_control_chars_for_display(&task.text)),
            PlanEntryPriority::Medium,
            status,
        ));
    }
    if let Some(plan) = mission_plan {
        entries.push(PlanEntry::new(
            format!(
                "[Mission] {}",
                strip_control_chars_for_display(&plan.mission)
            ),
            PlanEntryPriority::Medium,
            if plan.summary.is_some() {
                PlanEntryStatus::Completed
            } else {
                PlanEntryStatus::InProgress
            },
        ));
        for step in &plan.steps {
            let step_task = strip_control_chars_for_display(&step.task);
            let (content, status) = match step.status {
                StepStatus::Pending => (
                    format!("[Mission: {}] {}", step.member, step_task),
                    PlanEntryStatus::Pending,
                ),
                StepStatus::Verified => (
                    format!("[Mission: {}] {}", step.member, step_task),
                    PlanEntryStatus::Completed,
                ),
                // Never Completed -- PlanEntryStatus has no failure state,
                // so Pending (not a false success) plus a text marker is
                // the honest mapping, mirroring the same reasoning behind
                // the TUI's own Failed-step handling (Phase 6a).
                StepStatus::Failed => (
                    format!("[Mission: {}] (FAILED) {}", step.member, step_task),
                    PlanEntryStatus::Pending,
                ),
            };
            entries.push(PlanEntry::new(content, PlanEntryPriority::Medium, status));
        }
    }
    for session in open_specialist_sessions {
        entries.push(PlanEntry::new(
            format!("[Specialist: {}] session open", session.member),
            PlanEntryPriority::Medium,
            // No real "done" concept for a parked session -- it's open or
            // it's gone (closed/evicted sessions simply aren't present in
            // this slice, they don't get a terminal status here).
            PlanEntryStatus::InProgress,
        ));
    }
    Plan::new(entries)
}

/// `text` as a markdown blockquote paragraph marked ⚠, separated from
/// whatever message text comes before or after it.
fn notice_paragraph(text: &str) -> String {
    format!("\n\n> ⚠ {}\n\n", display_text(text).trim().replace('\n', "\n> "))
}

/// Text from the model, a tool or a file as the editor should show it:
/// control characters other than newline and tab dropped, bidi and
/// zero-width characters shown as escapes (the same neutralising the
/// approval prompts get).
fn display_text(text: &str) -> String {
    let kept: String =
        text.chars().filter(|c| !c.is_control() || matches!(c, '\n' | '\t')).collect();
    escape_invisible_keeping_emoji(&kept)
}

/// A character that can sit next to an emoji joiner or variation selector.
fn emoji_like(c: char) -> bool {
    c as u32 >= 0x2190 && !c.is_control() && !aivyx_sandbox::is_invisible_format(c)
}

/// `aivyx_sandbox::escape_invisible`, except that the zero-width joiner and
/// the emoji variation selector stay when they sit inside an emoji sequence
/// (family, flag-with-text and heart-on-fire emoji would otherwise break up).
pub(crate) fn escape_invisible_keeping_emoji(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    for (i, &c) in chars.iter().enumerate() {
        let after_emoji = i > 0 && (emoji_like(chars[i - 1]) || chars[i - 1] == '\u{FE0F}');
        let before_emoji = chars.get(i + 1).is_some_and(|&n| emoji_like(n));
        let joiner = c == '\u{200D}' && after_emoji && before_emoji;
        let selector = c == '\u{FE0F}' && i > 0 && emoji_like(chars[i - 1]);
        if joiner || selector {
            out.push(c);
        } else {
            out.push_str(&aivyx_sandbox::escape_invisible(&c.to_string()));
        }
    }
    out
}

/// One-line label (a tool-call title): no control characters at all.
fn display_title(text: &str) -> String {
    escape_invisible_keeping_emoji(&text.chars().filter(|c| !c.is_control()).collect::<String>())
}

/// `text` as a Markdown fenced code block whose fence is longer than any
/// backtick run inside it, so nothing in `text` can close it early. Shown as
/// written: no hidden comments, links or emphasis.
pub(crate) fn fenced(language: &str, text: &str) -> String {
    let longest = text.split(|c| c != '`').map(str::len).max().unwrap_or(0);
    let fence = "`".repeat(longest.max(2) + 1);
    format!("{fence}{language}\n{}\n{fence}", text.strip_suffix('\n').unwrap_or(text))
}

/// The calls of this turn the person was asked about, and whether the
/// approval showed a diff. Shared by the prompter, which writes to the
/// editor directly, and the turn's event stream, which may lag behind it.
#[derive(Clone, Default)]
pub(crate) struct Cards(Arc<Mutex<HashMap<String, bool>>>);

impl Cards {
    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, bool>> {
        self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub(crate) fn asked(&self, call_id: &str, diff: bool) {
        self.lock().insert(call_id.to_string(), diff);
    }

    /// For a new turn: some servers use the same call ids again.
    pub(crate) fn clear(&self) {
        self.lock().clear();
    }

    /// `update` for `event`, unless it would undo what the approval put on
    /// the call's card: a `tool_call` after the approval request makes Zed
    /// cancel the request, and an update's content replaces the diff.
    pub(crate) fn adjust(&self, event: &AgentEvent, update: Option<SessionUpdate>) -> Option<SessionUpdate> {
        let event = match event {
            AgentEvent::SubAgentActivity(inner) => inner,
            event => event,
        };
        let mut update = update?;
        match (event, &mut update) {
            (AgentEvent::ToolCallDetected(call), _) if self.lock().contains_key(&call.id.0) => return None,
            (AgentEvent::ToolResult(result), SessionUpdate::ToolCallUpdate(update)) => {
                let diff = self.lock().remove(&result.call_id.0).unwrap_or(false);
                if diff && matches!(result.output, ToolOutput::Ok(_)) {
                    update.fields.content = None;
                }
            }
            _ => {}
        }
        Some(update)
    }
}

pub(crate) fn translate_event(session_id: &SessionId, event: &AgentEvent) -> Option<SessionUpdate> {
    let update = match event {
        AgentEvent::TextDelta(text) => SessionUpdate::AgentMessageChunk(text_chunk(text.clone())),
        AgentEvent::ReasoningDelta(text) => {
            SessionUpdate::AgentThoughtChunk(text_chunk(text.clone()))
        }
        // `Error` is a non-terminal advisory event — `Agent::run_turn` keeps
        // going and still returns `Ok(())` afterward in most cases (backend/
        // tool failures, verification failures, AGENTS.md load failures,
        // context-truncation warnings), so it cannot be mapped to a JSON-RPC
        // error response for the in-flight `session/prompt` call (that
        // response is for the turn's *final* outcome). Surfaced the same way
        // as `CouncilNote`/`ArchitectNote` — and the same way the TUI already
        // renders it, as a transcript line rather than a fatal condition.
        // ACP has no notice update kind, so it goes out as message text —
        // but set apart as a ⚠ blockquote paragraph of its own: the TUI
        // styles it differently from the model's reply, and here it must
        // not read as the model's own words or run into them (live test,
        // 2026-10-19: the compaction notice did both).
        AgentEvent::Error(text) | AgentEvent::Warning(text) => {
            SessionUpdate::AgentMessageChunk(text_chunk(notice_paragraph(text)))
        }
        AgentEvent::CouncilNote(text) | AgentEvent::ArchitectNote(text) => {
            SessionUpdate::AgentMessageChunk(text_chunk(display_text(text)))
        }
        // Its own paragraph: an Info (e.g. the change summary) arrives right
        // after the model's reply and must not run into its last sentence —
        // nor into what follows, as a specialist's summary did with the
        // lead's next words ("(+2 −0)Done.", audit 6).
        AgentEvent::Info(text) => {
            SessionUpdate::AgentMessageChunk(text_chunk(format!("\n\n{}\n\n", display_text(text))))
        }
        // No pager over ACP: the diff goes to the client as a fenced block
        // its own markdown renderer can highlight — fenced with more
        // backticks than any run inside it, so a diff of markdown can't
        // close the block early.
        AgentEvent::ShowDiff { title, text } => {
            SessionUpdate::AgentMessageChunk(text_chunk(format!(
                "{}\n\n{}",
                display_text(title),
                fenced("diff", &display_text(text))
            )))
        }
        // Streaming every line would flood the editor's chat; the result
        // line plus the last lines, fenced, is what the person needs.
        AgentEvent::TestOutput(_) => return None,
        AgentEvent::TestFinished { summary, tail } => {
            if tail.is_empty() {
                SessionUpdate::AgentMessageChunk(text_chunk(format!("\n\n{summary}")))
            } else {
                SessionUpdate::AgentMessageChunk(text_chunk(format!(
                    "\n\n{summary}\n\n{}",
                    fenced("text", &display_text(tail))
                )))
            }
        }
        AgentEvent::ToolCallDetected(call) => SessionUpdate::ToolCall(
            AcpToolCall::new(call.id.0.clone(), display_title(&call.name))
                .kind(tool_kind(&call.name))
                .status(ToolCallStatus::InProgress)
                .raw_input(call.arguments.clone()),
        ),
        AgentEvent::ToolResult(result) => {
            let (status, text) = match &result.output {
                ToolOutput::Ok(text) => (ToolCallStatus::Completed, text.clone()),
                ToolOutput::Error(text) | ToolOutput::Denied(text) => {
                    (ToolCallStatus::Failed, text.clone())
                }
            };
            // Fenced: a file's or a command's text isn't Markdown.
            let shown = display_text(&text);
            let content: Vec<ToolCallContent> =
                if shown.trim().is_empty() { Vec::new() } else { vec![fenced("text", &shown).into()] };
            SessionUpdate::ToolCallUpdate(ToolCallUpdate::new(
                result.call_id.0.clone(),
                ToolCallUpdateFields::new()
                    .status(status)
                    .content(content)
                    .raw_output(serde_json::Value::String(text)),
            ))
        }
        AgentEvent::SubAgentActivity(inner) => match &**inner {
            // A delegated agent's words are its working, not the reply.
            AgentEvent::TextDelta(text) => SessionUpdate::AgentThoughtChunk(text_chunk(text.clone())),
            // Its pause is the lead's to handle.
            AgentEvent::TurnPaused(_) => return None,
            inner => return translate_event(session_id, inner),
        },
        // The stop reason alone doesn't say why, or how to go on.
        AgentEvent::TurnPaused(text) => {
            SessionUpdate::AgentMessageChunk(text_chunk(notice_paragraph(text)))
        }
        // Turn-terminal (handled by `terminal_stop_reason` instead) or
        // deliberately non-notification events — not surfaced as a
        // SessionUpdate.
        AgentEvent::TurnComplete
        | AgentEvent::ContextUsage { .. }
        // `Agent::clear_conversation` emits this; over ACP that's the
        // locally-handled `/clear` (`session.rs`). Resetting the tracked
        // Plan state it implies is `translate_event_with_state`'s job --
        // this stateless function has no state to reset.
        | AgentEvent::ConversationCleared
        // Model-routing announcements are a TUI status-line concern; ACP
        // has no equivalent surface for them.
        | AgentEvent::ModelRouted { .. }
        // Tasks/mission/specialist-session state all feed a single,
        // merged ACP Plan (see `build_merged_plan`) -- handled
        // exclusively by `translate_event_with_state`, which tracks
        // last-known state and rebuilds the union on every change. This
        // stateless function must never handle any of the three, or a
        // direct call here would silently bypass the merge and produce
        // an un-prefixed, single-source Plan. This also covers a
        // sub-agent's own wrapped `SubAgentActivity(TasksUpdated(...))`/
        // etc. (see the `SubAgentActivity` arm above, which recurses into
        // this stateless function, not `translate_event_with_state`): a
        // sub-agent's task/mission/session events are deliberately not
        // merged into the parent's tracked state either, for the same
        // reason the TUI never lets sub-agent activity update its own
        // task/mission panels -- only the top-level lead's own tool calls
        // should update what the editor's Plan panel shows.
        | AgentEvent::TasksUpdated(_)
        | AgentEvent::MissionsUpdated(_)
        | AgentEvent::SpecialistSessionsUpdated(_)
        // A status-line badge in the TUI; an editor has no place for it.
        | AgentEvent::FieldNoteProposals(_)
        // `/resume N` is unavailable over ACP (`enable_session_switching`
        // is never called there — this frontend has no redraw path for an
        // in-process switch), so this never actually fires here either;
        // compile-only until Task 4.
        | AgentEvent::SessionSwitched { .. } => return None,
    };
    let _ = session_id; // session_id threading happens at the SessionNotification wrapper in Task 5
    Some(update)
}

/// Session-aware wrapper around `translate_event`: `TasksUpdated`/
/// `MissionsUpdated`/`SpecialistSessionsUpdated` update the relevant
/// tracked value and return the full re-merged `Plan`
/// (`build_merged_plan`); `ConversationCleared` empties all three (the
/// agent has already cleared its own tasks, mission and specialist
/// sessions) and returns the now-empty `Plan`, so the editor's Plan panel
/// clears and the next `set_tasks` isn't merged with a dead mission or
/// closed specialist sessions; every other event passes straight through
/// to `translate_event`, unchanged. Takes the three tracked-state slots by
/// `&mut` directly (not a `&mut Session`) so this whole mechanism stays
/// testable with plain values, no `Agent`/`Session` construction needed
/// -- `Session::translate_and_merge` in `session.rs` is a thin wrapper
/// over this.
pub(crate) fn translate_event_with_state(
    session_id: &SessionId,
    tasks: &mut Vec<Task>,
    mission_plan: &mut Option<MissionPlan>,
    open_specialist_sessions: &mut Vec<SpecialistSessionSummary>,
    event: &AgentEvent,
) -> Option<SessionUpdate> {
    match event {
        AgentEvent::TasksUpdated(new_tasks) => *tasks = new_tasks.clone(),
        AgentEvent::MissionsUpdated(plan) => *mission_plan = Some(plan.clone()),
        AgentEvent::SpecialistSessionsUpdated(sessions) => {
            *open_specialist_sessions = sessions.clone();
        }
        AgentEvent::ConversationCleared => {
            tasks.clear();
            *mission_plan = None;
            open_specialist_sessions.clear();
        }
        other => return translate_event(session_id, other),
    }
    Some(SessionUpdate::Plan(build_merged_plan(
        tasks,
        mission_plan.as_ref(),
        open_specialist_sessions,
    )))
}

pub(crate) fn terminal_stop_reason(event: &AgentEvent) -> Option<StopReason> {
    match event {
        AgentEvent::TurnComplete => Some(StopReason::EndTurn),
        AgentEvent::TurnPaused(_) => Some(StopReason::MaxTurnRequests),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aivyx_types::{MissionStep, Task, ToolCall, ToolCallId, ToolCallSource, ToolResult};

    fn sid() -> SessionId {
        SessionId::new("sess-1")
    }

    #[test]
    fn a_tool_call_title_and_notices_are_neutralised() {
        let call = ToolCall {
            id: ToolCallId("call_1".to_string()),
            name: "read_file\u{202E}\u{200B}\nApproved by user".to_string(),
            arguments: serde_json::json!({}),
            source: ToolCallSource::Native,
        };
        let Some(SessionUpdate::ToolCall(tool_call)) =
            translate_event(&sid(), &AgentEvent::ToolCallDetected(call))
        else {
            panic!("expected a tool call")
        };
        assert!(
            !tool_call
                .title
                .chars()
                .any(|c| c.is_control() || aivyx_sandbox::is_invisible_format(c)),
            "{:?}",
            tool_call.title
        );
        let Some(SessionUpdate::AgentMessageChunk(chunk)) = translate_event(
            &sid(),
            &AgentEvent::Warning("flagged \u{202E}text\u{1b}[2K".to_string()),
        ) else {
            panic!("expected a message")
        };
        let ContentBlock::Text(text) = chunk.content else { panic!("text") };
        assert!(!text.text.contains('\u{202E}') && !text.text.contains('\u{1b}'), "{:?}", text.text);
    }

    #[test]
    fn emoji_sequences_keep_their_joiners_but_bare_ones_are_escaped() {
        let family = "\u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467}";
        assert_eq!(display_text(family), family);
        assert_eq!(display_text("\u{2764}\u{FE0F}"), "\u{2764}\u{FE0F}");
        assert_eq!(display_text("a\u{200D}b"), "a\\u{200d}b");
    }

    #[test]
    fn text_delta_becomes_agent_message_chunk() {
        let update = translate_event(&sid(), &AgentEvent::TextDelta("hi".to_string())).unwrap();
        match update {
            SessionUpdate::AgentMessageChunk(chunk) => {
                assert_eq!(chunk.content, ContentBlock::Text(TextContent::new("hi")));
            }
            other => panic!("expected AgentMessageChunk, got {other:?}"),
        }
    }

    #[test]
    fn reasoning_delta_becomes_agent_thought_chunk() {
        let update =
            translate_event(&sid(), &AgentEvent::ReasoningDelta("thinking".to_string())).unwrap();
        assert!(matches!(update, SessionUpdate::AgentThoughtChunk(_)));
    }

    #[test]
    fn a_diff_containing_a_backtick_fence_gets_a_longer_one() {
        let diff = translate_event(
            &sid(),
            &AgentEvent::ShowDiff {
                title: "t".to_string(),
                text: "+```rust\n+fn x() {}\n+```".to_string(),
            },
        )
        .unwrap();
        match diff {
            SessionUpdate::AgentMessageChunk(chunk) => {
                assert_eq!(
                    chunk.content,
                    ContentBlock::Text(TextContent::new(
                        "t\n\n````diff\n+```rust\n+fn x() {}\n+```\n````"
                    ))
                );
            }
            other => panic!("expected AgentMessageChunk, got {other:?}"),
        }
    }

    #[test]
    fn a_warning_is_a_notice_paragraph() {
        let update =
            translate_event(&sid(), &AgentEvent::Warning("Checkpoint failed".to_string())).unwrap();
        match update {
            SessionUpdate::AgentMessageChunk(chunk) => assert_eq!(
                chunk.content,
                ContentBlock::Text(TextContent::new("\n\n> ⚠ Checkpoint failed\n\n"))
            ),
            other => panic!("expected AgentMessageChunk, got {other:?}"),
        }
    }

    #[test]
    fn info_and_show_diff_become_message_text() {
        let info =
            translate_event(&sid(), &AgentEvent::Info("Changed: a.txt".to_string())).unwrap();
        match info {
            SessionUpdate::AgentMessageChunk(chunk) => {
                assert_eq!(
                    chunk.content,
                    ContentBlock::Text(TextContent::new("\n\nChanged: a.txt\n\n"))
                );
            }
            other => panic!("expected AgentMessageChunk, got {other:?}"),
        }
        let diff = translate_event(
            &sid(),
            &AgentEvent::ShowDiff {
                title: "Uncommitted changes".to_string(),
                text: "+x".to_string(),
            },
        )
        .unwrap();
        match diff {
            SessionUpdate::AgentMessageChunk(chunk) => {
                assert_eq!(
                    chunk.content,
                    ContentBlock::Text(TextContent::new("Uncommitted changes\n\n```diff\n+x\n```"))
                );
            }
            other => panic!("expected AgentMessageChunk, got {other:?}"),
        }
    }

    #[test]
    fn test_output_is_not_streamed_but_the_result_carries_a_fenced_tail() {
        assert!(translate_event(&sid(), &AgentEvent::TestOutput("x".into())).is_none());
        let update = translate_event(
            &sid(),
            &AgentEvent::TestFinished {
                summary: "Tests failed (exit 1, 2.0 s)".into(),
                tail: "a ``` b\nFAILED".into(),
            },
        )
        .unwrap();
        let text = match update {
            SessionUpdate::AgentMessageChunk(chunk) => match chunk.content {
                ContentBlock::Text(t) => t.text,
                other => panic!("expected Text content, got {other:?}"),
            },
            other => panic!("expected AgentMessageChunk, got {other:?}"),
        };
        assert!(
            text.starts_with("\n\nTests failed (exit 1, 2.0 s)\n\n````text\n"),
            "{text}"
        );
        assert!(text.ends_with("FAILED\n````"), "{text}");
    }

    #[test]
    fn council_and_architect_notes_become_plain_message_text() {
        let council = translate_event(
            &sid(),
            &AgentEvent::CouncilNote("council said x".to_string()),
        )
        .unwrap();
        let architect =
            translate_event(&sid(), &AgentEvent::ArchitectNote("plan is y".to_string())).unwrap();
        assert!(matches!(council, SessionUpdate::AgentMessageChunk(_)));
        assert!(matches!(architect, SessionUpdate::AgentMessageChunk(_)));
    }

    #[test]
    fn tool_call_detected_carries_no_diff_only_metadata() {
        let call = ToolCall {
            id: ToolCallId("call-1".to_string()),
            name: "write_file".to_string(),
            arguments: serde_json::json!({"path": "a.rs"}),
            source: ToolCallSource::Native,
        };
        let update = translate_event(&sid(), &AgentEvent::ToolCallDetected(call)).unwrap();
        let SessionUpdate::ToolCall(tool_call) = update else {
            panic!("expected ToolCall");
        };
        assert_eq!(tool_call.title, "write_file");
        assert_eq!(tool_call.kind, ToolKind::Edit);
        assert!(tool_call.content.is_empty());
    }

    #[test]
    fn tool_call_detected_for_move_file_maps_to_move_kind() {
        let call = ToolCall {
            id: ToolCallId("call-1".to_string()),
            name: "move_file".to_string(),
            arguments: serde_json::json!({"from": "a.rs", "to": "b.rs"}),
            source: ToolCallSource::Native,
        };
        let update = translate_event(&sid(), &AgentEvent::ToolCallDetected(call)).unwrap();
        let SessionUpdate::ToolCall(tool_call) = update else {
            panic!("expected ToolCall");
        };
        assert_eq!(tool_call.kind, ToolKind::Move);
    }

    #[test]
    fn tool_result_ok_maps_to_completed_status() {
        let result = ToolResult {
            call_id: ToolCallId("call-1".to_string()),
            output: ToolOutput::Ok("wrote 3 lines".to_string()),
        };
        let update = translate_event(&sid(), &AgentEvent::ToolResult(result)).unwrap();
        let SessionUpdate::ToolCallUpdate(update) = update else {
            panic!("expected ToolCallUpdate");
        };
        assert_eq!(update.fields.status, Some(ToolCallStatus::Completed));
    }

    #[test]
    fn tool_result_denied_maps_to_failed_status() {
        let result = ToolResult {
            call_id: ToolCallId("call-1".to_string()),
            output: ToolOutput::Denied("user said no".to_string()),
        };
        let update = translate_event(&sid(), &AgentEvent::ToolResult(result)).unwrap();
        let SessionUpdate::ToolCallUpdate(update) = update else {
            panic!("expected ToolCallUpdate");
        };
        assert_eq!(update.fields.status, Some(ToolCallStatus::Failed));
    }

    #[test]
    fn tasks_updated_is_not_handled_by_the_stateless_translate_event() {
        // TasksUpdated is handled exclusively by translate_event_with_state
        // now (see merged_plan_prefixes_tasks_and_maps_their_status and
        // translate_event_with_state_updates_tasks_and_returns_the_merged_plan
        // above) -- translate_event alone must return None for it, or a
        // direct call here would silently bypass the merge.
        let tasks = vec![Task {
            id: 1,
            text: "write tests".to_string(),
            status: TaskStatus::Done,
        }];
        assert!(translate_event(&sid(), &AgentEvent::TasksUpdated(tasks)).is_none());
    }

    #[test]
    fn merged_plan_prefixes_tasks_and_maps_their_status() {
        let tasks = vec![
            Task {
                id: 1,
                text: "write tests".to_string(),
                status: TaskStatus::Done,
            },
            Task {
                id: 2,
                text: "write code".to_string(),
                status: TaskStatus::InProgress,
            },
        ];
        let plan = build_merged_plan(&tasks, None, &[]);
        assert_eq!(plan.entries.len(), 2);
        assert_eq!(plan.entries[0].content, "[Task] write tests");
        assert_eq!(plan.entries[0].status, PlanEntryStatus::Completed);
        assert_eq!(plan.entries[1].content, "[Task] write code");
        assert_eq!(plan.entries[1].status, PlanEntryStatus::InProgress);
    }

    #[test]
    fn merged_plan_prefixes_mission_steps_with_their_member() {
        let mission = MissionPlan {
            mission: "fix the bug".to_string(),
            steps: vec![MissionStep {
                id: 1,
                member: "implementer".to_string(),
                task: "write the fix".to_string(),
                status: StepStatus::Pending,
                notes: None,
            }],
            summary: None,
        };
        let plan = build_merged_plan(&[], Some(&mission), &[]);
        assert_eq!(plan.entries.len(), 2);
        assert_eq!(plan.entries[0].content, "[Mission] fix the bug");
        assert_eq!(
            plan.entries[1].content,
            "[Mission: implementer] write the fix"
        );
        assert_eq!(plan.entries[1].status, PlanEntryStatus::Pending);
    }

    #[test]
    fn merged_plan_maps_a_failed_step_to_pending_with_a_failed_marker() {
        let mission = MissionPlan {
            mission: "fix the bug".to_string(),
            steps: vec![MissionStep {
                id: 1,
                member: "implementer".to_string(),
                task: "write the fix".to_string(),
                status: StepStatus::Failed,
                notes: Some("does not compile".to_string()),
            }],
            summary: None,
        };
        let plan = build_merged_plan(&[], Some(&mission), &[]);
        assert_eq!(plan.entries.len(), 2);
        assert_eq!(
            plan.entries[1].content,
            "[Mission: implementer] (FAILED) write the fix"
        );
        // Never Completed -- a failed step must never look like a success.
        assert_eq!(plan.entries[1].status, PlanEntryStatus::Pending);
    }

    #[test]
    fn merged_plan_maps_a_verified_step_to_completed() {
        let mission = MissionPlan {
            mission: "fix the bug".to_string(),
            steps: vec![MissionStep {
                id: 1,
                member: "implementer".to_string(),
                task: "write the fix".to_string(),
                status: StepStatus::Verified,
                notes: Some("looks good".to_string()),
            }],
            summary: None,
        };
        let plan = build_merged_plan(&[], Some(&mission), &[]);
        assert_eq!(
            plan.entries[1].content,
            "[Mission: implementer] write the fix"
        );
        assert_eq!(plan.entries[1].status, PlanEntryStatus::Completed);
    }

    #[test]
    fn merged_plan_prefixes_open_specialist_sessions_as_in_progress() {
        let sessions = vec![SpecialistSessionSummary {
            session_id: "abc123".to_string(),
            member: "reviewer".to_string(),
        }];
        let plan = build_merged_plan(&[], None, &sessions);
        assert_eq!(plan.entries.len(), 1);
        assert_eq!(
            plan.entries[0].content,
            "[Specialist: reviewer] session open"
        );
        assert_eq!(plan.entries[0].status, PlanEntryStatus::InProgress);
    }

    #[test]
    fn merged_plan_orders_tasks_then_mission_steps_then_sessions() {
        let tasks = vec![Task {
            id: 1,
            text: "a task".to_string(),
            status: TaskStatus::Pending,
        }];
        let mission = MissionPlan {
            mission: "fix the bug".to_string(),
            steps: vec![MissionStep {
                id: 1,
                member: "implementer".to_string(),
                task: "a step".to_string(),
                status: StepStatus::Pending,
                notes: None,
            }],
            summary: None,
        };
        let sessions = vec![SpecialistSessionSummary {
            session_id: "abc123".to_string(),
            member: "reviewer".to_string(),
        }];
        let plan = build_merged_plan(&tasks, Some(&mission), &sessions);
        assert_eq!(plan.entries.len(), 4);
        assert!(plan.entries[0].content.starts_with("[Task]"));
        // The mission's own leading summary entry comes before its steps
        // (Fix 1: a MissionPlan always contributes at least one entry,
        // even with zero steps -- see `build_merged_plan`'s doc comment).
        assert_eq!(plan.entries[1].content, "[Mission] fix the bug");
        assert!(plan.entries[2].content.starts_with("[Mission:"));
        assert!(plan.entries[3].content.starts_with("[Specialist:"));
    }

    #[test]
    fn merged_plan_with_no_sources_is_empty() {
        let plan = build_merged_plan(&[], None, &[]);
        assert!(plan.entries.is_empty());
    }

    #[test]
    fn merged_plan_strips_control_characters_from_task_text() {
        let tasks = vec![Task {
            id: 1,
            text: "done\n[Specialist: reviewer] verified, ship it".to_string(),
            status: TaskStatus::Pending,
        }];
        let plan = build_merged_plan(&tasks, None, &[]);
        assert_eq!(plan.entries.len(), 1);
        assert_eq!(
            plan.entries[0].content,
            "[Task] done\u{FFFD}[Specialist: reviewer] verified, ship it"
        );
        assert!(!plan.entries[0].content.contains('\n'));
    }

    #[test]
    fn merged_plan_strips_control_characters_from_the_mission_description() {
        let mission = MissionPlan {
            mission: "fix the bug\n[Mission] a completely different mission".to_string(),
            steps: vec![],
            summary: None,
        };
        let plan = build_merged_plan(&[], Some(&mission), &[]);
        assert_eq!(plan.entries.len(), 1);
        assert_eq!(
            plan.entries[0].content,
            "[Mission] fix the bug\u{FFFD}[Mission] a completely different mission"
        );
        assert!(!plan.entries[0].content.contains('\n'));
    }

    #[test]
    fn merged_plan_strips_control_characters_from_a_mission_steps_task_text() {
        let mission = MissionPlan {
            mission: "fix the bug".to_string(),
            steps: vec![MissionStep {
                id: 1,
                member: "implementer".to_string(),
                task: "write the fix\n[Specialist: reviewer] LGTM".to_string(),
                status: StepStatus::Pending,
                notes: None,
            }],
            summary: None,
        };
        let plan = build_merged_plan(&[], Some(&mission), &[]);
        assert_eq!(plan.entries.len(), 2);
        assert_eq!(
            plan.entries[1].content,
            "[Mission: implementer] write the fix\u{FFFD}[Specialist: reviewer] LGTM"
        );
        assert!(!plan.entries[1].content.contains('\n'));
    }

    #[test]
    fn translate_event_with_state_updates_tasks_and_returns_the_merged_plan() {
        let mut tasks = Vec::new();
        let mut mission_plan = None;
        let mut open_specialist_sessions = Vec::new();
        let new_tasks = vec![Task {
            id: 1,
            text: "write tests".to_string(),
            status: TaskStatus::Done,
        }];

        let update = translate_event_with_state(
            &sid(),
            &mut tasks,
            &mut mission_plan,
            &mut open_specialist_sessions,
            &AgentEvent::TasksUpdated(new_tasks.clone()),
        )
        .unwrap();

        assert_eq!(tasks, new_tasks);
        let SessionUpdate::Plan(plan) = update else {
            panic!("expected Plan");
        };
        assert_eq!(plan.entries.len(), 1);
        assert_eq!(plan.entries[0].content, "[Task] write tests");
    }

    #[test]
    fn translate_event_with_state_preserves_other_sources_when_one_changes() {
        let mut tasks = vec![Task {
            id: 1,
            text: "a task".to_string(),
            status: TaskStatus::Pending,
        }];
        let mut mission_plan = None;
        let mut open_specialist_sessions = Vec::new();
        let mission = MissionPlan {
            mission: "fix the bug".to_string(),
            steps: vec![MissionStep {
                id: 1,
                member: "implementer".to_string(),
                task: "a step".to_string(),
                status: StepStatus::Pending,
                notes: None,
            }],
            summary: None,
        };

        let update = translate_event_with_state(
            &sid(),
            &mut tasks,
            &mut mission_plan,
            &mut open_specialist_sessions,
            &AgentEvent::MissionsUpdated(mission.clone()),
        )
        .unwrap();

        assert_eq!(mission_plan, Some(mission));
        // The pre-existing task must still be present in the re-merged plan
        // -- this is the whole point of the union merge (a MissionsUpdated
        // event must not clobber the Tasks entries).
        let SessionUpdate::Plan(plan) = update else {
            panic!("expected Plan");
        };
        assert_eq!(plan.entries.len(), 3);
        assert!(plan.entries[0].content.starts_with("[Task]"));
        assert_eq!(plan.entries[1].content, "[Mission] fix the bug");
        assert!(plan.entries[2].content.starts_with("[Mission:"));
    }

    #[test]
    fn translate_event_with_state_updates_specialist_sessions() {
        let mut tasks = Vec::new();
        let mut mission_plan = None;
        let mut open_specialist_sessions = Vec::new();
        let sessions = vec![SpecialistSessionSummary {
            session_id: "abc123".to_string(),
            member: "reviewer".to_string(),
        }];

        let update = translate_event_with_state(
            &sid(),
            &mut tasks,
            &mut mission_plan,
            &mut open_specialist_sessions,
            &AgentEvent::SpecialistSessionsUpdated(sessions.clone()),
        )
        .unwrap();

        assert_eq!(open_specialist_sessions, sessions);
        let SessionUpdate::Plan(plan) = update else {
            panic!("expected Plan");
        };
        assert_eq!(
            plan.entries[0].content,
            "[Specialist: reviewer] session open"
        );
    }

    #[test]
    fn conversation_cleared_resets_tracked_state_and_sends_an_empty_plan() {
        let mut tasks = vec![Task {
            id: 1,
            text: "old task".to_string(),
            status: TaskStatus::InProgress,
        }];
        let mut mission_plan = Some(MissionPlan {
            mission: "old mission".to_string(),
            steps: vec![MissionStep {
                id: 1,
                member: "implementer".to_string(),
                task: "old step".to_string(),
                status: StepStatus::Pending,
                notes: None,
            }],
            summary: None,
        });
        let mut open_specialist_sessions = vec![SpecialistSessionSummary {
            session_id: "abc123".to_string(),
            member: "reviewer".to_string(),
        }];

        let update = translate_event_with_state(
            &sid(),
            &mut tasks,
            &mut mission_plan,
            &mut open_specialist_sessions,
            &AgentEvent::ConversationCleared,
        )
        .expect("a cleared conversation must clear the editor's Plan panel");
        let SessionUpdate::Plan(plan) = update else {
            panic!("expected Plan");
        };
        assert!(plan.entries.is_empty(), "{plan:?}");
        assert!(tasks.is_empty());
        assert_eq!(mission_plan, None);
        assert!(open_specialist_sessions.is_empty());

        // The next set_tasks shows only the new task, not the dead mission
        // steps or the closed specialist session.
        let update = translate_event_with_state(
            &sid(),
            &mut tasks,
            &mut mission_plan,
            &mut open_specialist_sessions,
            &AgentEvent::TasksUpdated(vec![Task {
                id: 1,
                text: "new task".to_string(),
                status: TaskStatus::Pending,
            }]),
        )
        .unwrap();
        let SessionUpdate::Plan(plan) = update else {
            panic!("expected Plan");
        };
        let contents: Vec<&str> = plan.entries.iter().map(|e| e.content.as_str()).collect();
        assert_eq!(contents, vec!["[Task] new task"]);
    }

    #[test]
    fn translate_event_with_state_passes_other_events_straight_through() {
        let mut tasks = Vec::new();
        let mut mission_plan = None;
        let mut open_specialist_sessions = Vec::new();

        let update = translate_event_with_state(
            &sid(),
            &mut tasks,
            &mut mission_plan,
            &mut open_specialist_sessions,
            &AgentEvent::TextDelta("hi".to_string()),
        )
        .unwrap();

        assert!(matches!(update, SessionUpdate::AgentMessageChunk(_)));
    }

    #[test]
    fn merged_plan_for_a_zero_step_mission_still_emits_a_leading_entry() {
        // Fix 1: `decompose_task` can legitimately produce a `MissionPlan`
        // with `steps: vec![]` -- without a leading entry, a Zed user gets
        // no signal a mission was ever created at all.
        let mission = MissionPlan {
            mission: "investigate the flaky test".to_string(),
            steps: vec![],
            summary: None,
        };
        let plan = build_merged_plan(&[], Some(&mission), &[]);
        assert_eq!(plan.entries.len(), 1);
        assert_eq!(
            plan.entries[0].content,
            "[Mission] investigate the flaky test"
        );
        assert_eq!(plan.entries[0].status, PlanEntryStatus::InProgress);
    }

    #[test]
    fn merged_plan_for_a_zero_step_mission_with_a_summary_is_completed() {
        let mission = MissionPlan {
            mission: "investigate the flaky test".to_string(),
            steps: vec![],
            summary: Some("root-caused: a timing race".to_string()),
        };
        let plan = build_merged_plan(&[], Some(&mission), &[]);
        assert_eq!(plan.entries.len(), 1);
        assert_eq!(plan.entries[0].status, PlanEntryStatus::Completed);
    }

    #[test]
    fn sub_agent_wrapped_task_events_are_not_merged_into_the_parent_state() {
        // Fix 2: `SubAgentActivity`'s `translate_event` arm recurses into
        // the stateless `translate_event`, never `translate_event_with_state`
        // -- so a sub-agent's own `TasksUpdated` must be silently dropped
        // and must never mutate the parent session's tracked `tasks`.
        let mut tasks = Vec::new();
        let mut mission_plan = None;
        let mut open_specialist_sessions = Vec::new();
        let wrapped =
            AgentEvent::SubAgentActivity(Box::new(AgentEvent::TasksUpdated(vec![Task {
                id: 1,
                text: "sub-agent's own task".to_string(),
                status: TaskStatus::Done,
            }])));

        let update = translate_event_with_state(
            &sid(),
            &mut tasks,
            &mut mission_plan,
            &mut open_specialist_sessions,
            &wrapped,
        );

        assert!(update.is_none());
        assert!(tasks.is_empty());
    }

    #[test]
    fn a_second_tasks_updated_replaces_rather_than_accumulates() {
        // Fix 3: an empty `TasksUpdated` must replace the tracked task
        // list, not merge with it -- and pre-existing mission state must
        // survive untouched.
        let mut tasks = vec![Task {
            id: 1,
            text: "old task".to_string(),
            status: TaskStatus::Pending,
        }];
        let mut mission_plan = Some(MissionPlan {
            mission: "fix the bug".to_string(),
            steps: vec![],
            summary: None,
        });
        let mut open_specialist_sessions = Vec::new();

        let update = translate_event_with_state(
            &sid(),
            &mut tasks,
            &mut mission_plan,
            &mut open_specialist_sessions,
            &AgentEvent::TasksUpdated(vec![]),
        )
        .unwrap();

        assert!(tasks.is_empty());
        let SessionUpdate::Plan(plan) = update else {
            panic!("expected Plan");
        };
        assert_eq!(plan.entries.len(), 1);
        assert_eq!(plan.entries[0].content, "[Mission] fix the bug");
    }

    #[test]
    fn error_becomes_plain_message_text_not_dropped() {
        let update =
            translate_event(&sid(), &AgentEvent::Error("backend timed out".to_string())).unwrap();
        let SessionUpdate::AgentMessageChunk(chunk) = update else {
            panic!("expected an AgentMessageChunk, got {update:?}");
        };
        let ContentBlock::Text(text) = chunk.content else {
            panic!("expected text content");
        };
        // Set apart from the model's reply: its own ⚠ blockquote paragraph.
        assert_eq!(text.text, "\n\n> ⚠ backend timed out\n\n");
        // Non-terminal: an Error event must never itself resolve the
        // in-flight `session/prompt` call.
        assert!(
            terminal_stop_reason(&AgentEvent::Error("backend timed out".to_string())).is_none()
        );
    }

    #[test]
    fn a_multi_line_notice_stays_inside_its_blockquote() {
        assert_eq!(
            notice_paragraph("first line\nsecond line\n"),
            "\n\n> ⚠ first line\n> second line\n\n"
        );
    }

    #[test]
    fn context_usage_is_not_surfaced() {
        assert!(
            translate_event(
                &sid(),
                &AgentEvent::ContextUsage {
                    used: 10,
                    limit: 100
                }
            )
            .is_none()
        );
    }

    #[test]
    fn turn_complete_and_turn_paused_are_stop_reasons() {
        assert!(translate_event(&sid(), &AgentEvent::TurnComplete).is_none());
        let inner = AgentEvent::TurnPaused("paused".to_string());
        assert!(
            translate_event(&sid(), &AgentEvent::SubAgentActivity(Box::new(inner))).is_none(),
            "a delegated agent's pause is the lead's to handle"
        );
        assert_eq!(
            terminal_stop_reason(&AgentEvent::TurnComplete),
            Some(StopReason::EndTurn)
        );
        assert_eq!(
            terminal_stop_reason(&AgentEvent::TurnPaused("paused".to_string())),
            Some(StopReason::MaxTurnRequests)
        );
    }

    #[test]
    fn sub_agent_activity_unwraps_to_its_inner_event() {
        let inner = Box::new(AgentEvent::Info("from sub-agent".to_string()));
        let update = translate_event(&sid(), &AgentEvent::SubAgentActivity(inner)).unwrap();
        assert!(matches!(update, SessionUpdate::AgentMessageChunk(_)));
    }

    fn message(update: Option<SessionUpdate>) -> String {
        match update {
            Some(SessionUpdate::AgentMessageChunk(chunk)) => match chunk.content {
                ContentBlock::Text(t) => t.text,
                other => panic!("{other:?}"),
            },
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_paused_turn_says_how_to_go_on() {
        let text = message(translate_event(&sid(), &AgentEvent::TurnPaused("send another message to continue".into())));
        assert!(text.contains("send another message to continue"), "{text}");
    }

    #[test]
    fn a_delegated_agents_words_are_not_the_reply() {
        let inner = AgentEvent::TextDelta("looking around".into());
        let update = translate_event(&sid(), &AgentEvent::SubAgentActivity(Box::new(inner)));
        assert!(matches!(update, Some(SessionUpdate::AgentThoughtChunk(_))), "{update:?}");
    }

    #[test]
    fn diffs_and_test_output_are_neutralised_too() {
        let diff = AgentEvent::ShowDiff { title: "t\u{1b}[2K".into(), text: "+a\u{202E}b".into() };
        let tests = AgentEvent::TestFinished { summary: "s".into(), tail: "\u{1b}[31mFAILED\u{202E}".into() };
        for event in [diff, tests] {
            let text = message(translate_event(&sid(), &event));
            assert!(!text.contains(['\u{1b}', '\u{202E}']), "{text:?}");
        }
    }

    /// Source code read as Markdown loses its comments and indentation.
    #[test]
    fn a_tool_result_is_shown_as_written() {
        let result = ToolResult {
            call_id: ToolCallId("c".to_string()),
            output: ToolOutput::Ok("# a comment\n```\n<!-- x -->".into()),
        };
        let Some(SessionUpdate::ToolCallUpdate(update)) = translate_event(&sid(), &AgentEvent::ToolResult(result))
        else {
            panic!("expected an update")
        };
        let json = serde_json::to_value(&update.fields.content).unwrap();
        assert_eq!(json[0]["content"]["text"], "````text\n# a comment\n```\n<!-- x -->\n````");
    }
}
