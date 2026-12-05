use std::collections::BTreeMap;
use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;

use aivyx_sandbox::{ActionKind, PermissionRequest, PermissionTarget};
use aivyx_types::{ToolDefinition, ToolOutput};
use async_trait::async_trait;
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::json;

use crate::process::{CommandSpec, OutputScrub, run_noting_sandbox};
use crate::{SecretNoticeSlot, SecretNotes, Tool, ToolError, ToolExecutionContext};

#[derive(Deserialize, JsonSchema)]
struct RunCommandArgs {
    /// Name of a pre-configured command to run (see the tool description for available names).
    command: String,
}

/// Runs one of a fixed, user-configured set of commands (e.g. the project's
/// own build/test/lint) and reports its output back. The model selects a
/// command by name; it never supplies a program or arbitrary arguments —
/// that's what makes it safe to auto-cache repeated runs via the normal
/// Always-Allow flow without waiting on Phase 5's real process sandboxing.
pub struct RunCommandTool {
    commands: Vec<CommandSpec>,
    /// Operator-configured environment, one entry per `commands` entry (the
    /// same index); values may hold `{{secret:NAME}}` handles, resolved on
    /// each call.
    env: Vec<BTreeMap<String, String>>,
    secrets: Option<Arc<dyn aivyx_secrets::SecretStore>>,
    secret_notes: Option<SecretNotes>,
    secret_notice: SecretNoticeSlot,
}

impl RunCommandTool {
    pub fn new(commands: Vec<CommandSpec>) -> Self {
        Self {
            commands,
            env: Vec::new(),
            secrets: None,
            secret_notes: None,
            secret_notice: SecretNoticeSlot::default(),
        }
    }

    /// The environment each command runs with, in the same order as the
    /// commands given to `new` (a missing entry is an empty environment).
    #[must_use]
    pub fn with_env(mut self, env: Vec<BTreeMap<String, String>>) -> Self {
        self.env = env;
        self
    }

    /// Where `{{secret:NAME}}` handles in a command's `env` are resolved
    /// from. Without it a handle is refused.
    #[must_use]
    pub fn with_secrets(mut self, store: Arc<dyn aivyx_secrets::SecretStore>) -> Self {
        self.secrets = Some(store);
        self
    }

    /// Where the store's one-time operator note goes after a resolution:
    /// `notes` yields it, `slot` is the executor's
    /// (`ToolExecutor::with_secret_notice_slot`).
    #[must_use]
    pub fn with_secret_notes(mut self, notes: SecretNotes, slot: SecretNoticeSlot) -> Self {
        self.secret_notes = Some(notes);
        self.secret_notice = slot;
        self
    }

    /// A copy with no secret store (and no note hook): a handle in its `env`
    /// is refused. For sessions that must never resolve secrets (delegates,
    /// specialists, team members, an MCP-server session).
    #[must_use]
    pub fn without_secrets(&self) -> Self {
        Self {
            commands: self.commands.clone(),
            env: self.env.clone(),
            secrets: None,
            secret_notes: None,
            secret_notice: SecretNoticeSlot::default(),
        }
    }

    /// The first command named `name`, with its position (its `env` entry).
    fn find(&self, name: &str) -> Result<(usize, &CommandSpec), ToolError> {
        self.commands
            .iter()
            .enumerate()
            .find(|(_, c)| c.name == name)
            .ok_or_else(|| {
                let available = self
                    .commands
                    .iter()
                    .map(|c| c.name.as_str())
                    .collect::<Vec<_>>()
                    .join(", ");
                ToolError::InvalidArguments(format!(
                    "unknown command '{name}'; available: {available}"
                ))
            })
    }
}

#[async_trait]
impl Tool for RunCommandTool {
    fn name(&self) -> &str {
        "run_command"
    }

    fn holds_secret_store(&self) -> bool {
        self.secrets.is_some()
    }

    fn secret_target(
        &self,
        arguments: &serde_json::Value,
        _cwd: &std::path::Path,
    ) -> Option<aivyx_secrets::SecretTarget> {
        let command = arguments.get("command")?.as_str()?;
        Some(aivyx_secrets::SecretTarget::Command(command.to_string()))
    }

    fn definition(&self) -> ToolDefinition {
        let names = self
            .commands
            .iter()
            .map(|c| c.name.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        ToolDefinition {
            name: self.name().to_string(),
            description: format!(
                "Run a pre-configured project command (e.g. build/test/lint) and get its exit \
                 status and output back. Commands are fixed by user configuration — you select \
                 one by name and cannot supply a program or arbitrary arguments. Available \
                 commands: {names}."
            ),
            parameters_schema: serde_json::Value::from(schemars::schema_for!(RunCommandArgs)),
        }
    }

    fn permission_request(
        &self,
        arguments: &serde_json::Value,
        _cwd: &Path,
    ) -> Result<PermissionRequest, ToolError> {
        let args: RunCommandArgs = serde_json::from_value(arguments.clone())
            .map_err(|err| ToolError::InvalidArguments(err.to_string()))?;
        let (index, spec) = self.find(&args.command)?;
        // The names (never values) of the secrets its environment receives.
        let secrets = self
            .env
            .get(index)
            .and_then(|env| aivyx_secrets::find_handles(&json!(env)).ok())
            .filter(|names| !names.is_empty())
            .map(|names| format!("(secrets: {})", names.join(", ")));

        Ok(PermissionRequest {
            tool_name: self.name().to_string(),
            action: ActionKind::Execute,
            target: PermissionTarget::Command {
                program: spec.program.clone(),
                args: spec.args.clone(),
            },
            // Minimal — the TUI's `target_line` already renders
            // `Command: {program} {args}` from `target` above.
            arguments_preview: json!({ "name": spec.name }),
            preview: secrets,
            diff: None,
        })
    }

    async fn execute(
        &self,
        arguments: serde_json::Value,
        ctx: &ToolExecutionContext,
    ) -> Result<ToolOutput, ToolError> {
        let args: RunCommandArgs = serde_json::from_value(arguments)
            .map_err(|err| ToolError::InvalidArguments(err.to_string()))?;
        let (index, spec) = self.find(&args.command)?;

        // The operator's `env` for this command. Handles resolve here, per
        // call and never cached, against this command's name; a refusal
        // never starts the child. A command with no handle never reads the
        // store.
        let mut env = self.env.get(index).cloned().unwrap_or_default();
        let mut scrubber = aivyx_secrets::Scrubber::default();
        let mut used = Vec::new();
        let env_json = json!(env);
        if aivyx_secrets::contains_handle(&env_json) {
            let name = spec.name.clone();
            let resolved =
                crate::resolve_with_store(self.secrets.as_ref(), &env_json, self.name(), |_| {
                    Some(aivyx_secrets::SecretTarget::Command(name.clone()))
                })
                .await;
            crate::deliver_secret_note(self.secret_notes.as_ref(), &self.secret_notice);
            match resolved {
                Ok(Some(resolved)) => {
                    let Ok(values) = serde_json::from_value(resolved.input) else {
                        return Ok(ToolOutput::Denied(
                            "secret handles could not be resolved into the command's environment"
                                .to_string(),
                        ));
                    };
                    env = values;
                    used = resolved.used;
                    scrubber = resolved.scrubber;
                }
                Ok(None) => {}
                Err(refusal) => return Ok(ToolOutput::Denied(refusal)),
            }
        }
        // The env's own secrets first; else the call's (handles in the model's
        // arguments), whose scrubber the executor put in the context.
        let scrub = if used.is_empty() {
            ctx.output_scrub()
        } else {
            Some(OutputScrub::new(&scrubber))
        };

        let mut command = tokio::process::Command::new(&spec.program);
        command
            .args(&spec.args)
            .envs(&env)
            .current_dir(&ctx.cwd)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let command = ctx.confiner.confine(command);

        // The value goes out with the spawn, whether or not the command
        // succeeds.
        if !used.is_empty() {
            tracing::info!(tool = %self.name(), command = %spec.name, secrets = ?used, "secret used");
            if let Some(store) = &self.secrets {
                for name in &used {
                    // Best-effort bookkeeping.
                    let _ = store.touch(name).await;
                }
            }
        }
        let result = run_noting_sandbox(
            command,
            spec.timeout,
            ctx.cancellation.clone(),
            scrub.as_ref(),
        )
        .await;
        drop(env);
        if used.is_empty() {
            return result;
        }
        // The cut is already scrubbed; this catches what the tool itself
        // says (spawn errors, notes).
        match result {
            Ok(ToolOutput::Ok(s)) => Ok(ToolOutput::Ok(scrubber.scrub_str(&s))),
            Ok(ToolOutput::Error(s)) => Ok(ToolOutput::Error(scrubber.scrub_str(&s))),
            Ok(ToolOutput::Denied(s)) => Ok(ToolOutput::Denied(scrubber.scrub_str(&s))),
            Err(e) => Err(crate::scrub_error(&scrubber, e)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::time::Duration;

    #[test]
    fn secret_target_is_the_command_name() {
        let tool = RunCommandTool::new(vec![]);
        let args = serde_json::json!({ "command": "deploy" });
        let t = tool.secret_target(&args, std::path::Path::new("/w"));
        assert_eq!(t, Some(aivyx_secrets::SecretTarget::Command("deploy".into())));
    }

    fn spec(name: &str, program: &str, args: &[&str], timeout: Duration) -> CommandSpec {
        CommandSpec {
            name: name.to_string(),
            program: program.to_string(),
            args: args.iter().map(|s| s.to_string()).collect(),
            timeout,
        }
    }

    async fn run_tool(tool: &RunCommandTool, command: &str) -> Result<ToolOutput, ToolError> {
        let ctx = ToolExecutionContext {
            scrubber: None,
            cwd: std::env::temp_dir(),
            confiner: std::sync::Arc::new(aivyx_sandbox::NoopConfiner),
            cancellation: tokio_util::sync::CancellationToken::new(),
        };
        tool.execute(json!({ "command": command }), &ctx).await
    }

    const VALUE: &str = "s3cr3t-value-123";

    async fn store_with(bound: aivyx_secrets::Binding) -> Arc<aivyx_secrets::MemoryStore> {
        use aivyx_secrets::SecretStore as _;
        let store = Arc::new(aivyx_secrets::MemoryStore::default());
        store
            .set("tok", aivyx_secrets::SecretValue::new(VALUE.to_string()).unwrap(), bound)
            .await
            .unwrap();
        store
    }

    fn binding(commands: &[&str]) -> aivyx_secrets::Binding {
        aivyx_secrets::Binding {
            tools: vec!["run_command".to_string()],
            commands: commands.iter().map(|s| (*s).to_string()).collect(),
            ..Default::default()
        }
    }

    /// `show` and `other` both run `script` with `TOKEN = {{secret:tok}}`.
    fn env_tool(script: &str, store: Option<Arc<aivyx_secrets::MemoryStore>>) -> RunCommandTool {
        let env: std::collections::BTreeMap<String, String> =
            [("TOKEN".to_string(), "{{secret:tok}}".to_string())].into();
        let mut tool = RunCommandTool::new(vec![
            spec("show", "sh", &["-c", script], Duration::from_secs(5)),
            spec("other", "sh", &["-c", script], Duration::from_secs(5)),
        ])
        .with_env(vec![env.clone(), env]);
        if let Some(store) = store {
            tool = tool.with_secrets(store);
        }
        tool
    }

    fn marker() -> (tempfile::TempDir, String) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ran").display().to_string();
        (dir, path)
    }

    #[tokio::test]
    async fn an_env_handle_reaches_the_child_and_the_model_sees_the_handle() {
        use aivyx_secrets::SecretStore as _;
        let store = store_with(binding(&["show"])).await;
        let tool = env_tool("printenv TOKEN", Some(store.clone()));

        let ToolOutput::Ok(text) = run_tool(&tool, "show").await.unwrap() else {
            panic!("expected Ok output")
        };
        assert!(text.contains("{{secret:tok}}"), "{text}");
        assert!(!text.contains(VALUE), "{text}");
        let infos = store.list().await.unwrap();
        assert!(infos[0].last_used.is_some(), "touch bookkeeping");
    }

    #[tokio::test]
    async fn a_command_the_binding_does_not_name_is_refused_and_never_starts() {
        let (_dir, mark) = marker();
        let store = store_with(binding(&["show"])).await;
        let tool = env_tool(&format!("touch {mark}; printenv TOKEN"), Some(store));

        let ToolOutput::Denied(msg) = run_tool(&tool, "other").await.unwrap() else {
            panic!("expected Denied")
        };
        assert!(msg.contains("tok"), "{msg}");
        assert!(!msg.contains(VALUE), "{msg}");
        assert!(!std::path::Path::new(&mark).exists(), "child must not start");
    }

    #[tokio::test]
    async fn a_handle_with_no_store_is_refused_and_never_starts() {
        let (_dir, mark) = marker();
        let tool = env_tool(&format!("touch {mark}; printenv TOKEN"), None);

        let ToolOutput::Denied(msg) = run_tool(&tool, "show").await.unwrap() else {
            panic!("expected Denied")
        };
        assert!(msg.contains("tok"), "{msg}");
        assert!(!std::path::Path::new(&mark).exists(), "child must not start");
    }

    #[tokio::test]
    async fn a_secret_not_bound_to_run_command_is_refused() {
        let (_dir, mark) = marker();
        let store = store_with(aivyx_secrets::Binding {
            tools: vec!["web_fetch".to_string()],
            ..Default::default()
        })
        .await;
        let tool = env_tool(&format!("touch {mark}"), Some(store));

        assert!(matches!(run_tool(&tool, "show").await.unwrap(), ToolOutput::Denied(_)));
        assert!(!std::path::Path::new(&mark).exists());
    }

    #[tokio::test]
    async fn the_values_echo_on_stderr_or_in_a_failure_is_scrubbed() {
        let store = store_with(binding(&["show"])).await;
        let tool = env_tool("echo \"leak $TOKEN\" >&2; exit 3", Some(store));

        let ToolOutput::Ok(text) = run_tool(&tool, "show").await.unwrap() else {
            panic!("expected Ok output")
        };
        assert!(text.contains("exit status: 3"), "{text}");
        assert!(text.contains("leak {{secret:tok}}"), "{text}");
        assert!(!text.contains(VALUE), "{text}");
    }

    /// The text after a stream's truncation marker must not start with any
    /// 3+ character suffix of the value (the tail of one cut by the cap).
    fn assert_no_fragment_after_marker(text: &str) {
        let mut seen = false;
        for part in text.split("bytes truncated ...]\n").skip(1) {
            seen = true;
            for k in 3..=VALUE.len() {
                assert!(!part.starts_with(&VALUE[VALUE.len() - k..]), "fragment leaked: {}", &part[..40]);
            }
        }
        assert!(seen, "expected a truncated stream");
        assert!(!text.contains(VALUE));
    }

    #[tokio::test]
    async fn a_value_straddling_the_truncation_cut_leaves_no_fragment() {
        let store = store_with(binding(&["show"])).await;
        for redirect in ["", ">&2"] {
            // The cap keeps the last 51200 bytes: 8 chars of the value, then
            // 51192 `y`.
            let script = format!(
                "{{ head -c 60000 /dev/zero | tr '\\0' x; printf %s \"$TOKEN\"; \
                 head -c 51192 /dev/zero | tr '\\0' y; }} {redirect}"
            );
            let tool = env_tool(&script, Some(store.clone()));
            let ToolOutput::Ok(text) = run_tool(&tool, "show").await.unwrap() else {
                panic!("expected Ok output")
            };
            assert_no_fragment_after_marker(&text);
        }
    }

    #[tokio::test]
    async fn the_values_echo_in_a_timeout_message_is_scrubbed() {
        let store = store_with(binding(&["show"])).await;
        let env: std::collections::BTreeMap<String, String> =
            [("TOKEN".to_string(), "{{secret:tok}}".to_string())].into();
        let tool = RunCommandTool::new(vec![spec(
            "show",
            "sh",
            &["-c", "echo $TOKEN; sleep 10"],
            Duration::from_millis(500),
        )])
        .with_env(vec![env])
        .with_secrets(store);

        let ToolError::ExecutionFailed(msg) = run_tool(&tool, "show").await.unwrap_err() else {
            panic!("expected ExecutionFailed")
        };
        assert!(msg.contains("timed out"), "{msg}");
        assert!(msg.contains("{{secret:tok}}"), "{msg}");
        assert!(!msg.contains(VALUE), "{msg}");
    }

    #[test]
    fn the_permission_prompt_names_the_secrets_the_env_receives() {
        let tool = env_tool("true", None);
        let request = tool
            .permission_request(&json!({ "command": "show" }), std::path::Path::new("/w"))
            .unwrap();
        assert_eq!(request.preview.as_deref(), Some("(secrets: tok)"));
        let plain = RunCommandTool::new(vec![spec("a", "true", &[], Duration::from_secs(1))]);
        let request = plain
            .permission_request(&json!({ "command": "a" }), std::path::Path::new("/w"))
            .unwrap();
        assert_eq!(request.preview, None);
    }

    #[tokio::test]
    async fn the_no_field_notes_marker_beats_a_commands_own_env() {
        // An allowed_commands `env` (plain or a secret handle) can't turn
        // the marker off: `build_confiner` sets it last.
        let store = store_with(binding(&["show"])).await;
        let env: std::collections::BTreeMap<String, String> =
            [(aivyx_sandbox::NO_FIELD_NOTES_ENV.to_string(), "{{secret:tok}}".to_string())].into();
        let plain: std::collections::BTreeMap<String, String> =
            [(aivyx_sandbox::NO_FIELD_NOTES_ENV.to_string(), "0".to_string())].into();
        let script = ["-c", "printf 'marker=%s' \"$AIVYX_CODER_NO_FIELD_NOTES\""];
        let tool = RunCommandTool::new(vec![
            spec("show", "sh", &script, Duration::from_secs(5)),
            spec("plain", "sh", &script, Duration::from_secs(5)),
        ])
        .with_env(vec![env, plain])
        .with_secrets(store);
        let cwd = std::env::temp_dir().canonicalize().unwrap();
        let ctx = ToolExecutionContext {
            scrubber: None,
            confiner: aivyx_sandbox::build_confiner(
                &cwd,
                &[],
                &[],
                aivyx_sandbox::ConfineOptions::new().require_enforcement(false),
            ),
            cwd,
            cancellation: tokio_util::sync::CancellationToken::new(),
        };
        for name in ["show", "plain"] {
            let ToolOutput::Ok(text) = tool.execute(json!({ "command": name }), &ctx).await.unwrap() else {
                panic!("expected Ok output")
            };
            assert!(text.contains("marker=1"), "{name}: {text}");
        }
    }

    #[tokio::test]
    async fn a_plain_env_value_passes_through_without_a_store() {
        let env: std::collections::BTreeMap<String, String> =
            [("MODE".to_string(), "plain-value".to_string())].into();
        let tool = RunCommandTool::new(vec![spec(
            "show",
            "sh",
            &["-c", "printenv MODE"],
            Duration::from_secs(5),
        )])
        .with_env(vec![env]);

        let ToolOutput::Ok(text) = run_tool(&tool, "show").await.unwrap() else {
            panic!("expected Ok output")
        };
        assert!(text.contains("plain-value"), "{text}");
    }

    #[tokio::test]
    async fn runs_a_configured_command_and_reports_real_output() {
        let tool = RunCommandTool::new(vec![spec(
            "greet",
            "echo",
            &["hello"],
            Duration::from_secs(5),
        )]);

        let ToolOutput::Ok(text) = run_tool(&tool, "greet").await.unwrap() else {
            panic!("expected Ok output")
        };
        assert!(text.contains("exit status: 0 (success)"));
        assert!(text.contains("hello"));
    }

    #[tokio::test]
    async fn a_failing_command_is_ok_output_not_a_tool_error() {
        // A non-zero exit is normal, informative verification-loop output —
        // not a tool-level failure.
        let tool = RunCommandTool::new(vec![spec(
            "fail",
            "sh",
            &["-c", "echo boom >&2; exit 7"],
            Duration::from_secs(5),
        )]);

        let ToolOutput::Ok(text) = run_tool(&tool, "fail").await.unwrap() else {
            panic!("expected Ok output even for a failing command")
        };
        assert!(text.contains("exit status: 7 (failed)"));
        assert!(text.contains("boom"));
    }

    #[tokio::test]
    async fn unknown_command_name_lists_available_names() {
        let tool = RunCommandTool::new(vec![spec("test", "true", &[], Duration::from_secs(5))]);

        let err = run_tool(&tool, "nonexistent").await.unwrap_err();
        let ToolError::InvalidArguments(msg) = err else {
            panic!("expected InvalidArguments")
        };
        assert!(msg.contains("nonexistent"));
        assert!(msg.contains("test"));
    }

    #[tokio::test]
    async fn a_long_running_command_is_killed_on_timeout() {
        let tool = RunCommandTool::new(vec![spec(
            "slow",
            "sleep",
            &["10"],
            Duration::from_millis(200),
        )]);

        let err = run_tool(&tool, "slow").await.unwrap_err();
        let ToolError::ExecutionFailed(msg) = err else {
            panic!("expected ExecutionFailed")
        };
        assert!(msg.contains("timed out"));
    }

    #[tokio::test]
    async fn cancellation_kills_an_in_flight_command() {
        let tool = RunCommandTool::new(vec![spec(
            "slow",
            "sleep",
            &["10"],
            Duration::from_secs(30),
        )]);
        let cancellation = tokio_util::sync::CancellationToken::new();
        let ctx = ToolExecutionContext {
            scrubber: None,
            cwd: std::env::temp_dir(),
            confiner: std::sync::Arc::new(aivyx_sandbox::NoopConfiner),
            cancellation: cancellation.clone(),
        };

        let handle =
            tokio::spawn(async move { tool.execute(json!({ "command": "slow" }), &ctx).await });
        tokio::time::sleep(Duration::from_millis(100)).await;
        cancellation.cancel();

        let err = handle.await.unwrap().unwrap_err();
        let ToolError::ExecutionFailed(msg) = err else {
            panic!("expected ExecutionFailed")
        };
        assert!(msg.contains("cancelled"));
    }
}
