use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use aivyx_sandbox::{ActionKind, PermissionRequest, PermissionTarget};
use aivyx_types::{ToolDefinition, ToolOutput};
use async_trait::async_trait;
use schemars::JsonSchema;
use serde::Deserialize;

use crate::process::run;
use crate::{Tool, ToolError, ToolExecutionContext};

const GIT_PUSH_TIMEOUT: Duration = Duration::from_secs(120);

/// The modal preview is advisory context for a human; cap it the same way
/// `git_commit`'s own preview is capped.
const MAX_PREVIEW_CHARS: usize = 4000;

#[derive(Deserialize, JsonSchema)]
struct GitPushArgs {
    /// Remote name (default "origin").
    #[serde(default)]
    remote: Option<String>,
}

/// Pushes the current branch via the user's real `git` (their credentials,
/// their remotes). Always runs with `-u` (set-upstream) — a no-op on
/// subsequent pushes once tracking is already configured, so one code path
/// handles both first-push and later pushes. Deliberately never
/// constructs a `--force`/`--force-with-lease` argv anywhere in this file
/// — force-pushing is a materially more destructive operation class this
/// tool doesn't take on.
pub struct GitPushTool;

impl GitPushTool {
    pub fn new() -> Self {
        Self
    }
}

impl Default for GitPushTool {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl Tool for GitPushTool {
    fn name(&self) -> &str {
        "git_push"
    }

    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: self.name().to_string(),
            description: "Push the current branch to a remote (default \"origin\"), setting \
                upstream tracking if not already configured. Never force-pushes."
                .to_string(),
            parameters_schema: serde_json::Value::from(schemars::schema_for!(GitPushArgs)),
        }
    }

    fn permission_request(
        &self,
        arguments: &serde_json::Value,
        cwd: &Path,
    ) -> Result<PermissionRequest, ToolError> {
        let args: GitPushArgs = serde_json::from_value(arguments.clone())
            .map_err(|err| ToolError::InvalidArguments(err.to_string()))?;
        let remote = args.remote.clone().unwrap_or_else(|| "origin".to_string());
        if remote.starts_with('-') {
            return Err(ToolError::InvalidArguments(
                "remote must not start with '-' — this could be misinterpreted as a \
                    command-line flag"
                    .to_string(),
            ));
        }
        let current = current_branch(cwd).unwrap_or_else(|| "(unknown)".to_string());
        check_branch(&current)?;
        let argv = vec![
            "push".to_string(),
            "-u".to_string(),
            remote.clone(),
            current.clone(),
        ];

        Ok(PermissionRequest {
            tool_name: self.name().to_string(),
            action: ActionKind::Execute,
            target: PermissionTarget::Command {
                program: "git".to_string(),
                args: argv,
            },
            arguments_preview: arguments.clone(),
            preview: Some(build_preview(cwd, &remote, &current)),
            diff: None,
        })
    }

    async fn execute(
        &self,
        arguments: serde_json::Value,
        ctx: &ToolExecutionContext,
    ) -> Result<ToolOutput, ToolError> {
        let args: GitPushArgs = serde_json::from_value(arguments)
            .map_err(|err| ToolError::InvalidArguments(err.to_string()))?;
        let remote = args.remote.unwrap_or_else(|| "origin".to_string());
        let current = current_branch_confined(ctx).await.ok_or_else(|| {
            ToolError::ExecutionFailed("could not determine the current branch".to_string())
        })?;
        check_branch(&current)?;
        let argv = vec!["push".to_string(), "-u".to_string(), remote, current];
        run(
            git_command(&argv, ctx),
            GIT_PUSH_TIMEOUT,
            ctx.cancellation.clone(),
            ctx.output_scrub().as_ref(),
        )
        .await
    }
}

/// The name is handed to `git push` as a refspec, where a leading `+` means
/// a forced push of the rest: `+main` would overwrite the remote's `main`.
/// An empty name is a detached `HEAD`.
fn check_branch(name: &str) -> Result<(), ToolError> {
    if name.is_empty() {
        return Err(ToolError::ExecutionFailed(
            "no branch is checked out (detached HEAD) — create one with git_branch first".to_string(),
        ));
    }
    if name.starts_with('+') {
        return Err(ToolError::ExecutionFailed(format!(
            "the branch `{name}` starts with `+`, which git would read as a forced push — rename it first"
        )));
    }
    Ok(())
}

fn git_command(args: &[String], ctx: &ToolExecutionContext) -> tokio::process::Command {
    let mut command = tokio::process::Command::new("git");
    command
        .args(args)
        // Never ask for a login on the terminal the interface draws on.
        .env("GIT_TERMINAL_PROMPT", "0")
        .current_dir(&ctx.cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    ctx.confiner.confine(command)
}

/// Preview-only: called from `permission_request`, which — like every
/// `Tool::permission_request` in this crate — is synchronous and has no
/// `ToolExecutionContext`/confiner in scope (see `git_commit.rs`'s and
/// `git_branch.rs`'s own identically-shaped, identically-unconfined preview
/// helpers). Confining this would require either awaiting a
/// `tokio::process::Command` from a non-`async fn` or changing the `Tool`
/// trait's `permission_request` signature to thread a confiner through
/// every tool in the crate — both out of scope here. The spawned argv is
/// fixed and not model-influenced, so this is a bounded, local metadata
/// read, not the confiner-bypass this task fixes below.
fn current_branch(cwd: &Path) -> Option<String> {
    super::unconfined_git_capture(cwd, &["branch", "--show-current"]).map(|s| s.trim().to_string())
}

/// Same query as `current_branch` above, but for `execute` (post-approval),
/// where a real `ToolExecutionContext` is always in scope — routed through
/// `ctx.confiner.confine(...)` the same way `git_command` already is.
async fn current_branch_confined(ctx: &ToolExecutionContext) -> Option<String> {
    let mut command = tokio::process::Command::new("git");
    command
        .args(["branch", "--show-current"])
        .current_dir(&ctx.cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    let output = crate::process::output_in_group_bounded(
        ctx.confiner.confine(command),
        crate::process::PREFLIGHT_TIMEOUT,
        &ctx.cancellation,
    )
    .await
    .ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).trim().to_string())
}

/// What the human sees before approving: the commits that would be pushed.
/// Gracefully empty (not an error) if there's no upstream yet (first
/// push) — `git log <remote>/<branch>..HEAD` exits non-zero when the
/// remote-tracking ref doesn't exist, which `run_git_capture`'s
/// `output.status.success()` gate already treats as "nothing to show."
fn build_preview(cwd: &Path, remote: &str, branch: &str) -> String {
    // What no branch of the remote has, as of the last fetch: on a first
    // push that is everything it sends.
    let known = format!("--remotes={remote}");
    let mut preview = match super::unconfined_git_capture(cwd, &["log", "--oneline", "HEAD", "--not", &known]) {
        Some(log) if !log.trim().is_empty() => format!("Commits to push:\n{log}"),
        _ => format!("No commits that {remote} doesn't have already; this sets `{branch}` there."),
    };
    if preview.chars().count() > MAX_PREVIEW_CHARS {
        let truncated: String = preview.chars().take(MAX_PREVIEW_CHARS).collect();
        preview = format!("{truncated}\n[... preview truncated ...]");
    }
    preview
}


#[cfg(test)]
mod tests {
    use super::*;
    use aivyx_checkpoint::test_support::{git, init_repo};
    use aivyx_sandbox::ExecutionConfiner;
    use serde_json::json;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn ctx(dir: &Path) -> ToolExecutionContext {
        ToolExecutionContext {
            scrubber: None,
            cwd: dir.to_path_buf(),
            confiner: std::sync::Arc::new(aivyx_sandbox::NoopConfiner),
            cancellation: tokio_util::sync::CancellationToken::new(),
        }
    }

    /// Records how many times `confine()` was invoked, without altering the
    /// command — lets a test assert a spawn was actually routed through the
    /// confiner rather than bypassing it with a raw `std::process::Command`.
    struct SpyConfiner {
        calls: AtomicUsize,
    }

    impl SpyConfiner {
        fn new() -> std::sync::Arc<Self> {
            std::sync::Arc::new(Self {
                calls: AtomicUsize::new(0),
            })
        }
    }

    impl ExecutionConfiner for SpyConfiner {
        fn confine(&self, command: tokio::process::Command) -> tokio::process::Command {
            self.calls.fetch_add(1, Ordering::SeqCst);
            command
        }
    }

    fn ctx_with_confiner(dir: &Path, confiner: std::sync::Arc<dyn ExecutionConfiner>) -> ToolExecutionContext {
        ToolExecutionContext {
            scrubber: None,
            cwd: dir.to_path_buf(),
            confiner,
            cancellation: tokio_util::sync::CancellationToken::new(),
        }
    }

    /// A real, local **bare** repository used as the test remote — a
    /// genuine `git remote add`/`git push` round-trip entirely on local
    /// disk, no network, no GitHub. A plain absolute filesystem path
    /// works directly as a git remote URL for a local bare repo (no
    /// `file://` prefix needed).
    async fn add_bare_remote(dir: &Path, name: &str) -> tempfile::TempDir {
        let bare_dir = tempfile::tempdir().unwrap();
        git(bare_dir.path(), &["init", "--bare", "-q"]).await;
        git(
            dir,
            &["remote", "add", name, bare_dir.path().to_str().unwrap()],
        )
        .await;
        bare_dir
    }

    #[tokio::test]
    async fn first_push_sets_upstream_and_succeeds() {
        let dir = tempfile::tempdir().unwrap();
        init_repo(dir.path()).await;
        let _bare_dir = add_bare_remote(dir.path(), "origin").await;

        let tool = GitPushTool::new();
        let output = tool.execute(json!({}), &ctx(dir.path())).await.unwrap();
        let ToolOutput::Ok(text) = output else {
            panic!("expected Ok output")
        };
        assert!(text.contains("success"), "push failed: {text}");

        let tracking = git(
            dir.path(),
            &["rev-parse", "--abbrev-ref", "--symbolic-full-name", "@{u}"],
        )
        .await;
        assert_eq!(tracking.trim(), "origin/main");
    }

    #[tokio::test]
    async fn subsequent_push_succeeds_with_upstream_already_set() {
        let dir = tempfile::tempdir().unwrap();
        init_repo(dir.path()).await;
        let _bare_dir = add_bare_remote(dir.path(), "origin").await;

        let tool = GitPushTool::new();
        tool.execute(json!({}), &ctx(dir.path())).await.unwrap();

        std::fs::write(dir.path().join("tracked.txt"), "v2\n").unwrap();
        git(dir.path(), &["commit", "-aqm", "second commit"]).await;

        let output = tool.execute(json!({}), &ctx(dir.path())).await.unwrap();
        let ToolOutput::Ok(text) = output else {
            panic!("expected Ok output")
        };
        assert!(text.contains("success"), "second push failed: {text}");
    }

    #[tokio::test]
    async fn preview_shows_commits_ahead_of_the_remote() {
        let dir = tempfile::tempdir().unwrap();
        init_repo(dir.path()).await;
        let _bare_dir = add_bare_remote(dir.path(), "origin").await;
        git(dir.path(), &["push", "-u", "origin", "main"]).await;
        std::fs::write(dir.path().join("tracked.txt"), "v2\n").unwrap();
        git(dir.path(), &["commit", "-aqm", "ahead commit"]).await;

        let tool = GitPushTool::new();
        let request = tool.permission_request(&json!({}), dir.path()).unwrap();
        let preview = request.preview.expect("preview expected");
        assert!(preview.contains("ahead commit"), "preview: {preview}");
    }

    #[tokio::test]
    async fn preview_is_graceful_when_there_is_no_upstream_yet() {
        let dir = tempfile::tempdir().unwrap();
        init_repo(dir.path()).await;

        let tool = GitPushTool::new();
        let request = tool.permission_request(&json!({}), dir.path()).unwrap();
        let preview = request.preview.expect("preview expected");
        assert!(preview.contains("Commits to push"), "{preview}");
    }

    #[tokio::test]
    async fn remote_starting_with_dash_is_rejected() {
        let tool = GitPushTool::new();
        let result = tool.permission_request(&json!({ "remote": "-f" }), Path::new("."));
        assert!(matches!(result, Err(ToolError::InvalidArguments(_))));
    }

    #[tokio::test]
    async fn current_branch_spawns_through_the_confiner() {
        let dir = tempfile::tempdir().unwrap();
        init_repo(dir.path()).await;
        let spy = SpyConfiner::new();

        let branch = current_branch_confined(&ctx_with_confiner(dir.path(), spy.clone())).await;

        assert_eq!(branch.as_deref(), Some("main"));
        assert_eq!(spy.calls.load(Ordering::SeqCst), 1);
    }

    /// `git push origin +main` is a forced push of `main`, whatever the
    /// current branch: a branch may be called `+main`.
    #[tokio::test]
    async fn a_branch_named_with_a_plus_is_not_pushed() {
        let dir = tempfile::tempdir().unwrap();
        init_repo(dir.path()).await;
        git(dir.path(), &["checkout", "-b", "+main"]).await;
        let tool = GitPushTool::new();
        let err = tool.permission_request(&json!({}), dir.path()).unwrap_err();
        assert!(err.to_string().contains("force"), "{err}");
        assert!(tool.execute(json!({}), &ctx(dir.path())).await.is_err());
    }

    /// The first push sends every commit, so the approval lists them.
    #[tokio::test]
    async fn a_first_push_lists_what_it_sends() {
        let dir = tempfile::tempdir().unwrap();
        init_repo(dir.path()).await;
        std::fs::write(dir.path().join("n.txt"), "n").unwrap();
        git(dir.path(), &["add", "."]).await;
        git(dir.path(), &["commit", "-m", "never seen upstream"]).await;
        let request = GitPushTool::new().permission_request(&json!({}), dir.path()).unwrap();
        let preview = request.preview.unwrap();
        assert!(preview.contains("never seen upstream"), "{preview}");
    }
}
