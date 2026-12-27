//! Tool trait + execution pipeline.
//!
//! `ToolExecutor::dispatch` centralizes the permission check rather than
//! leaving it to individual `Tool::execute` impls, so a tool author can't
//! forget to gate a dangerous action. `read_file`/`write_file`/`edit_file`
//! (this pass) are the first concrete tools; shell-exec/grep/git are a
//! later pass.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use aivyx_sandbox::{ActionKind, ExecutionConfiner, PermissionGate, PermissionRequest, PermissionTarget};
use aivyx_types::{ImageData, ToolCall, ToolDefinition, ToolOutput, ToolResult};
use async_trait::async_trait;
use thiserror::Error;
use tokio_util::sync::CancellationToken;

pub mod bounded_read;
mod diff;
mod generated;
mod lsp;
mod mcp;
mod memory_topic;
mod path_resolve;
mod process;
mod pty;
mod rpc;
mod tools;
pub mod web;
pub mod wiki;

pub use aivyx_checkpoint::{DetectOutcome, GitCheckpointer, exclude_pathspecs, run_git};
pub use generated::{
    DEFAULT_GENERATED_PATTERNS, GeneratedFiles, default_generated_patterns, tracked_paths,
};

/// `git add -A` pathspecs for everything under `dir` except the deny list:
/// absolute deny paths inside `dir` (as the checkpointer excludes them) and
/// bare basename patterns (`.env`, `*.pem`) in every directory — which the
/// checkpointer's own `exclude_pathspecs` doesn't express. Shared by `/diff`
/// and `/commit` so neither shows or stages a deny-listed file.
pub fn deny_aware_pathspecs(dir: &Path, deny: &[PathBuf]) -> Vec<String> {
    let mut specs = vec![".".to_string()];
    specs.extend(exclude_pathspecs(dir, deny));
    specs.extend(
        deny.iter()
            .filter(|d| d.parent() == Some(Path::new("")))
            .filter_map(|d| d.to_str())
            .map(|pattern| format!(":(exclude,glob)**/{pattern}")),
    );
    specs
}
pub use lsp::LspClient;
pub use mcp::{McpClient, ToolInfo};
pub use path_resolve::{missing_leading_slash, resolve};
pub use process::{
    CommandSpec, ParentDeathGuard, ProcessGroup, SANDBOX_DENIAL_NOTE, SANDBOX_FAILURE_NOTE,
    die_with_parent, kill_all_process_groups, kill_process_group, mentions_permission_error,
    OutputScrub, output_in_group, run, run_noting_sandbox, sandbox_note, timed_out,
};
pub use tools::{
    CoderTextCompleter, DeleteFileTool, EditFileTool, FieldNotesProposeTool, FieldNotesReadTool,
    FindReferencesTool, GenerateImageTool,
    GenerateSvgTool, GenerateThreeDTool, GetMcpPromptTool, GitBranchTool, GitCommitTool, GitPrTool,
    GitPushTool, GitReadTool, confined_git, GlobTool, GoToDefinitionTool, GrepTool, ListMcpPromptsTool,
    ListMcpResourcesTool, LoadSkillTool, McpToolAdapter, MemoryForgetTool, MemoryReadTool,
    MemoryWriteTool, MoveFileTool, PLAYBOOK_LIST, PLAYBOOK_RUN, PatchFileTool, PlaybookListTool,
    PlaybookNotes, PlaybookRunTool, PlaybookSource, PlaybookSummary, PreparedRun, ReadFileTool,
    ReadMcpResourceTool, approval_text, is_playbook_tool, neutralise_line, neutralise_text,
    RememberPreferenceTool, ReplResizeTarget, ReplSendTool, ReplStartTool, ReplStopTool,
    RunCommandTool, RunShellTool, SetTasksTool, SharedReplSession, UpscaleImageTool, WebFetchTool,
    WebSearchTool, WriteFileTool, new_shared_repl_session,
};

#[derive(Debug, Error)]
pub enum ToolError {
    #[error("invalid arguments for tool: {0}")]
    InvalidArguments(String),
    #[error("tool execution failed: {0}")]
    ExecutionFailed(String),
    #[error("no tool registered with name: {0}")]
    NotFound(String),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
}

pub struct ToolExecutionContext {
    /// Set when the call used secrets: every tool that caps its output
    /// scrubs it first (`output_scrub`), so a value cut by the cap leaves
    /// no fragment. `None` for a call with no secret handle.
    pub scrubber: Option<Arc<aivyx_secrets::Scrubber>>,
    pub cwd: PathBuf,
    pub confiner: Arc<dyn ExecutionConfiner>,
    pub cancellation: CancellationToken,
}

impl ToolExecutionContext {
    /// The scrub a capping tool applies before it cuts its output.
    pub fn output_scrub(&self) -> Option<OutputScrub<'_>> {
        self.scrubber.as_deref().map(OutputScrub::new)
    }
}

#[async_trait]
pub trait Tool: Send + Sync {
    fn name(&self) -> &str;

    /// Whether this tool holds a secret store (resolves handles in its own
    /// input). Only `run_command` can; tests use it to check that sessions
    /// that must not resolve secrets got a store-less copy.
    fn holds_secret_store(&self) -> bool {
        false
    }

    /// Whether `{{secret:NAME}}` handles in this tool's arguments reach it
    /// as written instead of being resolved to values first. Only a tool
    /// that stores or checks the handle itself (`field_notes_propose`)
    /// says so; for every other tool a handle is resolved at dispatch.
    fn keeps_secret_handles(&self) -> bool {
        false
    }
    fn definition(&self) -> ToolDefinition;

    /// Where this call is aimed, for secret bindings. Return the target as
    /// given: an absolute path (relative paths joined onto `cwd`) without
    /// normalising — the binding check refuses paths with `.`/`..`
    /// components.
    fn secret_target(
        &self,
        _arguments: &serde_json::Value,
        _cwd: &std::path::Path,
    ) -> Option<aivyx_secrets::SecretTarget> {
        None
    }

    /// Whether this tool can mutate anything outside the agent's own
    /// session state (filesystem, processes, network). Decides whether the
    /// tool is offered to the model at all while plan mode is active — the
    /// static, argument-free counterpart of `permission_request`'s
    /// `ActionKind`. Defaults to `true` (fail-closed): a new tool stays
    /// hidden in plan mode unless it explicitly declares itself safe.
    ///
    /// Does NOT by itself decide whether a call is checkpointed — see
    /// `needs_checkpoint` below for that, separate, question.
    fn mutates_outside_session(&self) -> bool {
        true
    }

    /// Whether this tool is offered to the model while plan mode is active.
    /// Defaults to `!mutates_outside_session()`. Override to `false` for a
    /// tool that is session-safe (and so needs no checkpoint) but whose
    /// `ActionKind` the gate still denies in plan mode (`repl_send`/
    /// `repl_stop`: `Interact`), so it is never offered just to fail.
    fn plan_visible(&self) -> bool {
        !self.mutates_outside_session()
    }

    /// Whether a call to this tool should be preceded by a git checkpoint.
    /// Defaults to `mutates_outside_session()`, which is correct for every
    /// tool that actually touches the filesystem — a checkpoint exists so a
    /// mutating call can be rolled back. `web_fetch`/`web_search` are the
    /// deliberate exception: they must stay `mutates_outside_session() ==
    /// true` (network is not session-local, so plan mode must still hide
    /// them and the gate must still treat them as `ActionKind::Network`),
    /// but a network read cannot mutate the worktree, so checkpointing one
    /// only wastes a `git add -A` + `write-tree` and — because
    /// `GitCheckpointer` dedups by tree hash — can cause a network call
    /// that runs before a real edit in the same batch to be the one that
    /// "mints" the checkpoint, misattributing it as an edit in the
    /// batch-rollback notice (`agent/mod.rs`'s `batch_touched_paths`) while
    /// the real edit goes unlisted. Override this (not
    /// `mutates_outside_session`) to `false` on a tool that is gated as
    /// mutating for plan-mode purposes but never actually changes the
    /// worktree.
    fn needs_checkpoint(&self) -> bool {
        self.mutates_outside_session()
    }

    /// `Some` only for `playbook_run`: the executor runs a playbook itself
    /// (one approval for the plan, then every step through its own
    /// dispatch) instead of calling `execute`.
    fn playbook_runner(&self) -> Option<&PlaybookRunTool> {
        None
    }

    /// This tool with `extra` denied on top of its own list, for an agent
    /// that may see less. A tool that holds a deny list, because the gate
    /// can't see everything it reads, must return one; `None` means the
    /// gate's check covers it.
    fn restricted(&self, _extra: &[PathBuf]) -> Option<Arc<dyn Tool>> {
        None
    }

    /// Inspect (already schema-validated) arguments and describe the
    /// permission needed. May do a bounded read (e.g. to build a diff
    /// preview) but must not perform the actual mutating side effect.
    fn permission_request(
        &self,
        arguments: &serde_json::Value,
        cwd: &Path,
    ) -> Result<PermissionRequest, ToolError>;

    /// The argument-parsing-and-path-resolution slice of `permission_request`
    /// — just enough to compute the `(ActionKind, PermissionTarget)` pair
    /// that determines an Always-Allow cache key, with none of the
    /// additional fallible, *current-filesystem-state*-dependent checks
    /// (file exists, diff/preview content, "destination doesn't exist yet")
    /// that the full `permission_request` layers on top.
    ///
    /// This distinction matters because some tools' `permission_request`
    /// is not idempotent with respect to their own prior execution: calling
    /// it again *after* the tool already ran can fail purely because the
    /// tool's own effect changed the filesystem state being inspected (e.g.
    /// `edit_file` re-parsing `old_string` against a file that no longer
    /// contains it, `delete_file` statting a path it just removed,
    /// `move_file` statting a `from` that no longer exists). Such a tool
    /// overrides this method with just the pure parse-and-resolve step so
    /// `ToolExecutor::reconstruct_permission_request` — which only ever
    /// needs the key, never the preview — can still recompute a historical
    /// call's cache key after the call has already run.
    ///
    /// Defaults to delegating to `permission_request` and discarding
    /// everything but `action`/`target`, which is correct for any tool
    /// whose full implementation has no such execution-state dependency
    /// (e.g. `write_file`, `run_command`) — override only when it does.
    fn permission_target(
        &self,
        arguments: &serde_json::Value,
        cwd: &Path,
    ) -> Result<(ActionKind, PermissionTarget), ToolError> {
        self.permission_request(arguments, cwd)
            .map(|request| (request.action, request.target))
    }

    /// Only ever invoked by `ToolExecutor` after `PermissionGate::check`
    /// returns `Allow`/`AllowAlways`.
    async fn execute(
        &self,
        arguments: serde_json::Value,
        ctx: &ToolExecutionContext,
    ) -> Result<ToolOutput, ToolError>;

    /// How long after the user stops the turn this tool may take to finish
    /// in its own way (kill its command, say how far it got). After that the
    /// executor drops the call: a tool waiting on a server that never
    /// answers would otherwise hold the turn for good.
    fn stop_grace(&self) -> std::time::Duration {
        std::time::Duration::from_secs(3)
    }

    /// `execute`, plus images for the model to look at (at most
    /// `MAX_TOOL_IMAGES`, small previews): the agent shows them after the
    /// step's tool results when the model can take images. Defaults to
    /// `execute` with none; a tool that makes images overrides this.
    async fn execute_with_images(
        &self,
        arguments: serde_json::Value,
        ctx: &ToolExecutionContext,
    ) -> Result<(ToolOutput, Vec<ImageData>), ToolError> {
        Ok((self.execute(arguments, ctx).await?, Vec::new()))
    }
}

/// The most images one tool call (and one step) shows the model.
pub const MAX_TOOL_IMAGES: usize = 4;

#[derive(Default, Clone)]
pub struct ToolRegistry {
    tools: Vec<Arc<dyn Tool>>,
    /// See `set_verify_only`.
    verify_only: Option<Arc<dyn Tool>>,
}

impl ToolRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register(&mut self, tool: Arc<dyn Tool>) {
        self.tools.push(tool);
    }

    /// Registers `tool`, first dropping any tool of the same name.
    pub fn replace(&mut self, tool: Arc<dyn Tool>) {
        self.tools.retain(|t| t.name() != tool.name());
        self.tools.push(tool);
    }

    pub fn get(&self, name: &str) -> Option<&Arc<dyn Tool>> {
        self.tools.iter().find(|tool| tool.name() == name)
    }

    /// Fed into `ChatRequest.tools` so the model knows what it can call.
    pub fn definitions(&self) -> Vec<ToolDefinition> {
        self.tools.iter().map(|tool| tool.definition()).collect()
    }

    /// The subset of `definitions` offered while plan mode is active: only
    /// tools that cannot mutate anything outside the session. Withholding
    /// the rest (instead of offering them and denying at the gate) matters
    /// for small local models, which retry-loop on unavailable actions.
    pub fn plan_definitions(&self) -> Vec<ToolDefinition> {
        self.tools
            .iter()
            .filter(|tool| tool.plan_visible())
            .map(|tool| tool.definition())
            .collect()
    }

    /// Removes every registered tool whose name matches an entry in
    /// `names`, in place. Absent names are silently ignored — a caller
    /// excluding a tool that was never registered (e.g. because a
    /// feature flag left it out) is not an error condition.
    pub fn exclude(&mut self, names: &[&str]) {
        self.tools.retain(|tool| !names.contains(&tool.name()));
    }

    /// Denies `extra` to every tool that holds a deny list of its own
    /// (`Tool::restricted`).
    pub fn restrict(&mut self, extra: &[PathBuf]) {
        for tool in &mut self.tools {
            if let Some(restricted) = tool.restricted(extra) {
                *tool = restricted;
            }
        }
    }

    /// Registers `tool` for the agent's own `[verification]` runs only: the
    /// model isn't offered it, and a call of the model's doesn't find it.
    pub fn set_verify_only(&mut self, tool: Arc<dyn Tool>) {
        self.verify_only = Some(tool);
    }

    fn for_call(&self, call: &ToolCall) -> Option<&Arc<dyn Tool>> {
        self.get(&call.name).or_else(|| {
            self.verify_only.as_ref().filter(|tool| {
                call.source == aivyx_types::ToolCallSource::AutoVerification && tool.name() == call.name
            })
        })
    }
}

pub struct ToolExecutor {
    registry: ToolRegistry,
    gate: Arc<dyn PermissionGate>,
    confiner: Arc<dyn ExecutionConfiner>,
    /// When set, the worktree is snapshotted before every mutating tool
    /// call (see `checkpoint.rs`). `None` = disabled (config, or not a
    /// git repository).
    checkpointer: Option<Arc<GitCheckpointer>>,
    /// The directory `checkpointer` snapshots, when known. Set only by
    /// `set_checkpointer_at` — plain `set_checkpointer` leaves this `None`,
    /// which makes `Agent::run_turn`'s undo-snapshot/change-summary
    /// machinery a no-op for that executor (see `checkpoint_cwd`'s doc
    /// comment). Every production call site (the top-level agent and every
    /// delegated sub-agent/specialist/MCP session — `agent_builder.rs`,
    /// `delegate.rs`, `delegate_to_specialist.rs`, `specialist_sessions.rs`,
    /// `aivyx-mcp-server/src/session.rs`) uses `set_checkpointer_at`; plain
    /// `set_checkpointer` remains as a lower-level primitive for a caller
    /// that genuinely wants checkpoint/restore without undo-ledger
    /// tracking, but nothing in this codebase currently is one.
    checkpoint_cwd: Option<PathBuf>,
    /// The deny paths `checkpointer` excludes from its snapshots, for
    /// `worktree_tree_over`'s own staging. Set with `checkpoint_cwd`.
    checkpoint_deny_paths: Vec<PathBuf>,
    /// Whether tool-call checkpoints are failing, so the user hears about
    /// it (`take_checkpoint_failure`) instead of only the log: a failing
    /// checkpoint leaves nothing for `/undo` or a rollback to return to.
    checkpoint_health: std::sync::Mutex<CheckpointHealth>,
    /// Images tool calls returned (`Tool::execute_with_images`), by call
    /// id, until the agent takes them (`take_images`).
    images: std::sync::Mutex<std::collections::HashMap<String, Vec<ImageData>>>,
    /// Where `{{secret:NAME}}` handles in a call's arguments are resolved
    /// from. `None` = no store: a call carrying a handle is refused.
    secrets: Option<Arc<dyn aivyx_secrets::SecretStore>>,
    /// Asked after a call fetched values; whatever it returns (the store's
    /// one-time "no keyring" note) waits in `secret_notice`.
    secret_notes: Option<SecretNotes>,
    secret_notice: SecretNoticeSlot,
    /// Where successful, scrubbed tool output is recorded so a field-notes
    /// proposal can cite it, with this executor's session key. `None` =
    /// field notes are not wired in this session.
    citations: Option<(Arc<aivyx_fieldnotes::CitationLog>, String)>,
    /// The session's injection taint (the gate's and the agent's instance),
    /// which a playbook step's output flags and a playbook's network step
    /// reads. `None` (not wired): every playbook network step is put to the
    /// user, as if tainted.
    injection_taint: Option<aivyx_sandbox::InjectionTaint>,
    /// What the last playbook run's steps did, keyed by the run's call id,
    /// until the agent takes it (`take_playbook_effects`).
    playbook_effects: std::sync::Mutex<Option<(String, PlaybookRunEffects)>>,
}

/// What one playbook run's steps did to the worktree, for the agent's own
/// bookkeeping (enforced verification, batch rollback): a run's edits
/// count as edits, though the run itself is not checkpointed.
#[derive(Debug, Clone, Default)]
pub struct PlaybookRunEffects {
    /// The playbook's name.
    pub name: String,
    /// Every step call that was dispatched, in order (retries included).
    pub steps: Vec<PlaybookStepEffect>,
    /// The worktree before the run's first checkpointed step: the latest
    /// checkpoint ref right after that step's snapshot. `None` when no step
    /// was checkpointed or that snapshot failed (see `anchor_ok`).
    pub anchor: Option<String>,
    /// Whether that first snapshot succeeded (`true` when none was taken).
    pub anchor_ok: bool,
}

impl PlaybookRunEffects {
    /// Whether any step was checkpointed (a mutating step got past the
    /// gate with checkpoints on).
    pub fn checkpointed(&self) -> bool {
        self.steps.iter().any(|s| s.checkpointed)
    }
}

/// One dispatched playbook step.
#[derive(Debug, Clone)]
pub struct PlaybookStepEffect {
    /// The call as dispatched (captures substituted in).
    pub call: ToolCall,
    /// The tool returned `Ok`.
    pub ok: bool,
    /// A checkpoint was taken before it (so it got past the gate).
    pub checkpointed: bool,
}

/// How `dispatch_inner_with` asks the gate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum GateMode {
    /// A model's (or the agent's) own call: `PermissionGate::check`.
    Normal,
    /// One step of an approved playbook run. `capture_fed`: the step's
    /// input is not one the plan text showed verbatim (a captured value
    /// was substituted into it). `capture_not_plain`: some value
    /// substituted into it is not a plain token (or couldn't be told).
    Step { capture_fed: bool, capture_not_plain: bool },
}

pub type SecretNotes = Arc<dyn Fn() -> Option<String> + Send + Sync>;

/// Where a store's one-time note waits for the agent
/// (`ToolExecutor::take_secret_notice`). Shared with tools that resolve
/// secrets themselves (`run_command`'s `env`).
pub type SecretNoticeSlot = Arc<std::sync::Mutex<Option<String>>>;

/// Moves the store's note, if it has one now, into `slot`.
pub(crate) fn deliver_secret_note(notes: Option<&SecretNotes>, slot: &SecretNoticeSlot) {
    if let Some(notes) = notes
        && let Some(note) = notes()
    {
        *slot.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(note);
    }
}

/// See `ToolExecutor::checkpoint_health`.
#[derive(Default)]
struct CheckpointHealth {
    /// Whether the most recent tool-call checkpoint failed.
    failing: bool,
    /// Whether the most recent attempt made its snapshot (a cancelled one
    /// didn't, but isn't `failing`).
    last_ok: bool,
    /// The error that started the current run of failures, until taken.
    unreported: Option<String>,
    /// Checkpoint attempts that weren't cancelled, and how many of those
    /// failed, for the run report.
    attempts: u32,
    failures: u32,
}

/// Tools whose successful output is model-written, or the model's own
/// input echoed back, so a value in it is no evidence for a field note:
/// - `delegate_task`, `delegate_to_specialist`, `spawn_specialist`,
///   `query_specialist`, `close_specialist`: another model's answer;
/// - `memory_read`, `memory_write`, `memory_forget`, `remember_preference`:
///   memory the model wrote (or is writing);
/// - `set_tasks`, `decompose_task`, `verify_output`, `synthesize_results`:
///   the model's own plan and verdicts;
/// - `write_file`, `edit_file`, `patch_file`, `delete_file`, `move_file`:
///   echo the model's edit (a diff, a path);
/// - `git_commit`, `git_pr`: echo a model-written message or PR body;
/// - `generate_svg`, `generate_image`, `generate_3d`, `upscale_image`: a
///   model-prompted generation and its prompt;
/// - `playbook_list`, `playbook_run`: the operator's own playbook files and
///   a run report (each step's own output is recorded under its own tool).
///
/// A file the model wrote and then read back, or a command that echoes its
/// argument, can still be cited: citation is best-effort evidence, not
/// proof (see the security model).
/// `NOT_CITABLE_PREFIXES` adds whole families by name prefix.
pub const NOT_CITABLE: &[&str] = &[
    "delegate_task",
    "delegate_to_specialist",
    "spawn_specialist",
    "query_specialist",
    "close_specialist",
    "memory_read",
    "memory_write",
    "memory_forget",
    "remember_preference",
    "set_tasks",
    "decompose_task",
    "verify_output",
    "synthesize_results",
    "write_file",
    "edit_file",
    "patch_file",
    "delete_file",
    "move_file",
    "git_commit",
    "git_pr",
    "generate_svg",
    "generate_image",
    "generate_3d",
    "upscale_image",
    "playbook_list",
    "playbook_run",
];

/// Tool-name prefixes never citable: the field-notes tools (a fact read
/// back is no evidence for it) and every memory tool (memory the model
/// wrote).
pub const NOT_CITABLE_PREFIXES: &[&str] = &["field_notes_", "memory_"];

/// Whether a successful output of tool `name` may back a field-note
/// citation. Never a field-notes tool's own output either: a fact read back
/// from the notebook is not evidence for it, and citing it would let a
/// read-then-propose refresh a stale fact without the operator.
fn citable(name: &str) -> bool {
    !NOT_CITABLE_PREFIXES.iter().any(|p| name.starts_with(p)) && !NOT_CITABLE.contains(&name)
}

impl ToolExecutor {
    pub fn new(
        registry: ToolRegistry,
        gate: Arc<dyn PermissionGate>,
        confiner: Arc<dyn ExecutionConfiner>,
    ) -> Self {
        Self {
            registry,
            gate,
            confiner,
            checkpointer: None,
            checkpoint_cwd: None,
            checkpoint_deny_paths: Vec::new(),
            checkpoint_health: std::sync::Mutex::default(),
            images: std::sync::Mutex::default(),
            secrets: None,
            secret_notes: None,
            secret_notice: SecretNoticeSlot::default(),
            citations: None,
            injection_taint: None,
            playbook_effects: std::sync::Mutex::default(),
        }
    }

    /// What the playbook run `call_id` (a `playbook_run` call this executor
    /// dispatched last) did, removing it. `None` for any other call, or a
    /// run refused before its first step.
    pub fn take_playbook_effects(
        &self,
        call_id: &aivyx_types::ToolCallId,
    ) -> Option<PlaybookRunEffects> {
        let mut slot = self
            .playbook_effects
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match slot.take() {
            Some((id, effects)) if id == call_id.0 => Some(effects),
            other => {
                *slot = other;
                None
            }
        }
    }

    /// Shares the session's injection taint (the same instance the gate
    /// and the agent hold) with playbook runs: each step's output is
    /// scanned into it, and a network step is put to the user once it is
    /// set.
    #[must_use]
    pub fn with_injection_taint(mut self, taint: aivyx_sandbox::InjectionTaint) -> Self {
        self.injection_taint = Some(taint);
        self
    }

    /// Records every successful tool output (after the secret scrub, never
    /// an error or a denial) into `log` under `session`, so a field-notes
    /// proposal can cite what a tool showed.
    #[must_use]
    pub fn with_citations(mut self, log: Arc<aivyx_fieldnotes::CitationLog>, session: String) -> Self {
        self.citations = Some((log, session));
        self
    }

    /// Records `output` for citation when it is a success. The one place
    /// that decides what is citable: an error or a denial can echo the
    /// model's own input, so it never is. Nor is a tool whose output the
    /// model wrote itself (`citable`).
    fn record_citation(&self, call: &ToolCall, output: &ToolOutput) {
        if !citable(&call.name) {
            return;
        }
        if let (Some((log, session)), ToolOutput::Ok(text)) = (&self.citations, output) {
            log.record(session, &call.name, text, aivyx_fieldnotes::now_secs());
        }
    }

    /// Resolves secret handles in tool-call arguments from `store`. The
    /// resolved arguments live only inside one `dispatch` call.
    #[must_use]
    pub fn with_secrets(mut self, store: Arc<dyn aivyx_secrets::SecretStore>) -> Self {
        self.secrets = Some(store);
        self
    }

    /// Registers where the store's one-time operator note comes from.
    #[must_use]
    pub fn with_secret_notes(mut self, notes: SecretNotes) -> Self {
        self.secret_notes = Some(notes);
        self
    }

    /// Delivers the store's operator note into `slot` (shared with tools
    /// that resolve secrets themselves) instead of an executor-owned one.
    #[must_use]
    pub fn with_secret_notice_slot(mut self, slot: SecretNoticeSlot) -> Self {
        self.secret_notice = slot;
        self
    }

    /// The store's operator note (e.g. values kept in a file because no
    /// keyring is usable), once. The agent shows it to the user.
    pub fn take_secret_notice(&self) -> Option<String> {
        self.secret_notice
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
    }

    /// Fetches every handle's secret and resolves `call.arguments`. `Err` is
    /// the refusal text for the model (already scrubbed, never a value).
    async fn resolve_secrets(
        &self,
        tool: &dyn Tool,
        call: &ToolCall,
        cwd: &Path,
    ) -> Result<Option<aivyx_secrets::Resolved>, String> {
        let result = resolve_with_store(self.secrets.as_ref(), &call.arguments, &call.name, |v| {
            tool.secret_target(v, cwd)
        })
        .await;
        deliver_secret_note(self.secret_notes.as_ref(), &self.secret_notice);
        result
    }

    /// The confiner this executor runs tool subprocesses under — so
    /// commands that shell out on the agent's behalf outside a tool call
    /// (e.g. `/commit`) are confined the same way.
    pub fn confiner(&self) -> Arc<dyn ExecutionConfiner> {
        Arc::clone(&self.confiner)
    }

    pub fn set_checkpointer(&mut self, checkpointer: Arc<GitCheckpointer>) {
        self.checkpointer = Some(checkpointer);
    }

    /// Like `set_checkpointer`, but also remembers `cwd` so `checkpoint_cwd`
    /// and therefore the `/undo` mark-recording path (`agent/mod.rs`) can
    /// resolve checkpoint refs to commit oids. Use this everywhere a real
    /// `Agent::run_turn` will drive this executor — the top-level agent's
    /// own executor and every delegated sub-agent/specialist/MCP session's
    /// own executor alike — since without it, `checkpoint_cwd()` stays
    /// `None` and that `Agent`'s own per-turn change summary / `[git]
    /// ignore` filtering silently never runs. `deny_paths` must be the ones
    /// `checkpointer` was detected with: `checkpoint_now` verifies
    /// snapshots against a tree built with the same excludes.
    pub fn set_checkpointer_at(
        &mut self,
        cwd: PathBuf,
        deny_paths: Vec<PathBuf>,
        checkpointer: Arc<GitCheckpointer>,
    ) {
        self.checkpoint_cwd = Some(cwd);
        self.checkpoint_deny_paths = deny_paths;
        self.checkpointer = Some(checkpointer);
    }

    /// The deny paths `set_checkpointer_at` was given — the carve-outs any
    /// "everything in the worktree" git operation (e.g. `/commit`'s
    /// staging) must keep out.
    pub fn checkpoint_deny_paths(&self) -> &[PathBuf] {
        &self.checkpoint_deny_paths
    }

    /// The directory the checkpointer snapshots, if `set_checkpointer_at`
    /// was used to configure it.
    pub fn checkpoint_cwd(&self) -> Option<&Path> {
        self.checkpoint_cwd.as_deref()
    }

    /// Snapshot the worktree now (e.g. before `/undo`, so `/redo` can
    /// return to it) and return a checkpoint ref whose tree is *verified*
    /// to be the worktree's current tree — or `None` when there is no
    /// checkpointer, `set_checkpointer_at` wasn't used, or the snapshot
    /// can't be confirmed.
    ///
    /// Verification matters because `GitCheckpointer::checkpoint` swallows
    /// its own errors (a git failure, the 10 s timeout): "the newest
    /// checkpoint" may be stale. So this recomputes the worktree's tree the
    /// way the checkpointer does (a private index plus `write-tree`, with
    /// the same deny-path excludes) and returns the newest of the last few
    /// checkpoints *this checkpointer took* whose recorded tree matches —
    /// never a ref read back from `refs/aivyx/checkpoints/`, which other
    /// processes, or a confined command, can write. When the tree is
    /// unchanged since the last checkpoint (deduplicated), that earlier
    /// checkpoint is the match.
    pub async fn checkpoint_now(
        &self,
        label: &str,
        cancellation: &CancellationToken,
    ) -> Option<String> {
        /// How many of the newest checkpoints to search for the matching tree.
        const SCAN: usize = 8;
        let checkpointer = self.checkpointer.as_ref()?;
        let cwd = self.checkpoint_cwd.as_deref()?;
        checkpointer.checkpoint(label, cancellation).await;
        let tree = self
            .current_worktree_tree(cwd, checkpointer, cancellation)
            .await?;
        checkpointer
            .checkpoints()
            .into_iter()
            .rev()
            .take(SCAN)
            .find(|taken| taken.tree == tree)
            .map(|taken| taken.ref_name)
    }

    /// The tree oid of the worktree as the checkpointer would snapshot it
    /// now, staged by the checkpointer itself (so with exactly its deny
    /// path and generated-file rules) into a throwaway copy of its private
    /// index under the git dir (never the user's index).
    async fn current_worktree_tree(
        &self,
        cwd: &Path,
        checkpointer: &GitCheckpointer,
        cancellation: &CancellationToken,
    ) -> Option<String> {
        // Per-call atomic-counter suffix, mirroring `worktree_tree_over`'s
        // identical index-naming scheme -- without it, concurrent calls on
        // the same executor (e.g. multiple MCP sessions in one process
        // sharing a checkpointer) raced on this fixed per-process path,
        // each one's `git add`/`write-tree`/`remove_file` stepping on
        // another's in-flight throwaway index.
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let git_dir = run_git(cwd, &["rev-parse", "--absolute-git-dir"], &[])
            .await
            .ok()?;
        let git_dir = PathBuf::from(git_dir.trim());
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let index = git_dir.join(format!("aivyx-verify-index-{}-{n}", std::process::id()));
        // Start from a copy of the checkpointer's own index, not an empty
        // one: git keeps an already-indexed file even after it becomes
        // ignored, so only the same starting index yields the same tree the
        // checkpointer wrote — and its cached stat data spares re-hashing
        // the whole worktree on every message.
        let _ = std::fs::remove_file(&index);
        let checkpointer_index = git_dir.join("aivyx").join("index");
        // Only a regular file: `.git` is writable by confined commands, and
        // a symlink here would copy whatever it points at into `.git`.
        if std::fs::symlink_metadata(&checkpointer_index).is_ok_and(|m| m.is_file()) {
            let _ = std::fs::copy(&checkpointer_index, &index);
        }
        let tree = checkpointer.tree_in_index(&index, cancellation).await.ok();
        let _ = std::fs::remove_file(&index);
        tree
    }

    /// The tree of the worktree as it would be committed on top of `base`
    /// (a commit or tree; `None` for a repository with no commits) — for
    /// `/diff` and `/commit`, not for checkpoints. Unlike a checkpoint, a
    /// file `base` tracks that is now ignored or under a deny path keeps
    /// its `base` version instead of vanishing (it is never staged, but the
    /// index is seeded from `base`), so a clean worktree yields exactly
    /// `base`'s tree. Uses a throwaway index under the git dir, removed
    /// afterwards; `None` without `set_checkpointer_at` or on a git failure.
    pub async fn worktree_tree_over(&self, base: Option<&str>) -> Option<String> {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let cwd = self.checkpoint_cwd.as_deref()?;
        let git_dir = run_git(cwd, &["rev-parse", "--absolute-git-dir"], &[])
            .await
            .ok()?;
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let index = PathBuf::from(git_dir.trim())
            .join(format!("aivyx-diff-index-{}-{n}", std::process::id()));
        let _ = std::fs::remove_file(&index);
        let index_str = index.to_str()?.to_string();
        let env = [("GIT_INDEX_FILE", index_str.as_str())];
        let mut add_args: Vec<String> = vec!["add".into(), "-A".into(), "--".into()];
        add_args.extend(deny_aware_pathspecs(cwd, &self.checkpoint_deny_paths));
        let add_args: Vec<&str> = add_args.iter().map(String::as_str).collect();
        let seeded = match base {
            Some(base) => run_git(cwd, &["read-tree", base], &env).await.is_ok(),
            None => true,
        };
        let tree = if seeded && run_git(cwd, &add_args, &env).await.is_ok() {
            run_git(cwd, &["write-tree"], &env).await.ok()
        } else {
            None
        };
        let _ = std::fs::remove_file(&index);
        Some(tree?.trim().to_string()).filter(|t| !t.is_empty())
    }

    /// The error from the first tool-call checkpoint that failed since
    /// the last one that succeeded, once: further failures in a row stay
    /// in the log (one broken repository failed 87 in a row), and a
    /// success followed by a new failure reports again.
    pub fn take_checkpoint_failure(&self) -> Option<String> {
        self.checkpoint_health
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .unreported
            .take()
    }

    /// Whether the checkpoint `dispatch` last took (before the most recent
    /// call it checkpointed) worked. When it didn't, `latest_checkpoint_ref`
    /// is an older state than "right before that call", so restoring to it
    /// would also throw away whatever came between.
    pub fn last_checkpoint_ok(&self) -> bool {
        self.checkpoint_health
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .last_ok
    }

    /// Tool-call checkpoint attempts so far and how many failed; cancelled
    /// attempts count as neither.
    pub fn checkpoint_counts(&self) -> (u32, u32) {
        let health = self
            .checkpoint_health
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        (health.attempts, health.failures)
    }

    /// Whether `dispatch` checkpoints a call to `tool_name` before running
    /// it once the gate allows it: the tool exists, its `needs_checkpoint()`
    /// is true, and a checkpointer is configured. Lets `Agent` decide per
    /// call whether a successful result has a pre-call snapshot, without
    /// inferring it from a newly minted ref (which a deduplicated snapshot
    /// never produces).
    pub fn needs_checkpoint(&self, tool_name: &str) -> bool {
        self.checkpointer.is_some()
            && self
                .registry
                .get(tool_name)
                .is_some_and(|tool| tool.needs_checkpoint())
    }

    /// The most recent checkpoint ref, or `None` if no checkpointer is
    /// configured (checkpointing disabled, or `cwd` isn't a git repo) or
    /// none has been taken yet. `Agent` (Phase 11c's autonomous discard
    /// path) uses this to remember "state right before the first unverified
    /// edit" without needing to know `GitCheckpointer` exists.
    pub async fn latest_checkpoint_ref(&self, cancellation: &CancellationToken) -> Option<String> {
        self.checkpointer.as_ref()?.latest_ref(cancellation).await
    }

    /// Restores the worktree to `ref_name` — see
    /// `GitCheckpointer::restore_to` for exactly what that means. `Err` if
    /// no checkpointer is configured (nothing to restore from) or the
    /// underlying git operation fails.
    pub async fn restore_to_checkpoint(
        &self,
        ref_name: &str,
        cancellation: &CancellationToken,
    ) -> Result<(), String> {
        let checkpointer = self
            .checkpointer
            .as_ref()
            .ok_or("no checkpointer is configured")?;
        checkpointer.restore_to(ref_name, cancellation).await
    }

    pub fn definitions(&self) -> Vec<ToolDefinition> {
        self.registry.definitions()
    }

    /// See `ToolRegistry::plan_definitions`.
    pub fn plan_definitions(&self) -> Vec<ToolDefinition> {
        self.registry.plan_definitions()
    }

    /// Rebuilds the `(action, target)` pair a historical `ToolCall` (e.g.
    /// one about to be dropped from history by compaction) would have
    /// produced, by replaying it through `tool.permission_target` — the
    /// same pure parse-and-resolve step `dispatch_inner`'s own call to
    /// `tool.permission_request` runs internally before layering any
    /// execution-state-dependent checks on top. This is what makes the
    /// resulting `PermissionKey` provably identical to whatever key was
    /// cached for the original call: it isn't a hand-rolled reconstruction
    /// that merely mirrors that logic, it's a second call to the same
    /// underlying derivation with the same recorded arguments and the same
    /// `cwd`. Deliberately calls `permission_target`, not
    /// `permission_request`, directly: several tools' full
    /// `permission_request` (`edit_file`, `delete_file`, `move_file`,
    /// `patch_file`) re-derives its result from *current* filesystem state
    /// that the tool's own prior execution already changed (e.g. `edit_file`
    /// re-matching `old_string` against a file that no longer contains it),
    /// so calling `permission_request` here would spuriously fail for
    /// exactly the calls this function most needs to succeed for — see Task
    /// 8 review Finding 1 (security audit, 2026-09-16).
    ///
    /// Builds a minimal `PermissionRequest` around that pair — `preview`/
    /// `diff` are `None` and `arguments_preview` is the raw call arguments,
    /// since eviction only ever needs `action`/`target` (what
    /// `PermissionKey::from_request` reads) and never renders anything to a
    /// human.
    ///
    /// `None` if the tool is no longer registered, or its arguments no
    /// longer parse against it (e.g. `run_command` naming an
    /// `allowed_commands` entry removed from config since the call was
    /// made) — both rare. The caller should log when this happens: unlike
    /// the case this used to (incorrectly) claim, there generally *is*
    /// something worth evicting in this situation, since a cached
    /// Always-Allow entry doesn't disappear just because reconstruction
    /// failed to name it.
    pub fn reconstruct_permission_request(
        &self,
        call: &ToolCall,
        cwd: &Path,
    ) -> Option<PermissionRequest> {
        let tool = self.registry.for_call(call)?;
        let (action, target) = tool.permission_target(&call.arguments, cwd).ok()?;
        Some(PermissionRequest {
            tool_name: call.name.clone(),
            action,
            target,
            arguments_preview: call.arguments.clone(),
            preview: None,
            diff: None,
        })
    }

    /// Evicts a cached Always-Allow decision matching `request`, if any —
    /// see `PermissionGate::forget_always_allow`.
    pub fn forget_permission(&self, request: &PermissionRequest) {
        self.gate.forget_always_allow(request);
    }

    pub async fn dispatch(
        &self,
        call: ToolCall,
        cwd: &std::path::Path,
        cancellation: CancellationToken,
    ) -> ToolResult {
        let output = self.dispatch_inner(&call, cwd, cancellation).await;
        let output = output.unwrap_or_else(|err| ToolOutput::Error(err.to_string()));
        ToolResult {
            call_id: call.id,
            output,
        }
    }

    async fn dispatch_inner(
        &self,
        call: &ToolCall,
        cwd: &std::path::Path,
        cancellation: CancellationToken,
    ) -> Result<ToolOutput, ToolError> {
        self.dispatch_inner_with(call, cwd, cancellation, GateMode::Normal).await
    }

    /// Why the file a call names may not even be read, if it may not. A read
    /// is allowed or refused, never asked about.
    async fn refuses_to_show(
        &self,
        tool: &dyn Tool,
        arguments: &serde_json::Value,
        cwd: &Path,
    ) -> Option<String> {
        let (_, target) = tool.permission_target(arguments, cwd).ok()?;
        let request = PermissionRequest {
            tool_name: tool.name().to_string(),
            action: ActionKind::Read,
            target,
            arguments_preview: serde_json::Value::Null,
            preview: None,
            diff: None,
        };
        match self.gate.check(&request).await {
            aivyx_sandbox::PermissionDecision::Deny(reason) => {
                Some(reason.unwrap_or_else(|| "the file can't be read".to_string()))
            }
            _ => None,
        }
    }

    pub(crate) async fn dispatch_inner_with(
        &self,
        call: &ToolCall,
        cwd: &std::path::Path,
        cancellation: CancellationToken,
        mode: GateMode,
    ) -> Result<ToolOutput, ToolError> {
        let tool = self
            .registry
            .for_call(call)
            .ok_or_else(|| ToolError::NotFound(call.name.clone()))?;
        if tool.playbook_runner().is_some() || is_playbook_tool(&call.name) {
            if let GateMode::Step { .. } = mode {
                // Also refused at plan time; this is the executor's own stop.
                return Ok(ToolOutput::Denied(
                    "a playbook cannot start another playbook".to_string(),
                ));
            }
            if let Some(runner) = tool.playbook_runner() {
                return self.dispatch_playbook(runner, call, cwd, cancellation).await;
            }
        }

        // No tool takes anything but an object. A tool that ignores what it
        // can't read would run as if called with nothing.
        if !call.arguments.is_object() {
            let why = match &call.arguments {
                serde_json::Value::String(text) => {
                    match serde_json::from_str::<serde_json::Value>(text) {
                        Err(err) => format!(" ({err})"),
                        Ok(_) => String::new(),
                    }
                }
                _ => String::new(),
            };
            return Ok(ToolOutput::Error(format!(
                "`{}` was not run: its arguments must be one valid JSON object{why}. Send the \
                 call again with corrected arguments.",
                call.name
            )));
        }

        // Handles are resolved only for the tool call itself; everything the
        // tool, the prompt or the gate can say about the resolved arguments
        // is scrubbed on the way out. The model's original call is never
        // touched.
        let mut resolved_args = None;
        let mut used: Vec<String> = Vec::new();
        let mut scrubber = Arc::new(aivyx_secrets::Scrubber::default());
        if !tool.keeps_secret_handles() && aivyx_secrets::contains_handle(&call.arguments) {
            match self.resolve_secrets(tool.as_ref(), call, cwd).await {
                Ok(Some(r)) => {
                    resolved_args = Some(r.input);
                    used = r.used;
                    scrubber = Arc::new(r.scrubber);
                }
                Ok(None) => {}
                Err(text) => return Ok(ToolOutput::Denied(text)),
            }
        }
        let arguments = resolved_args.as_ref().unwrap_or(&call.arguments);

        let mut permission_request = match tool.permission_request(arguments, cwd) {
            Ok(request) => request,
            Err(err) => {
                // An edit or patch that doesn't fit is found out here, before
                // the gate is asked, and its error quotes the file.
                if let Some(refusal) = self.refuses_to_show(tool.as_ref(), arguments, cwd).await {
                    return Ok(ToolOutput::Denied(scrubber.scrub_str(&refusal)));
                }
                return Err(scrub_error(&scrubber, err));
            }
        };
        if !scrubber.is_empty() {
            // A file path can't carry a secret: the gate's path checks and
            // the Always-Allow cache key on it, and it can't be shown.
            if request_path_carries_secret(&scrubber, &permission_request) {
                tracing::info!(tool = %call.name, secrets = ?used, "secret refused: in a file path");
                return Ok(ToolOutput::Denied(
                    "secret handles can't be used in a file path".to_string(),
                ));
            }
            scrub_request(&scrubber, &mut permission_request);
        }

        use aivyx_sandbox::PermissionDecision;
        let ask = match mode {
            GateMode::Normal => true,
            GateMode::Step { capture_fed, capture_not_plain } => {
                self.step_needs_prompt(&permission_request, capture_fed, capture_not_plain)
            }
        };
        let decision = if ask {
            aivyx_sandbox::CURRENT_TOOL_CALL_ID
                .scope(call.id.0.clone(), self.gate.check(&permission_request))
                .await
        } else {
            aivyx_sandbox::CURRENT_TOOL_CALL_ID
                .scope(call.id.0.clone(), self.gate.check_preapproved(&permission_request))
                .await
        };
        match decision {
            PermissionDecision::Allow | PermissionDecision::AllowAlways => {}
            PermissionDecision::Deny(reason) => {
                // The gate's reason (plan mode, deny_paths, user refusal)
                // gives the model something to adapt to; without one, fall
                // back to the generic message.
                return Ok(ToolOutput::Denied(scrubber.scrub_str(&reason.unwrap_or_else(
                    || format!("permission denied for tool `{}`", call.name),
                ))));
            }
        }

        // Snapshot the worktree before anything that can actually mutate
        // it — after the gate (denied calls change nothing worth
        // checkpointing), before the effect. Best-effort: a failed
        // checkpoint logs, is kept for `take_checkpoint_failure`, and the
        // call proceeds. Deliberately
        // `needs_checkpoint()`, not `mutates_outside_session()`: the latter
        // also drives plan-mode filtering and must stay `true` for
        // `web_fetch`/`web_search` (network is not session-local), but
        // those two never touch the worktree, so checkpointing them would
        // be pure waste and — worse — can cause a network call to
        // misattribute itself as the "edit" a later rollback undoes (see
        // `needs_checkpoint`'s doc comment on the `Tool` trait).
        if tool.needs_checkpoint()
            && let Some(checkpointer) = &self.checkpointer
        {
            let outcome = checkpointer.try_checkpoint(&call.name, &cancellation).await;
            let mut health = self
                .checkpoint_health
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            health.last_ok = outcome.is_ok();
            match outcome {
                Ok(()) => {
                    health.failing = false;
                    health.attempts += 1;
                }
                // A cancelled snapshot isn't a broken one.
                Err(_) if cancellation.is_cancelled() => {}
                Err(err) => {
                    health.attempts += 1;
                    health.failures += 1;
                    tracing::warn!(tool = %call.name, error = %err, "checkpoint failed (tool call proceeds)");
                    if !health.failing {
                        health.failing = true;
                        health.unreported = Some(err);
                    }
                }
            }
        }

        let ctx = ToolExecutionContext {
            scrubber: (!used.is_empty()).then(|| Arc::clone(&scrubber)),
            cwd: cwd.to_path_buf(),
            confiner: Arc::clone(&self.confiner),
            cancellation,
        };

        let executed = {
            let stopped = async {
                ctx.cancellation.cancelled().await;
                tokio::time::sleep(tool.stop_grace()).await;
            };
            tokio::select! {
                biased;
                done = tool.execute_with_images(arguments.clone(), &ctx) => done,
                _ = stopped => Err(ToolError::ExecutionFailed("the call was cancelled".to_string())),
            }
        };
        drop(resolved_args);
        // The value was sent whether or not the tool succeeded.
        if !used.is_empty() {
            tracing::info!(tool = %call.name, secrets = ?used, "secret used");
            if let Some(store) = &self.secrets {
                for name in &used {
                    // Best-effort bookkeeping.
                    let _ = store.touch(name).await;
                }
            }
        }
        let (output, images) = executed.map_err(|e| scrub_error(&scrubber, e))?;
        if !images.is_empty() {
            self.images
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(call.id.0.clone(), images.into_iter().take(MAX_TOOL_IMAGES).collect());
        }
        if used.is_empty() {
            self.record_citation(call, &output);
            return Ok(output);
        }
        let output = match output {
            ToolOutput::Ok(s) => ToolOutput::Ok(scrubber.scrub_str(&s)),
            ToolOutput::Error(s) => ToolOutput::Error(scrubber.scrub_str(&s)),
            ToolOutput::Denied(s) => ToolOutput::Denied(scrubber.scrub_str(&s)),
        };
        self.record_citation(call, &output);
        Ok(output)
    }

    /// Whether a playbook step goes to the user after all (`check`)
    /// instead of riding on the run's approval (`check_preapproved`):
    /// (a) a network request once the session is flagged for prompt
    /// injection (by now, including by an earlier step of this run), or
    /// with no taint wired at all (fail closed); (b) an input the plan did
    /// not show verbatim (a captured value was substituted in) aimed at a
    /// file that runs code later; (c) a command (a `Command` target, an
    /// `Execute` or an MCP tool call) once the session is flagged; (d) a
    /// command fed a captured value that is not a plain token (or whose
    /// values couldn't be told apart). Every deny tier applies either way.
    fn step_needs_prompt(
        &self,
        request: &PermissionRequest,
        capture_fed: bool,
        capture_not_plain: bool,
    ) -> bool {
        let tainted = self.injection_taint.as_ref().is_none_or(|t| t.current().is_some());
        let command = matches!(request.action, ActionKind::Execute | ActionKind::McpTool)
            || matches!(request.target, PermissionTarget::Command { .. });
        (request.action == ActionKind::Network && tainted)
            || (capture_fed && aivyx_sandbox::runs_code_later_for_request(request).is_some())
            || (command && tainted)
            || (command && capture_fed && capture_not_plain)
    }

    /// `playbook_run`: plan once, one permission request whose preview is
    /// the plan text, then that very plan's steps, each through
    /// `dispatch_inner_with` (deny paths, plan mode, the autonomous-mode
    /// denials, sandbox, checkpoints, secrets and scrubbing all apply).
    async fn dispatch_playbook(
        &self,
        runner: &PlaybookRunTool,
        call: &ToolCall,
        cwd: &Path,
        cancellation: CancellationToken,
    ) -> Result<ToolOutput, ToolError> {
        *self.playbook_effects.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        if cancellation.is_cancelled() {
            return Ok(ToolOutput::Error("cancelled before the playbook started".to_string()));
        }
        // An unattended run that has ingested flagged content is paused for
        // human review: no run starts, before the file is even read.
        if runner.autonomous_active()
            && let Some(finding) =
                self.injection_taint.as_ref().and_then(aivyx_sandbox::InjectionTaint::current)
        {
            return Ok(ToolOutput::Denied(aivyx_sandbox::injection_pause_denial(&finding.source)));
        }
        // Every secret value, for the approval text, the captures and the
        // report. Fails closed: a store that can't be read could hide a
        // value in plain sight.
        let scrubber = match &self.secrets {
            Some(store) => match aivyx_fieldnotes::scrubber_from(store.as_ref()).await {
                Ok(s) => s,
                Err(_) => {
                    tracing::warn!("secret store: reading failed (playbook_run)");
                    deliver_secret_note(self.secret_notes.as_ref(), &self.secret_notice);
                    return Ok(ToolOutput::Error(
                        "the secret store could not be read, so no playbook can run".to_string(),
                    ));
                }
            },
            None => aivyx_secrets::Scrubber::default(),
        };
        deliver_secret_note(self.secret_notes.as_ref(), &self.secret_notice);
        let known = |name: &str| self.registry.get(name).is_some();
        let prepared = match runner.prepare(&call.arguments, &known, &scrubber).await {
            Ok(p) => p,
            Err(refusal) => return Ok(ToolOutput::Error(refusal)),
        };

        use aivyx_sandbox::PermissionDecision;
        let decision = aivyx_sandbox::CURRENT_TOOL_CALL_ID
            .scope(call.id.0.clone(), self.gate.check(&prepared.request))
            .await;
        match decision {
            PermissionDecision::Allow => {}
            PermissionDecision::AllowAlways => {
                // One approval is for one run: never remembered.
                self.gate.forget_always_allow(&prepared.request);
            }
            PermissionDecision::Deny(reason) => {
                return Ok(ToolOutput::Denied(scrubber.scrub_str(&reason.unwrap_or_else(
                    || format!("permission denied for tool `{}`", call.name),
                ))));
            }
        }
        // The approval is bound to the plan it showed: the plan run is the
        // one object planned above, never re-read. Defence in depth: as
        // written this can't fail (both sides render the same `Plan` with
        // the same scrubber); it is here so a later change that re-plans
        // between the prompt and the run can't run something else.
        if prepared.request.preview.as_deref()
            != Some(approval_text(&prepared.plan, &scrubber).as_str())
        {
            return Ok(ToolOutput::Error(
                "the playbook changed after it was approved; ask again".to_string(),
            ));
        }

        let steps = PlaybookSteps {
            executor: self,
            plan: &prepared.plan,
            cwd,
            cancellation: cancellation.clone(),
            parent: call,
            next: std::sync::atomic::AtomicUsize::new(0),
            stderr: std::sync::Mutex::new(Vec::new()),
            refused: std::sync::atomic::AtomicBool::new(false),
            effects: tokio::sync::Mutex::new(PlaybookRunEffects {
                name: prepared.plan.name.clone(),
                anchor_ok: true,
                ..PlaybookRunEffects::default()
            }),
        };
        let cancelled = || cancellation.is_cancelled();
        let mut report = aivyx_playbooks::run(&prepared.plan, &steps, &scrubber, &cancelled).await;
        steps.add_stderr_tails(&mut report, &scrubber);
        let effects = std::mem::take(&mut *steps.effects.lock().await);
        *self.playbook_effects.lock().unwrap_or_else(std::sync::PoisonError::into_inner) =
            Some((call.id.0.clone(), effects));
        let text = scrubber.scrub_str(&report.text());
        Ok(match report.outcome {
            aivyx_playbooks::RunOutcome::Succeeded => ToolOutput::Ok(text),
            _ => ToolOutput::Error(text),
        })
    }

    /// The images the call `call_id` returned, if any, removing them.
    pub fn take_images(&self, call_id: &aivyx_types::ToolCallId) -> Vec<ImageData> {
        self.images
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&call_id.0)
            .unwrap_or_default()
    }
}

/// Runs one playbook's steps through the executor that started it.
struct PlaybookSteps<'a> {
    executor: &'a ToolExecutor,
    plan: &'a aivyx_playbooks::Plan,
    cwd: &'a Path,
    cancellation: CancellationToken,
    parent: &'a ToolCall,
    next: std::sync::atomic::AtomicUsize,
    /// Per call, in order (retries included): a command step's stderr,
    /// which its checks and captures never see.
    stderr: std::sync::Mutex<Vec<Option<String>>>,
    /// The attempt just run was refused (denied by the gate, or a nested
    /// playbook): no retry would change that, so `should_retry` says no.
    refused: std::sync::atomic::AtomicBool,
    /// What the steps did, for `ToolExecutor::take_playbook_effects`.
    effects: tokio::sync::Mutex<PlaybookRunEffects>,
}

impl PlaybookSteps<'_> {
    /// A failed command step's report shows the end of its stderr after
    /// the end of its stdout (still the last `OUTPUT_TAIL_BYTES`), so it
    /// says why. Calls map to steps by their attempt counts.
    fn add_stderr_tails(&self, report: &mut aivyx_playbooks::Report, scrubber: &aivyx_secrets::Scrubber) {
        let stderr = std::mem::take(
            &mut *self.stderr.lock().unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        let mut calls = stderr.into_iter();
        for step in &mut report.steps {
            let last = calls.by_ref().take(step.attempts as usize).last().flatten();
            if step.passed {
                continue;
            }
            if let Some(err) = last.filter(|e| !e.trim().is_empty()) {
                let both = format!("{}\n--- stderr ---\n{}", step.output_tail, scrubber.scrub_str(&err));
                step.output_tail = tail_bytes(&both, aivyx_playbooks::OUTPUT_TAIL_BYTES);
            }
        }
    }
}

/// The last `max` bytes of `s`, on a character boundary.
fn tail_bytes(s: &str, max: usize) -> String {
    let mut start = s.len().saturating_sub(max);
    while !s.is_char_boundary(start) {
        start += 1;
    }
    s[start..].to_string()
}

#[async_trait]
impl aivyx_playbooks::StepExecutor for PlaybookSteps<'_> {
    async fn execute(&self, tool: &str, input: serde_json::Value) -> aivyx_playbooks::StepOutcome {
        // A call refused before it starts still takes its stderr slot, so
        // the calls keep mapping to steps by their attempt counts.
        let fail = |text: &str| {
            self.stderr.lock().unwrap_or_else(std::sync::PoisonError::into_inner).push(None);
            aivyx_playbooks::StepOutcome { ok: false, exit: None, text: text.to_string() }
        };
        // No step tool starts after a cancel (the crate also checks
        // between steps; this covers a retry).
        if self.cancellation.is_cancelled() {
            return fail("cancelled before this step started");
        }
        if is_playbook_tool(tool) {
            self.refused.store(true, std::sync::atomic::Ordering::Relaxed);
            return fail("a playbook cannot start another playbook");
        }
        // Not capture-fed when the plan text showed this exact call: a
        // step without `{{var:…}}` arrives as planned. Otherwise the values
        // substituted in are read back by aligning the input with every
        // planned template for this tool; any non-plain value, or an input
        // that fits no template unambiguously, counts as not plain.
        let (mut capture_fed, mut fits, mut not_plain) = (true, false, false);
        for planned in self.plan.steps.iter().filter(|p| p.step.tool == tool) {
            match tools::substituted_values(&planned.step.input, &input) {
                Some(values) if values.is_empty() => capture_fed = false,
                Some(values) => {
                    fits = true;
                    not_plain |= !values.iter().all(|v| tools::plain_token(v));
                }
                None => {}
            }
        }
        let capture_not_plain = !fits || not_plain;
        let n = self.next.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
        let call = ToolCall {
            id: aivyx_types::ToolCallId(format!("{}.step{n}", self.parent.id.0)),
            name: tool.to_string(),
            arguments: input,
            source: self.parent.source,
        };
        let (attempts_before, _) = self.executor.checkpoint_counts();
        let output = self
            .executor
            .dispatch_inner_with(
                &call,
                self.cwd,
                self.cancellation.clone(),
                GateMode::Step { capture_fed, capture_not_plain },
            )
            .await
            .unwrap_or_else(|err| ToolOutput::Error(err.to_string()));
        // A snapshot was attempted for this step only if it got past the
        // gate to a tool that can change the worktree.
        let checkpointed = self.executor.checkpoint_counts().0 > attempts_before;
        {
            let mut effects = self.effects.lock().await;
            if checkpointed && !effects.checkpointed() {
                effects.anchor_ok = self.executor.last_checkpoint_ok();
                effects.anchor = if effects.anchor_ok {
                    self.executor.latest_checkpoint_ref(&self.cancellation).await
                } else {
                    None
                };
            }
            effects.steps.push(PlaybookStepEffect {
                call: call.clone(),
                ok: matches!(output, ToolOutput::Ok(_)),
                checkpointed,
            });
        }
        // A step's images are not shown to anyone.
        drop(self.executor.take_images(&call.id));
        if matches!(output, ToolOutput::Denied(_)) {
            self.refused.store(true, std::sync::atomic::Ordering::Relaxed);
        }
        let (ok, text) = match output {
            ToolOutput::Ok(t) => (true, t),
            ToolOutput::Error(t) | ToolOutput::Denied(t) => (false, t),
        };
        // The agent scans the report only after the whole run; a later
        // step must already see what an earlier one brought in.
        if let Some(taint) = &self.executor.injection_taint
            && let Some(finding) =
                aivyx_sandbox::scan_for_injection_markers(&text, &format!("playbook step ({tool})"))
        {
            taint.flag(finding);
        }
        // A command step's checks and captures read its stdout: not the
        // `exit status` header (that is `exit`), not stderr (kept for the
        // report of a failed step).
        let command = if ok && matches!(tool, "run_command" | "run_shell") {
            tools::command_output(&text)
        } else {
            None
        };
        let (exit, text, stderr) = match command {
            Some(c) => (c.exit, c.stdout, Some(c.stderr)),
            None => (if ok { tools::exit_status(&text) } else { None }, text, None),
        };
        self.stderr.lock().unwrap_or_else(std::sync::PoisonError::into_inner).push(stderr);
        aivyx_playbooks::StepOutcome { ok, exit, text }
    }

    /// A refused step is final: the user isn't asked again and a deny
    /// rule won't change, so it fails now and its `on_fail` decides.
    fn should_retry(&self, _report: &aivyx_playbooks::StepReport) -> bool {
        !self.refused.swap(false, std::sync::atomic::Ordering::Relaxed)
    }

    /// A refusal on a step's last attempt (no retry asked about) is never
    /// read as the next step's.
    fn step_finished(&self, _report: &aivyx_playbooks::StepReport) {
        self.refused.store(false, std::sync::atomic::Ordering::Relaxed);
    }
}

/// Fetches the secret behind every handle in `input` from `store` (none =
/// refuse) and resolves it for `tool_name`. The binding's tool list is
/// checked from the metadata before any value is read. `Err` is the
/// refusal text for the model (already scrubbed, never a value). Shared by
/// the executor (the model's arguments) and tools that resolve handles in
/// their own operator-configured input (`run_command`'s `env`).
pub(crate) async fn resolve_with_store(
    store: Option<&Arc<dyn aivyx_secrets::SecretStore>>,
    input: &serde_json::Value,
    tool_name: &str,
    target_of: impl Fn(&serde_json::Value) -> Option<aivyx_secrets::SecretTarget>,
) -> Result<Option<aivyx_secrets::Resolved>, String> {
    let names = aivyx_secrets::find_handles(input)
        .map_err(|e| aivyx_secrets::Refusal::Malformed(e.to_string()).to_string())?;
    let mut fetched = std::collections::HashMap::new();
    let mut infos = Vec::new();
    if let Some(store) = store {
        infos = match store.list().await {
            Ok(infos) => infos,
            Err(_) => {
                // Fail closed with no error text (a backend could quote
                // a value); not "no secret named", which would mislead.
                tracing::warn!("secret store: listing failed");
                return Err(format!(
                    "secret store: listing failed (needed for {})",
                    names.join(", ")
                ));
            }
        };
        // Tool binding first, from the metadata alone: a call that will
        // be refused on it never reads a value.
        for name in &names {
            if let Some(info) = infos.iter().find(|i| &i.name == name)
                && !info.binding.allows_tool(tool_name)
            {
                let refusal = aivyx_secrets::Refusal::Tool {
                    name: name.clone(),
                    tool: tool_name.to_string(),
                    bound_here: aivyx_secrets::substitute::bound_here(&infos, tool_name),
                };
                tracing::info!(tool = %tool_name, secret = ?refusal.secret(), reason = refusal.reason(), "secret refused");
                return Err(refusal.to_string());
            }
        }
        for name in &names {
            if !infos.iter().any(|i| &i.name == name) {
                continue;
            }
            match store.get(name).await {
                Ok(Some(entry)) => {
                    fetched.insert(name.clone(), entry);
                }
                Ok(None) => {}
                Err(_) => {
                    // The error's text is not logged or shown: a
                    // backend could quote what it read.
                    tracing::warn!(secret = %name, "secret store: read failed");
                    return Err(format!("secret store: reading `{name}` failed"));
                }
            }
        }
    }
    let pairs: Vec<(&str, &str)> = fetched
        .iter()
        .map(|(n, (_, v))| (n.as_str(), v.expose()))
        .collect();
    let refusal_scrub = aivyx_secrets::Scrubber::new(&pairs);
    use aivyx_secrets::Refusal;
    let refusal = match aivyx_secrets::resolve(input, tool_name, &fetched, target_of) {
        Ok(r) => return Ok(r),
        Err(Refusal::Unknown { name, tool, .. }) => Refusal::Unknown {
            bound_here: aivyx_secrets::substitute::bound_here(&infos, &tool),
            name,
            tool,
        },
        Err(Refusal::Tool { name, tool, .. }) => Refusal::Tool {
            bound_here: aivyx_secrets::substitute::bound_here(&infos, &tool),
            name,
            tool,
        },
        Err(other) => other,
    };
    tracing::info!(tool = %tool_name, secret = ?refusal.secret(), reason = refusal.reason(), "secret refused");
    Err(refusal_scrub.scrub_str(&refusal.to_string()))
}

/// Re-wraps `err` with its message scrubbed (a tool error can quote the
/// resolved arguments).
pub(crate) fn scrub_error(scrubber: &aivyx_secrets::Scrubber, err: ToolError) -> ToolError {
    if scrubber.is_empty() {
        return err;
    }
    match err {
        ToolError::InvalidArguments(m) => ToolError::InvalidArguments(scrubber.scrub_str(&m)),
        ToolError::ExecutionFailed(m) => ToolError::ExecutionFailed(scrubber.scrub_str(&m)),
        ToolError::NotFound(m) => ToolError::NotFound(scrubber.scrub_str(&m)),
        ToolError::Io(e) => ToolError::Io(std::io::Error::new(
            e.kind(),
            scrubber.scrub_str(&e.to_string()),
        )),
    }
}

/// Whether the request's path target (either side of a move) contains a
/// substituted value.
fn request_path_carries_secret(
    scrubber: &aivyx_secrets::Scrubber,
    request: &PermissionRequest,
) -> bool {
    let changed = |p: &Path| {
        let text = p.to_string_lossy();
        scrubber.scrub_str(&text) != *text
    };
    match &request.target {
        PermissionTarget::Path(p) => changed(p),
        PermissionTarget::Move { from, to } => changed(from) || changed(to),
        PermissionTarget::Command { .. } | PermissionTarget::Other(_) => false,
    }
}

/// Scrubs what a permission prompt shows: the arguments preview, the
/// preview text, the diffs and command/other targets. Path targets stay as
/// they are (a secret in a path shows scrubbed in the preview only).
fn scrub_request(scrubber: &aivyx_secrets::Scrubber, request: &mut PermissionRequest) {
    scrubber.scrub_value(&mut request.arguments_preview);
    if let Some(p) = &mut request.preview {
        *p = scrubber.scrub_str(p);
    }
    if let Some(d) = &mut request.diff {
        d.old_content = scrubber.scrub_str(&d.old_content);
        d.new_content = scrubber.scrub_str(&d.new_content);
    }
    match &mut request.target {
        PermissionTarget::Command { program, args } => {
            *program = scrubber.scrub_str(program);
            for a in args {
                *a = scrubber.scrub_str(a);
            }
        }
        PermissionTarget::Other(s) => *s = scrubber.scrub_str(s),
        PermissionTarget::Path(_) | PermissionTarget::Move { .. } => {}
    }
}

#[cfg(test)]
mod playbook_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use aivyx_sandbox::PlanMode;

    /// Returns one image with its output, like `generate_image`.
    struct OneImage;

    #[async_trait]
    impl Tool for OneImage {
        fn name(&self) -> &str {
            "one_image"
        }
        fn definition(&self) -> ToolDefinition {
            ToolDefinition {
                name: "one_image".to_string(),
                description: "test".to_string(),
                parameters_schema: serde_json::json!({}),
            }
        }
        fn mutates_outside_session(&self) -> bool {
            false
        }
        fn permission_request(
            &self,
            _arguments: &serde_json::Value,
            _cwd: &Path,
        ) -> Result<PermissionRequest, ToolError> {
            Ok(PermissionRequest {
                tool_name: "one_image".to_string(),
                action: aivyx_sandbox::ActionKind::Read,
                target: aivyx_sandbox::PermissionTarget::Other("test".to_string()),
                arguments_preview: serde_json::json!({}),
                preview: None,
                diff: None,
            })
        }
        async fn execute(
            &self,
            _arguments: serde_json::Value,
            _ctx: &ToolExecutionContext,
        ) -> Result<ToolOutput, ToolError> {
            unreachable!("the executor calls execute_with_images")
        }
        async fn execute_with_images(
            &self,
            _arguments: serde_json::Value,
            _ctx: &ToolExecutionContext,
        ) -> Result<(ToolOutput, Vec<ImageData>), ToolError> {
            let image = ImageData {
                media_type: "image/png".to_string(),
                data: "aGk=".to_string(),
            };
            Ok((ToolOutput::Ok("made one".to_string()), vec![image; MAX_TOOL_IMAGES + 2]))
        }
    }

    struct AllowAll;

    #[async_trait]
    impl PermissionGate for AllowAll {
        async fn check(&self, _request: &PermissionRequest) -> aivyx_sandbox::PermissionDecision {
            aivyx_sandbox::PermissionDecision::Allow
        }
    }

    /// A tool that ignores its arguments must not run on ones nobody could
    /// read, and the model has to hear what was wrong with them.
    #[tokio::test]
    async fn a_call_with_unreadable_arguments_is_answered_not_run() {
        let mut registry = ToolRegistry::new();
        registry.register(Arc::new(OneImage));
        let executor = ToolExecutor::new(
            registry,
            Arc::new(AllowAll),
            Arc::new(aivyx_sandbox::NoopConfiner),
        );
        for bad in [serde_json::json!("{\"path\": "), serde_json::json!([1])] {
            let call = ToolCall {
                id: aivyx_types::ToolCallId("1".to_string()),
                name: "one_image".to_string(),
                arguments: bad,
                source: aivyx_types::ToolCallSource::Native,
            };
            let result = executor.dispatch(call, Path::new("/"), CancellationToken::new()).await;
            let ToolOutput::Error(text) = result.output else { panic!("{:?}", result.output) };
            assert!(text.contains("one_image") && text.contains("JSON object"), "{text}");
        }
    }

    #[tokio::test]
    async fn the_executor_hands_a_calls_images_over_once_and_caps_them() {
        let mut registry = ToolRegistry::new();
        registry.register(Arc::new(OneImage));
        let executor = ToolExecutor::new(
            registry,
            Arc::new(AllowAll),
            Arc::new(aivyx_sandbox::NoopConfiner),
        );
        let call = ToolCall {
            id: aivyx_types::ToolCallId("c1".to_string()),
            name: "one_image".to_string(),
            arguments: serde_json::json!({}),
            source: aivyx_types::ToolCallSource::Native,
        };
        let result = executor
            .dispatch(call, Path::new("."), CancellationToken::new())
            .await;
        assert!(matches!(result.output, ToolOutput::Ok(_)));
        assert_eq!(executor.take_images(&result.call_id).len(), MAX_TOOL_IMAGES);
        assert!(executor.take_images(&result.call_id).is_empty());
    }

    /// Never finishes and ignores cancellation, as an MCP server or an
    /// image model that hangs would make its tool do.
    struct NeverDone;

    #[async_trait]
    impl Tool for NeverDone {
        fn name(&self) -> &str {
            "never_done"
        }
        fn definition(&self) -> ToolDefinition {
            OneImage.definition()
        }
        fn mutates_outside_session(&self) -> bool {
            false
        }
        fn permission_request(
            &self,
            arguments: &serde_json::Value,
            cwd: &Path,
        ) -> Result<PermissionRequest, ToolError> {
            OneImage.permission_request(arguments, cwd)
        }
        async fn execute(
            &self,
            _arguments: serde_json::Value,
            _ctx: &ToolExecutionContext,
        ) -> Result<ToolOutput, ToolError> {
            std::future::pending().await
        }
    }

    #[tokio::test]
    async fn stopping_ends_a_call_whose_tool_ignores_it() {
        let mut registry = ToolRegistry::new();
        registry.register(Arc::new(NeverDone));
        let executor =
            ToolExecutor::new(registry, Arc::new(AllowAll), Arc::new(aivyx_sandbox::NoopConfiner));
        let call = ToolCall {
            id: aivyx_types::ToolCallId("c1".to_string()),
            name: "never_done".to_string(),
            arguments: serde_json::json!({}),
            source: aivyx_types::ToolCallSource::Native,
        };
        let stop = CancellationToken::new();
        stop.cancel();
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(8),
            executor.dispatch(call, Path::new("."), stop),
        )
        .await
        .expect("the call went on after the stop");
        assert!(matches!(&result.output, ToolOutput::Error(e) if e.contains("cancelled")), "{:?}", result.output);
    }

    #[test]
    fn plan_definitions_offer_only_session_safe_tools() {
        // The full default tool set, registered in main.rs order: the plan
        // subset must be exactly the read/search tools plus set_tasks — a
        // newly added tool lands on the mutating (hidden) side unless it
        // explicitly opts out, so this test also catches an accidental
        // opt-out on something dangerous.
        let mut registry = ToolRegistry::new();
        registry.register(Arc::new(ReadFileTool));
        registry.register(Arc::new(WriteFileTool));
        registry.register(Arc::new(EditFileTool));
        registry.register(Arc::new(GrepTool::new(vec![])));
        registry.register(Arc::new(GlobTool::new(vec![])));
        registry.register(Arc::new(RunShellTool));
        registry.register(Arc::new(SetTasksTool::new(
            Arc::default(),
            PlanMode::new(),
        )));
        registry.register(Arc::new(GitReadTool::new(vec![])));
        registry.register(Arc::new(GitCommitTool::new(vec![])));
        registry.register(Arc::new(ReplStartTool::new(
            new_shared_repl_session(),
            std::time::Duration::from_millis(1),
            std::time::Duration::from_millis(1),
            std::time::Duration::from_secs(1),
        )));
        registry.register(Arc::new(ReplSendTool::new(
            new_shared_repl_session(),
            std::time::Duration::from_millis(1),
            std::time::Duration::from_millis(1),
            None,
        )));
        registry.register(Arc::new(ReplStopTool::new(new_shared_repl_session())));
        // Task 1 (HIGH, 2026-09-16 audit) — web_fetch/web_search must land
        // on the mutating (hidden-in-plan-mode) side, same as every other
        // non-session-safe tool above; this is the regression guard the
        // task's own review asked for, since neither tool was registered
        // in this test before the fix.
        registry.register(Arc::new(WebFetchTool::new(5, false)));
        registry.register(Arc::new(WebSearchTool::new(None, 10, 5)));
        // Same regression-guard reasoning as web_fetch/web_search above,
        // for generate_svg (Aivyx-Vision adoption, 2026-09-18): a new
        // network-reaching tool must land on the mutating side here too,
        // not just be covered by its own unit test in isolation.
        struct NeverCalledCompleter;
        #[async_trait::async_trait]
        impl aivyx_vision_svg::TextCompleter for NeverCalledCompleter {
            async fn complete(
                &self,
                _prompt: &str,
            ) -> Result<String, aivyx_vision_svg::TextCompleterError> {
                unreachable!("this test only inspects tool definitions, never executes one")
            }
        }
        registry.register(Arc::new(GenerateSvgTool::new(Arc::new(NeverCalledCompleter))));

        let all: Vec<String> = registry.definitions().into_iter().map(|d| d.name).collect();
        let plan: Vec<String> = registry
            .plan_definitions()
            .into_iter()
            .map(|d| d.name)
            .collect();

        assert_eq!(all.len(), 15);
        assert_eq!(
            plan,
            vec!["read_file", "grep", "glob", "set_tasks", "git_read"],
            "web_fetch/web_search/generate_svg must NOT appear here -- network access is not session-safe; \
             repl_send/repl_stop must NOT either -- the gate denies Interact in plan mode"
        );
        // Hiding them from plan mode must not change act-mode definitions or
        // checkpoint behaviour.
        assert!(all.contains(&"repl_send".to_string()));
        assert!(all.contains(&"repl_stop".to_string()));
        for name in ["repl_send", "repl_stop"] {
            let tool = registry.get(name).unwrap();
            assert!(!tool.mutates_outside_session(), "{name}");
            assert!(!tool.needs_checkpoint(), "{name}");
        }
    }

    #[tokio::test]
    async fn write_approval_does_not_satisfy_a_forget_via_real_tool_output() {
        // aivyx-sandbox's own confirmation.rs has a regression test for this
        // exact finding (memory_write and memory_forget must not share an
        // Always-Allow cache entry on the same topic), but it drives the gate
        // with hand-built PermissionRequests, not the tools' own real
        // permission_request() output. This is the aivyx-tools-side half the
        // backlog asked for: both tools' REAL permission_request() calls,
        // through a REAL ConfirmationGate, closing the loop end-to-end so a
        // future change to either tool's target-string format can't silently
        // reopen the same hole without a test noticing.
        use aivyx_sandbox::{
            AutonomousMode, ConfirmationGate, PermissionDecision, PermissionPrompter, PlanMode,
            UserResponse,
        };
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct FakePrompter {
            response: UserResponse,
            calls: AtomicUsize,
        }
        #[async_trait]
        impl PermissionPrompter for FakePrompter {
            async fn prompt(&self, _request: &PermissionRequest) -> UserResponse {
                self.calls.fetch_add(1, Ordering::SeqCst);
                self.response.clone()
            }
        }

        let prompter = Arc::new(FakePrompter {
            response: UserResponse::AllowAlways,
            calls: AtomicUsize::new(0),
        });
        let gate = ConfirmationGate::new(
            prompter.clone(),
            vec![],
            vec![],
            PlanMode::new(),
            AutonomousMode::new(),
            PathBuf::from("/irrelevant"),
            false,
        );

        let write_tool = MemoryWriteTool::new(Arc::new(aivyx_recall::InMemoryRecall::new()));
        let write_request = write_tool
            .permission_request(
                &serde_json::json!({"topic": "global:editor", "body": "prefers tabs"}),
                Path::new("/irrelevant"),
            )
            .unwrap();
        let decision = gate.check(&write_request).await;
        assert_eq!(decision, PermissionDecision::AllowAlways);
        assert_eq!(prompter.calls.load(Ordering::SeqCst), 1);

        let forget_tool = MemoryForgetTool::new(Arc::new(aivyx_recall::InMemoryRecall::new()));
        let forget_request = forget_tool
            .permission_request(
                &serde_json::json!({"topic": "global:editor"}),
                Path::new("/irrelevant"),
            )
            .unwrap();
        let decision = gate.check(&forget_request).await;
        assert_eq!(decision, PermissionDecision::AllowAlways);
        // The approval for memory_write must NOT satisfy memory_forget on
        // the same topic -- the gate must prompt again.
        assert_eq!(prompter.calls.load(Ordering::SeqCst), 2);
    }

    /// Task 8 (security audit, 2026-09-16): the single most important
    /// correctness question in that task is whether
    /// `reconstruct_permission_request` really produces a `PermissionRequest`
    /// whose cache key is byte-for-byte identical to whatever `dispatch`
    /// itself used to cache the original approval — not merely "close" or
    /// "the same shape." This drives a REAL `ConfirmationGate` (not a test
    /// double) through both a `Command`-target tool (`run_command`) and a
    /// `Path`-target tool (`write_file`), and proves the equivalence
    /// directly: `forget_permission` fed the *reconstructed* request must
    /// actually evict the entry `dispatch` cached, forcing the gate to
    /// prompt again on a replayed identical call instead of silently
    /// reusing the stale approval.
    #[tokio::test]
    async fn reconstruct_permission_request_reproduces_the_exact_cache_key_dispatch_used() {
        use aivyx_sandbox::{
            AutonomousMode, ConfirmationGate, NoopConfiner, PermissionPrompter, PlanMode,
            UserResponse,
        };
        use aivyx_types::{ToolCall, ToolCallId, ToolCallSource};
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct CountingAlwaysAllowPrompter(AtomicUsize);
        #[async_trait]
        impl PermissionPrompter for CountingAlwaysAllowPrompter {
            async fn prompt(&self, _request: &PermissionRequest) -> UserResponse {
                self.0.fetch_add(1, Ordering::SeqCst);
                UserResponse::AllowAlways
            }
        }

        let cwd = std::env::temp_dir();

        // ---- Command target (run_command) ----
        let mut registry = ToolRegistry::new();
        registry.register(Arc::new(RunCommandTool::new(vec![CommandSpec {
            name: "deploy".to_string(),
            program: "true".to_string(),
            args: vec![],
            timeout: std::time::Duration::from_secs(5),
        }])));
        let prompter = Arc::new(CountingAlwaysAllowPrompter(AtomicUsize::new(0)));
        let gate: Arc<dyn PermissionGate> = Arc::new(ConfirmationGate::new(
            prompter.clone(),
            vec![],
            vec![],
            PlanMode::new(),
            AutonomousMode::new(),
            cwd.clone(),
            false,
        ));
        let executor = ToolExecutor::new(registry, gate, Arc::new(NoopConfiner));

        let call = ToolCall {
            id: ToolCallId("c1".to_string()),
            name: "run_command".to_string(),
            arguments: serde_json::json!({ "command": "deploy" }),
            source: ToolCallSource::Native,
        };
        // Cache a real AllowAlways approval through the real dispatch path.
        executor
            .dispatch(call.clone(), &cwd, CancellationToken::new())
            .await;
        assert_eq!(prompter.0.load(Ordering::SeqCst), 1);

        // Dispatching the identical call again must be a silent cache hit
        // (no second prompt) -- the baseline this test needs to disprove
        // once eviction runs below.
        executor
            .dispatch(call.clone(), &cwd, CancellationToken::new())
            .await;
        assert_eq!(
            prompter.0.load(Ordering::SeqCst),
            1,
            "sanity check: a repeat dispatch before eviction must be a cache hit"
        );

        // Reconstruct the request from the historical ToolCall alone (name
        // + arguments, exactly what a compacted history block retains) and
        // evict it.
        let reconstructed = executor
            .reconstruct_permission_request(&call, &cwd)
            .expect("run_command's permission_request must succeed on unchanged arguments");
        executor.forget_permission(&reconstructed);

        // If the reconstructed key were even slightly different from the
        // one `dispatch` actually cached, this would still be a silent
        // cache hit and the count would stay at 1.
        executor
            .dispatch(call, &cwd, CancellationToken::new())
            .await;
        assert_eq!(
            prompter.0.load(Ordering::SeqCst),
            2,
            "eviction via the reconstructed request must have forced a fresh prompt"
        );

        // ---- Path target (write_file), same proof shape ----
        let mut registry = ToolRegistry::new();
        registry.register(Arc::new(WriteFileTool));
        let prompter = Arc::new(CountingAlwaysAllowPrompter(AtomicUsize::new(0)));
        let gate: Arc<dyn PermissionGate> = Arc::new(ConfirmationGate::new(
            prompter.clone(),
            vec![],
            vec![],
            PlanMode::new(),
            AutonomousMode::new(),
            cwd.clone(),
            false,
        ));
        let executor = ToolExecutor::new(registry, gate, Arc::new(NoopConfiner));

        let file = tempfile::NamedTempFile::new_in(&cwd).unwrap();
        let path = file.path().to_path_buf();
        let call = ToolCall {
            id: ToolCallId("w1".to_string()),
            name: "write_file".to_string(),
            arguments: serde_json::json!({ "path": path, "content": "hello\n" }),
            source: ToolCallSource::Native,
        };
        executor
            .dispatch(call.clone(), &cwd, CancellationToken::new())
            .await;
        assert_eq!(prompter.0.load(Ordering::SeqCst), 1);

        let reconstructed = executor
            .reconstruct_permission_request(&call, &cwd)
            .expect("write_file's permission_request must succeed on unchanged arguments");
        executor.forget_permission(&reconstructed);

        executor
            .dispatch(call, &cwd, CancellationToken::new())
            .await;
        assert_eq!(
            prompter.0.load(Ordering::SeqCst),
            2,
            "eviction of a Path-target key via the reconstructed request must also \
             force a fresh prompt"
        );
    }

    /// Task 8 review Finding 1 (security audit, 2026-09-16): `run_command`
    /// and `write_file` above happen to be exactly the two tools whose
    /// `permission_request` is idempotent with respect to their own prior
    /// execution — which is why the test above passed even while eviction
    /// silently never fired for `delete_file`/`edit_file`/`move_file`.
    /// `delete_file`'s own `permission_request` re-derives its target by
    /// `std::fs::metadata`-ing the path, which its own successful execution
    /// just removed — before the fix, this made `reconstruct_permission_request`
    /// return `None` (`Err` swallowed via `.ok()`) for every real
    /// `delete_file` call once it had actually run, so its cache entry was
    /// never evicted no matter how many turn-groups compaction dropped.
    ///
    /// This drives a REAL `delete_file` dispatch through to completion (the
    /// file is genuinely deleted), then reconstructs a `PermissionRequest`
    /// from the resulting historical `ToolCall` and proves both that
    /// reconstruction succeeds post-execution and that the eviction it
    /// enables actually takes effect. This test fails before the Finding 1
    /// fix (`reconstructed` is `None`, the `.expect` panics) and passes
    /// after it.
    #[tokio::test]
    async fn reconstruct_permission_request_succeeds_for_delete_file_after_its_own_execution() {
        use aivyx_sandbox::{
            AutonomousMode, ConfirmationGate, NoopConfiner, PermissionPrompter, PlanMode,
            UserResponse,
        };
        use aivyx_types::{ToolCall, ToolCallId, ToolCallSource, ToolOutput};
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct CountingAlwaysAllowPrompter(AtomicUsize);
        #[async_trait]
        impl PermissionPrompter for CountingAlwaysAllowPrompter {
            async fn prompt(&self, _request: &PermissionRequest) -> UserResponse {
                self.0.fetch_add(1, Ordering::SeqCst);
                UserResponse::AllowAlways
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().to_path_buf();
        std::fs::write(dir.path().join("doomed.txt"), "bye\n").unwrap();

        let mut registry = ToolRegistry::new();
        registry.register(Arc::new(DeleteFileTool));
        let prompter = Arc::new(CountingAlwaysAllowPrompter(AtomicUsize::new(0)));
        let gate: Arc<dyn PermissionGate> = Arc::new(ConfirmationGate::new(
            prompter.clone(),
            vec![],
            vec![],
            PlanMode::new(),
            AutonomousMode::new(),
            cwd.clone(),
            false,
        ));
        let executor = ToolExecutor::new(registry, Arc::clone(&gate), Arc::new(NoopConfiner));

        let call = ToolCall {
            id: ToolCallId("d1".to_string()),
            name: "delete_file".to_string(),
            arguments: serde_json::json!({ "path": "doomed.txt" }),
            source: ToolCallSource::Native,
        };

        let result = executor
            .dispatch(call.clone(), &cwd, CancellationToken::new())
            .await;
        assert!(
            matches!(result.output, ToolOutput::Ok(_)),
            "expected the delete to succeed, got {:?}",
            result.output
        );
        assert_eq!(prompter.0.load(Ordering::SeqCst), 1);
        assert!(
            !dir.path().join("doomed.txt").exists(),
            "the file must really be gone -- this is what breaks the old .ok()-swallowing code"
        );

        // The load-bearing assertion: reconstruction must succeed even
        // though delete_file's own permission_request would now fail
        // (the file it stats no longer exists).
        let reconstructed = executor
            .reconstruct_permission_request(&call, &cwd)
            .expect(
                "reconstruct_permission_request must succeed for a historical delete_file call \
                 even after its own execution removed the file -- this is exactly Finding 1's bug",
            );

        // The cache entry must still be live before eviction: checking the
        // reconstructed request directly must be a silent cache hit.
        use aivyx_sandbox::PermissionDecision;
        assert_eq!(
            gate.check(&reconstructed).await,
            PermissionDecision::AllowAlways
        );
        assert_eq!(
            prompter.0.load(Ordering::SeqCst),
            1,
            "sanity check: the cache entry must still be live before eviction"
        );

        executor.forget_permission(&reconstructed);

        // If eviction is genuinely wired up (not a vacuous no-op), a repeat
        // check of the exact same reconstructed target must now prompt again.
        assert_eq!(
            gate.check(&reconstructed).await,
            PermissionDecision::AllowAlways
        );
        assert_eq!(
            prompter.0.load(Ordering::SeqCst),
            2,
            "forget_permission on the reconstructed request must have evicted the cache entry"
        );
    }

    #[tokio::test]
    async fn dispatch_checkpoints_before_mutating_tools_only() {
        use aivyx_checkpoint::test_support::{git, init_repo};
        use aivyx_sandbox::{NoopConfiner, PermissionDecision};
        use aivyx_types::{ToolCall, ToolCallId, ToolCallSource};

        struct AllowAll;
        #[async_trait]
        impl PermissionGate for AllowAll {
            async fn check(&self, _r: &PermissionRequest) -> PermissionDecision {
                PermissionDecision::Allow
            }
        }

        let dir = tempfile::tempdir().unwrap();
        init_repo(dir.path()).await;
        let cwd = dir.path().canonicalize().unwrap();

        let mut registry = ToolRegistry::new();
        registry.register(Arc::new(ReadFileTool));
        registry.register(Arc::new(WriteFileTool));
        let mut executor = ToolExecutor::new(registry, Arc::new(AllowAll), Arc::new(NoopConfiner));
        executor.set_checkpointer(Arc::new(
            GitCheckpointer::detect(&cwd, vec![]).await.unwrap(),
        ));

        let call = |name: &str, args: serde_json::Value| ToolCall {
            id: ToolCallId("c".to_string()),
            name: name.to_string(),
            arguments: args,
            source: ToolCallSource::Native,
        };
        async fn count_refs(dir: &std::path::Path) -> usize {
            let out = tokio::process::Command::new("git")
                .args(["for-each-ref", "refs/aivyx/checkpoints/"])
                .current_dir(dir)
                .output()
                .await
                .unwrap();
            String::from_utf8_lossy(&out.stdout)
                .lines()
                .filter(|l| !l.is_empty())
                .count()
        }

        // A read dispatch: no checkpoint.
        executor
            .dispatch(
                call("read_file", serde_json::json!({ "path": "tracked.txt" })),
                &cwd,
                tokio_util::sync::CancellationToken::new(),
            )
            .await;
        assert_eq!(count_refs(&cwd).await, 0);

        // A write dispatch: exactly one checkpoint, taken BEFORE the write
        // (the snapshot holds the pre-write content).
        executor
            .dispatch(
                call(
                    "write_file",
                    serde_json::json!({ "path": "tracked.txt", "content": "overwritten\n" }),
                ),
                &cwd,
                tokio_util::sync::CancellationToken::new(),
            )
            .await;
        assert_eq!(count_refs(&cwd).await, 1);
        let ref_name = git(
            &cwd,
            &[
                "for-each-ref",
                "--format=%(refname)",
                "refs/aivyx/checkpoints/",
            ],
        )
        .await;
        let snapshot = git(&cwd, &["show", &format!("{}:tracked.txt", ref_name.trim())]).await;
        assert_eq!(snapshot, "v1\n", "checkpoint must hold pre-write content");
        assert_eq!(
            std::fs::read_to_string(cwd.join("tracked.txt")).unwrap(),
            "overwritten\n"
        );
    }

    #[tokio::test]
    async fn dispatch_does_not_checkpoint_web_fetch_but_still_checkpoints_write_file() {
        // Review-round regression test (final whole-branch review, Finding
        // 1): Task 1 correctly flipped `web_fetch`/`web_search`'s
        // `mutates_outside_session()` to `true` (closing a plan-mode
        // bypass), but `dispatch`'s checkpoint decision must NOT ride
        // along on that same flag — a network read cannot mutate the
        // worktree, so checkpointing it is pure waste and, worse, can
        // misattribute the checkpoint mint to the network call instead of
        // a real edit later in the same batch (see
        // `Tool::needs_checkpoint`'s doc comment). This asserts the
        // `needs_checkpoint()` split actually reaches `dispatch`: a
        // `web_fetch` call takes zero checkpoints, while a `write_file`
        // call in the very same executor still takes exactly one.
        use crate::web::test_support::spawn_mock_http_server;
        use aivyx_checkpoint::test_support::init_repo;
        use aivyx_sandbox::{NoopConfiner, PermissionDecision};
        use aivyx_types::{ToolCall, ToolCallId, ToolCallSource};

        struct AllowAll;
        #[async_trait]
        impl PermissionGate for AllowAll {
            async fn check(&self, _r: &PermissionRequest) -> PermissionDecision {
                PermissionDecision::Allow
            }
        }

        let dir = tempfile::tempdir().unwrap();
        init_repo(dir.path()).await;
        let cwd = dir.path().canonicalize().unwrap();

        let mut registry = ToolRegistry::new();
        registry.register(Arc::new(WebFetchTool::new(5, true)));
        registry.register(Arc::new(WriteFileTool));
        let mut executor = ToolExecutor::new(registry, Arc::new(AllowAll), Arc::new(NoopConfiner));
        executor.set_checkpointer(Arc::new(
            GitCheckpointer::detect(&cwd, vec![]).await.unwrap(),
        ));

        async fn count_refs(dir: &std::path::Path) -> usize {
            let out = tokio::process::Command::new("git")
                .args(["for-each-ref", "refs/aivyx/checkpoints/"])
                .current_dir(dir)
                .output()
                .await
                .unwrap();
            String::from_utf8_lossy(&out.stdout)
                .lines()
                .filter(|l| !l.is_empty())
                .count()
        }

        let body = "<html><body>ok</body></html>";
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\n\r\n{}",
            body.len(),
            body
        );
        let addr = spawn_mock_http_server(Box::leak(response.into_boxed_str())).await;

        // A web_fetch dispatch: no checkpoint, even though
        // `mutates_outside_session()` is `true` for this tool.
        executor
            .dispatch(
                ToolCall {
                    id: ToolCallId("c1".to_string()),
                    name: "web_fetch".to_string(),
                    arguments: serde_json::json!({ "url": format!("http://{addr}/") }),
                    source: ToolCallSource::Native,
                },
                &cwd,
                tokio_util::sync::CancellationToken::new(),
            )
            .await;
        assert_eq!(
            count_refs(&cwd).await,
            0,
            "web_fetch must not take a checkpoint"
        );

        // A real mutating tool in the same executor: still checkpointed.
        executor
            .dispatch(
                ToolCall {
                    id: ToolCallId("c2".to_string()),
                    name: "write_file".to_string(),
                    arguments: serde_json::json!({ "path": "new.txt", "content": "hi\n" }),
                    source: ToolCallSource::Native,
                },
                &cwd,
                tokio_util::sync::CancellationToken::new(),
            )
            .await;
        assert_eq!(
            count_refs(&cwd).await,
            1,
            "write_file must still take exactly one checkpoint"
        );
    }

    #[tokio::test]
    async fn latest_checkpoint_ref_and_restore_delegate_to_the_checkpointer() {
        use aivyx_checkpoint::test_support::init_repo;
        use aivyx_sandbox::NoopConfiner;

        let dir = tempfile::tempdir().unwrap();
        init_repo(dir.path()).await;
        let cwd = dir.path().canonicalize().unwrap();

        let registry = ToolRegistry::new();
        let mut executor = ToolExecutor::new(
            registry,
            Arc::new(AllowAllForThisTest),
            Arc::new(NoopConfiner),
        );

        // No checkpointer configured: both wrappers degrade gracefully.
        assert!(
            executor
                .latest_checkpoint_ref(&CancellationToken::new())
                .await
                .is_none()
        );
        assert!(
            executor
                .restore_to_checkpoint("whatever", &CancellationToken::new())
                .await
                .is_err()
        );

        executor.set_checkpointer(Arc::new(
            GitCheckpointer::detect(&cwd, vec![]).await.unwrap(),
        ));
        std::fs::write(cwd.join("tracked.txt"), "v2\n").unwrap();
        executor
            .checkpointer
            .as_ref()
            .unwrap()
            .checkpoint("test", &CancellationToken::new())
            .await;

        let ref_name = executor
            .latest_checkpoint_ref(&CancellationToken::new())
            .await
            .expect("a checkpoint was just taken");

        std::fs::write(cwd.join("tracked.txt"), "broken\n").unwrap();
        executor
            .restore_to_checkpoint(&ref_name, &CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(cwd.join("tracked.txt")).unwrap(),
            "v2\n"
        );
    }

    #[tokio::test]
    async fn checkpoint_now_still_verifies_after_a_captured_file_becomes_ignored() {
        use aivyx_sandbox::{AlwaysDenyGate, NoopConfiner};

        let dir = tempfile::tempdir().unwrap();
        aivyx_checkpoint::test_support::init_repo(dir.path()).await;
        let mut executor =
            ToolExecutor::new(ToolRegistry::new(), Arc::new(AlwaysDenyGate), Arc::new(NoopConfiner));
        let cwd = dir.path().canonicalize().unwrap();
        executor.set_checkpointer_at(
            cwd.clone(),
            vec![],
            Arc::new(GitCheckpointer::detect(&cwd, vec![]).await.unwrap()),
        );
        // A build artifact exists before .gitignore covers it, so the
        // checkpointer's own index captures it and keeps it.
        std::fs::create_dir(cwd.join("build")).unwrap();
        std::fs::write(cwd.join("build/out.o"), "obj\n").unwrap();
        assert!(executor.checkpoint_now("first", &CancellationToken::new()).await.is_some());
        std::fs::write(cwd.join(".gitignore"), "build/\n").unwrap();
        std::fs::write(cwd.join("tracked.txt"), "changed\n").unwrap();
        assert!(
            executor.checkpoint_now("second", &CancellationToken::new()).await.is_some(),
            "a file ignored after it was captured must not make every snapshot fail"
        );
    }

    #[tokio::test]
    async fn checkpoint_now_verifies_with_untracked_build_output_present() {
        // The checkpointer leaves untracked generated files out; the tree
        // `checkpoint_now` checks its snapshot against must too, or every
        // snapshot in a project with a target/ fails to verify.
        use aivyx_sandbox::{AlwaysDenyGate, NoopConfiner};

        let dir = tempfile::tempdir().unwrap();
        aivyx_checkpoint::test_support::init_repo(dir.path()).await;
        let mut executor =
            ToolExecutor::new(ToolRegistry::new(), Arc::new(AlwaysDenyGate), Arc::new(NoopConfiner));
        let cwd = dir.path().canonicalize().unwrap();
        let checkpointer = GitCheckpointer::detect(&cwd, vec![])
            .await
            .unwrap()
            .with_generated_ignore(default_generated_patterns());
        executor.set_checkpointer_at(cwd.clone(), vec![], Arc::new(checkpointer));
        std::fs::create_dir_all(cwd.join("target/debug")).unwrap();
        std::fs::write(cwd.join("target/debug/app"), "binary\n").unwrap();
        std::fs::write(cwd.join("main.rs"), "fn main() {}\n").unwrap();

        let snapshot = executor.checkpoint_now("turn", &CancellationToken::new()).await;
        let snapshot = snapshot.expect("the snapshot must verify");
        let tree = run_git(&cwd, &["ls-tree", "-r", "--name-only", &snapshot], &[])
            .await
            .unwrap();
        assert!(tree.contains("main.rs"), "{tree}");
        assert!(!tree.contains("target/"), "{tree}");
    }

    #[tokio::test]
    async fn checkpoint_now_works_when_the_gitignore_already_covers_generated_output() {
        // 2026-10-23, ckl build test: a project whose .gitignore lists
        // node_modules/ failed every checkpoint (87 in one run), because
        // the generated-files exclusion named the already-ignored path in
        // `git add`, which git refuses.
        use aivyx_sandbox::{AlwaysDenyGate, NoopConfiner};

        let dir = tempfile::tempdir().unwrap();
        aivyx_checkpoint::test_support::init_repo(dir.path()).await;
        let mut executor =
            ToolExecutor::new(ToolRegistry::new(), Arc::new(AlwaysDenyGate), Arc::new(NoopConfiner));
        let cwd = dir.path().canonicalize().unwrap();
        let checkpointer = GitCheckpointer::detect(&cwd, vec![])
            .await
            .unwrap()
            .with_generated_ignore(default_generated_patterns());
        executor.set_checkpointer_at(cwd.clone(), vec![], Arc::new(checkpointer));
        std::fs::write(cwd.join(".gitignore"), "node_modules/\ndist/\n").unwrap();
        std::fs::create_dir_all(cwd.join("node_modules/react")).unwrap();
        std::fs::write(cwd.join("node_modules/react/index.js"), "x\n").unwrap();
        std::fs::write(cwd.join("app.ts"), "export {};\n").unwrap();

        let snapshot = executor.checkpoint_now("turn", &CancellationToken::new()).await;
        let snapshot = snapshot.expect("the checkpoint must succeed");
        let tree = run_git(&cwd, &["ls-tree", "-r", "--name-only", &snapshot], &[])
            .await
            .unwrap();
        assert!(tree.contains("app.ts") && tree.contains(".gitignore"), "{tree}");
        assert!(!tree.contains("node_modules"), "{tree}");
    }

    #[tokio::test]
    async fn checkpoint_now_snapshots_the_current_worktree() {
        use aivyx_sandbox::{AlwaysDenyGate, NoopConfiner};

        let dir = tempfile::tempdir().unwrap();
        aivyx_checkpoint::test_support::init_repo(dir.path()).await;
        let mut executor =
            ToolExecutor::new(ToolRegistry::new(), Arc::new(AlwaysDenyGate), Arc::new(NoopConfiner));
        let cwd = dir.path().canonicalize().unwrap();
        executor.set_checkpointer_at(
            cwd.clone(),
            vec![],
            Arc::new(GitCheckpointer::detect(&cwd, vec![]).await.unwrap()),
        );
        std::fs::write(cwd.join("tracked.txt"), "changed\n").unwrap();
        let r = executor
            .checkpoint_now("undo", &CancellationToken::new())
            .await
            .unwrap();
        let shown = run_git(&cwd, &["show", &format!("{r}:tracked.txt")], &[]).await.unwrap();
        assert_eq!(shown, "changed\n");
        assert_eq!(executor.checkpoint_cwd(), Some(cwd.as_path()));
    }

    #[tokio::test]
    async fn needs_checkpoint_follows_the_tool_and_the_checkpointer() {
        use aivyx_sandbox::{AlwaysDenyGate, NoopConfiner};

        let dir = tempfile::tempdir().unwrap();
        aivyx_checkpoint::test_support::init_repo(dir.path()).await;
        let cwd = dir.path().canonicalize().unwrap();
        let mut registry = ToolRegistry::new();
        registry.register(Arc::new(ReadFileTool));
        registry.register(Arc::new(WriteFileTool));
        registry.register(Arc::new(WebFetchTool::new(5, false)));
        let mut executor =
            ToolExecutor::new(registry, Arc::new(AlwaysDenyGate), Arc::new(NoopConfiner));
        // No checkpointer: nothing is ever checkpointed.
        assert!(!executor.needs_checkpoint("write_file"));
        executor.set_checkpointer(Arc::new(GitCheckpointer::detect(&cwd, vec![]).await.unwrap()));
        assert!(executor.needs_checkpoint("write_file"));
        assert!(!executor.needs_checkpoint("read_file"));
        assert!(!executor.needs_checkpoint("web_fetch"));
        assert!(!executor.needs_checkpoint("no_such_tool"));
    }

    /// The tree of the worktree as it is now, computed independently of
    /// `ToolExecutor` (own private index), for the `checkpoint_now` tests.
    async fn independent_worktree_tree(cwd: &Path) -> String {
        let index = cwd.join(".git").join("test-independent-index");
        let index = index.to_str().unwrap();
        run_git(cwd, &["add", "-A", "--", "."], &[("GIT_INDEX_FILE", index)])
            .await
            .unwrap();
        let tree = run_git(cwd, &["write-tree"], &[("GIT_INDEX_FILE", index)])
            .await
            .unwrap();
        std::fs::remove_file(index).unwrap();
        tree.trim().to_string()
    }

    async fn tree_of_ref(cwd: &Path, r: &str) -> String {
        run_git(cwd, &["rev-parse", &format!("{r}^{{tree}}")], &[])
            .await
            .unwrap()
            .trim()
            .to_string()
    }

    async fn undo_executor(cwd: &Path, deny_paths: Vec<PathBuf>) -> ToolExecutor {
        use aivyx_sandbox::{AlwaysDenyGate, NoopConfiner};
        let mut executor =
            ToolExecutor::new(ToolRegistry::new(), Arc::new(AlwaysDenyGate), Arc::new(NoopConfiner));
        executor.set_checkpointer_at(
            cwd.to_path_buf(),
            deny_paths.clone(),
            Arc::new(GitCheckpointer::detect(cwd, deny_paths).await.unwrap()),
        );
        executor
    }

    #[tokio::test]
    async fn checkpoint_now_returns_a_ref_whose_tree_is_the_worktree() {
        let dir = tempfile::tempdir().unwrap();
        aivyx_checkpoint::test_support::init_repo(dir.path()).await;
        let cwd = dir.path().canonicalize().unwrap();
        let executor = undo_executor(&cwd, vec![]).await;
        std::fs::write(cwd.join("tracked.txt"), "changed\n").unwrap();
        std::fs::write(cwd.join("new.txt"), "new\n").unwrap();
        let r = executor
            .checkpoint_now("undo", &CancellationToken::new())
            .await
            .expect("a working checkpoint is returned");
        assert_eq!(tree_of_ref(&cwd, &r).await, independent_worktree_tree(&cwd).await);
    }

    #[tokio::test]
    async fn concurrent_current_worktree_tree_calls_do_not_corrupt_each_other() {
        // Regression test: `current_worktree_tree`'s throwaway verify
        // index used to live at a fixed per-process path
        // (`aivyx-verify-index-{pid}`), with no per-call uniqueness --
        // unlike `worktree_tree_over`, which already adds a per-call
        // atomic-counter suffix for exactly this reason. Concurrent calls
        // on the same executor (e.g. multiple MCP sessions in one process
        // sharing a checkpointer, per `checkpoint_now`'s own doc comment)
        // raced writing to, reading, and removing that same file. Many
        // concurrent calls here, each checked against an independently
        // computed ground-truth tree, to make that interference visible.
        let dir = tempfile::tempdir().unwrap();
        aivyx_checkpoint::test_support::init_repo(dir.path()).await;
        let cwd = dir.path().canonicalize().unwrap();
        let executor = undo_executor(&cwd, vec![]).await;
        std::fs::write(cwd.join("tracked.txt"), "changed\n").unwrap();

        let expected = independent_worktree_tree(&cwd).await;

        let checkpointer = executor.checkpointer.clone().unwrap();
        let cancellation = CancellationToken::new();
        let results = futures::future::join_all(
            (0..30).map(|_| executor.current_worktree_tree(&cwd, &checkpointer, &cancellation)),
        )
        .await;

        for (i, result) in results.iter().enumerate() {
            assert_eq!(
                result.as_deref(),
                Some(expected.as_str()),
                "call {i} returned {result:?}, expected the real worktree tree {expected:?} -- \
                 concurrent calls must not corrupt each other's throwaway index"
            );
        }
    }

    #[tokio::test]
    async fn checkpoint_now_verifies_with_the_same_deny_path_excludes() {
        // A deny-listed file inside the worktree is never in a checkpoint's
        // tree; the verification tree must exclude it too, or every
        // snapshot would look failed.
        let dir = tempfile::tempdir().unwrap();
        aivyx_checkpoint::test_support::init_repo(dir.path()).await;
        let cwd = dir.path().canonicalize().unwrap();
        std::fs::write(cwd.join("secret.env"), "TOKEN=x\n").unwrap();
        let executor = undo_executor(&cwd, vec![cwd.join("secret.env")]).await;
        std::fs::write(cwd.join("tracked.txt"), "changed\n").unwrap();
        let r = executor
            .checkpoint_now("undo", &CancellationToken::new())
            .await
            .expect("deny paths must not make verification fail");
        let shown = run_git(&cwd, &["show", &format!("{r}:tracked.txt")], &[]).await.unwrap();
        assert_eq!(shown, "changed\n");
    }

    #[tokio::test]
    async fn checkpoint_now_never_returns_a_foreign_newer_ref() {
        // Another aivyx process sharing the repo can leave a newer ref in
        // refs/aivyx/checkpoints/. A deduplicated (or failed) snapshot must
        // not hand that ref back as "the current state".
        let dir = tempfile::tempdir().unwrap();
        aivyx_checkpoint::test_support::init_repo(dir.path()).await;
        let cwd = dir.path().canonicalize().unwrap();
        let executor = undo_executor(&cwd, vec![]).await;
        std::fs::write(cwd.join("tracked.txt"), "changed\n").unwrap();
        let real = executor
            .checkpoint_now("undo", &CancellationToken::new())
            .await
            .unwrap();
        run_git(
            &cwd,
            &["update-ref", "refs/aivyx/checkpoints/9999999999999-0000", "HEAD"],
            &[],
        )
        .await
        .unwrap();
        // Same tree as before: the checkpointer deduplicates and mints nothing.
        let again = executor.checkpoint_now("undo", &CancellationToken::new()).await;
        assert_ne!(again.as_deref(), Some("refs/aivyx/checkpoints/9999999999999-0000"));
        let again = again.expect("the real, matching snapshot is still found");
        assert_eq!(tree_of_ref(&cwd, &again).await, tree_of_ref(&cwd, &real).await);
    }

    #[tokio::test]
    async fn checkpoint_now_and_restore_use_only_this_checkpointers_own_checkpoints() {
        // A ref planted under refs/aivyx/checkpoints/ (any process sharing
        // the repository, or a confined command, can write one) is neither
        // returned by checkpoint_now nor accepted for a restore.
        let dir = tempfile::tempdir().unwrap();
        aivyx_checkpoint::test_support::init_repo(dir.path()).await;
        let cwd = dir.path().canonicalize().unwrap();
        let executor = undo_executor(&cwd, vec![]).await;
        std::fs::write(cwd.join("tracked.txt"), "before\n").unwrap();
        let before = executor.checkpoint_now("undo", &CancellationToken::new()).await.unwrap();
        let planted = "refs/aivyx/checkpoints/9999999999999-0000000-0000";
        run_git(&cwd, &["update-ref", planted, "HEAD"], &[]).await.unwrap();
        std::fs::write(cwd.join("tracked.txt"), "after\n").unwrap();
        std::fs::write(cwd.join("new.txt"), "new\n").unwrap();
        let after = executor.checkpoint_now("undo", &CancellationToken::new()).await.unwrap();
        assert_ne!(after, planted);
        assert!(executor.restore_to_checkpoint(planted, &CancellationToken::new()).await.is_err());

        executor.restore_to_checkpoint(&before, &CancellationToken::new()).await.unwrap();
        assert_eq!(std::fs::read_to_string(cwd.join("tracked.txt")).unwrap(), "before\n");
        assert!(!cwd.join("new.txt").exists());
        executor.restore_to_checkpoint(&after, &CancellationToken::new()).await.unwrap();
        assert_eq!(std::fs::read_to_string(cwd.join("tracked.txt")).unwrap(), "after\n");
        assert_eq!(std::fs::read_to_string(cwd.join("new.txt")).unwrap(), "new\n");
    }

    #[tokio::test]
    async fn a_failing_checkpoint_is_reported_once_per_run_of_failures() {
        // 2026-10-23, ckl build test: 87 checkpoints failed in one run and
        // only the log said so. The first failure is kept for the agent to
        // show; the rest of that run of failures isn't; after a success, a
        // new failure is reported again.
        use aivyx_checkpoint::test_support::init_repo;
        use aivyx_sandbox::{NoopConfiner, PermissionDecision};
        use aivyx_types::{ToolCall, ToolCallId, ToolCallSource};

        struct AllowAll;
        #[async_trait]
        impl PermissionGate for AllowAll {
            async fn check(&self, _r: &PermissionRequest) -> PermissionDecision {
                PermissionDecision::Allow
            }
        }

        let dir = tempfile::tempdir().unwrap();
        init_repo(dir.path()).await;
        let cwd = dir.path().canonicalize().unwrap();
        let mut registry = ToolRegistry::new();
        registry.register(Arc::new(WriteFileTool));
        let mut executor = ToolExecutor::new(registry, Arc::new(AllowAll), Arc::new(NoopConfiner));
        executor.set_checkpointer_at(
            cwd.clone(),
            vec![],
            Arc::new(GitCheckpointer::detect(&cwd, vec![]).await.unwrap()),
        );
        let write = |n: u32| ToolCall {
            id: ToolCallId(format!("c{n}")),
            name: "write_file".to_string(),
            arguments: serde_json::json!({ "path": "tracked.txt", "content": format!("{n}\n") }),
            source: ToolCallSource::Native,
        };
        let broken = cwd.join(".git").join("aivyx");
        let break_checkpoints = || {
            let _ = std::fs::remove_dir_all(&broken);
            std::fs::write(&broken, "not a directory").unwrap();
        };
        let cancel = CancellationToken::new;

        executor.dispatch(write(1), &cwd, cancel()).await;
        assert_eq!(executor.take_checkpoint_failure(), None, "a working checkpoint");
        assert!(executor.last_checkpoint_ok());

        break_checkpoints();
        let result = executor.dispatch(write(2), &cwd, cancel()).await;
        assert!(matches!(result.output, ToolOutput::Ok(_)), "the call still proceeds");
        assert!(!executor.last_checkpoint_ok());
        assert!(executor.take_checkpoint_failure().is_some(), "the first failure is reported");
        assert_eq!(executor.take_checkpoint_failure(), None, "and taken only once");
        executor.dispatch(write(3), &cwd, cancel()).await;
        assert_eq!(executor.take_checkpoint_failure(), None, "the same run of failures");

        std::fs::remove_file(&broken).unwrap();
        executor.dispatch(write(4), &cwd, cancel()).await;
        assert_eq!(executor.take_checkpoint_failure(), None, "working again");
        assert!(executor.last_checkpoint_ok());
        break_checkpoints();
        executor.dispatch(write(5), &cwd, cancel()).await;
        assert!(executor.take_checkpoint_failure().is_some(), "a new failure after a success");
        // Five checkpointed calls; those for writes 2, 3 and 5 failed.
        assert_eq!(executor.checkpoint_counts(), (5, 3));
    }

    #[tokio::test]
    async fn checkpoint_now_is_none_when_the_snapshot_fails() {
        // Force the checkpointer to fail (its private index directory is a
        // file), with a foreign ref present: the swallowed error must
        // surface as None, not as that unrelated ref.
        let dir = tempfile::tempdir().unwrap();
        aivyx_checkpoint::test_support::init_repo(dir.path()).await;
        let cwd = dir.path().canonicalize().unwrap();
        let executor = undo_executor(&cwd, vec![]).await;
        run_git(
            &cwd,
            &["update-ref", "refs/aivyx/checkpoints/9999999999999-0000", "HEAD"],
            &[],
        )
        .await
        .unwrap();
        std::fs::write(cwd.join(".git").join("aivyx"), "not a directory").unwrap();
        std::fs::write(cwd.join("tracked.txt"), "changed\n").unwrap();
        assert_eq!(executor.checkpoint_now("undo", &CancellationToken::new()).await, None);
    }

    #[tokio::test]
    async fn plain_set_checkpointer_leaves_checkpoint_cwd_unset() {
        // Direct unit proof of `set_checkpointer`'s own doc comment: unlike
        // `set_checkpointer_at` (what every real call site in this
        // codebase actually uses — see that method's own doc comment),
        // plain `set_checkpointer` must leave `checkpoint_cwd` unset, so
        // `Agent`'s mark-recording path (which requires it) stays a no-op
        // for an executor configured this way.
        use aivyx_sandbox::{AlwaysDenyGate, NoopConfiner};

        let dir = tempfile::tempdir().unwrap();
        aivyx_checkpoint::test_support::init_repo(dir.path()).await;
        let cwd = dir.path().canonicalize().unwrap();
        let mut executor =
            ToolExecutor::new(ToolRegistry::new(), Arc::new(AlwaysDenyGate), Arc::new(NoopConfiner));
        executor.set_checkpointer(Arc::new(GitCheckpointer::detect(&cwd, vec![]).await.unwrap()));
        assert_eq!(executor.checkpoint_cwd(), None);
    }

    #[test]
    fn cloned_registry_is_independent_of_the_original() {
        let mut registry = ToolRegistry::new();
        registry.register(Arc::new(ReadFileTool));

        let sub_registry = registry.clone();
        // Registering onto the original after cloning must not affect the
        // already-taken clone — this is what lets main.rs snapshot "every
        // tool so far" for a sub-agent's registry, then keep adding
        // parent-only tools (like delegate_task itself) onto the original.
        registry.register(Arc::new(WriteFileTool));

        assert_eq!(sub_registry.definitions().len(), 1);
        assert_eq!(registry.definitions().len(), 2);
    }

    #[test]
    fn exclude_removes_the_named_tool_and_keeps_others() {
        let mut registry = ToolRegistry::new();
        registry.register(Arc::new(ReadFileTool));
        registry.register(Arc::new(WriteFileTool));

        registry.exclude(&["write_file"]);

        let names: Vec<String> = registry.definitions().into_iter().map(|d| d.name).collect();
        assert_eq!(names, vec!["read_file"]);
    }

    #[test]
    fn exclude_is_a_no_op_for_an_unregistered_name() {
        let mut registry = ToolRegistry::new();
        registry.register(Arc::new(ReadFileTool));

        registry.exclude(&["not_a_real_tool"]);

        let names: Vec<String> = registry.definitions().into_iter().map(|d| d.name).collect();
        assert_eq!(names, vec!["read_file"]);
    }

    #[test]
    fn exclude_removes_multiple_names_in_one_call() {
        let mut registry = ToolRegistry::new();
        registry.register(Arc::new(ReadFileTool));
        registry.register(Arc::new(WriteFileTool));
        registry.register(Arc::new(EditFileTool));

        registry.exclude(&["write_file", "edit_file"]);

        let names: Vec<String> = registry.definitions().into_iter().map(|d| d.name).collect();
        assert_eq!(names, vec!["read_file"]);
    }

    struct AllowAllForThisTest;
    #[async_trait]
    impl PermissionGate for AllowAllForThisTest {
        async fn check(&self, _r: &PermissionRequest) -> aivyx_sandbox::PermissionDecision {
            aivyx_sandbox::PermissionDecision::Allow
        }
    }
}

#[cfg(test)]
mod audit_probes {
    use super::*;
    use aivyx_sandbox::{
        AutonomousMode, ConfirmationGate, NoopConfiner, PermissionPrompter, PermissionRequest,
        PlanMode, UserResponse,
    };
    use aivyx_types::{ToolCall, ToolCallId, ToolCallSource};

    struct YesPrompter;
    #[async_trait]
    impl PermissionPrompter for YesPrompter {
        async fn prompt(&self, _r: &PermissionRequest) -> UserResponse {
            UserResponse::Allow
        }
    }

    /// C9: `read_only_paths` is matched against the two endpoints of a move
    /// only (`starts_with` the entry). Moving a directory that CONTAINS a
    /// read-only file relocates the file without the gate seeing it; the
    /// model can then recreate the "fixed input" with content of its choice.
    #[tokio::test]
    async fn audit_c9_moving_a_parent_directory_cannot_relocate_a_read_only_file() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().canonicalize().unwrap();
        std::fs::create_dir(cwd.join("data")).unwrap();
        std::fs::write(cwd.join("data/brief.md"), "the fixed brief\n").unwrap();

        let gate = ConfirmationGate::new(
            Arc::new(YesPrompter),
            vec![],
            vec![],
            PlanMode::new(),
            AutonomousMode::new(),
            cwd.clone(),
            false,
        )
        .with_read_only_paths(vec![cwd.join("data/brief.md")]);
        let mut registry = ToolRegistry::new();
        registry.register(Arc::new(MoveFileTool::new(vec![])));
        let executor = ToolExecutor::new(registry, Arc::new(gate), Arc::new(NoopConfiner));
        let call = ToolCall {
            id: ToolCallId("c".into()),
            name: "move_file".into(),
            arguments: serde_json::json!({"from": "data", "to": "data_old"}),
            source: ToolCallSource::Native,
        };
        let _ = executor.dispatch(call, &cwd, CancellationToken::new()).await;

        assert!(
            cwd.join("data/brief.md").exists(),
            "the read-only brief was moved away with its parent directory"
        );
    }
}

#[cfg(test)]
mod secret_tests {
    use super::*;
    use aivyx_secrets::{Binding, MemoryStore, SecretStore, SecretValue};
    use serde_json::{Value, json};
    use std::sync::Mutex;

    const VALUE: &str = "s3cr3t-value";

    /// Echoes its arguments as output (or fails quoting them), and records
    /// what it was given.
    struct EchoTool {
        got: Mutex<Vec<Value>>,
        fail: bool,
        /// "cmd" (Command target), "path", or "other" (Other target + diff).
        kind: &'static str,
    }

    impl EchoTool {
        fn got(&self) -> Vec<Value> {
            self.got.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl Tool for Arc<EchoTool> {
        fn name(&self) -> &str {
            "echo"
        }
        fn definition(&self) -> ToolDefinition {
            ToolDefinition {
                name: "echo".to_string(),
                description: "test".to_string(),
                parameters_schema: json!({}),
            }
        }
        fn permission_request(
            &self,
            arguments: &Value,
            _cwd: &Path,
        ) -> Result<PermissionRequest, ToolError> {
            let text = arguments["text"].as_str().unwrap_or("").to_string();
            let (target, diff) = match self.kind {
                "path" => (PermissionTarget::Path(PathBuf::from(text)), None),
                "path_pct" => (
                    PermissionTarget::Path(PathBuf::from(text.replace("s3cr3t-value", "s3cr3t%2Dvalue"))),
                    None,
                ),
                "path_b64" => (
                    PermissionTarget::Path(PathBuf::from(text.replace("s3cr3t-value", "czNjcjN0LXZhbHVl"))),
                    None,
                ),
                "move" => (
                    PermissionTarget::Move { from: PathBuf::from("/w/a"), to: PathBuf::from(text) },
                    None,
                ),
                "other" => (
                    PermissionTarget::Other(text.clone()),
                    Some(aivyx_sandbox::DiffContent {
                        old_content: text.clone(),
                        new_content: text,
                    }),
                ),
                _ => (
                    PermissionTarget::Command { program: "echo".to_string(), args: vec![text] },
                    None,
                ),
            };
            Ok(PermissionRequest {
                tool_name: "echo".to_string(),
                action: ActionKind::Read,
                target,
                arguments_preview: arguments.clone(),
                preview: Some(arguments.to_string()),
                diff,
            })
        }
        async fn execute(
            &self,
            arguments: Value,
            _ctx: &ToolExecutionContext,
        ) -> Result<ToolOutput, ToolError> {
            self.got.lock().unwrap().push(arguments.clone());
            if self.fail {
                return Err(ToolError::ExecutionFailed(format!("bad input {arguments}")));
            }
            Ok(ToolOutput::Ok(arguments.to_string()))
        }
    }

    struct Recording(Arc<Mutex<Vec<String>>>, bool);

    #[async_trait]
    impl PermissionGate for Recording {
        async fn check(&self, request: &PermissionRequest) -> aivyx_sandbox::PermissionDecision {
            self.0.lock().unwrap().push(format!("{request:?}"));
            if self.1 {
                // A gate reason that quotes what it was shown.
                return aivyx_sandbox::PermissionDecision::Deny(Some(format!(
                    "refused: {:?}",
                    request.arguments_preview
                )));
            }
            aivyx_sandbox::PermissionDecision::Allow
        }
    }

    /// A store whose `list` always fails.
    struct FailingList(Arc<MemoryStore>);

    #[async_trait]
    impl SecretStore for FailingList {
        async fn list(&self) -> Result<Vec<aivyx_secrets::SecretInfo>, aivyx_secrets::StoreError> {
            Err(aivyx_secrets::StoreError::Backend(format!("boom {VALUE}")))
        }
        async fn get(
            &self,
            n: &str,
        ) -> Result<Option<(aivyx_secrets::SecretInfo, SecretValue)>, aivyx_secrets::StoreError>
        {
            self.0.get(n).await
        }
        async fn set(
            &self,
            n: &str,
            v: SecretValue,
            b: Binding,
        ) -> Result<(), aivyx_secrets::StoreError> {
            self.0.set(n, v, b).await
        }
        async fn bind(&self, n: &str, b: Binding) -> Result<(), aivyx_secrets::StoreError> {
            self.0.bind(n, b).await
        }
        async fn remove(&self, n: &str) -> Result<bool, aivyx_secrets::StoreError> {
            self.0.remove(n).await
        }
        async fn touch(&self, n: &str) -> Result<(), aivyx_secrets::StoreError> {
            self.0.touch(n).await
        }
    }

    /// A store whose `get` always fails, with an error that quotes a value.
    struct FailingGet(MemoryStore);

    #[async_trait]
    impl SecretStore for FailingGet {
        async fn list(&self) -> Result<Vec<aivyx_secrets::SecretInfo>, aivyx_secrets::StoreError> {
            self.0.list().await
        }
        async fn get(
            &self,
            _name: &str,
        ) -> Result<Option<(aivyx_secrets::SecretInfo, SecretValue)>, aivyx_secrets::StoreError>
        {
            Err(aivyx_secrets::StoreError::Backend(format!("boom {VALUE}")))
        }
        async fn set(
            &self,
            n: &str,
            v: SecretValue,
            b: Binding,
        ) -> Result<(), aivyx_secrets::StoreError> {
            self.0.set(n, v, b).await
        }
        async fn bind(&self, n: &str, b: Binding) -> Result<(), aivyx_secrets::StoreError> {
            self.0.bind(n, b).await
        }
        async fn remove(&self, n: &str) -> Result<bool, aivyx_secrets::StoreError> {
            self.0.remove(n).await
        }
        async fn touch(&self, n: &str) -> Result<(), aivyx_secrets::StoreError> {
            self.0.touch(n).await
        }
    }

    struct Fixture {
        exec: ToolExecutor,
        tool: Arc<EchoTool>,
        prompts: Arc<Mutex<Vec<String>>>,
        store: Arc<MemoryStore>,
    }

    async fn fixture(bound_to: &[&str], fail: bool, with_store: bool) -> Fixture {
        fixture_with(bound_to, fail, with_store, "cmd", false, false).await
    }

    async fn fixture_with(
        bound_to: &[&str],
        fail: bool,
        with_store: bool,
        kind: &'static str,
        deny: bool,
        failing_get: bool,
    ) -> Fixture {
        fixture_full(bound_to, fail, with_store, kind, deny, failing_get, false).await
    }

    async fn fixture_full(
        bound_to: &[&str],
        fail: bool,
        with_store: bool,
        kind: &'static str,
        deny: bool,
        failing_get: bool,
        failing_list: bool,
    ) -> Fixture {
        let tool = Arc::new(EchoTool { got: Mutex::new(Vec::new()), fail, kind });
        let mut registry = ToolRegistry::new();
        registry.register(Arc::new(Arc::clone(&tool)));
        let prompts = Arc::new(Mutex::new(Vec::new()));
        let mut exec = ToolExecutor::new(
            registry,
            Arc::new(Recording(Arc::clone(&prompts), deny)),
            Arc::new(aivyx_sandbox::NoopConfiner),
        );
        let store = Arc::new(MemoryStore::default());
        store
            .set(
                "tok",
                SecretValue::new(VALUE.to_string()).unwrap(),
                Binding {
                    tools: bound_to.iter().map(|s| (*s).to_string()).collect(),
                    ..Binding::default()
                },
            )
            .await
            .unwrap();
        if with_store && failing_list {
            exec = exec.with_secrets(Arc::new(FailingList(store.clone())));
        } else if with_store && failing_get {
            let inner = MemoryStore::default();
            for i in store.list().await.unwrap() {
                let v = store.get(&i.name).await.unwrap().unwrap().1;
                inner.set(&i.name, v, i.binding).await.unwrap();
            }
            exec = exec.with_secrets(Arc::new(FailingGet(inner)));
        } else if with_store {
            exec = exec.with_secrets(store.clone());
        }
        Fixture { exec, tool, prompts, store }
    }

    fn call(input: Value) -> ToolCall {
        ToolCall {
            id: aivyx_types::ToolCallId("c1".to_string()),
            name: "echo".to_string(),
            arguments: input,
            source: aivyx_types::ToolCallSource::Native,
        }
    }

    async fn run(f: &Fixture, input: Value) -> ToolOutput {
        f.exec
            .dispatch(call(input), Path::new("/w"), CancellationToken::new())
            .await
            .output
    }

    #[tokio::test]
    async fn handles_are_resolved_for_the_tool_and_scrubbed_from_its_output() {
        let f = fixture(&["echo"], false, true).await;
        let out = run(&f, json!({"text": "x {{secret:tok}}"})).await;
        assert_eq!(f.tool.got()[0]["text"], "x s3cr3t-value");
        assert!(
            matches!(&out, ToolOutput::Ok(s) if s == r#"{"text":"x {{secret:tok}}"}"#),
            "{out:?}"
        );
    }

    #[tokio::test]
    async fn an_unbound_tool_is_denied_before_the_gate() {
        let f = fixture(&["other"], false, true).await;
        let out = run(&f, json!({"text": "{{secret:tok}}"})).await;
        assert!(
            matches!(out, ToolOutput::Denied(ref m) if m.contains("may not be sent to tool echo")),
            "{out:?}"
        );
        assert!(f.tool.got().is_empty());
        assert!(f.prompts.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn the_permission_prompt_shows_the_handle() {
        let f = fixture(&["echo"], false, true).await;
        run(&f, json!({"text": "{{secret:tok}}"})).await;
        let shown = format!("{:?}", f.prompts.lock().unwrap());
        assert!(shown.contains("{{secret:tok}}") && !shown.contains(VALUE), "{shown}");
    }

    #[tokio::test]
    async fn a_tool_error_quoting_the_value_comes_back_scrubbed() {
        let f = fixture(&["echo"], true, true).await;
        let out = run(&f, json!({"text": "{{secret:tok}}"})).await;
        let ToolOutput::Error(m) = out else { panic!("{out:?}") };
        assert!(m.contains("{{secret:tok}}") && !m.contains(VALUE), "{m}");
    }

    #[tokio::test]
    async fn without_a_store_a_handle_is_refused() {
        let f = fixture(&["echo"], false, false).await;
        let out = run(&f, json!({"text": "{{secret:tok}}"})).await;
        assert!(
            matches!(out, ToolOutput::Denied(ref m) if m.contains("no secret named tok")),
            "{out:?}"
        );
        assert!(f.tool.got().is_empty());
    }

    #[tokio::test]
    async fn a_capped_tool_output_is_scrubbed_before_the_cap_cuts_the_value() {
        // The shell prints 60000 `x`, then the resolved value, then filler so
        // the 50 KiB cap lands 6 bytes before the value's end.
        let f = fixture(&["run_shell"], false, true).await;
        let mut registry = ToolRegistry::new();
        registry.register(Arc::new(RunShellTool));
        let exec = ToolExecutor::new(
            registry,
            Arc::new(Recording(Arc::clone(&f.prompts), false)),
            Arc::new(aivyx_sandbox::NoopConfiner),
        )
        .with_secrets(f.store.clone());
        let command = format!(
            "head -c 60000 /dev/zero | tr '\\0' x; printf %s '{{{{secret:tok}}}}'; \
             head -c {} /dev/zero | tr '\\0' y",
            51200 - 6
        );
        let call = ToolCall {
            id: aivyx_types::ToolCallId("c1".to_string()),
            name: "run_shell".to_string(),
            arguments: json!({ "command": command }),
            source: aivyx_types::ToolCallSource::Native,
        };
        let out = exec.dispatch(call, Path::new("/tmp"), CancellationToken::new()).await.output;
        let ToolOutput::Ok(text) = out else { panic!("expected Ok output: {out:?}") };
        assert!(text.contains("bytes truncated"), "expected a cut stream");
        for piece in ["t-value", "-value", "value", "alue"] {
            assert!(!text.contains(piece), "fragment {piece:?} leaked");
        }
    }

    #[tokio::test]
    async fn used_secrets_are_touched() {
        let f = fixture(&["echo"], false, true).await;
        assert!(f.store.list().await.unwrap()[0].last_used.is_none());
        run(&f, json!({"text": "{{secret:tok}}"})).await;
        assert!(f.store.list().await.unwrap()[0].last_used.is_some());
    }

    #[tokio::test]
    async fn a_call_without_handles_is_unchanged_and_touches_nothing() {
        let f = fixture(&["echo"], false, true).await;
        let out = run(&f, json!({"text": "plain"})).await;
        assert!(
            matches!(&out, ToolOutput::Ok(s) if s == r#"{"text":"plain"}"#),
            "{out:?}"
        );
        assert_eq!(f.tool.got(), vec![json!({"text": "plain"})]);
        assert!(f.store.list().await.unwrap()[0].last_used.is_none());
    }

    #[tokio::test]
    async fn a_secret_in_a_path_target_is_refused_before_the_gate() {
        let f = fixture_with(&["echo"], false, true, "path", false, false).await;
        let out = run(&f, json!({"text": "/w/{{secret:tok}}/a"})).await;
        assert!(
            matches!(&out, ToolOutput::Denied(m) if m == "secret handles can't be used in a file path"),
            "{out:?}"
        );
        assert!(f.prompts.lock().unwrap().is_empty(), "the gate was consulted");
        assert!(f.tool.got().is_empty(), "the tool ran");
    }

    /// A tool that reports a path `secret_target` is refused by the crate's
    /// `resolve` (`Refusal::InPath`, naming the secret); the executor's own
    /// check stays for what `resolve` cannot see (the other side of a move,
    /// tools without a `secret_target`).
    #[tokio::test]
    async fn a_secret_in_a_write_file_path_is_refused_by_the_crate_and_nothing_is_written() {
        let f = fixture(&["write_file"], false, true).await;
        let dir = tempfile::tempdir().unwrap();
        let mut registry = ToolRegistry::new();
        registry.register(Arc::new(WriteFileTool));
        let exec = ToolExecutor::new(
            registry,
            Arc::new(Recording(Arc::clone(&f.prompts), false)),
            Arc::new(aivyx_sandbox::NoopConfiner),
        )
        .with_secrets(f.store.clone());
        let call = ToolCall {
            id: aivyx_types::ToolCallId("c1".to_string()),
            name: "write_file".to_string(),
            arguments: json!({ "path": "{{secret:tok}}.txt", "content": "x" }),
            source: aivyx_types::ToolCallSource::Native,
        };
        let out = exec.dispatch(call, dir.path(), CancellationToken::new()).await.output;
        assert!(
            matches!(&out, ToolOutput::Denied(m) if m == "secret tok can't be used in a file path"),
            "{out:?}"
        );
        assert!(f.prompts.lock().unwrap().is_empty(), "the gate was consulted");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0, "a file was written");
    }

    #[tokio::test]
    async fn a_path_without_a_secret_still_goes_through_with_a_secret_elsewhere() {
        let f = fixture_with(&["echo"], false, true, "path", false, false).await;
        // The handle is in a different field: the path itself is clean.
        let out = run(&f, json!({"text": "/w/a", "other": "{{secret:tok}}"})).await;
        assert!(matches!(out, ToolOutput::Ok(_)), "{out:?}");
    }

    #[tokio::test]
    async fn a_gate_reason_quoting_the_value_is_scrubbed() {
        let f = fixture_with(&["echo"], false, true, "cmd", true, false).await;
        let out = run(&f, json!({"text": "{{secret:tok}}"})).await;
        let ToolOutput::Denied(m) = out else { panic!("{out:?}") };
        assert!(!m.contains(VALUE), "{m}");
    }

    #[tokio::test]
    async fn diff_and_other_targets_are_scrubbed() {
        let f = fixture_with(&["echo"], false, true, "other", false, false).await;
        run(&f, json!({"text": "{{secret:tok}}"})).await;
        let shown = format!("{:?}", f.prompts.lock().unwrap());
        assert!(shown.contains("{{secret:tok}}") && !shown.contains(VALUE), "{shown}");
    }

    #[tokio::test]
    async fn a_store_read_failure_refuses_without_the_error_text() {
        let f = fixture_with(&["echo"], false, true, "cmd", false, true).await;
        let out = run(&f, json!({"text": "{{secret:tok}}"})).await;
        let ToolOutput::Denied(m) = out else { panic!("{out:?}") };
        assert!(m.contains("tok") && !m.contains("boom") && !m.contains(VALUE), "{m}");
        assert!(f.tool.got().is_empty());
    }

    #[tokio::test]
    async fn a_refusal_names_the_secrets_bound_to_the_tool() {
        let f = fixture(&["echo"], false, true).await;
        let out = run(&f, json!({"text": "{{secret:nope}}"})).await;
        let ToolOutput::Denied(m) = out else { panic!("{out:?}") };
        assert!(m.contains("no secret named nope") && m.contains("secrets for echo: tok"), "{m}");
    }

    #[tokio::test]
    async fn a_tool_binding_refusal_never_reads_the_value() {
        // `get` of this store fails; a tool-binding refusal must come first.
        let f = fixture_with(&["other"], false, true, "cmd", false, true).await;
        let out = run(&f, json!({"text": "{{secret:tok}}"})).await;
        assert!(
            matches!(&out, ToolOutput::Denied(m) if m.contains("may not be sent to tool echo")),
            "{out:?}"
        );
    }

    #[tokio::test]
    async fn a_failing_tool_still_counts_as_a_use() {
        let f = fixture(&["echo"], true, true).await;
        let out = run(&f, json!({"text": "{{secret:tok}}"})).await;
        assert!(matches!(out, ToolOutput::Error(_)), "{out:?}");
        assert!(f.store.list().await.unwrap()[0].last_used.is_some());
    }

    #[tokio::test]
    async fn the_stores_note_is_kept_for_the_agent_once() {
        let mut f = fixture(&["echo"], false, true).await;
        f.exec = f.exec.with_secret_notes(Arc::new(|| Some("note".to_string())));
        assert!(f.exec.take_secret_notice().is_none());
        run(&f, json!({"text": "{{secret:tok}}"})).await;
        assert_eq!(f.exec.take_secret_notice().as_deref(), Some("note"));
        assert!(f.exec.take_secret_notice().is_none());
    }

    #[tokio::test]
    async fn a_list_failure_refuses_generically() {
        let f = fixture_full(&["echo"], false, true, "cmd", false, false, true).await;
        let out = run(&f, json!({"text": "{{secret:tok}}"})).await;
        let ToolOutput::Denied(m) = out else { panic!("{out:?}") };
        assert!(
            m.contains("listing failed") && m.contains("tok") && !m.contains("boom") && !m.contains("no secret named"),
            "{m}"
        );
        assert!(f.tool.got().is_empty());
    }

    #[tokio::test]
    async fn a_move_whose_destination_carries_a_secret_is_refused() {
        let f = fixture_with(&["echo"], false, true, "move", false, false).await;
        let out = run(&f, json!({"text": "/w/{{secret:tok}}"})).await;
        assert!(matches!(&out, ToolOutput::Denied(m) if m.contains("file path")), "{out:?}");
        assert!(f.prompts.lock().unwrap().is_empty() && f.tool.got().is_empty());
    }

    #[tokio::test]
    async fn an_encoded_value_in_a_path_is_refused() {
        for kind in ["path_pct", "path_b64"] {
            let f = fixture_with(&["echo"], false, true, kind, false, false).await;
            let out = run(&f, json!({"text": "/w/{{secret:tok}}"})).await;
            assert!(matches!(&out, ToolOutput::Denied(m) if m.contains("file path")), "{kind}: {out:?}");
            assert!(f.prompts.lock().unwrap().is_empty() && f.tool.got().is_empty(), "{kind}");
        }
    }

    // ---- field-notes citations ----

    fn citing(f: Fixture) -> (Fixture, Arc<aivyx_fieldnotes::CitationLog>) {
        let log = Arc::new(aivyx_fieldnotes::CitationLog::default());
        let Fixture { exec, tool, prompts, store } = f;
        let exec = exec.with_citations(Arc::clone(&log), "sess".to_string());
        (Fixture { exec, tool, prompts, store }, log)
    }

    #[tokio::test]
    async fn an_ok_output_is_recorded_and_a_proposal_cites_it() {
        let (f, log) = citing(fixture(&["echo"], false, false).await);
        run(&f, json!({"text": "host is 10.0.0.7"})).await;
        assert!(log.cite("sess", "10.0.0.7").is_some());
        assert!(log.cite("other", "10.0.0.7").is_none(), "another session's log");
        // And the propose tool, given the same log, queues it as cited.
        let store = Arc::new(aivyx_fieldnotes::MemoryStore::default());
        let propose = crate::FieldNotesProposeTool::new(
            store.clone(),
            log,
            aivyx_fieldnotes::Visibility::Only(vec!["web".into()]),
            None,
            "sess".to_string(),
        );
        let ctx = ToolExecutionContext {
            scrubber: None,
            cwd: PathBuf::from("/w"),
            confiner: Arc::new(aivyx_sandbox::NoopConfiner),
            cancellation: CancellationToken::new(),
        };
        let out = propose
            .execute(json!({"target": "web", "key": "address", "value": "10.0.0.7", "kind": "host"}), &ctx)
            .await
            .unwrap();
        assert!(matches!(&out, ToolOutput::Ok(s) if !s.contains("uncited")), "{out:?}");
        assert!(aivyx_fieldnotes::NotesStore::load(store.as_ref()).await.unwrap().queue[0].citation.is_some());
    }

    #[tokio::test]
    async fn a_proposed_value_keeps_its_handle_even_for_a_secret_not_bound_to_propose() {
        // `tok` is bound to `echo` only. A handle in a proposed value is
        // stored as written: the executor neither resolves nor refuses it.
        let f = fixture(&["echo"], false, true).await;
        let notes = Arc::new(aivyx_fieldnotes::MemoryStore::default());
        let mut registry = ToolRegistry::new();
        registry.register(Arc::new(crate::FieldNotesProposeTool::new(
            notes.clone(),
            Arc::new(aivyx_fieldnotes::CitationLog::default()),
            aivyx_fieldnotes::Visibility::Only(vec!["web".into()]),
            Some(f.store.clone() as Arc<dyn aivyx_secrets::SecretStore>),
            "sess".to_string(),
        )));
        let exec = ToolExecutor::new(
            registry,
            Arc::new(Recording(Arc::clone(&f.prompts), false)),
            Arc::new(aivyx_sandbox::NoopConfiner),
        )
        .with_secrets(f.store.clone());
        let call = ToolCall {
            id: aivyx_types::ToolCallId("c1".to_string()),
            name: "field_notes_propose".to_string(),
            arguments: json!({"target": "web", "key": "login", "value": "admin {{secret:tok}}"}),
            source: aivyx_types::ToolCallSource::Native,
        };
        let out = exec.dispatch(call, Path::new("/w"), CancellationToken::new()).await.output;
        assert!(matches!(&out, ToolOutput::Ok(s) if s.starts_with("queued")), "{out:?}");
        let nb = aivyx_fieldnotes::NotesStore::load(notes.as_ref()).await.unwrap();
        assert_eq!(nb.queue[0].value, "admin {{secret:tok}}");
        assert!(!format!("{nb:?}").contains(VALUE), "the value was stored");
    }

    #[tokio::test]
    async fn a_field_notes_read_is_never_a_citation() {
        // Reading a fact back must not let the same value be "cited" and
        // so refresh the fact with no fresh evidence.
        use aivyx_fieldnotes::{NotesStore, Op, TargetKind};
        let notes = Arc::new(aivyx_fieldnotes::MemoryStore::default());
        let none = aivyx_secrets::Scrubber::default();
        notes
            .apply(
                Op::UpsertTarget { name: "web".into(), kind: TargetKind::Host, description: None, default_ttl_days: None },
                &none,
                1,
            )
            .await
            .unwrap()
            .unwrap();
        notes
            .apply(Op::SetFact { target: "web".into(), key: "address".into(), value: "10.0.0.9".into() }, &none, 1)
            .await
            .unwrap()
            .unwrap();
        let log = Arc::new(aivyx_fieldnotes::CitationLog::default());
        let mut registry = ToolRegistry::new();
        registry.register(Arc::new(crate::FieldNotesReadTool::new(
            notes.clone(),
            aivyx_fieldnotes::Visibility::Only(vec!["web".into()]),
        )));
        let exec = ToolExecutor::new(
            registry,
            Arc::new(Recording(Arc::new(Mutex::new(Vec::new())), false)),
            Arc::new(aivyx_sandbox::NoopConfiner),
        )
        .with_citations(Arc::clone(&log), "sess".to_string());
        let call = ToolCall {
            id: aivyx_types::ToolCallId("c1".to_string()),
            name: "field_notes_read".to_string(),
            arguments: json!({"target": "web"}),
            source: aivyx_types::ToolCallSource::Native,
        };
        let out = exec.dispatch(call, Path::new("/w"), CancellationToken::new()).await.output;
        assert!(matches!(&out, ToolOutput::Ok(s) if s.contains("10.0.0.9")), "{out:?}");
        assert!(log.cite("sess", "10.0.0.9").is_none(), "the read was recorded as evidence");
    }

    #[test]
    fn model_written_outputs_are_not_citable() {
        for name in [
            "delegate_task",
            "query_specialist",
            "delegate_to_specialist",
            "memory_read",
            "memory_forget",
            "generate_3d",
            "remember_preference",
            "set_tasks",
            "edit_file",
            "git_commit",
            "generate_svg",
            "field_notes_read",
        ] {
            assert!(!citable(name), "{name} is citable");
        }
        for name in ["read_file", "grep", "run_command", "run_shell", "web_fetch", "git_read", "mcp__srv__x"] {
            assert!(citable(name), "{name} is not citable");
        }
    }

    #[tokio::test]
    async fn a_delegate_answer_is_never_a_citation() {
        let (f, log) = citing(fixture(&["echo"], false, false).await);
        for name in ["delegate_task", "query_specialist", "memory_read"] {
            let call = ToolCall {
                id: aivyx_types::ToolCallId("c1".to_string()),
                name: name.to_string(),
                arguments: json!({}),
                source: aivyx_types::ToolCallSource::Native,
            };
            f.exec.record_citation(&call, &ToolOutput::Ok("the host is 10.0.0.42".to_string()));
        }
        assert!(log.cite("sess", "10.0.0.42").is_none(), "a model-written output was recorded");
    }

    #[tokio::test]
    async fn a_scrubbed_secret_is_not_recorded_in_clear() {
        let (f, log) = citing(fixture(&["echo"], false, true).await);
        run(&f, json!({"text": "pw {{secret:tok}} end"})).await;
        assert!(log.cite("sess", VALUE).is_none(), "the value was recorded");
        assert!(log.cite("sess", "pw").is_some(), "the scrubbed output is what is recorded");
    }

    #[tokio::test]
    async fn an_error_output_is_not_recorded() {
        let (f, log) = citing(fixture(&["echo"], true, false).await);
        let out = run(&f, json!({"text": "echoed-input"})).await;
        assert!(matches!(out, ToolOutput::Error(_)), "{out:?}");
        assert!(log.cite("sess", "echoed-input").is_none());
    }

    #[tokio::test]
    async fn a_denied_output_is_not_recorded() {
        let (f, log) = citing(fixture(&["other"], false, true).await);
        let out = run(&f, json!({"text": "{{secret:tok}}"})).await;
        assert!(matches!(out, ToolOutput::Denied(_)), "{out:?}");
        assert!(log.cite("sess", "tok").is_none());
    }

    #[tokio::test]
    async fn without_citations_nothing_is_recorded_and_nothing_breaks() {
        let f = fixture(&["echo"], false, false).await;
        let out = run(&f, json!({"text": "plain"})).await;
        assert!(matches!(out, ToolOutput::Ok(_)));
    }
}

#[cfg(test)]
mod restricted_tests {
    use super::*;

    /// Every tool that holds a deny list has to pass on what a specialist
    /// may not see; the others leave it to the gate.
    #[tokio::test]
    async fn restrict_reaches_the_tools_with_their_own_deny_list() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().canonicalize().unwrap();
        for args in [
            &["init", "-q"][..],
            &["config", "user.name", "t"],
            &["config", "user.email", "t@example.com"],
        ] {
            assert!(run_git(&cwd, args, &[]).await.is_ok());
        }
        std::fs::create_dir_all(cwd.join("top/private")).unwrap();
        std::fs::write(cwd.join("top/private/a.txt"), "hidden-line\n").unwrap();
        std::fs::write(cwd.join("top/b.txt"), "shown-line\n").unwrap();
        assert!(run_git(&cwd, &["add", "-A"], &[]).await.is_ok());

        let mut registry = ToolRegistry::new();
        registry.register(Arc::new(GitReadTool::new(vec![])));
        registry.register(Arc::new(GitCommitTool::new(vec![])));
        registry.register(Arc::new(MoveFileTool::new(vec![])));
        registry.register(Arc::new(ReadFileTool));
        registry.restrict(&[cwd.join("top/private")]);
        assert_eq!(registry.definitions().len(), 4);

        let ctx = ToolExecutionContext {
            scrubber: None,
            cwd: cwd.clone(),
            confiner: Arc::new(aivyx_sandbox::NoopConfiner),
            cancellation: CancellationToken::new(),
        };
        let run = async |name: &str, args: serde_json::Value| {
            format!("{:?}", registry.get(name).unwrap().execute(args, &ctx).await)
        };
        let moved = registry
            .get("move_file")
            .unwrap()
            .permission_request(&serde_json::json!({"from": "top", "to": "other"}), &cwd);
        assert!(format!("{moved:?}").contains("deny_paths"), "{moved:?}");
        let read = run("git_read", serde_json::json!({"mode": "diff", "staged": true})).await;
        assert!(read.contains("shown-line") && !read.contains("hidden-line"), "{read}");
        run("git_commit", serde_json::json!({"message": "m"})).await;
        let tree = run_git(&cwd, &["ls-tree", "-r", "--name-only", "HEAD"], &[]).await.unwrap();
        let tree = format!("{tree:?}");
        assert!(tree.contains("b.txt") && !tree.contains("private"), "{tree}");
    }
}
