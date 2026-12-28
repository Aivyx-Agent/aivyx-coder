use std::path::{Path, PathBuf};
use std::sync::Arc;

use aivyx_sandbox::{ActionKind, PermissionRequest, PermissionTarget, path_is_denied};
use aivyx_types::{ToolDefinition, ToolOutput};
use async_trait::async_trait;
use ignore::WalkBuilder;
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::json;

use crate::bounded_read;
use crate::path_resolve::{describe_link, is_link, missing_leading_slash, resolve_entry};
use crate::{Tool, ToolError, ToolExecutionContext};

#[derive(Deserialize, JsonSchema)]
struct MoveFileArgs {
    /// Path to the file or directory to move, absolute or relative to the working directory.
    from: String,
    /// Destination path, absolute or relative to the working directory. Must not already exist.
    to: String,
}

/// `ActionKind::Move`'s only constructor. Atomic rename via a single
/// `tokio::fs::rename` — works for files and whole directory trees on the
/// same filesystem in one syscall. Refuses if `to` already exists (no
/// overwrite mode) or if `from`/`to` end up on different filesystems
/// (`EXDEV`/`CrossesDevices` is surfaced directly, no copy+delete
/// fallback) — see the design doc's resolved questions for why both are
/// refusals, not silent alternate behavior.
pub struct MoveFileTool {
    /// Only consulted for a directory `from` (see `find_denied_descendant`
    /// in the directory-support pass) — the top-level
    /// `ConfirmationGate::denied_path` check already covers a `from`/`to`
    /// that directly matches a `deny_paths` entry; this field exists so a
    /// directory move can also refuse when a denied path lives *nested
    /// inside* the tree being relocated, the same reasoning
    /// `GrepTool`/`GlobTool` already document for needing `deny_paths`
    /// beyond `permission_request`'s single-target check.
    deny_paths: Vec<PathBuf>,
    /// `[permissions] read_only_paths`: the gate refuses a move that names a
    /// read-only path or one of its parent directories; this list lets a
    /// directory move also refuse when a pattern entry (`*.csv`) matches a
    /// file nested inside the tree.
    read_only_paths: Vec<PathBuf>,
}

impl MoveFileTool {
    pub fn new(deny_paths: Vec<PathBuf>) -> Self {
        Self { deny_paths, read_only_paths: Vec::new() }
    }

    pub fn with_read_only_paths(mut self, read_only_paths: Vec<PathBuf>) -> Self {
        self.read_only_paths = read_only_paths;
        self
    }
}

#[async_trait]
impl Tool for MoveFileTool {
    fn name(&self) -> &str {
        "move_file"
    }

    fn restricted(&self, extra: &[PathBuf]) -> Option<Arc<dyn Tool>> {
        Some(Arc::new(Self {
            deny_paths: [self.deny_paths.as_slice(), extra].concat(),
            read_only_paths: self.read_only_paths.clone(),
        }))
    }

    fn secret_target(
        &self,
        arguments: &serde_json::Value,
        cwd: &std::path::Path,
    ) -> Option<aivyx_secrets::SecretTarget> {
        crate::path_resolve::secret_path_target(arguments, "to", cwd)
    }

    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: self.name().to_string(),
            description: "Move or rename a file or directory. Refuses if the destination \
                already exists (no overwrite) or if source and destination are on different \
                filesystems (no copy+delete fallback). Atomic on the same filesystem."
                .to_string(),
            parameters_schema: serde_json::Value::from(schemars::schema_for!(MoveFileArgs)),
        }
    }

    /// Pure parse-and-resolve, with none of the filesystem checks below —
    /// see the trait doc comment for why this must stay independent of
    /// whether `from` still exists or `to` still doesn't.
    /// `reconstruct_permission_request` calls this (not `permission_request`)
    /// specifically so it keeps working after the move it's reconstructing
    /// already ran (Task 8 review Finding 1, security audit, 2026-09-16) —
    /// `permission_request` itself would otherwise always fail
    /// post-execution, since `from` is now gone and/or `to` now exists.
    fn permission_target(
        &self,
        arguments: &serde_json::Value,
        cwd: &Path,
    ) -> Result<(ActionKind, PermissionTarget), ToolError> {
        let args: MoveFileArgs = serde_json::from_value(arguments.clone())
            .map_err(|err| ToolError::InvalidArguments(err.to_string()))?;
        for path in [&args.from, &args.to] {
            if let Some(hint) = missing_leading_slash(cwd, path) {
                return Err(ToolError::InvalidArguments(hint));
            }
        }
        Ok((
            ActionKind::Move,
            PermissionTarget::Move {
                from: resolve_entry(cwd, &args.from),
                to: resolve_entry(cwd, &args.to),
            },
        ))
    }

    fn permission_request(
        &self,
        arguments: &serde_json::Value,
        cwd: &Path,
    ) -> Result<PermissionRequest, ToolError> {
        let (action, target) = self.permission_target(arguments, cwd)?;
        let PermissionTarget::Move { from, to } = &target else {
            unreachable!("move_file's permission_target always returns a Move target")
        };
        let args: MoveFileArgs = serde_json::from_value(arguments.clone())
            .map_err(|err| ToolError::InvalidArguments(err.to_string()))?;

        let metadata = std::fs::symlink_metadata(from).map_err(|_| {
            ToolError::ExecutionFailed(format!("{} does not exist", from.display()))
        })?;
        if std::fs::symlink_metadata(to).is_ok() {
            return Err(ToolError::ExecutionFailed(format!(
                "{} already exists — move_file refuses to overwrite; delete it first if that's \
                 intended",
                to.display()
            )));
        }

        let preview = if metadata.is_dir() {
            if let Some(denied) = find_denied_descendant(from, &self.deny_paths) {
                aivyx_report::refused(aivyx_report::Kind::RefusedWrite, &denied, self.name());
                return Err(ToolError::ExecutionFailed(format!(
                    "{} is under a configured deny_paths entry — refusing to move a directory \
                     that contains it (moving would relocate it outside deny_paths' protection)",
                    denied.display()
                )));
            }
            if let Some(fixed) = find_denied_descendant(from, &self.read_only_paths) {
                return Err(ToolError::ExecutionFailed(format!(
                    "{} is a fixed input (read_only_paths) — refusing to move a directory that \
                     contains it",
                    fixed.display()
                )));
            }
            format!(
                "Move directory {} to {}\n\n{}",
                from.display(),
                to.display(),
                directory_listing(from)
            )
        } else if is_link(from) {
            format!("Move {} to {}\n\n{}", from.display(), to.display(), describe_link(from))
        } else {
            match bounded_read::read_whole(from) {
                Ok(content) => {
                    format!("Move {} to {}\n\n{}", from.display(), to.display(), content)
                }
                Err(_) => format!(
                    "WARNING: {} could not be read as text (binary file?). This will move it to \
                     {} unchanged.",
                    from.display(),
                    to.display()
                ),
            }
        };

        Ok(PermissionRequest {
            tool_name: self.name().to_string(),
            action,
            target,
            arguments_preview: json!({ "from": args.from, "to": args.to }),
            preview: Some(preview),
            diff: None,
        })
    }

    async fn execute(
        &self,
        arguments: serde_json::Value,
        ctx: &ToolExecutionContext,
    ) -> Result<ToolOutput, ToolError> {
        let args: MoveFileArgs = serde_json::from_value(arguments)
            .map_err(|err| ToolError::InvalidArguments(err.to_string()))?;
        let from = resolve_entry(&ctx.cwd, &args.from);
        let to = resolve_entry(&ctx.cwd, &args.to);

        // Re-checked here, not just in permission_request: narrows (does not
        // eliminate) the window between the user approving the move and this
        // call actually running, during which something could have created
        // `to` — rename(2) would otherwise silently replace it. symlink_metadata
        // (not metadata) so a symlink planted at `to` is caught without
        // following it.
        if std::fs::symlink_metadata(&to).is_ok() {
            return Err(ToolError::ExecutionFailed(format!(
                "{} now exists (created after this move was approved) — refusing to overwrite it",
                to.display()
            )));
        }

        if let Some(parent) = to.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        tokio::fs::rename(&from, &to)
            .await
            .map_err(|err| map_rename_error(err, &from, &to))?;

        Ok(ToolOutput::Ok(format!("moved {} to {}", from.display(), to.display())))
    }
}

/// Split out of `execute` so the `EXDEV` mapping is unit-testable without
/// two real filesystems in CI — construct the `io::Error` directly instead.
fn map_rename_error(err: std::io::Error, from: &Path, to: &Path) -> ToolError {
    if err.kind() == std::io::ErrorKind::CrossesDevices {
        ToolError::ExecutionFailed(format!(
            "{} and {} are on different filesystems — move_file only performs an atomic \
             same-filesystem rename and does not fall back to copy+delete",
            from.display(),
            to.display()
        ))
    } else {
        ToolError::Io(err)
    }
}

/// Independent of `permission_request`'s own `from`/`to` top-level check
/// (`ConfirmationGate::denied_path`, which only sees the two endpoints) — a
/// nested `deny_paths` entry several levels inside a directory being moved
/// would otherwise silently relocate to a path `deny_paths` no longer
/// matches. `standard_filters(false)` is deliberate and load-bearing:
/// unlike `grep`/`glob`'s gitignore-aware walk (relevance, not security),
/// this scan must see every real entry regardless of `.gitignore` — see
/// `a_gitignored_deny_path_nested_in_the_directory_is_still_caught`.
fn find_denied_descendant(root: &Path, deny_paths: &[PathBuf]) -> Option<PathBuf> {
    for entry in WalkBuilder::new(root).standard_filters(false).build() {
        let Ok(entry) = entry else { continue };
        let path = entry.path();
        if path_is_denied(path, deny_paths) {
            return Some(path.to_path_buf());
        }
    }
    None
}

/// Cosmetic only (not security-relevant, unlike `find_denied_descendant`
/// above) — gitignore-aware and capped, matching `glob.rs`'s own
/// `MAX_PATHS` truncation convention, so a human isn't shown an unbounded
/// dump for a large directory.
const MAX_LISTED_ENTRIES: usize = 200;

fn directory_listing(root: &Path) -> String {
    let mut entries: Vec<String> = Vec::new();
    let mut truncated = false;
    for entry in WalkBuilder::new(root).build() {
        let Ok(entry) = entry else { continue };
        if !entry.file_type().is_some_and(|ft| ft.is_file()) {
            continue;
        }
        if entries.len() >= MAX_LISTED_ENTRIES {
            truncated = true;
            break;
        }
        let path = entry.path();
        entries.push(path.strip_prefix(root).unwrap_or(path).display().to_string());
    }
    let mut output = entries.join("\n");
    if truncated {
        output.push_str(&format!(
            "\n... {MAX_LISTED_ENTRIES}+ files, showing first {MAX_LISTED_ENTRIES}"
        ));
    }
    if output.is_empty() {
        output = "(empty directory)".to_string();
    }
    output
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secret_target_is_the_destination() {
        let args = serde_json::json!({ "from": "a", "to": "d/.env" });
        let t = MoveFileTool::new(vec![]).secret_target(&args, std::path::Path::new("/w"));
        assert_eq!(t, Some(aivyx_secrets::SecretTarget::Path("/w/d/.env".into())));
    }

    #[test]
    fn a_move_refuses_a_slipped_project_path_at_either_end() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().canonicalize().unwrap();
        let slipped = format!("{}/b.rs", cwd.display().to_string().trim_start_matches('/'));
        for (from, to) in [("a.rs", slipped.as_str()), (slipped.as_str(), "a.rs")] {
            let args = serde_json::json!({ "from": from, "to": to });
            assert!(
                matches!(
                    MoveFileTool::new(vec![]).permission_target(&args, &cwd),
                    Err(ToolError::InvalidArguments(_))
                ),
                "{from} -> {to}"
            );
        }
    }

    fn ctx(dir: &Path) -> ToolExecutionContext {
        ToolExecutionContext {
            scrubber: None,
            cwd: dir.to_path_buf(),
            confiner: std::sync::Arc::new(aivyx_sandbox::NoopConfiner),
            cancellation: tokio_util::sync::CancellationToken::new(),
        }
    }

    #[test]
    fn a_directory_move_is_refused_when_a_read_only_pattern_matches_a_nested_file() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("data")).unwrap();
        std::fs::write(dir.path().join("data/rows.csv"), "a,b\n").unwrap();
        let tool = MoveFileTool::new(vec![]).with_read_only_paths(vec![PathBuf::from("*.csv")]);
        let err = tool
            .permission_request(&json!({ "from": "data", "to": "data_old" }), dir.path())
            .unwrap_err();
        assert!(err.to_string().contains("fixed input"), "{err}");
        let free = MoveFileTool::new(vec![]);
        assert!(
            free.permission_request(&json!({ "from": "data", "to": "data_old" }), dir.path()).is_ok()
        );
    }

    /// Task 8 review Finding 1 (security audit, 2026-09-16): after a
    /// successful move, `from` no longer exists — before the fix, calling
    /// `permission_request` again with the same arguments would fail
    /// (`from` fails its `std::fs::metadata` check), which is exactly what
    /// made `reconstruct_permission_request` return `None` and skip
    /// eviction. `permission_target` must keep succeeding here.
    #[tokio::test]
    async fn permission_target_succeeds_after_the_move_it_describes_already_ran() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("old.txt"), "hello\n").unwrap();
        let args = json!({ "from": "old.txt", "to": "new.txt" });

        let tool = MoveFileTool::new(vec![]);
        tool.execute(args.clone(), &ctx(dir.path())).await.unwrap();
        assert!(
            tool.permission_request(&args, dir.path()).is_err(),
            "sanity check: permission_request is expected to fail post-execution \
             (from is gone, to now exists)"
        );

        let (action, target) = tool
            .permission_target(&args, dir.path())
            .expect("permission_target must succeed even though permission_request now fails");
        assert_eq!(action, ActionKind::Move);
        assert_eq!(
            target,
            PermissionTarget::Move {
                from: dir.path().join("old.txt"),
                to: dir.path().join("new.txt"),
            }
        );
    }

    #[tokio::test]
    async fn execute_moves_a_file() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("old.txt"), "hello\n").unwrap();

        let tool = MoveFileTool::new(vec![]);
        let output = tool
            .execute(json!({ "from": "old.txt", "to": "new.txt" }), &ctx(dir.path()))
            .await
            .unwrap();

        let ToolOutput::Ok(text) = output else {
            panic!("expected Ok output")
        };
        assert!(text.contains("moved"), "text: {text}");
        assert!(!dir.path().join("old.txt").exists());
        assert_eq!(
            std::fs::read_to_string(dir.path().join("new.txt")).unwrap(),
            "hello\n"
        );
    }

    #[test]
    fn permission_request_is_action_move_with_a_move_target() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("old.txt"), "hello\n").unwrap();

        let tool = MoveFileTool::new(vec![]);
        let request = tool
            .permission_request(&json!({ "from": "old.txt", "to": "new.txt" }), dir.path())
            .unwrap();

        assert_eq!(request.action, ActionKind::Move);
        let PermissionTarget::Move { from, to } = &request.target else {
            panic!("expected a Move target, got {:?}", request.target);
        };
        assert_eq!(from, &dir.path().join("old.txt"));
        assert_eq!(to, &dir.path().join("new.txt"));
    }

    #[test]
    fn preview_shows_source_content_for_a_text_file() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("old.txt"), "important notes\n").unwrap();

        let tool = MoveFileTool::new(vec![]);
        let request = tool
            .permission_request(&json!({ "from": "old.txt", "to": "new.txt" }), dir.path())
            .unwrap();

        let preview = request.preview.expect("expected a preview");
        assert!(preview.contains("important notes"));
        assert!(preview.contains("old.txt"));
        assert!(preview.contains("new.txt"));
    }

    #[test]
    fn preview_warns_instead_of_showing_content_for_a_binary_file() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("data.bin"), [0xFF, 0xFE, 0x00, 0xD8, 0x00]).unwrap();

        let tool = MoveFileTool::new(vec![]);
        let request = tool
            .permission_request(&json!({ "from": "data.bin", "to": "moved.bin" }), dir.path())
            .unwrap();

        let preview = request.preview.expect("expected a warning preview, not None");
        assert!(preview.contains("WARNING"));
        assert!(preview.contains("binary"));
    }

    #[test]
    fn a_nonexistent_source_is_rejected() {
        let dir = tempfile::tempdir().unwrap();

        let tool = MoveFileTool::new(vec![]);
        let result = tool.permission_request(
            &json!({ "from": "does-not-exist.txt", "to": "new.txt" }),
            dir.path(),
        );

        assert!(matches!(result, Err(ToolError::ExecutionFailed(_))));
    }

    #[test]
    fn an_existing_destination_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("old.txt"), "hello\n").unwrap();
        std::fs::write(dir.path().join("new.txt"), "already here\n").unwrap();

        let tool = MoveFileTool::new(vec![]);
        let result =
            tool.permission_request(&json!({ "from": "old.txt", "to": "new.txt" }), dir.path());

        let Err(ToolError::ExecutionFailed(message)) = result else {
            panic!("expected ExecutionFailed, got {result:?}");
        };
        assert!(message.contains("already exists"), "message: {message}");
    }

    #[test]
    fn moving_a_path_onto_itself_is_rejected_as_an_existing_destination() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "hello\n").unwrap();

        let tool = MoveFileTool::new(vec![]);
        let result = tool.permission_request(&json!({ "from": "a.txt", "to": "a.txt" }), dir.path());

        let Err(ToolError::ExecutionFailed(message)) = result else {
            panic!("expected ExecutionFailed, got {result:?}");
        };
        assert!(message.contains("already exists"), "message: {message}");
    }

    #[test]
    fn cross_filesystem_rename_error_is_surfaced_clearly() {
        let err = std::io::Error::from(std::io::ErrorKind::CrossesDevices);
        let mapped = map_rename_error(err, Path::new("/a/old.txt"), Path::new("/b/new.txt"));
        let ToolError::ExecutionFailed(message) = mapped else {
            panic!("expected ExecutionFailed, got {mapped:?}");
        };
        assert!(message.contains("different filesystems"), "message: {message}");
    }

    #[test]
    fn other_io_errors_pass_through_unmapped() {
        let err = std::io::Error::from(std::io::ErrorKind::PermissionDenied);
        let mapped = map_rename_error(err, Path::new("/a/old.txt"), Path::new("/b/new.txt"));
        assert!(matches!(mapped, ToolError::Io(_)));
    }

    #[tokio::test]
    async fn execute_refuses_a_destination_that_appeared_after_permission_was_granted() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("old.txt"), "hello\n").unwrap();
        // Simulates the race: permission_request ran (and approved) when
        // new.txt didn't exist yet, but something created it before execute()
        // ran — calling execute() directly here skips permission_request
        // entirely, which is exactly that scenario.
        std::fs::write(dir.path().join("new.txt"), "raced in\n").unwrap();

        let tool = MoveFileTool::new(vec![]);
        let result = tool
            .execute(json!({ "from": "old.txt", "to": "new.txt" }), &ctx(dir.path()))
            .await;

        assert!(result.is_err(), "execute must refuse rather than silently clobber");
        assert_eq!(
            std::fs::read_to_string(dir.path().join("new.txt")).unwrap(),
            "raced in\n",
            "the pre-existing destination content must survive"
        );
        assert!(dir.path().join("old.txt").exists(), "the source must not have moved");
    }

    #[tokio::test]
    async fn execute_moves_a_directory() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("src")).unwrap();
        std::fs::write(dir.path().join("src/a.rs"), "fn a() {}\n").unwrap();

        let tool = MoveFileTool::new(vec![]);
        let output = tool
            .execute(json!({ "from": "src", "to": "lib" }), &ctx(dir.path()))
            .await
            .unwrap();

        let ToolOutput::Ok(text) = output else {
            panic!("expected Ok output")
        };
        assert!(text.contains("moved"), "text: {text}");
        assert!(!dir.path().join("src").exists());
        assert_eq!(
            std::fs::read_to_string(dir.path().join("lib/a.rs")).unwrap(),
            "fn a() {}\n"
        );
    }

    #[test]
    fn an_existing_destination_directory_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("src")).unwrap();
        std::fs::create_dir(dir.path().join("lib")).unwrap();

        let tool = MoveFileTool::new(vec![]);
        let result = tool.permission_request(&json!({ "from": "src", "to": "lib" }), dir.path());

        let Err(ToolError::ExecutionFailed(message)) = result else {
            panic!("expected ExecutionFailed, got {result:?}");
        };
        assert!(message.contains("already exists"), "message: {message}");
    }

    #[test]
    fn preview_lists_directory_contents() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("src")).unwrap();
        std::fs::write(dir.path().join("src/a.rs"), "fn a() {}\n").unwrap();
        std::fs::write(dir.path().join("src/b.rs"), "fn b() {}\n").unwrap();

        let tool = MoveFileTool::new(vec![]);
        let request = tool
            .permission_request(&json!({ "from": "src", "to": "lib" }), dir.path())
            .unwrap();

        let preview = request.preview.expect("expected a preview");
        assert!(preview.contains("a.rs"));
        assert!(preview.contains("b.rs"));
    }

    #[test]
    fn preview_truncates_directory_listing_when_exceeded() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("src")).unwrap();
        for i in 0..(MAX_LISTED_ENTRIES + 5) {
            std::fs::write(dir.path().join(format!("src/f{i}.txt")), "").unwrap();
        }

        let tool = MoveFileTool::new(vec![]);
        let request = tool
            .permission_request(&json!({ "from": "src", "to": "lib" }), dir.path())
            .unwrap();

        let preview = request.preview.expect("expected a preview");
        let listed = preview.lines().filter(|l| l.ends_with(".txt")).count();
        assert_eq!(listed, MAX_LISTED_ENTRIES);
        assert!(preview.contains(&format!("{MAX_LISTED_ENTRIES}+ files")));
    }

    #[test]
    fn a_directory_move_is_refused_when_a_deny_path_is_nested_inside_it() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("secrets")).unwrap();
        std::fs::write(dir.path().join("secrets/.env"), "SECRET=1\n").unwrap();

        let tool = MoveFileTool::new(vec![dir.path().join("secrets/.env")]);
        let result = tool.permission_request(
            &json!({ "from": "secrets", "to": "archive/secrets" }),
            dir.path(),
        );

        let Err(ToolError::ExecutionFailed(message)) = result else {
            panic!("expected ExecutionFailed, got {result:?}");
        };
        assert!(message.contains(".env"), "message: {message}");
        // Nothing was moved — the walk happens before any mutation.
        assert!(dir.path().join("secrets/.env").exists());
    }

    #[test]
    fn a_gitignored_deny_path_nested_in_the_directory_is_still_caught() {
        // Regression test for the reason this scan can't reuse grep/glob's
        // own walk unmodified: a `.env` is exactly the kind of file that's
        // both deny_paths-worthy and routinely gitignored. If the scan were
        // gitignore-aware, a nested .env would be silently invisible to it.
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(".gitignore"), "secrets/.env\n").unwrap();
        std::fs::create_dir(dir.path().join("secrets")).unwrap();
        std::fs::write(dir.path().join("secrets/.env"), "SECRET=1\n").unwrap();

        let tool = MoveFileTool::new(vec![dir.path().join("secrets/.env")]);
        let result = tool.permission_request(
            &json!({ "from": "secrets", "to": "archive/secrets" }),
            dir.path(),
        );

        assert!(
            matches!(result, Err(ToolError::ExecutionFailed(_))),
            "a gitignored deny_paths entry must still block the move"
        );
    }

    #[test]
    fn a_bare_basename_deny_paths_entry_blocks_a_nested_move() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("secrets")).unwrap();
        std::fs::write(dir.path().join("secrets/.env"), "SECRET=1\n").unwrap();

        let tool = MoveFileTool::new(vec![PathBuf::from(".env")]);
        let result = tool.permission_request(
            &json!({ "from": "secrets", "to": "archive/secrets" }),
            dir.path(),
        );

        let Err(ToolError::ExecutionFailed(message)) = result else {
            panic!("expected ExecutionFailed, got {result:?}");
        };
        assert!(message.contains(".env"), "message: {message}");
        assert!(dir.path().join("secrets/.env").exists());
    }

    #[test]
    fn a_non_dotfile_deny_path_hidden_only_by_gitignore_is_still_caught() {
        // Regression test distinguishing the git-ignore-specific mechanism
        // from the hidden-dotfile filter the sibling test above actually
        // exercises: `ignore::WalkBuilder` only consults `.gitignore` when a
        // `.git` directory is present (`require_git` defaults to true), so
        // this test creates a real one. `secrets/creds.txt` is not a
        // dotfile, so the hidden-file filter can't be what's hiding it here
        // — only gitignore awareness could, and `standard_filters(false)`
        // must defeat it.
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join(".git")).unwrap();
        std::fs::write(dir.path().join(".gitignore"), "secrets/creds.txt\n").unwrap();
        std::fs::create_dir(dir.path().join("secrets")).unwrap();
        std::fs::write(dir.path().join("secrets/creds.txt"), "SECRET=1\n").unwrap();

        let tool = MoveFileTool::new(vec![dir.path().join("secrets/creds.txt")]);
        let result = tool.permission_request(
            &json!({ "from": "secrets", "to": "archive/secrets" }),
            dir.path(),
        );

        assert!(
            matches!(result, Err(ToolError::ExecutionFailed(_))),
            "a deny_paths entry hidden only by .gitignore (not a dotfile) must still block the move"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn moving_a_link_moves_the_link() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().canonicalize().unwrap();
        std::fs::write(cwd.join("real.txt"), "stay\n").unwrap();
        std::os::unix::fs::symlink("real.txt", cwd.join("link")).unwrap();
        let args = json!({ "from": "link", "to": "link2" });
        let tool = MoveFileTool::new(vec![]);
        let request = tool.permission_request(&args, &cwd).unwrap();
        assert_eq!(
            request.target,
            PermissionTarget::Move { from: cwd.join("link"), to: cwd.join("link2") }
        );
        tool.execute(args, &ctx(&cwd)).await.unwrap();
        assert!(cwd.join("real.txt").exists());
        assert_eq!(std::fs::read_link(cwd.join("link2")).unwrap(), Path::new("real.txt"));
        // A dangling link in the way is something in the way.
        std::os::unix::fs::symlink("nowhere", cwd.join("taken")).unwrap();
        let err = tool
            .permission_request(&json!({ "from": "real.txt", "to": "taken" }), &cwd)
            .unwrap_err();
        assert!(err.to_string().contains("already exists"), "{err}");
    }

    /// `write_file` makes missing folders; a model without a shell has no
    /// other way to move a file into a new one.
    #[tokio::test]
    async fn a_move_makes_the_folder_it_moves_into() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.rs"), "x\n").unwrap();
        MoveFileTool::new(vec![])
            .execute(json!({ "from": "a.rs", "to": "new/deep/a.rs" }), &ctx(dir.path()))
            .await
            .unwrap();
        assert!(dir.path().join("new/deep/a.rs").exists());
    }
}
