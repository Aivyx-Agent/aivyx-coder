use std::path::PathBuf;

use aivyx_llm::LlmError;
use aivyx_types::{Message, MissionPlan, ToolCall, ToolResult};
use thiserror::Error;

use crate::session::Task;
use crate::specialist_sessions::SpecialistSessionSummary;

#[derive(Debug, Clone)]
pub enum AgentEvent {
    TextDelta(String),
    /// A reasoning-capable model's chain-of-thought, streamed separately
    /// from its final answer — display-only, never accumulated into
    /// `Agent`'s own `history`. See `docs/superpowers/specs/
    /// 2026-07-19-reasoning-visibility-design.md`.
    ReasoningDelta(String),
    ToolCallDetected(ToolCall),
    ToolResult(ToolResult),
    TurnComplete,
    Error(String),
    /// The per-round-trip iteration cap (`max_tool_iterations`) was hit
    /// while the model was still actively issuing tool calls — not a
    /// natural no-more-tool-calls stop. Deliberately distinct from both
    /// `TurnComplete` and `Error`: nothing was lost (every dispatched tool
    /// call already has a matching result in history, and the session
    /// persists as usual), so this is a pause the user can resume from by
    /// sending another message, not a failure. See ROADMAP.md Phase 12
    /// Part A — `AgentError::MaxIterationsExceeded` is reserved for a
    /// future, coarser autonomous-session budget (Phase 11c) instead.
    TurnPaused(String),
    /// The backend's reported prompt-token count for the most recent
    /// request, against the configured context window — drives the TUI's
    /// live budget indicator.
    ContextUsage {
        used: u32,
        limit: u32,
    },
    /// The task list changed during this turn (the model called
    /// `set_tasks`) — carries the full new list for the TUI's task panel.
    TasksUpdated(Vec<Task>),
    /// How many field-note proposals for this project's granted targets
    /// wait for the operator (a status-line badge). Sent after each turn
    /// and after `/notes`; never sent when field notes aren't wired.
    FieldNoteProposals(usize),
    /// The mission plan changed (`decompose_task`/`verify_output`/
    /// `synthesize_results` was called) -- carries the full new plan for
    /// the TUI's mission panel. Unlike `TasksUpdated`, emitted directly by
    /// the mission-structure tools themselves (each holds its own
    /// `events_tx`), not polled/emitted by `Agent`'s own turn loop -- see
    /// `docs/superpowers/specs/2026-09-20-nonagon-team-tui-missions-surface-design.md`.
    ///
    /// Note: `Agent::clear_conversation` (`/clear`) now resets the shared
    /// `Arc<Mutex<MissionPlan>>` itself to a pristine default (and calls
    /// `close_all()` on the specialist session pool), when both are
    /// attached via `set_mission_plan_handle`/
    /// `set_specialist_session_pool_handle` -- i.e. whenever `[team]
    /// enabled = true` (they're `None`, and `clear_conversation` a no-op
    /// for them, otherwise). So a later `verify_output`/
    /// `synthesize_results`/`spawn_specialist` call after `/clear` operates
    /// on genuinely fresh state, and the display reset and the real
    /// backing state agree.
    MissionsUpdated(MissionPlan),
    /// The set of open specialist sessions changed (`spawn_specialist` or
    /// `close_specialist` was called -- not `query_specialist`, which only
    /// exchanges messages with an already-open session, changing nothing
    /// about which sessions exist). Carries the full new list.
    SpecialistSessionsUpdated(Vec<SpecialistSessionSummary>),
    /// `Agent::clear_conversation` ran (the `/clear` command) — the
    /// frontend should reset whatever display state it owns (transcript,
    /// task panel, mission panel, context-usage indicator). Carries no
    /// payload: the new state is simply "empty" in every dimension.
    ConversationCleared,
    /// One block of council-mode output (a stage banner, a member's answer
    /// or ranking, the chairman's synthesis, or a failure note) — the whole
    /// deliberation streams through these; see `council::convene`.
    CouncilNote(String),
    /// One block of architect-mode output (the planning-in-progress note,
    /// the produced plan, or a failure note) — mirrors `CouncilNote`
    /// exactly, but for the single-seat architect/editor pairing feature.
    /// See `crate::architect::plan`.
    ArchitectNote(String),
    /// The model router sent this conversation's main thread to a
    /// different model than its previous call. Only emitted when routing is
    /// on; `model` is `id@endpoint`, `reason` one human sentence.
    ModelRouted {
        model: String,
        reason: String,
    },
    /// One event produced by a `delegate_task` sub-agent's own turn loop,
    /// forwarded verbatim from its private `AgentEvent` channel so it can
    /// render in the transcript distinguished from the parent's own
    /// activity — see `crate::delegate::DelegateTaskTool`. `Box`ed since
    /// `AgentEvent` itself isn't `Copy` and this variant would otherwise
    /// make every `AgentEvent` at least as large as its own biggest
    /// variant recursively.
    SubAgentActivity(Box<AgentEvent>),
    /// A neutral, informational line — not an error, not a warning, and
    /// not a turn boundary (it never ends or interrupts a turn). E.g. the
    /// per-turn change summary (`Changed: a.txt (+1, new) · …`) emitted
    /// after a turn that changed files. Frontends render it dim/unprefixed,
    /// unlike `Error`'s red notice.
    Info(String),
    /// Something the user should know about mid-turn that doesn't stop it,
    /// e.g. a failed checkpoint. Shown like `Error`'s notice, but unlike
    /// `Error` a frontend must not treat it as the end of the turn.
    Warning(String),
    /// A diff to show the user (`/diff`): `title` is a one-line heading
    /// (e.g. `Uncommitted changes`), `text` the unified diff itself,
    /// already truncated for display. Frontends show it in a pager (TUI)
    /// or a fenced ```diff block (ACP).
    ShowDiff {
        title: String,
        text: String,
    },
    /// One line of `/test` output (stdout or stderr, as it arrives), no
    /// trailing newline. Frontends show it in a dim block that keeps only
    /// the most recent lines.
    TestOutput(String),
    /// `/test` ended: `summary` is the result line (`Tests passed (1.2 s)`,
    /// `Tests failed (exit 1, 1.2 s)`, `Tests cancelled`, …), `tail` the
    /// last 80 output lines — for a frontend that didn't show the stream
    /// (ACP).
    TestFinished {
        summary: String,
        tail: String,
    },
    /// `/resume N` switched the active conversation in place, without
    /// restarting the process: the frontend should redraw its own display
    /// state (transcript, task panel, context-usage indicator) from
    /// `history`/`tasks` -- the same reset `ConversationCleared` asks for,
    /// but with the resumed conversation's real content instead of an
    /// empty one. Carries the full snapshot rather than making the
    /// frontend separately query `Agent`, mirroring `TasksUpdated`'s own
    /// "carries the full new list" precedent.
    SessionSwitched {
        history: Vec<Message>,
        tasks: Vec<Task>,
    },
}

/// How edit content travels to and from the model. See ROADMAP.md Phase 2
/// for the A/B evidence behind the configured default.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EditFormat {
    /// Edits are edit_file/write_file tool calls with JSON arguments.
    Native,
    /// Edits are SEARCH/REPLACE blocks in the assistant's plain text,
    /// parsed by `edit_blocks` and applied through the same tools (and
    /// therefore the same permission gate) as synthesized calls; the edit
    /// tools themselves are withheld from the model's tool list.
    Prompted,
}

/// Configures the enforced verification loop (ROADMAP.md Phase 12 Part B):
/// after file edits, before a turn is allowed to end, the named
/// `allowed_commands` entry is auto-run via `run_command`.
#[derive(Debug, Clone)]
pub(crate) struct VerificationConfig {
    pub(crate) command_name: String,
    /// Clamped to a minimum of 1 by `Agent::set_verification` — a 0 here
    /// would report "still failing" without ever actually attempting a
    /// verification run.
    pub(crate) max_retries: u32,
    /// Set via `Agent::set_scoped_verification` (called separately, after
    /// `set_verification` establishes the base config this field attaches
    /// to). `None` means every retry always runs the full `command_name`,
    /// exactly as before this feature existed. See
    /// docs/superpowers/specs/2026-07-28-verification-test-selection-design.md.
    pub(crate) scoped: Option<ScopedVerificationConfig>,
}

/// The scoped-verification command and the confiner to sandbox it with —
/// bundled together since the scoped run bypasses `ToolExecutor::dispatch`
/// entirely (see the design doc's Decision 4) and must apply the same
/// confinement `dispatch` would have applied, manually.
#[derive(Clone)]
pub(crate) struct ScopedVerificationConfig {
    pub(crate) spec: aivyx_tools::CommandSpec,
    pub(crate) confiner: std::sync::Arc<dyn aivyx_sandbox::ExecutionConfiner>,
}

impl std::fmt::Debug for ScopedVerificationConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ScopedVerificationConfig")
            .field("spec", &self.spec)
            .finish_non_exhaustive()
    }
}

/// Scalar knobs for an `Agent`, grouped so `Agent::new`'s arity stays sane
/// as configuration accumulates (it has grown every phase so far).
#[derive(Debug, Clone, Copy)]
pub struct AgentConfig {
    /// Max LLM round-trips per user turn; clamped to a minimum of 1.
    pub max_tool_iterations: u32,
    /// The model's context window, in tokens; clamped to a minimum of 1.
    pub context_tokens: u32,
    /// How edit content travels (see `EditFormat`).
    pub edit_format: EditFormat,
}

impl Default for AgentConfig {
    fn default() -> Self {
        Self {
            max_tool_iterations: 25,
            context_tokens: 8192,
            edit_format: EditFormat::Native,
        }
    }
}

#[derive(Debug, Error)]
pub enum AgentError {
    #[error("llm backend error: {0}")]
    Llm(#[from] LlmError),
    /// Reserved for a future, coarser autonomous-session budget (Phase
    /// 11c) — the per-round-trip `max_tool_iterations` cap no longer
    /// constructs this (see `AgentEvent::TurnPaused`, ROADMAP.md Phase 12
    /// Part A): hitting that cap mid-work is a resumable pause, not a
    /// failure. Kept as a real hard ceiling for whatever unattended-budget
    /// check Phase 11c adds, so an unbounded autonomous loop still has
    /// something able to say no.
    #[error("maximum tool iterations ({0}) exceeded for this turn")]
    MaxIterationsExceeded(u32),
    #[error("response exceeded the maximum allowed size and was aborted")]
    ResponseTooLarge,
}

/// Where to find the user-global `AGENTS.md` (if resolvable) and the
/// per-file token budget both the global and project files share.
pub(crate) struct AgentsFileConfig {
    pub(crate) global_path: Option<PathBuf>,
    pub(crate) budget_tokens: u32,
    pub(crate) deny_paths: Vec<PathBuf>,
    /// A config pack's instructions, `(pack name, AGENTS.md path)`, set by
    /// `Agent::set_pack_instructions` when a pack is in use here.
    pub(crate) pack: Option<(String, PathBuf)>,
}

/// `deny_paths` needed to check a reported editor-context file path before
/// surfacing it — see `Agent::refresh_editor_context`. No budget/enable
/// fields here: unlike `AGENTS.md`, there's no token-budget concept for a
/// one-line status string, and `Some`/`None` on the outer
/// `editor_context_config` field is itself the enable/disable signal,
/// mirroring `AgentsFileConfig`'s own pattern.
pub(crate) struct EditorContextConfig {
    pub(crate) deny_paths: Vec<PathBuf>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use aivyx_sandbox::NoopConfiner;
    use std::sync::Arc;
    use std::time::Duration;

    #[test]
    fn scoped_verification_config_is_cloneable_and_debug_formattable() {
        let scoped = ScopedVerificationConfig {
            spec: aivyx_tools::CommandSpec {
                name: "test_scoped".to_string(),
                program: "pytest".to_string(),
                args: vec!["{touched_paths}".to_string()],
                timeout: Duration::from_secs(30),
            },
            confiner: Arc::new(NoopConfiner),
        };
        let cloned = scoped.clone();
        assert_eq!(cloned.spec.name, "test_scoped");
        // Must not panic and must not attempt to format the confiner itself.
        let debug_text = format!("{scoped:?}");
        assert!(debug_text.contains("test_scoped"));
    }

    #[test]
    fn verification_config_carries_an_optional_scoped_config() {
        let config = VerificationConfig {
            command_name: "test".to_string(),
            max_retries: 3,
            scoped: None,
        };
        assert!(config.scoped.is_none());
    }
}
