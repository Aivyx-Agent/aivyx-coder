use std::path::Path;

use aivyx_sandbox::{ActionKind, DiffContent, PermissionRequest, PermissionTarget};
use aivyx_types::{ToolDefinition, ToolOutput};
use async_trait::async_trait;
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::json;

use crate::diff::unified_diff;
use crate::bounded_read;
use crate::path_resolve::{missing_leading_slash, resolve};
use crate::{Tool, ToolError, ToolExecutionContext};

#[derive(Deserialize, JsonSchema)]
struct WriteFileArgs {
    /// Path to the file to create or overwrite, absolute or relative to the working directory.
    path: String,
    /// Full contents to write. Overwrites the entire file if it already exists.
    content: String,
}

pub struct WriteFileTool;

#[async_trait]
impl Tool for WriteFileTool {
    fn name(&self) -> &str {
        "write_file"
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
            description: "Create a file or overwrite it entirely with new content. Creates parent \
                directories as needed. For changing part of an existing file, prefer edit_file."
                .to_string(),
            parameters_schema: serde_json::Value::from(schemars::schema_for!(WriteFileArgs)),
        }
    }

    fn permission_request(
        &self,
        arguments: &serde_json::Value,
        cwd: &Path,
    ) -> Result<PermissionRequest, ToolError> {
        let args: WriteFileArgs = serde_json::from_value(arguments.clone())
            .map_err(|err| ToolError::InvalidArguments(err.to_string()))?;
        if let Some(hint) = missing_leading_slash(cwd, &args.path) {
            return Err(ToolError::InvalidArguments(hint));
        }
        let resolved = resolve(cwd, &args.path);

        let (preview, diff) = match bounded_read::read_whole(&resolved) {
            Ok(old) => (
                Some(unified_diff(&resolved.display().to_string(), &old, &args.content)),
                Some(DiffContent { old_content: old, new_content: args.content.clone() }),
            ),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => (
                Some(unified_diff(&resolved.display().to_string(), "", &args.content)),
                Some(DiffContent { old_content: String::new(), new_content: args.content.clone() }),
            ),
            // Fails open on the gate decision (the user can still approve
            // or deny) but must NOT look identical to the new-file case —
            // an existing binary/non-UTF8 file is about to be destroyed.
            // No structured diff either: there's no text content to hand a
            // diff viewer.
            Err(_) => (
                Some(format!(
                    "WARNING: {} already exists but could not be read as text (binary file?). \
                     This write will overwrite it entirely.",
                    resolved.display()
                )),
                None,
            ),
        };

        Ok(PermissionRequest {
            tool_name: self.name().to_string(),
            action: ActionKind::Write,
            target: PermissionTarget::Path(resolved),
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
        let args: WriteFileArgs = serde_json::from_value(arguments)
            .map_err(|err| ToolError::InvalidArguments(err.to_string()))?;
        let resolved = resolve(&ctx.cwd, &args.path);

        bounded_read::check_write_target(&resolved)?;
        if let Some(parent) = resolved.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        tokio::fs::write(&resolved, &args.content).await?;

        Ok(ToolOutput::Ok(format!(
            "wrote {} bytes to {}",
            args.content.len(),
            resolved.display()
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secret_target_joins_a_relative_path_onto_cwd() {
        let args = serde_json::json!({ "path": "a/.env" });
        let t = WriteFileTool.secret_target(&args, std::path::Path::new("/w"));
        assert_eq!(t, Some(aivyx_secrets::SecretTarget::Path("/w/a/.env".into())));
    }

    #[test]
    fn secret_target_keeps_dotdot_and_absolute_paths_as_given() {
        let cwd = std::path::Path::new("/w");
        let t = WriteFileTool.secret_target(&serde_json::json!({ "path": "a/../b" }), cwd);
        assert_eq!(t, Some(aivyx_secrets::SecretTarget::Path("/w/a/../b".into())));
        let t = WriteFileTool.secret_target(&serde_json::json!({ "path": "/x/y" }), cwd);
        assert_eq!(t, Some(aivyx_secrets::SecretTarget::Path("/x/y".into())));
    }

    #[test]
    fn a_project_path_missing_its_leading_slash_is_refused_with_a_hint() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().canonicalize().unwrap();
        let slipped = format!("{}/src/main.rs", cwd.display().to_string().trim_start_matches('/'));
        let args = serde_json::json!({ "path": slipped, "content": "x" });
        let Err(ToolError::InvalidArguments(msg)) = WriteFileTool.permission_request(&args, &cwd)
        else {
            panic!("a slipped path must be refused");
        };
        assert!(msg.contains("use `src/main.rs`"), "{msg}");
    }

    #[test]
    fn new_file_preview_shows_additions_only() {
        let dir = tempfile::tempdir().unwrap();
        let args = serde_json::json!({ "path": "new.txt", "content": "hello\n" });

        let request = WriteFileTool.permission_request(&args, dir.path()).unwrap();

        let preview = request.preview.expect("expected a preview");
        assert!(preview.contains("+hello"));
    }

    #[test]
    fn existing_binary_file_gets_a_warning_instead_of_a_silent_diff() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("existing.bin");
        std::fs::write(&target, [0xFF, 0xFE, 0x00, 0xD8, 0x00]).unwrap();
        let args = serde_json::json!({ "path": "existing.bin", "content": "hello\n" });

        let request = WriteFileTool.permission_request(&args, dir.path()).unwrap();

        let preview = request
            .preview
            .expect("expected a warning preview, not None");
        assert!(preview.contains("WARNING"));
        assert!(preview.contains("binary"));
    }

    #[test]
    fn new_file_diff_has_empty_old_content() {
        let dir = tempfile::tempdir().unwrap();
        let args = serde_json::json!({ "path": "new.txt", "content": "hello\n" });

        let request = WriteFileTool.permission_request(&args, dir.path()).unwrap();

        let diff = request.diff.expect("expected diff content for a new file");
        assert_eq!(diff.old_content, "");
        assert_eq!(diff.new_content, "hello\n");
    }

    #[test]
    fn existing_binary_file_has_no_structured_diff() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("existing.bin");
        std::fs::write(&target, [0xFF, 0xFE, 0x00, 0xD8, 0x00]).unwrap();
        let args = serde_json::json!({ "path": "existing.bin", "content": "hello\n" });

        let request = WriteFileTool.permission_request(&args, dir.path()).unwrap();

        assert!(request.diff.is_none(), "a binary file has no text diff content");
    }
}
