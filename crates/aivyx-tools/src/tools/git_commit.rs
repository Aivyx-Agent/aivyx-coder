use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use aivyx_sandbox::{
    ActionKind, ExecutionConfiner, PermissionRequest, PermissionTarget, path_is_denied,
};
use aivyx_types::{ToolDefinition, ToolOutput};
use async_trait::async_trait;
use schemars::JsonSchema;
use serde::Deserialize;

use aivyx_checkpoint::exclude_pathspecs;
use crate::path_resolve::resolve;
use crate::process::run;
use crate::{Tool, ToolError, ToolExecutionContext};

const GIT_COMMIT_TIMEOUT: Duration = Duration::from_secs(60);

/// The modal preview is advisory context for a human; cap it so a huge
/// worktree can't blow up the modal.
const MAX_PREVIEW_CHARS: usize = 4000;

#[derive(Deserialize, JsonSchema)]
struct GitCommitArgs {
    /// Commit message. The first line is the subject; add a blank line before any body.
    message: String,
    /// Specific files/directories to commit (absolute or relative to the working directory). Omit to commit all current changes.
    #[serde(default)]
    paths: Vec<String>,
}

/// Stages and commits via the user's real `git` (their identity, hooks,
/// and config). Always prompted: the permission target is the literal
/// `git commit` argv (a `Command`, deliberately not a `Path`), so an
/// Always-Allow can never blanket-approve future commits — every distinct
/// message is a distinct cache key.
pub struct GitCommitTool {
    deny_paths: Vec<PathBuf>,
}

fn denied(path: &Path) -> ToolError {
    ToolError::ExecutionFailed(format!(
        "path `{}` is under a configured deny_paths entry",
        path.display()
    ))
}

impl GitCommitTool {
    pub fn new(deny_paths: Vec<PathBuf>) -> Self {
        Self { deny_paths }
    }

    /// The paths as they are on disk, or the one that is denied.
    fn resolved_paths(&self, args: &GitCommitArgs, cwd: &Path) -> Result<Vec<PathBuf>, PathBuf> {
        let mut resolved = Vec::new();
        for path in &args.paths {
            let path = resolve(cwd, path);
            if path_is_denied(&path, &self.deny_paths) {
                return Err(path);
            }
            resolved.push(path);
        }
        Ok(resolved)
    }

    /// The commit's `git` call, as the gate and an approval know it.
    fn target(args: &GitCommitArgs, resolved: &[PathBuf]) -> PermissionTarget {
        let mut argv = vec!["commit".to_string(), "-m".to_string(), args.message.clone()];
        if !resolved.is_empty() {
            argv.push("--".to_string());
            argv.extend(resolved.iter().map(|p| p.display().to_string()));
        }
        PermissionTarget::Command { program: "git".to_string(), args: argv }
    }

    /// Pathspecs shared by the `add` and the pathspec-scoped `commit`:
    /// explicit paths as given, or "everything under the cwd minus
    /// deny_paths". The commit being pathspec-scoped (rather than
    /// whole-index) keeps anything the user had staged *outside* the
    /// requested scope out of the agent's commit.
    fn pathspecs(&self, resolved: &[PathBuf], cwd: &Path) -> Vec<String> {
        let mut specs: Vec<String> = if resolved.is_empty() {
            vec![".".to_string()]
        } else {
            // As written: a `*` in a name is that name, not a pattern.
            resolved.iter().map(|p| format!(":(literal){}", p.display())).collect()
        };
        // Always: a named folder can hold a denied file.
        specs.extend(exclude_pathspecs(cwd, &self.deny_paths));
        specs
    }
}

#[async_trait]
impl Tool for GitCommitTool {
    fn name(&self) -> &str {
        "git_commit"
    }

    fn restricted(&self, extra: &[PathBuf]) -> Option<Arc<dyn Tool>> {
        Some(Arc::new(Self::new([self.deny_paths.as_slice(), extra].concat())))
    }

    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: self.name().to_string(),
            description: "Stage and commit changes to the git repository in the working \
                directory, with the given commit message. Commits all current changes unless \
                specific paths are given. Note: this (re)stages the affected paths — any \
                partially staged hunks within them are staged in full. The user sees a summary \
                of what will be committed and must approve."
                .to_string(),
            parameters_schema: serde_json::Value::from(schemars::schema_for!(GitCommitArgs)),
        }
    }

    fn permission_request(
        &self,
        arguments: &serde_json::Value,
        cwd: &Path,
    ) -> Result<PermissionRequest, ToolError> {
        let args: GitCommitArgs = serde_json::from_value(arguments.clone())
            .map_err(|err| ToolError::InvalidArguments(err.to_string()))?;
        if args.message.trim().is_empty() {
            return Err(ToolError::InvalidArguments(
                "commit message must not be empty".to_string(),
            ));
        }
        let resolved = self.resolved_paths(&args, cwd).map_err(|path| {
            // It would be read into the history.
            aivyx_report::refused(aivyx_report::Kind::RefusedRead, &path, self.name());
            denied(&path)
        })?;

        Ok(PermissionRequest {
            tool_name: self.name().to_string(),
            action: ActionKind::Execute,
            target: Self::target(&args, &resolved),
            arguments_preview: arguments.clone(),
            preview: Some(build_preview(cwd, &self.pathspecs(&resolved, cwd))),
            diff: None,
        })
    }

    /// Without the report: this only asks what the call is about, and the
    /// executor does so again after a refusal.
    fn permission_target(
        &self,
        arguments: &serde_json::Value,
        cwd: &Path,
    ) -> Result<(ActionKind, PermissionTarget), ToolError> {
        let args: GitCommitArgs = serde_json::from_value(arguments.clone())
            .map_err(|err| ToolError::InvalidArguments(err.to_string()))?;
        let resolved = self.resolved_paths(&args, cwd).map_err(|path| denied(&path))?;
        Ok((ActionKind::Execute, Self::target(&args, &resolved)))
    }

    async fn execute(
        &self,
        arguments: serde_json::Value,
        ctx: &ToolExecutionContext,
    ) -> Result<ToolOutput, ToolError> {
        let args: GitCommitArgs = serde_json::from_value(arguments)
            .map_err(|err| ToolError::InvalidArguments(err.to_string()))?;
        let resolved = self.resolved_paths(&args, &ctx.cwd).map_err(|path| denied(&path))?;
        let pathspecs = self.pathspecs(&resolved, &ctx.cwd);

        // Stage first so untracked files become committable; the commit
        // itself is pathspec-scoped to the same set either way.
        let mut add_args: Vec<String> = vec!["add".into(), "-A".into(), "--".into()];
        add_args.extend(pathspecs.iter().cloned());
        let add_output = run(
            git_command(&add_args, ctx),
            GIT_COMMIT_TIMEOUT,
            ctx.cancellation.clone(),
            ctx.output_scrub().as_ref(),
        )
        .await?;
        if let ToolOutput::Ok(text) = &add_output
            && text.contains("(failed)")
        {
            return Ok(add_output); // e.g. not a repository — informative as-is
        }

        let mut commit_args: Vec<String> =
            vec!["commit".into(), "-m".into(), args.message, "--".into()];
        commit_args.extend(pathspecs);
        run(
            git_command(&commit_args, ctx),
            GIT_COMMIT_TIMEOUT,
            ctx.cancellation.clone(),
            ctx.output_scrub().as_ref(),
        )
        .await
    }
}

fn git_command(args: &[String], ctx: &ToolExecutionContext) -> tokio::process::Command {
    confined_git(args, &ctx.cwd, ctx.confiner.as_ref())
}

/// A confined `git <args>` in `cwd` with null stdin and piped
/// stdout/stderr — shared by this tool and the `/commit` command so both
/// build git invocations the same way.
///
/// Global `-c core.fsmonitor=false` on every invocation (audit finding A1
/// item 3): defense in depth alongside the gate's hard-deny on writing
/// `.git/config` in the first place -- hooks themselves still run
/// deliberately (the user's own), this only stops a *planted* fsmonitor
/// hook from firing via these `add`/`commit` calls.
///
/// Global `-c maintenance.auto=false` too: after a commit git starts its
/// auto-maintenance detached, which needs `setsid()` — refused inside the
/// sandbox — so every successful commit would otherwise end with
/// `fatal: setsid failed` in the tool output. The user's own (unconfined)
/// git keeps doing the housekeeping.
pub fn confined_git(
    args: &[String],
    cwd: &Path,
    confiner: &dyn ExecutionConfiner,
) -> tokio::process::Command {
    let mut command = tokio::process::Command::new("git");
    command
        .args(["-c", "core.fsmonitor=false", "-c", "maintenance.auto=false"])
        .args(args)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    confiner.confine(command)
}

/// What the human sees in the modal before approving: a file-granularity
/// change summary plus the working-tree status (which is what surfaces
/// untracked files and anything of the user's own that the commit scope
/// would sweep in). Synchronous and bounded — the `Tool` contract allows a
/// bounded read here, and both commands are local metadata operations.
fn build_preview(cwd: &Path, pathspecs: &[String]) -> String {
    let mut preview = String::new();
    let mut stat_args = vec!["diff", "--no-ext-diff", "--no-textconv", "HEAD", "--stat", "--"];
    stat_args.extend(pathspecs.iter().map(String::as_str));
    if let Some(stat) = super::unconfined_git_capture(cwd, &stat_args)
        && !stat.trim().is_empty()
    {
        preview.push_str("Changes vs HEAD:\n");
        preview.push_str(&stat);
    }
    if let Some(status) = super::unconfined_git_capture(cwd, &["status", "--short"]) {
        preview.push_str("\nWorking tree status:\n");
        preview.push_str(&status);
    }
    if preview.is_empty() {
        preview = "(no preview available — is this a git repository?)".to_string();
    }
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
    use serde_json::json;

    fn ctx(dir: &Path) -> ToolExecutionContext {
        ToolExecutionContext {
            scrubber: None,
            cwd: dir.to_path_buf(),
            confiner: std::sync::Arc::new(aivyx_sandbox::NoopConfiner),
            cancellation: tokio_util::sync::CancellationToken::new(),
        }
    }

    #[tokio::test]
    async fn a_value_straddling_the_cap_leaves_no_fragment() {
        use std::os::unix::fs::PermissionsExt;
        // A pre-commit hook's stdout is part of the commit's output.
        for case in crate::process::straddle::cases(0) {
            let dir = tempfile::tempdir().unwrap();
            init_repo(dir.path()).await;
            let hook = dir.path().join(".git/hooks/pre-commit");
            std::fs::create_dir_all(hook.parent().unwrap()).unwrap();
            std::fs::write(
                &hook,
                format!("#!/bin/sh\n{}\n", crate::process::straddle::script(&case)),
            )
            .unwrap();
            std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
            std::fs::write(dir.path().join("tracked.txt"), "edited\n").unwrap();
            let mut ctx = ctx(dir.path());
            ctx.scrubber = Some(std::sync::Arc::clone(&case.scrubber));

            let output = GitCommitTool::new(vec![])
                .execute(json!({ "message": "straddle" }), &ctx)
                .await
                .unwrap();
            let ToolOutput::Ok(text) = output else { panic!("expected Ok output") };
            assert!(text.contains("bytes truncated"), "expected a cut stream");
            crate::process::straddle::assert_clean(&text, &case);
        }
    }

    #[test]
    fn confined_git_disables_fsmonitor_before_the_subcommand() {
        let dir = tempfile::tempdir().unwrap();
        let command = confined_git(&["status".into()], dir.path(), &aivyx_sandbox::NoopConfiner);
        let args: Vec<_> = command.as_std().get_args().collect();
        assert_eq!(args, ["-c", "core.fsmonitor=false", "-c", "maintenance.auto=false", "status"]);
        assert_eq!(command.as_std().get_current_dir(), Some(dir.path()));
    }

    /// Under the real confiner `setsid` is refused, so git's detached
    /// auto-maintenance after a commit would print `fatal: setsid failed`
    /// into every successful commit's output.
    #[cfg(all(feature = "sandbox-backend", target_os = "linux"))]
    #[tokio::test]
    async fn a_confined_commit_does_not_report_a_failed_setsid() {
        let dir = tempfile::tempdir().unwrap();
        init_repo(dir.path()).await;
        let cwd = dir.path().canonicalize().unwrap();
        std::fs::write(cwd.join("tracked.txt"), "edited\n").unwrap();
        let ctx = ToolExecutionContext {
            scrubber: None,
            cwd: cwd.clone(),
            confiner: aivyx_sandbox::build_confiner(&cwd, &[], &[], aivyx_sandbox::ConfineOptions::new()),
            cancellation: tokio_util::sync::CancellationToken::new(),
        };

        let output = GitCommitTool::new(vec![])
            .execute(json!({ "message": "confined commit" }), &ctx)
            .await
            .unwrap();

        let ToolOutput::Ok(text) = output else { panic!("expected Ok output") };
        assert!(text.contains("exit status: 0 (success)"), "{text}");
        assert!(!text.contains("setsid failed"), "{text}");
    }

    #[tokio::test]
    async fn the_preview_never_runs_repo_configured_programs() {
        // The preview runs before the user approves, outside the sandbox: a
        // .git/config planted by an earlier confined command must not make
        // it run anything.
        let dir = tempfile::tempdir().unwrap();
        init_repo(dir.path()).await;
        let cwd = dir.path().canonicalize().unwrap();
        let marks = tempfile::tempdir().unwrap();
        let fsmonitor = marks.path().join("fsmonitor-ran");
        let clean = marks.path().join("clean-ran");
        git(&cwd, &["config", "core.fsmonitor", &format!("sh -c 'touch {}; exit 1' --", fsmonitor.display())]).await;
        git(&cwd, &["config", "filter.evil.clean", &format!("sh -c 'touch {}; cat'", clean.display())]).await;
        std::fs::write(cwd.join(".gitattributes"), "*.txt filter=evil\n").unwrap();
        std::fs::write(cwd.join("tracked.txt"), "changed\n").unwrap();

        let preview = build_preview(&cwd, &[]);

        assert!(preview.contains("tracked.txt"), "{preview}");
        assert!(!fsmonitor.exists(), "the preview ran the repo's fsmonitor");
        assert!(!clean.exists(), "the preview ran the repo's clean filter");
    }

    #[tokio::test]
    async fn commits_all_changes_including_untracked_files() {
        let dir = tempfile::tempdir().unwrap();
        init_repo(dir.path()).await;
        std::fs::write(dir.path().join("tracked.txt"), "edited\n").unwrap();
        std::fs::write(dir.path().join("new.txt"), "brand new\n").unwrap();

        let tool = GitCommitTool::new(vec![]);
        let output = tool
            .execute(json!({ "message": "agent: test commit" }), &ctx(dir.path()))
            .await
            .unwrap();

        let ToolOutput::Ok(text) = output else {
            panic!("expected Ok output")
        };
        assert!(text.contains("success"), "commit failed: {text}");

        let log = git(dir.path(), &["log", "--oneline", "-n", "1"]).await;
        assert!(log.contains("agent: test commit"));
        let status = git(dir.path(), &["status", "--porcelain"]).await;
        assert_eq!(status.trim(), "", "worktree should be clean: {status}");
    }

    #[tokio::test]
    async fn a_scoped_commit_leaves_other_changes_uncommitted() {
        let dir = tempfile::tempdir().unwrap();
        init_repo(dir.path()).await;
        std::fs::write(dir.path().join("tracked.txt"), "edited\n").unwrap();
        std::fs::write(dir.path().join("other.txt"), "leave me\n").unwrap();

        let tool = GitCommitTool::new(vec![]);
        tool.execute(
            json!({ "message": "scoped", "paths": ["tracked.txt"] }),
            &ctx(dir.path()),
        )
        .await
        .unwrap();

        let status = git(dir.path(), &["status", "--porcelain"]).await;
        assert!(
            status.contains("other.txt"),
            "other.txt should remain: {status}"
        );
        assert!(!status.contains("tracked.txt"));
    }

    #[tokio::test]
    async fn a_denied_explicit_path_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        init_repo(dir.path()).await;
        let cwd = dir.path().canonicalize().unwrap();
        let secret = cwd.join("secret");
        std::fs::create_dir(&secret).unwrap();
        std::fs::write(secret.join("key"), "TOP-SECRET\n").unwrap();

        let tool = GitCommitTool::new(vec![secret]);
        let result = tool
            .execute(
                json!({ "message": "sneaky", "paths": ["secret/key"] }),
                &ctx(&cwd),
            )
            .await;
        assert!(matches!(result, Err(ToolError::ExecutionFailed(_))));
    }

    #[tokio::test]
    async fn a_bare_basename_deny_paths_entry_rejects_a_matching_explicit_path() {
        let dir = tempfile::tempdir().unwrap();
        init_repo(dir.path()).await;
        let cwd = dir.path().canonicalize().unwrap();
        std::fs::create_dir(cwd.join("secret")).unwrap();
        std::fs::write(cwd.join("secret/.env"), "TOP-SECRET\n").unwrap();

        let tool = GitCommitTool::new(vec![PathBuf::from(".env")]);
        let result = tool
            .execute(
                json!({ "message": "sneaky", "paths": ["secret/.env"] }),
                &ctx(&cwd),
            )
            .await;
        assert!(matches!(result, Err(ToolError::ExecutionFailed(_))));
    }

    #[tokio::test]
    async fn commit_all_excludes_denied_subpaths() {
        let dir = tempfile::tempdir().unwrap();
        init_repo(dir.path()).await;
        let cwd = dir.path().canonicalize().unwrap();
        let secret = cwd.join("secret");
        std::fs::create_dir(&secret).unwrap();
        std::fs::write(secret.join("key"), "TOP-SECRET\n").unwrap();
        std::fs::write(cwd.join("public.txt"), "fine\n").unwrap();

        let tool = GitCommitTool::new(vec![secret]);
        tool.execute(json!({ "message": "all" }), &ctx(&cwd))
            .await
            .unwrap();

        let tree = git(&cwd, &["ls-tree", "-r", "--name-only", "HEAD"]).await;
        assert!(tree.contains("public.txt"));
        assert!(!tree.contains("secret"), "denied subtree committed: {tree}");
    }

    #[tokio::test]
    async fn permission_request_is_a_command_target_with_a_stat_preview() {
        let dir = tempfile::tempdir().unwrap();
        init_repo(dir.path()).await;
        std::fs::write(dir.path().join("tracked.txt"), "edited\n").unwrap();

        let tool = GitCommitTool::new(vec![]);
        let request = tool
            .permission_request(&json!({ "message": "preview me" }), dir.path())
            .unwrap();

        assert_eq!(request.action, ActionKind::Execute);
        let PermissionTarget::Command { program, args } = &request.target else {
            panic!("expected a Command target, got {:?}", request.target);
        };
        assert_eq!(program, "git");
        assert!(args.contains(&"preview me".to_string()));
        let preview = request.preview.expect("preview expected");
        assert!(preview.contains("tracked.txt"), "preview: {preview}");
    }

    #[tokio::test]
    async fn an_empty_message_is_invalid() {
        let tool = GitCommitTool::new(vec![]);
        let result = tool.permission_request(&json!({ "message": "  " }), Path::new("."));
        assert!(matches!(result, Err(ToolError::InvalidArguments(_))));
    }

    #[test]
    fn git_command_prefixes_the_global_fsmonitor_override() {
        // Audit finding A1 item 3: defense in depth alongside the gate's
        // hard-deny on writing `.git/config` -- a repo's own config naming
        // an fsmonitor hook must not get the chance to run even via the
        // tool's own confined `add`/`commit` invocations.
        let dir = tempfile::tempdir().unwrap();
        let ctx = ctx(dir.path());
        let command = git_command(&["status".to_string()], &ctx);
        let args: Vec<String> = command
            .as_std()
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            &args[..2],
            &["-c".to_string(), "core.fsmonitor=false".to_string()],
            "argv: {args:?}"
        );
        assert_eq!(args[4], "status");
    }

    /// Naming a folder, or a name git reads as a pattern, must not take the
    /// denied files along.
    #[tokio::test]
    async fn named_paths_never_take_a_denied_file_with_them() {
        for path in ["config", "*", "."] {
            let dir = tempfile::tempdir().unwrap();
            let cwd = dir.path().canonicalize().unwrap();
            init_repo(&cwd).await;
            std::fs::create_dir(cwd.join("config")).unwrap();
            std::fs::write(cwd.join("config/.env"), "TOKEN=1\n").unwrap();
            std::fs::write(cwd.join("config/app.toml"), "a = 1\n").unwrap();
            let tool = GitCommitTool::new(vec![PathBuf::from(".env")]);
            let _ = tool.execute(json!({ "message": "m", "paths": [path] }), &ctx(&cwd)).await;
            let files = git(&cwd, &["ls-files"]).await;
            assert!(!files.contains(".env"), "{path}: {files}");
            assert_eq!(files.contains("config/app.toml"), path != "*", "{path}: {files}");
        }
    }
}
