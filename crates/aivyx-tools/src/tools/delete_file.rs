use std::path::Path;

use aivyx_sandbox::{ActionKind, DiffContent, PermissionRequest, PermissionTarget};
use aivyx_types::{ToolDefinition, ToolOutput};
use async_trait::async_trait;
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::json;

use crate::bounded_read;
use crate::path_resolve::{describe_link, is_link, missing_leading_slash, resolve_entry};
use crate::{Tool, ToolError, ToolExecutionContext};

#[derive(Deserialize, JsonSchema)]
struct DeleteFileArgs {
    /// Path to the file to delete, absolute or relative to the working directory.
    path: String,
}

/// `ActionKind::Delete`'s first real constructor — every other tool in
/// this codebase declares `Read`/`Write`/`Execute`/`Internal`/`McpTool`.
/// Single-file only: a directory target is refused with a clear error
/// rather than silently doing something unexpected or requiring a
/// `recursive` flag this tool doesn't offer — `run_shell` remains the
/// path for directory removal. Deletion is pure `tokio::fs`, no
/// subprocess — no argv exists to be misparsed, unlike a `rm` shell-out.
pub struct DeleteFileTool;

#[async_trait]
impl Tool for DeleteFileTool {
    fn name(&self) -> &str {
        "delete_file"
    }

    fn secret_target(
        &self,
        arguments: &serde_json::Value,
        cwd: &std::path::Path,
    ) -> Option<aivyx_secrets::SecretTarget> {
        crate::path_resolve::secret_path_target(arguments, "path", cwd)
    }

    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: self.name().to_string(),
            description: "Delete a single file. Refuses to delete directories — delete the \
                files inside them instead. The user sees the file's content (or a binary-file warning) and must \
                approve before it's removed."
                .to_string(),
            parameters_schema: serde_json::Value::from(schemars::schema_for!(DeleteFileArgs)),
        }
    }

    /// Pure parse-and-resolve, with none of the filesystem checks below —
    /// see the trait doc comment for why this must stay independent of
    /// whether the target still exists. `reconstruct_permission_request`
    /// calls this (not `permission_request`) specifically so it keeps
    /// working after the delete it's reconstructing already ran (Task 8
    /// review Finding 1, security audit, 2026-09-16) — `permission_request`
    /// itself would otherwise always fail post-execution, since the file it
    /// `std::fs::metadata`s is now gone.
    fn permission_target(
        &self,
        arguments: &serde_json::Value,
        cwd: &Path,
    ) -> Result<(ActionKind, PermissionTarget), ToolError> {
        let args: DeleteFileArgs = serde_json::from_value(arguments.clone())
            .map_err(|err| ToolError::InvalidArguments(err.to_string()))?;
        if let Some(hint) = missing_leading_slash(cwd, &args.path) {
            return Err(ToolError::InvalidArguments(hint));
        }
        Ok((ActionKind::Delete, PermissionTarget::Path(resolve_entry(cwd, &args.path))))
    }

    fn permission_request(
        &self,
        arguments: &serde_json::Value,
        cwd: &Path,
    ) -> Result<PermissionRequest, ToolError> {
        let (action, target) = self.permission_target(arguments, cwd)?;
        let PermissionTarget::Path(resolved) = &target else {
            unreachable!("delete_file's permission_target always returns a Path target")
        };
        let args: DeleteFileArgs = serde_json::from_value(arguments.clone())
            .map_err(|err| ToolError::InvalidArguments(err.to_string()))?;

        let metadata = std::fs::symlink_metadata(resolved).map_err(|_| {
            ToolError::ExecutionFailed(format!("{} does not exist", resolved.display()))
        })?;
        if metadata.is_dir() {
            return Err(ToolError::ExecutionFailed(format!(
                "{} is a directory — delete_file only removes single files; delete the \
                 files inside it instead",
                resolved.display()
            )));
        }

        let (preview, diff) = match bounded_read::read_whole(resolved) {
            _ if is_link(resolved) => (Some(describe_link(resolved)), None),
            Ok(content) => (
                Some(content.clone()),
                Some(DiffContent { old_content: content, new_content: String::new() }),
            ),
            Err(_) => (
                Some(format!(
                    "WARNING: {} could not be read as text (binary file?). This will delete it \
                     entirely.",
                    resolved.display()
                )),
                None,
            ),
        };

        Ok(PermissionRequest {
            tool_name: self.name().to_string(),
            action,
            target,
            arguments_preview: json!({ "path": args.path }),
            preview,
            diff,
        })
    }

    async fn execute(
        &self,
        arguments: serde_json::Value,
        ctx: &ToolExecutionContext,
    ) -> Result<ToolOutput, ToolError> {
        let args: DeleteFileArgs = serde_json::from_value(arguments)
            .map_err(|err| ToolError::InvalidArguments(err.to_string()))?;
        let resolved = resolve_entry(&ctx.cwd, &args.path);

        tokio::fs::remove_file(&resolved).await?;

        Ok(ToolOutput::Ok(format!("deleted {}", resolved.display())))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx(dir: &Path) -> ToolExecutionContext {
        ToolExecutionContext {
            scrubber: None,
            cwd: dir.to_path_buf(),
            confiner: std::sync::Arc::new(aivyx_sandbox::NoopConfiner),
            cancellation: tokio_util::sync::CancellationToken::new(),
        }
    }

    #[tokio::test]
    async fn execute_deletes_the_file() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("gone.txt"), "bye\n").unwrap();

        let tool = DeleteFileTool;
        let output = tool
            .execute(json!({ "path": "gone.txt" }), &ctx(dir.path()))
            .await
            .unwrap();

        let ToolOutput::Ok(text) = output else {
            panic!("expected Ok output")
        };
        assert!(text.contains("deleted"), "text: {text}");
        assert!(!dir.path().join("gone.txt").exists());
    }

    #[test]
    fn permission_request_is_action_delete_with_a_path_target() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("target.txt"), "content\n").unwrap();

        let tool = DeleteFileTool;
        let request = tool
            .permission_request(&json!({ "path": "target.txt" }), dir.path())
            .unwrap();

        assert_eq!(request.action, ActionKind::Delete);
        let PermissionTarget::Path(path) = &request.target else {
            panic!("expected a Path target, got {:?}", request.target);
        };
        assert_eq!(path, &dir.path().join("target.txt"));
    }

    #[test]
    fn preview_shows_file_content_for_a_text_file() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("readme.txt"), "important notes\n").unwrap();

        let tool = DeleteFileTool;
        let request = tool
            .permission_request(&json!({ "path": "readme.txt" }), dir.path())
            .unwrap();

        let preview = request.preview.expect("expected a preview");
        assert!(preview.contains("important notes"));
    }

    #[test]
    fn preview_warns_instead_of_showing_content_for_a_binary_file() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("data.bin"), [0xFF, 0xFE, 0x00, 0xD8, 0x00]).unwrap();

        let tool = DeleteFileTool;
        let request = tool
            .permission_request(&json!({ "path": "data.bin" }), dir.path())
            .unwrap();

        let preview = request.preview.expect("expected a warning preview, not None");
        assert!(preview.contains("WARNING"));
        assert!(preview.contains("binary"));
    }

    #[test]
    fn a_nonexistent_path_is_rejected() {
        let dir = tempfile::tempdir().unwrap();

        let tool = DeleteFileTool;
        let result = tool.permission_request(&json!({ "path": "does-not-exist.txt" }), dir.path());

        assert!(matches!(result, Err(ToolError::ExecutionFailed(_))));
    }

    #[test]
    fn a_directory_target_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("a_directory")).unwrap();

        let tool = DeleteFileTool;
        let result = tool.permission_request(&json!({ "path": "a_directory" }), dir.path());

        let Err(ToolError::ExecutionFailed(message)) = result else {
            panic!("expected ExecutionFailed, got {result:?}");
        };
        assert!(message.contains("directory"), "message: {message}");
    }

    #[test]
    fn diff_carries_old_content_with_empty_new_content() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("readme.txt"), "important notes\n").unwrap();

        let tool = DeleteFileTool;
        let request = tool
            .permission_request(&json!({ "path": "readme.txt" }), dir.path())
            .unwrap();

        let diff = request.diff.expect("expected diff content for a text file");
        assert_eq!(diff.old_content, "important notes\n");
        assert_eq!(diff.new_content, "");
    }

    #[test]
    fn binary_file_has_no_structured_diff() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("data.bin"), [0xFF, 0xFE, 0x00, 0xD8, 0x00]).unwrap();

        let tool = DeleteFileTool;
        let request = tool
            .permission_request(&json!({ "path": "data.bin" }), dir.path())
            .unwrap();

        assert!(request.diff.is_none(), "a binary file has no text diff content");
    }

    /// Deleting a link removes the link, as `rm` does, not the file it
    /// points at, which may be anywhere.
    #[cfg(unix)]
    #[tokio::test]
    async fn deleting_a_link_leaves_what_it_points_at() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().canonicalize().unwrap();
        std::fs::write(cwd.join("real.txt"), "keep me\n").unwrap();
        std::os::unix::fs::symlink("real.txt", cwd.join("link")).unwrap();
        std::os::unix::fs::symlink("nowhere", cwd.join("dangling")).unwrap();
        std::fs::create_dir(cwd.join("dir")).unwrap();
        std::os::unix::fs::symlink("dir", cwd.join("dirlink")).unwrap();
        for name in ["link", "dangling", "dirlink"] {
            let args = json!({ "path": name });
            let request = DeleteFileTool.permission_request(&args, &cwd).unwrap();
            assert_eq!(request.target, PermissionTarget::Path(cwd.join(name)));
            assert!(request.preview.unwrap().contains("link to"), "{name}");
            DeleteFileTool.execute(args, &ctx(&cwd)).await.unwrap();
            assert!(std::fs::symlink_metadata(cwd.join(name)).is_err(), "{name}");
        }
        assert_eq!(std::fs::read_to_string(cwd.join("real.txt")).unwrap(), "keep me\n");
        assert!(cwd.join("dir").is_dir());
    }
}
