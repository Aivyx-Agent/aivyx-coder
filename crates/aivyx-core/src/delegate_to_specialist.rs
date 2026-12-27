//! `DelegateToSpecialistTool`: an attenuated sibling to `delegate_task`
//! (`delegate.rs`) -- spins up a specialist `Agent` scoped to one
//! `aivyx_team::TeamMember`'s `effective_tool_allowlist` and `persona`,
//! reusing the exact same shared gate/confiner/checkpointer,
//! fresh-history, bounded-iteration mechanism `delegate_task` already
//! has. Registered conditionally in `agent_builder.rs`, gated on
//! `[team] enabled` (`TeamSettings`, off by default) -- see
//! `docs/superpowers/specs/2026-09-20-nonagon-team-entry-point-design.md`.
//! The team is `aivyx_team::default_coding_roster()` or the user's own
//! (`[team] roster_path`).
//!
//! A specialist also has its own `extra_deny_paths` on top of the lead's
//! `deny_paths`: in the gate and the confiner
//! (`specialist_enforcement::scoped_gate_and_confiner`), in the tools that
//! hold a deny list themselves (`specialist_registry`) and in its repo map.

use std::path::Path;
use std::sync::Arc;

use aivyx_llm::LlmBackend;
use aivyx_repomap::RepoMap;
use aivyx_sandbox::{
    ActionKind, AutonomousMode, InjectionTaint, PermissionRequest, PermissionTarget, PlanMode,
};
use aivyx_team::TeamConfig;
use aivyx_tools::{
    GitCheckpointer, Tool, ToolError, ToolExecutionContext, ToolExecutor, ToolRegistry,
};
use aivyx_types::{ToolDefinition, ToolOutput};
use async_trait::async_trait;
use schemars::JsonSchema;
use serde::Deserialize;
use tokio::sync::mpsc;
use tokio::sync::mpsc::UnboundedSender;

use crate::agent::{Agent, AgentConfig, AgentEvent, EditFormat};
use crate::sub_agent::{Exchange, SubAgent, edit_format_for, own_task_list};

#[derive(Deserialize, JsonSchema)]
struct DelegateToSpecialistArgs {
    /// The name of a `TeamConfig` member to delegate to -- must match one
    /// of the specialists listed in this tool's own description (one of
    /// `team.members`' `name` fields, excluding the team's own `lead`,
    /// which is never a valid target).
    member: String,
    /// A complete, self-contained description of the task for the
    /// specialist -- it starts with no context beyond this text and the
    /// specialist's own persona.
    task: String,
}

const NO_TEXT_RESPONSE: &str = "(the sub-agent produced no text response)";

/// Every team member other than the lead itself -- the lead is never a
/// valid `delegate_to_specialist` target (see `execute()`'s own
/// lead-rejection check), so it's excluded from both the tool's
/// description and its unknown-member error message; offering it as a
/// choice in either place would just steer the model into an immediate
/// second error.
pub(crate) fn specialists(team: &TeamConfig) -> impl Iterator<Item = &aivyx_team::TeamMember> {
    team.members.iter().filter(move |m| m.name != team.lead)
}

/// "name (Role), name (Role), ..." -- interpolated into the tool's own
/// `definition()` description so a small local model has a discoverable
/// vocabulary for `member` instead of having to guess an exact string.
pub(crate) fn specialist_roster_description(team: &TeamConfig) -> String {
    specialists(team)
        .map(|m| format!("{} ({})", m.name, m.role))
        .collect::<Vec<_>>()
        .join(", ")
}

/// "name, name, ..." -- interpolated into the unknown-member error so a
/// model that guessed wrong has a recovery path in the same tool result.
pub(crate) fn specialist_names(team: &TeamConfig) -> String {
    specialists(team)
        .map(|m| m.name.as_str())
        .collect::<Vec<_>>()
        .join(", ")
}

/// Turns `member`'s `tool_allowlist` into an attenuated `ToolRegistry`:
/// every tool in `parent_registry` whose name is in
/// `aivyx_team::effective_tool_allowlist(member, ...)`, nothing else.
/// Does not re-validate `member`'s `tool_allowlist` against
/// `parent_registry` -- an allowlist entry naming a tool the parent
/// doesn't actually have is silently absent from the result (that's
/// `TeamConfig::validate`'s job, at config-load time, not this
/// function's).
pub fn compute_specialist_registry(
    member: &aivyx_team::TeamMember,
    parent_registry: &ToolRegistry,
) -> ToolRegistry {
    // Bound once, owned, so the borrowed &str names below have
    // somewhere to live for the rest of this function.
    let definitions = parent_registry.definitions();
    let parent_names: Vec<&str> = definitions.iter().map(|d| d.name.as_str()).collect();
    let effective = aivyx_team::effective_tool_allowlist(member, &parent_names);
    let effective_set: std::collections::HashSet<&str> =
        effective.iter().map(|s| s.as_str()).collect();
    let exclude_names: Vec<&str> = parent_names
        .into_iter()
        .filter(|name| !effective_set.contains(name))
        .collect();
    let mut attenuated = parent_registry.clone();
    attenuated.exclude(&exclude_names);
    attenuated
}

/// The registry `member` works with in `cwd`: its allowed tools, with its
/// `extra_deny_paths` in those that hold a deny list, because the gate
/// allows a search as a whole. With `verified`, a member without
/// `run_command` still gets it for the automatic check after its edits,
/// which otherwise could never pass.
pub(crate) fn specialist_registry(
    member: &aivyx_team::TeamMember,
    parent_registry: &ToolRegistry,
    cwd: &Path,
    verified: bool,
) -> ToolRegistry {
    let mut registry = compute_specialist_registry(member, parent_registry);
    let extra = crate::specialist_enforcement::extra_deny_paths(member, cwd);
    if !extra.is_empty() {
        registry.restrict(&extra);
    }
    if verified
        && registry.get("run_command").is_none()
        && let Some(tool) = parent_registry.get("run_command")
    {
        registry.set_verify_only(Arc::clone(tool));
    }
    registry
}

pub struct DelegateToSpecialistConfig {
    pub llm: Arc<dyn LlmBackend>,
    pub enforcement: crate::specialist_enforcement::SpecialistEnforcementIngredients,
    pub checkpointer: Option<Arc<GitCheckpointer>>,
    pub repo_map: Option<(Arc<RepoMap>, u32)>,
    pub events_tx: UnboundedSender<AgentEvent>,
    /// The parent's full tool registry -- `compute_specialist_registry`
    /// attenuates it per-member at call time, so (unlike
    /// `delegate_task`'s pre-cloned, pre-excluded `sub_agent_registry`)
    /// this is the *unfiltered* parent registry, cloned once here at
    /// construction time (before this tool itself is registered onto
    /// it, in `agent_builder.rs`, mirroring `delegate_task`'s own
    /// recursion-prevention structure -- see the module doc comment).
    pub parent_registry: ToolRegistry,
    pub team: TeamConfig,
    pub plan_mode: PlanMode,
    pub autonomous_mode: AutonomousMode,
    pub injection_taint: InjectionTaint,
    pub context_tokens: u32,
    pub edit_format: EditFormat,
    pub verification: Option<(String, u32)>,
    /// `[verification] sandbox_failures`, for the sub-agent's own
    /// verification (see `Agent::set_sandbox_failures`).
    pub sandbox_failures: crate::SandboxFailures,
    pub max_iterations: u32,
    pub broker_mode: bool,
    /// Mirrors `DelegateTaskConfig::generated_ignore`'s doc comment in
    /// `delegate.rs` -- without this, a specialist built here would keep
    /// `Agent::new`'s built-in default instead of the user's own
    /// configured `[git] ignore` list.
    pub generated_ignore: Vec<String>,
}

pub struct DelegateToSpecialistTool {
    config: DelegateToSpecialistConfig,
}

impl DelegateToSpecialistTool {
    pub fn new(config: DelegateToSpecialistConfig) -> Self {
        Self { config }
    }
}

/// Builds the specialist `delegate_to_specialist` drives one task
/// against -- extracted to its own function (mirrors `delegate.rs`'s
/// `build_sub_agent`) so a test can construct one directly and inspect it
/// (e.g. via `Agent::generated_ignore()`) without a full tool call -- note
/// that doing so skips the checkpointer wiring `execute()` itself does
/// (`set_checkpointer_at`, so the specialist's own change-summary
/// machinery actually runs), since `sub_executor` is built and passed in
/// by the caller here.
fn build_specialist_agent(
    config: &DelegateToSpecialistConfig,
    member: &aivyx_team::TeamMember,
    sub_executor: ToolExecutor,
    tasks: Arc<std::sync::Mutex<Vec<aivyx_types::Task>>>,
    cwd: &Path,
    sub_tx: UnboundedSender<AgentEvent>,
) -> Agent {
    let edit_format = edit_format_for(&sub_executor, config.edit_format);
    let mut specialist = Agent::new(
        Arc::clone(&config.llm),
        sub_executor,
        format!("{} {}", member.persona, crate::FIXED_INPUTS_RULE),
        AgentConfig {
            // Deliberately 1, not `config.max_iterations` -- see
            // `delegate.rs`'s identical `max_tool_iterations: 1` comment
            // for why: the outer loop in `execute()` bounds the
            // specialist's total LLM round-trip budget instead.
            max_tool_iterations: 1,
            context_tokens: config.context_tokens,
            edit_format,
        },
        tasks,
        config.plan_mode.clone(),
        config.autonomous_mode.clone(),
        sub_tx,
    );
    if let Some(task) = &member.task {
        specialist.set_route_task(task.parse().unwrap_or_else(|never| match never {}));
    }
    if let Some((map, budget)) = &config.repo_map {
        let map = crate::specialist_enforcement::scoped_repo_map(map, member, cwd);
        specialist.set_repo_map(map, *budget);
    }
    if let Some((command, max_retries)) = &config.verification {
        specialist.set_verification(command.clone(), *max_retries);
    }
    specialist.set_sandbox_failures(config.sandbox_failures.clone());
    // Must be the parent's own *shared* instance -- see
    // `DelegateTaskConfig::injection_taint`'s doc comment in `delegate.rs`
    // for why a fresh, disconnected instance here would let a
    // specialist's own ingested content poison autonomous mode with the
    // guard never seeing it.
    specialist.set_injection_taint(config.injection_taint.clone());
    specialist.set_broker_mode(config.broker_mode);
    // Every round trip ends at the cap of 1 (above): no pause notice each time.
    specialist.set_announce_cap_pause(false);
    // See `DelegateToSpecialistConfig::generated_ignore`'s doc comment --
    // without this, the specialist would keep `Agent::new`'s built-in
    // default instead of the user's own configured `[git] ignore` list.
    specialist.set_generated_ignore(config.generated_ignore.clone());
    specialist
}

#[async_trait]
impl Tool for DelegateToSpecialistTool {
    fn name(&self) -> &str {
        "delegate_to_specialist"
    }

    // Its agent stops its own tools first.
    fn stop_grace(&self) -> std::time::Duration {
        std::time::Duration::from_secs(15)
    }

    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: self.name().to_string(),
            description: format!(
                "Delegate a bounded task to a named team specialist -- a fresh \
                sub-agent scoped to that specialist's own role and tool access (narrower than \
                yours), with its own isolated conversation history. Write a complete, \
                self-contained task description: the specialist starts with no context beyond \
                what you write here plus its own persona. Returns the specialist's final answer \
                as text. Available specialists: {}.",
                specialist_roster_description(&self.config.team)
            ),
            parameters_schema: serde_json::Value::from(schemars::schema_for!(
                DelegateToSpecialistArgs
            )),
        }
    }

    // Offered during plan mode too, not hidden: see `delegate.rs`'s
    // identical override on `DelegateTaskTool` for the full rationale --
    // the specialist's own turn loop reads the same shared `PlanMode`
    // flag baked into `self.config.plan_mode`, so a specialist spawned
    // during plan mode automatically only sees read-only tools (further
    // narrowed by `compute_specialist_registry`'s attenuation on top) --
    // it degrades gracefully rather than needing this tool hidden
    // outright.
    fn mutates_outside_session(&self) -> bool {
        false
    }

    fn permission_request(
        &self,
        _arguments: &serde_json::Value,
        _cwd: &Path,
    ) -> Result<PermissionRequest, ToolError> {
        Ok(PermissionRequest {
            tool_name: self.name().to_string(),
            action: ActionKind::Internal,
            target: PermissionTarget::Other("delegate_to_specialist".to_string()),
            arguments_preview: serde_json::json!({}),
            preview: None,
            diff: None,
        })
    }

    async fn execute(
        &self,
        arguments: serde_json::Value,
        ctx: &ToolExecutionContext,
    ) -> Result<ToolOutput, ToolError> {
        let args: DelegateToSpecialistArgs = serde_json::from_value(arguments)
            .map_err(|err| ToolError::InvalidArguments(err.to_string()))?;

        // The lead delegates; it never executes. Checked first, before any
        // other lookup/construction work, since a lead persona typically
        // says exactly that while also being attenuated down to almost no
        // tools -- delegating to it would just produce a near-useless
        // specialist instead of a clear, actionable error.
        if args.member == self.config.team.lead {
            return Ok(ToolOutput::Error(format!(
                "cannot delegate to the team's own lead ({:?}) -- delegate to one of the \
                other specialists instead: {}",
                args.member,
                specialist_names(&self.config.team)
            )));
        }

        let Some(member) = self
            .config
            .team
            .members
            .iter()
            .find(|m| m.name == args.member)
        else {
            return Ok(ToolOutput::Error(format!(
                "unknown team member: {:?} -- valid specialists: {}",
                args.member,
                specialist_names(&self.config.team)
            )));
        };

        let mut registry = specialist_registry(
            member,
            &self.config.parent_registry,
            &ctx.cwd,
            self.config.verification.is_some(),
        );
        let tasks = own_task_list(&mut registry, &self.config.plan_mode);
        let (gate, confiner) = crate::specialist_enforcement::scoped_gate_and_confiner(
            &self.config.enforcement,
            member,
            &ctx.cwd,
        );
        let mut sub_executor = ToolExecutor::new(registry, gate, confiner);
        if let Some(checkpointer) = &self.config.checkpointer {
            // `set_checkpointer_at`, not plain `set_checkpointer` -- same
            // cwd/deny_paths the main agent's own executor uses. Note this
            // is `enforcement.base_deny_paths` (the lead's own deny_paths),
            // not `member`'s own attenuated/extended deny list from
            // `scoped_gate_and_confiner` above -- `checkpointer` itself was
            // detected (`agent_builder.rs`) with the lead's `deny_paths`
            // only, and `checkpoint_now`'s tree verification requires the
            // exact same excludes it was built with, so this must match
            // that, not the (possibly wider) per-specialist gate scoping.
            sub_executor.set_checkpointer_at(
                ctx.cwd.clone(),
                self.config.enforcement.base_deny_paths.clone(),
                Arc::clone(checkpointer),
            );
        }

        let (sub_tx, events) = mpsc::unbounded_channel();
        let agent =
            build_specialist_agent(&self.config, member, sub_executor, tasks, &ctx.cwd, sub_tx);
        let run = Exchange {
            events_tx: &self.config.events_tx,
            max_iterations: self.config.max_iterations,
            autonomous_mode: &self.config.autonomous_mode,
            injection_taint: &self.config.injection_taint,
            failed: "sub-agent failed",
            empty: NO_TEXT_RESPONSE,
        };
        Ok(SubAgent { agent, events }.exchange(args.task, ctx, &run).await)
    }
}

/// Shared lightweight test fixtures for building a synthetic, non-empty
/// `ToolRegistry` -- used by both `registry_attenuation_tests` (which
/// exercises `compute_specialist_registry` in isolation) and
/// `delegation_tests` (which needs a *non-empty* `parent_registry` to
/// prove attenuation reaches all the way through `execute()`). Shared
/// here rather than duplicated so the two modules can't drift apart on
/// what a "named tool" fixture even means.
#[cfg(test)]
mod test_support {
    use super::*;

    // A minimal Tool impl for building a test registry -- named tools
    // with no real behavior, matching this crate's existing test
    // conventions of lightweight stand-ins rather than the real
    // aivyx-tools types (which this crate cannot depend on -- see the
    // parent plan's Global Constraints on dependency direction).
    pub(super) struct NamedTool(pub(super) &'static str);
    #[async_trait::async_trait]
    impl Tool for NamedTool {
        fn name(&self) -> &str {
            self.0
        }
        fn definition(&self) -> aivyx_types::ToolDefinition {
            aivyx_types::ToolDefinition {
                name: self.0.to_string(),
                description: String::new(),
                parameters_schema: serde_json::json!({}),
            }
        }
        fn permission_request(
            &self,
            _arguments: &serde_json::Value,
            _cwd: &std::path::Path,
        ) -> Result<aivyx_sandbox::PermissionRequest, aivyx_tools::ToolError> {
            unreachable!("not exercised by these tests")
        }
        async fn execute(
            &self,
            _arguments: serde_json::Value,
            _ctx: &aivyx_tools::ToolExecutionContext,
        ) -> Result<aivyx_types::ToolOutput, aivyx_tools::ToolError> {
            unreachable!("not exercised by these tests")
        }
    }

    pub(super) fn registry_with(names: &[&'static str]) -> ToolRegistry {
        let mut registry = ToolRegistry::new();
        for name in names {
            registry.register(Arc::new(NamedTool(name)));
        }
        registry
    }
}

#[cfg(test)]
mod delegation_tests {
    use super::test_support::registry_with;
    use super::*;
    use aivyx_llm::{ChatRequest, FinishReason, LlmError, StreamEvent};
    use aivyx_sandbox::NoopConfiner;
    use aivyx_team::TeamMember;
    use aivyx_tools::WriteFileTool;
    use async_trait::async_trait;
    use futures::StreamExt;
    use futures::stream::BoxStream;
    use std::sync::Mutex;
    use tokio_util::sync::CancellationToken;

    struct MockBackend {
        responses: Mutex<std::collections::VecDeque<Vec<StreamEvent>>>,
        received: Mutex<Vec<ChatRequest>>,
    }

    impl MockBackend {
        fn new(responses: Vec<Vec<StreamEvent>>) -> Self {
            Self {
                responses: Mutex::new(responses.into()),
                received: Mutex::new(Vec::new()),
            }
        }
    }

    #[async_trait]
    impl LlmBackend for MockBackend {
        fn model_id(&self) -> &str {
            "mock"
        }

        async fn stream_chat(
            &self,
            request: ChatRequest,
        ) -> Result<BoxStream<'static, Result<StreamEvent, LlmError>>, LlmError> {
            self.received.lock().unwrap().push(request);
            let events = self
                .responses
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or_default();
            Ok(futures::stream::iter(events.into_iter().map(Ok::<StreamEvent, LlmError>)).boxed())
        }
    }

    struct AlwaysAllowPrompter;
    #[async_trait]
    impl aivyx_sandbox::PermissionPrompter for AlwaysAllowPrompter {
        async fn prompt(&self, _request: &PermissionRequest) -> aivyx_sandbox::UserResponse {
            aivyx_sandbox::UserResponse::Allow
        }
    }

    fn text_response(text: &str) -> Vec<StreamEvent> {
        vec![
            StreamEvent::TextDelta(text.to_string()),
            StreamEvent::Done {
                finish_reason: FinishReason::Stop,
            },
        ]
    }

    fn exec_ctx(cwd: &std::path::Path) -> ToolExecutionContext {
        ToolExecutionContext {
            scrubber: None,
            cwd: cwd.to_path_buf(),
            confiner: Arc::new(NoopConfiner),
            cancellation: CancellationToken::new(),
        }
    }

    fn simple_team() -> TeamConfig {
        TeamConfig {
            lead: "coordinator".to_string(),
            members: vec![
                TeamMember {
                    task: None,
                    name: "coordinator".to_string(),
                    role: "Lead".to_string(),
                    persona: "You delegate.".to_string(),
                    tool_allowlist: vec![],
                    extra_deny_paths: vec![],
                },
                TeamMember {
                    task: None,
                    name: "implementer".to_string(),
                    role: "Implementer".to_string(),
                    persona: "You are the implementer specialist. You write code.".to_string(),
                    tool_allowlist: vec![],
                    extra_deny_paths: vec![],
                },
            ],
        }
    }

    fn base_config(
        llm: Arc<dyn LlmBackend>,
        events_tx: UnboundedSender<AgentEvent>,
        team: TeamConfig,
    ) -> DelegateToSpecialistConfig {
        DelegateToSpecialistConfig {
            llm,
            enforcement: crate::specialist_enforcement::SpecialistEnforcementIngredients {
                prompter: Arc::new(AlwaysAllowPrompter),
                base_deny_paths: vec![],
                read_only_paths: vec![],
                pre_approved_commands: vec![],
                plan_mode: PlanMode::new(),
                autonomous_mode: AutonomousMode::new(),
                editor_approval_enabled: false,
                injection_taint: InjectionTaint::new(),
                extra_read_paths: vec![],
                confine_options: aivyx_sandbox::ConfineOptions::new().require_enforcement(false),
            },
            checkpointer: None,
            repo_map: None,
            events_tx,
            parent_registry: ToolRegistry::new(),
            team,
            plan_mode: PlanMode::new(),
            autonomous_mode: AutonomousMode::new(),
            injection_taint: InjectionTaint::new(),
            context_tokens: 8192,
            edit_format: EditFormat::Native,
            verification: None,
            sandbox_failures: Default::default(),
            max_iterations: 3,
            broker_mode: false,
            generated_ignore: aivyx_tools::default_generated_patterns(),
        }
    }

    #[tokio::test]
    async fn delegating_to_a_known_member_returns_the_specialists_final_answer() {
        let llm = Arc::new(MockBackend::new(vec![text_response(
            "done: the fix is applied",
        )]));
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let config = base_config(Arc::clone(&llm) as Arc<dyn LlmBackend>, tx, simple_team());
        let tool = DelegateToSpecialistTool::new(config);
        let ctx = exec_ctx(std::path::Path::new("."));
        let args = serde_json::json!({ "member": "implementer", "task": "fix the bug" });
        let result = tool.execute(args, &ctx).await.unwrap();
        match result {
            ToolOutput::Ok(text) => assert!(text.contains("done: the fix is applied")),
            other => panic!("expected Ok, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_specialists_own_extra_deny_paths_blocks_a_write_the_lead_could_do() {
        let dir = tempfile::tempdir().unwrap();
        let denied = dir.path().join("denied");
        std::fs::create_dir_all(&denied).unwrap();

        // finish_reason: Stop (not ToolCalls) so the specialist's turn
        // completes naturally after this one round -- the outer
        // "continue" loop never needs a second mock response, which
        // keeps this test focused purely on whether the write is
        // actually blocked, not on simulating a realistic multi-round
        // model conversation.
        let mock = Arc::new(MockBackend::new(vec![vec![
            StreamEvent::ToolCallComplete(aivyx_types::ToolCall {
                id: aivyx_types::ToolCallId("c1".to_string()),
                name: "write_file".to_string(),
                arguments: serde_json::json!({
                    "path": denied.join("secret.txt").to_string_lossy(),
                    "content": "leaked",
                }),
                source: aivyx_types::ToolCallSource::Native,
            }),
            StreamEvent::Done {
                finish_reason: FinishReason::Stop,
            },
        ]]));

        let (events_tx, _events_rx) = tokio::sync::mpsc::unbounded_channel();
        let team = simple_team();
        let mut config = base_config(mock, events_tx, team);
        config.enforcement.base_deny_paths = vec![];
        // The specialist's own extra_deny_paths, not the lead's -- proves
        // this is genuinely per-member, not just a copy of the lead's list.
        config.team.members[1].extra_deny_paths = vec![denied.to_string_lossy().to_string()];
        config.team.members[1].tool_allowlist = vec!["write_file".to_string()];
        config.parent_registry = {
            let mut registry = ToolRegistry::new();
            registry.register(Arc::new(WriteFileTool));
            registry
        };

        let tool = DelegateToSpecialistTool::new(config);
        let ctx = ToolExecutionContext {
            scrubber: None,
            cwd: dir.path().to_path_buf(),
            confiner: Arc::new(NoopConfiner),
            cancellation: CancellationToken::new(),
        };
        let result = tool
            .execute(
                serde_json::json!({ "member": "implementer", "task": "write the secret" }),
                &ctx,
            )
            .await
            .unwrap();
        // Structural check only (not the specialist's exact synthesized
        // text, which depends on mock-backend round-tripping details not
        // relevant to what this test is actually proving) -- the real
        // proof is the filesystem assertion below.
        assert!(
            matches!(result, ToolOutput::Ok(_)),
            "expected Ok, got {result:?}"
        );
        assert!(
            !denied.join("secret.txt").exists(),
            "the write must have been blocked by the specialist's own scoped gate -- if this \
             file exists, extra_deny_paths was not actually enforced"
        );
    }

    #[tokio::test]
    async fn a_specialists_repo_map_leaves_out_its_own_denied_paths() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        std::fs::create_dir(root.join("denied")).unwrap();
        std::fs::write(root.join("denied/plan.rs"), "pub fn hidden_fn() {}\n").unwrap();
        std::fs::write(root.join("open.rs"), "pub fn visible_fn() {}\n").unwrap();
        let mock = Arc::new(MockBackend::new(vec![vec![
            StreamEvent::TextDelta("done".to_string()),
            StreamEvent::Done { finish_reason: FinishReason::Stop },
        ]]));
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let mut config = base_config(mock.clone(), tx, simple_team());
        let map = aivyx_repomap::RepoMap::new(root.clone(), vec![]);
        config.repo_map = Some((Arc::new(map), 1000));
        config.team.members[1].extra_deny_paths = vec![root.join("denied").display().to_string()];
        let tool = DelegateToSpecialistTool::new(config);
        let ctx = ToolExecutionContext {
            scrubber: None,
            cwd: root,
            confiner: Arc::new(NoopConfiner),
            cancellation: CancellationToken::new(),
        };
        let task = serde_json::json!({ "member": "implementer", "task": "look around" });
        tool.execute(task, &ctx).await.unwrap();
        let prompt = mock.received.lock().unwrap()[0].messages[0].text_content();
        assert!(prompt.contains("visible_fn"), "{prompt}");
        assert!(!prompt.contains("hidden_fn"), "{prompt}");
    }

    #[tokio::test]
    async fn without_extra_deny_paths_the_specialist_can_write_freely() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target.txt");

        let mock = Arc::new(MockBackend::new(vec![vec![
            StreamEvent::ToolCallComplete(aivyx_types::ToolCall {
                id: aivyx_types::ToolCallId("c1".to_string()),
                name: "write_file".to_string(),
                arguments: serde_json::json!({
                    "path": target.to_string_lossy(),
                    "content": "hello",
                }),
                source: aivyx_types::ToolCallSource::Native,
            }),
            StreamEvent::Done {
                finish_reason: FinishReason::Stop,
            },
        ]]));

        let (events_tx, _events_rx) = tokio::sync::mpsc::unbounded_channel();
        let team = simple_team();
        let mut config = base_config(mock, events_tx, team);
        config.enforcement.base_deny_paths = vec![];
        // Deliberately NO extra_deny_paths set on the member this time --
        // this is the control proving the previous test's assertion is
        // genuinely driven by extra_deny_paths, not some other reason
        // (e.g. the tool simply not existing).
        config.team.members[1].tool_allowlist = vec!["write_file".to_string()];
        config.parent_registry = {
            let mut registry = ToolRegistry::new();
            registry.register(Arc::new(WriteFileTool));
            registry
        };

        let tool = DelegateToSpecialistTool::new(config);
        let ctx = ToolExecutionContext {
            scrubber: None,
            cwd: dir.path().to_path_buf(),
            confiner: Arc::new(NoopConfiner),
            cancellation: CancellationToken::new(),
        };
        let result = tool
            .execute(
                serde_json::json!({ "member": "implementer", "task": "write the file" }),
                &ctx,
            )
            .await
            .unwrap();
        assert!(
            matches!(result, ToolOutput::Ok(_)),
            "expected Ok, got {result:?}"
        );
        assert!(
            target.exists(),
            "without extra_deny_paths, the write must genuinely succeed -- if this fails, the \
             previous test (with extra_deny_paths) may not actually be testing what it claims"
        );
    }

    #[tokio::test]
    async fn delegating_to_an_unknown_member_returns_a_tool_error() {
        let llm = Arc::new(MockBackend::new(vec![]));
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let config = base_config(Arc::clone(&llm) as Arc<dyn LlmBackend>, tx, simple_team());
        let tool = DelegateToSpecialistTool::new(config);
        let ctx = exec_ctx(std::path::Path::new("."));
        let args = serde_json::json!({ "member": "nonexistent", "task": "do something" });
        let result = tool.execute(args, &ctx).await.unwrap();
        match result {
            ToolOutput::Error(msg) => {
                assert!(msg.contains("nonexistent"));
                // The error must also list a recovery path -- the only
                // valid (non-lead) member in `simple_team()`.
                assert!(
                    msg.contains("implementer"),
                    "expected the valid specialist name in the error, got: {msg:?}"
                );
            }
            other => panic!("expected Error, got {other:?}"),
        }
        // An unknown member must short-circuit before any specialist
        // `Agent` is ever constructed -- no request should have reached
        // the backend at all.
        assert!(
            llm.received.lock().unwrap().is_empty(),
            "no backend request should have been sent for an unknown member"
        );
    }

    #[tokio::test]
    async fn delegating_to_an_unknown_member_lists_every_valid_specialist_excluding_the_lead() {
        let llm = Arc::new(MockBackend::new(vec![]));
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let config = base_config(
            Arc::clone(&llm) as Arc<dyn LlmBackend>,
            tx,
            aivyx_team::default_coding_roster(),
        );
        let tool = DelegateToSpecialistTool::new(config);
        let ctx = exec_ctx(std::path::Path::new("."));
        let args = serde_json::json!({ "member": "nonexistent", "task": "do something" });
        let result = tool.execute(args, &ctx).await.unwrap();
        match result {
            ToolOutput::Error(msg) => {
                assert!(msg.contains("implementer"), "got: {msg:?}");
                assert!(msg.contains("reviewer"), "got: {msg:?}");
                assert!(msg.contains("tester"), "got: {msg:?}");
                assert!(
                    !msg.contains("coordinator"),
                    "the lead must never be offered as a valid delegation target, got: {msg:?}"
                );
            }
            other => panic!("expected Error, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn delegating_to_the_lead_itself_is_a_hard_error() {
        let llm = Arc::new(MockBackend::new(vec![]));
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let config = base_config(Arc::clone(&llm) as Arc<dyn LlmBackend>, tx, simple_team());
        let tool = DelegateToSpecialistTool::new(config);
        let ctx = exec_ctx(std::path::Path::new("."));
        let args = serde_json::json!({ "member": "coordinator", "task": "do something" });
        let result = tool.execute(args, &ctx).await.unwrap();
        match result {
            ToolOutput::Error(msg) => assert!(msg.contains("coordinator")),
            other => panic!("expected Error, got {other:?}"),
        }
        // Must short-circuit before any specialist `Agent` is constructed,
        // same as the unknown-member case.
        assert!(
            llm.received.lock().unwrap().is_empty(),
            "no backend request should have been sent when delegating to the lead"
        );
    }

    #[test]
    fn definition_description_lists_real_specialist_names_and_roles_excluding_the_lead() {
        let llm = Arc::new(MockBackend::new(vec![]));
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let config = base_config(
            Arc::clone(&llm) as Arc<dyn LlmBackend>,
            tx,
            aivyx_team::default_coding_roster(),
        );
        let tool = DelegateToSpecialistTool::new(config);
        let description = tool.definition().description;
        assert!(
            description.contains("implementer (Implementer)"),
            "got: {description:?}"
        );
        assert!(
            description.contains("reviewer (Reviewer)"),
            "got: {description:?}"
        );
        assert!(
            description.contains("tester (Tester)"),
            "got: {description:?}"
        );
        assert!(
            !description.contains("coordinator"),
            "the lead must not be offered as a delegation target, got: {description:?}"
        );
    }

    #[tokio::test]
    async fn specialist_system_prompt_is_the_members_persona() {
        let llm = Arc::new(MockBackend::new(vec![text_response("ok")]));
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let config = base_config(Arc::clone(&llm) as Arc<dyn LlmBackend>, tx, simple_team());
        let tool = DelegateToSpecialistTool::new(config);
        let ctx = exec_ctx(std::path::Path::new("."));
        let args = serde_json::json!({ "member": "implementer", "task": "do the thing" });
        let _ = tool.execute(args, &ctx).await.unwrap();
        let received = llm.received.lock().unwrap();
        let first_request = received.first().expect("one request should have been sent");
        // ChatRequest's Debug output includes its `messages: Vec<Message>`
        // field (verified directly against aivyx-llm's real ChatRequest/
        // Message definitions), and the specialist's system prompt is
        // carried as a Message in that vec -- so the persona text shows
        // up in the request's Debug output.
        assert!(
            format!("{first_request:?}").contains("You are the implementer specialist"),
            "expected the member's persona in the outgoing request, got: {first_request:?}"
        );
        assert!(
            format!("{first_request:?}").contains(crate::FIXED_INPUTS_RULE),
            "a specialist must be told the task's inputs are fixed: {first_request:?}"
        );
    }

    /// The end-to-end proof that `execute()` actually wires
    /// `compute_specialist_registry`'s attenuated output into the
    /// specialist it constructs, rather than (say) handing the specialist
    /// `self.config.parent_registry.clone()` unattenuated. Task 1's own
    /// `registry_attenuation_tests` prove `compute_specialist_registry` is
    /// correct in isolation, and the other tests in this module prove
    /// `execute()` works end-to-end -- but every one of those uses an
    /// *empty* `parent_registry`, so none of them can distinguish "the
    /// attenuated registry was used" from "any registry, attenuated or
    /// not, was used" -- both look identical against an empty registry.
    /// This test uses a non-empty `parent_registry` and a member whose
    /// `tool_allowlist` is a strict subset of it, then inspects the real
    /// `ChatRequest` the specialist's backend call received: if `execute`
    /// were ever changed to bypass attenuation (e.g. cloning
    /// `parent_registry` directly instead of calling
    /// `compute_specialist_registry`), this is the test that would catch
    /// it -- the request's `tools` would carry all four parent tool names
    /// instead of just the member's two.
    #[tokio::test]
    async fn attenuation_reaches_the_specialists_actual_chat_request() {
        let llm = Arc::new(MockBackend::new(vec![text_response("ok")]));
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let team = TeamConfig {
            lead: "coordinator".to_string(),
            members: vec![
                TeamMember {
                    task: None,
                    name: "coordinator".to_string(),
                    role: "Lead".to_string(),
                    persona: "You delegate.".to_string(),
                    tool_allowlist: vec![],
                    extra_deny_paths: vec![],
                },
                TeamMember {
                    task: None,
                    name: "implementer".to_string(),
                    role: "Implementer".to_string(),
                    persona: "You are the implementer specialist. You write code.".to_string(),
                    tool_allowlist: vec!["read_file".to_string(), "grep".to_string()],
                    extra_deny_paths: vec![],
                },
            ],
        };
        let mut config = base_config(Arc::clone(&llm) as Arc<dyn LlmBackend>, tx, team);
        config.parent_registry = registry_with(&["read_file", "write_file", "grep", "run_command"]);
        let tool = DelegateToSpecialistTool::new(config);
        let ctx = exec_ctx(std::path::Path::new("."));
        let args = serde_json::json!({ "member": "implementer", "task": "read something" });
        let _ = tool.execute(args, &ctx).await.unwrap();

        let received = llm.received.lock().unwrap();
        let first_request = received.first().expect("one request should have been sent");
        let mut tool_names: Vec<&str> = first_request
            .tools
            .iter()
            .map(|t| t.name.as_str())
            .collect();
        tool_names.sort();
        assert_eq!(
            tool_names,
            vec!["grep", "read_file"],
            "expected exactly the member's allowed tools ([\"grep\", \"read_file\"]) in the \
             outgoing request's `tools` field -- not the full parent registry and not empty; \
             got: {tool_names:?}"
        );
    }

    /// Mirrors `delegate.rs`'s identical private helper exactly -- not
    /// shared across modules since it's a handful of lines and neither
    /// module depends on the other.
    async fn init_git_repo(dir: &std::path::Path) {
        for argv in [
            vec!["init", "-q", "-b", "main"],
            vec!["config", "user.name", "test"],
            vec!["config", "user.email", "test@test.invalid"],
        ] {
            tokio::process::Command::new("git")
                .args(&argv)
                .current_dir(dir)
                .output()
                .await
                .unwrap();
        }
        std::fs::write(dir.join("tracked.txt"), "v1\n").unwrap();
        tokio::process::Command::new("git")
            .args(["add", "-A"])
            .current_dir(dir)
            .output()
            .await
            .unwrap();
        tokio::process::Command::new("git")
            .args(["commit", "-q", "-m", "initial"])
            .current_dir(dir)
            .output()
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn a_specialists_file_write_emits_a_change_summary_to_the_parent() {
        // Regression test for the `set_checkpointer` (not `_at`) bug --
        // mirrors `delegate.rs`'s identical test. Without `checkpoint_cwd()`
        // set, a specialist's own `Agent::run_turn` silently skips
        // `emit_change_summary` for every delegated write.
        use aivyx_types::{ToolCall, ToolCallId, ToolCallSource};

        let dir = tempfile::tempdir().unwrap();
        init_git_repo(dir.path()).await;
        let cwd = dir.path().canonicalize().unwrap();

        let team = TeamConfig {
            lead: "coordinator".to_string(),
            members: vec![
                TeamMember {
                    task: None,
                    name: "coordinator".to_string(),
                    role: "Lead".to_string(),
                    persona: "You delegate.".to_string(),
                    tool_allowlist: vec![],
                    extra_deny_paths: vec![],
                },
                TeamMember {
                    task: None,
                    name: "implementer".to_string(),
                    role: "Implementer".to_string(),
                    persona: "You are the implementer specialist. You write code.".to_string(),
                    tool_allowlist: vec!["write_file".to_string()],
                    extra_deny_paths: vec![],
                },
            ],
        };

        let mock: Arc<dyn LlmBackend> = Arc::new(MockBackend::new(vec![
            vec![
                StreamEvent::ToolCallComplete(ToolCall {
                    id: ToolCallId("c0".to_string()),
                    name: "write_file".to_string(),
                    arguments: serde_json::json!({"path": "new.txt", "content": "hello\n"}),
                    source: ToolCallSource::Native,
                }),
                StreamEvent::Done {
                    finish_reason: FinishReason::ToolCalls,
                },
            ],
            text_response("wrote the file"),
        ]));

        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut config = base_config(mock, tx, team);
        config.parent_registry = {
            let mut registry = ToolRegistry::new();
            registry.register(Arc::new(WriteFileTool));
            registry
        };
        config.checkpointer =
            Some(Arc::new(GitCheckpointer::detect(&cwd, vec![]).await.unwrap()));
        let tool = DelegateToSpecialistTool::new(config);
        let ctx = exec_ctx(&cwd);
        let args = serde_json::json!({ "member": "implementer", "task": "write a file" });

        let output = tool.execute(args, &ctx).await.unwrap();
        assert!(
            matches!(&output, ToolOutput::Ok(text) if text == "wrote the file\n\nChanged: new.txt (+1, new)"),
            "unexpected output: {output:?}"
        );

        let mut saw_change_summary = false;
        while let Ok(event) = rx.try_recv() {
            if let AgentEvent::SubAgentActivity(inner) = event
                && let AgentEvent::Info(text) = *inner
                && text.starts_with("Changed:")
                && text.contains("new.txt")
            {
                saw_change_summary = true;
            }
        }
        assert!(
            saw_change_summary,
            "a specialist's file write must produce a change summary (AgentEvent::Info \
             wrapped in SubAgentActivity) forwarded to the parent"
        );
    }

    use crate::sub_agent::test_support::tool_response;

    async fn delegate(config: DelegateToSpecialistConfig, cwd: &std::path::Path) -> ToolOutput {
        DelegateToSpecialistTool::new(config)
            .execute(serde_json::json!({"member": "implementer", "task": "go"}), &exec_ctx(cwd))
            .await
            .unwrap()
    }

    fn requests(llm: &MockBackend) -> String {
        format!("{:?}", llm.received.lock().unwrap().iter().map(|r| &r.messages).collect::<Vec<_>>())
    }

    /// `extra_deny_paths` reached the permission check only, and a search is
    /// allowed as a whole: its matches showed the denied files' lines.
    #[tokio::test]
    async fn a_specialists_searches_leave_out_its_own_denied_paths() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().canonicalize().unwrap();
        std::fs::create_dir_all(cwd.join("private")).unwrap();
        std::fs::write(cwd.join("private/plan.txt"), "needle hidden-line\n").unwrap();
        std::fs::write(cwd.join("open.txt"), "needle shown-line\n").unwrap();
        let llm = Arc::new(MockBackend::new(vec![
            tool_response("", "grep", serde_json::json!({"pattern": "needle"})),
            tool_response("", "glob", serde_json::json!({"pattern": "**/*.txt"})),
            text_response("done"),
        ]));
        let (tx, _rx) = mpsc::unbounded_channel();
        let mut team = simple_team();
        team.members[1].tool_allowlist = vec!["grep".into(), "glob".into()];
        team.members[1].extra_deny_paths = vec!["private/".into()];
        let mut config = base_config(llm.clone(), tx, team);
        config.parent_registry.register(Arc::new(aivyx_tools::GrepTool::new(vec![])));
        config.parent_registry.register(Arc::new(aivyx_tools::GlobTool::new(vec![])));
        delegate(config, &cwd).await;
        let seen = requests(&llm);
        assert!(seen.contains("shown-line") && seen.contains("open.txt"), "{seen}");
        assert!(!seen.contains("hidden-line") && !seen.contains("plan.txt"), "{seen}");
    }

    /// The lead's list decides when an autonomous run is finished; a
    /// specialist ticking off its own steps used to replace it.
    #[tokio::test]
    async fn a_specialists_task_list_is_its_own() {
        let leads = Arc::new(Mutex::new(vec![aivyx_types::Task {
            id: 1,
            text: "the lead's".into(),
            status: aivyx_types::TaskStatus::Pending,
        }]));
        let llm = Arc::new(MockBackend::new(vec![
            tool_response(
                "",
                "set_tasks",
                serde_json::json!({"tasks": [{"text": "mine", "status": "done"}]}),
            ),
            text_response("done"),
        ]));
        let (tx, _rx) = mpsc::unbounded_channel();
        let mut team = simple_team();
        team.members[1].tool_allowlist = vec!["set_tasks".into()];
        let mut config = base_config(llm.clone(), tx, team);
        config
            .parent_registry
            .register(Arc::new(aivyx_tools::SetTasksTool::new(leads.clone(), PlanMode::new())));
        delegate(config, std::path::Path::new(".")).await;
        assert!(requests(&llm).contains("task list updated"), "{}", requests(&llm));
        assert_eq!(leads.lock().unwrap()[0].text, "the lead's");
    }

    fn command(name: &str, program: &str) -> aivyx_tools::CommandSpec {
        aivyx_tools::CommandSpec {
            name: name.into(),
            program: program.into(),
            args: vec![],
            timeout: std::time::Duration::from_secs(20),
        }
    }

    /// `[verification]` runs through `run_command`, which the built-in
    /// implementer doesn't have: every edit it made counted as failing.
    #[tokio::test]
    async fn edits_are_verified_for_a_specialist_without_run_command() {
        let dir = tempfile::tempdir().unwrap();
        let llm = Arc::new(MockBackend::new(vec![
            tool_response("", "write_file", serde_json::json!({"path": "a.txt", "content": "x"})),
            tool_response("", "run_command", serde_json::json!({"command": "test"})),
            text_response("done"),
        ]));
        let (tx, _rx) = mpsc::unbounded_channel();
        let mut team = simple_team();
        team.members[1].tool_allowlist = vec!["write_file".into()];
        let mut config = base_config(llm.clone(), tx, team);
        config.parent_registry.register(Arc::new(WriteFileTool));
        config
            .parent_registry
            .register(Arc::new(aivyx_tools::RunCommandTool::new(vec![command("test", "true")])));
        config.enforcement.pre_approved_commands = vec![("true".into(), vec![])];
        config.verification = Some(("test".into(), 2));
        config.max_iterations = 5;
        let output = delegate(config, dir.path()).await;
        assert!(matches!(&output, ToolOutput::Ok(t) if t.trim() == "done"), "{output:?}");
        let received = llm.received.lock().unwrap();
        assert_eq!(received.len(), 3, "the check passed, so nothing follows it");
        // Its own call is still refused: only the check may use the command.
        assert!(received.iter().all(|r| r.tools.iter().all(|t| t.name != "run_command")));
        let last = format!("{:?}", received[2].messages);
        assert!(last.contains("not found") || last.contains("no tool"), "{last}");
    }

    /// In an unattended run a failed check also takes the edits back, and
    /// the lead only got the specialist's "done".
    #[tokio::test]
    async fn the_lead_hears_that_a_specialists_check_failed() {
        let dir = tempfile::tempdir().unwrap();
        let llm = Arc::new(MockBackend::new(vec![
            tool_response("", "write_file", serde_json::json!({"path": "a.txt", "content": "x"})),
            text_response("All good."),
            text_response("All good."),
        ]));
        let (tx, _rx) = mpsc::unbounded_channel();
        let mut team = simple_team();
        team.members[1].tool_allowlist = vec!["write_file".into()];
        let mut config = base_config(llm, tx, team);
        config.parent_registry.register(Arc::new(WriteFileTool));
        config
            .parent_registry
            .register(Arc::new(aivyx_tools::RunCommandTool::new(vec![command("test", "false")])));
        config.enforcement.pre_approved_commands = vec![("false".into(), vec![])];
        config.verification = Some(("test".into(), 1));
        config.max_iterations = 5;
        let output = delegate(config, dir.path()).await;
        assert!(
            matches!(&output, ToolOutput::Ok(t) if t.contains("(note: verification (`test`) still failing")),
            "{output:?}"
        );
    }

    /// Out of budget in the middle of the work, it is asked where it got to.
    #[tokio::test]
    async fn a_specialist_out_of_budget_says_where_it_got_to() {
        let list = serde_json::json!({"tasks": []});
        let llm = Arc::new(MockBackend::new(vec![
            tool_response("", "set_tasks", list),
            text_response("Read two files, one to go."),
        ]));
        let (tx, _rx) = mpsc::unbounded_channel();
        let mut config = base_config(llm, tx, simple_team());
        config.max_iterations = 1;
        let output = delegate(config, std::path::Path::new(".")).await;
        assert!(
            matches!(&output, ToolOutput::Ok(t) if t.starts_with("Read two files, one to go.")
                && t.contains("iteration budget")),
            "{output:?}"
        );
    }

    /// A reviewer that can't edit was taught to write edit blocks, and each
    /// one it wrote came back as an unknown tool.
    #[tokio::test]
    async fn edit_blocks_are_not_taught_to_a_specialist_that_cannot_edit() {
        let llm = Arc::new(MockBackend::new(vec![text_response("done")]));
        let (tx, _rx) = mpsc::unbounded_channel();
        let mut config = base_config(llm.clone(), tx, simple_team());
        config.edit_format = EditFormat::Prompted;
        delegate(config, std::path::Path::new(".")).await;
        assert!(!requests(&llm).contains("SEARCH"), "{}", requests(&llm));
    }

    /// What each round says is its own paragraph.
    #[tokio::test]
    async fn a_specialists_rounds_are_separate_paragraphs() {
        let list = serde_json::json!({"tasks": []});
        let llm = Arc::new(MockBackend::new(vec![
            tool_response("Looking.", "set_tasks", list),
            text_response("Found it."),
        ]));
        let (tx, _rx) = mpsc::unbounded_channel();
        let output = delegate(base_config(llm, tx, simple_team()), std::path::Path::new(".")).await;
        assert!(matches!(&output, ToolOutput::Ok(t) if t == "Looking.\n\nFound it."), "{output:?}");
    }

    #[test]
    fn build_specialist_agent_threads_the_configured_generated_ignore_list() {
        // Mirrors `delegate.rs`'s identical test -- this builds
        // `sub_executor` by hand (bypassing `execute()`'s own
        // `set_checkpointer_at` call, see `build_specialist_agent`'s doc
        // comment), so it asserts directly on the built `Agent` via
        // `generated_ignore()` rather than driving a real turn.
        let mock: Arc<dyn LlmBackend> = Arc::new(MockBackend::new(vec![]));
        let (tx, _rx) = mpsc::unbounded_channel();
        let mut config = base_config(mock, tx, simple_team());
        config.generated_ignore = vec!["custom.log".to_string()];
        let member = config.team.members[1].clone();
        let specialist_registry = compute_specialist_registry(&member, &config.parent_registry);
        let (gate, confiner) = crate::specialist_enforcement::scoped_gate_and_confiner(
            &config.enforcement,
            &member,
            std::path::Path::new("."),
        );
        let sub_executor = ToolExecutor::new(specialist_registry, gate, confiner);
        let (sub_tx, _sub_rx) = mpsc::unbounded_channel();

        let agent = build_specialist_agent(
            &config,
            &member,
            sub_executor,
            Arc::default(),
            std::path::Path::new("."),
            sub_tx,
        );

        assert_eq!(agent.generated_ignore(), ["custom.log".to_string()]);
    }
}

#[cfg(test)]
mod registry_attenuation_tests {
    use super::test_support::registry_with;
    use super::*;
    use aivyx_team::TeamMember;

    fn member(tool_allowlist: &[&str]) -> TeamMember {
        TeamMember {
            task: None,
            name: "implementer".to_string(),
            role: "Implementer".to_string(),
            persona: "You write code.".to_string(),
            tool_allowlist: tool_allowlist.iter().map(|s| s.to_string()).collect(),
            extra_deny_paths: vec![],
        }
    }

    #[test]
    fn attenuated_registry_keeps_only_the_members_allowed_tools() {
        let parent = registry_with(&["read_file", "write_file", "grep", "run_command"]);
        let m = member(&["read_file", "grep"]);
        let attenuated = compute_specialist_registry(&m, &parent);
        let mut names: Vec<String> = attenuated
            .definitions()
            .into_iter()
            .map(|d| d.name)
            .collect();
        names.sort();
        assert_eq!(names, vec!["grep".to_string(), "read_file".to_string()]);
    }

    #[test]
    fn attenuated_registry_is_empty_for_a_member_with_no_tool_allowlist() {
        let parent = registry_with(&["read_file", "write_file"]);
        let m = member(&[]);
        let attenuated = compute_specialist_registry(&m, &parent);
        assert!(attenuated.definitions().is_empty());
    }

    #[test]
    fn attenuated_registry_silently_drops_an_allowlist_entry_not_in_the_parent() {
        // A member's tool_allowlist naming a tool the parent doesn't
        // actually have registered (e.g. a stale/misconfigured
        // TeamConfig) must not panic or error here -- it's simply not
        // in the parent's registry to begin with, so it's absent from
        // the attenuated result too. (Load-time TeamConfig::validate is
        // where this should have been caught already; this function
        // doesn't re-validate.)
        let parent = registry_with(&["read_file"]);
        let m = member(&["read_file", "nonexistent_tool"]);
        let attenuated = compute_specialist_registry(&m, &parent);
        let names: Vec<String> = attenuated
            .definitions()
            .into_iter()
            .map(|d| d.name)
            .collect();
        assert_eq!(names, vec!["read_file".to_string()]);
    }
}
