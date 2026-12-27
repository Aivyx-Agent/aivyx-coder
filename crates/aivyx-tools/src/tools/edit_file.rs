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
struct EditFileArgs {
    /// Path to the file to edit, absolute or relative to the working directory.
    path: String,
    /// Exact text to find. Must match exactly once in the file unless replace_all is set.
    old_string: String,
    /// Text to replace old_string with.
    new_string: String,
    /// If true, replace every occurrence of old_string instead of requiring exactly one match.
    #[serde(default)]
    replace_all: bool,
}

/// Pure exact-match search/replace, shared by `permission_request` (a dry
/// run, to build the diff) and `execute` (the real run). 0 matches, or
/// more than 1 without `replace_all`, is a usage error — the model needs
/// to supply more context or opt into `replace_all`, not something a
/// human should be asked to approve/deny.
fn apply_edit(
    old: &str,
    old_string: &str,
    new_string: &str,
    replace_all: bool,
) -> Result<String, ToolError> {
    if old_string.is_empty() {
        return Err(ToolError::InvalidArguments(
            "old_string must not be empty".to_string(),
        ));
    }
    if old_string == new_string {
        // Without this, a confused model can loop forever on "successful"
        // edits that change nothing, believing each one worked — observed
        // live during the Phase 2 A/B (11 approved no-ops, zero net change).
        return Err(ToolError::InvalidArguments(
            "old_string and new_string are identical — this edit changes nothing. Re-check \
             what you intended to change; if the file already has the desired content, no \
             edit is needed"
                .to_string(),
        ));
    }

    let old_string = &*bounded_read::with_line_ends_of(old, old_string);
    let new_string = &*bounded_read::with_line_ends_of(old, new_string);
    let match_count = old.matches(old_string).count();
    if match_count == 0 {
        return Err(ToolError::InvalidArguments(nearest_miss_message(
            old, old_string,
        )));
    }
    if match_count > 1 && !replace_all {
        return Err(ToolError::InvalidArguments(format!(
            "old_string matches {match_count} places; include more surrounding context to make it unique, \
             or set replace_all to true"
        )));
    }

    Ok(if replace_all {
        old.replace(old_string, new_string)
    } else {
        old.replacen(old_string, new_string, 1)
    })
}

/// Zero-match errors quote the file region around the closest partial
/// match (the first line of `old_string` located in the file), so the
/// model's retry converges on the real content instead of guessing —
/// this is the repair loop's steering signal in both edit formats.
fn nearest_miss_message(content: &str, old_string: &str) -> String {
    let base = "old_string not found in file";
    let Some(anchor) = old_string.lines().map(str::trim).find(|l| !l.is_empty()) else {
        return base.to_string();
    };
    let Some(anchor_line) = content
        .lines()
        .position(|line| line.contains(anchor) || line.trim() == anchor)
    else {
        return format!("{base} (not even its first line, `{anchor}`, appears — re-read the file)");
    };

    let lines: Vec<&str> = content.lines().collect();
    let start = anchor_line.saturating_sub(2);
    let end = (anchor_line + old_string.lines().count() + 2).min(lines.len());
    format!(
        "{base}. The file near the closest partial match (line {}) actually reads:\n{}\n\
         Adjust old_string to match this exactly.",
        anchor_line + 1,
        lines[start..end].join("\n")
    )
}

pub struct EditFileTool;

#[async_trait]
impl Tool for EditFileTool {
    fn name(&self) -> &str {
        "edit_file"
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
            description: "Replace an exact substring in an existing file with new text. old_string must \
                match exactly once in the file (include enough surrounding context to make it unique), \
                unless replace_all is set. Fails if the file doesn't exist or old_string isn't found — \
                use write_file to create a new file."
                .to_string(),
            parameters_schema: serde_json::Value::from(schemars::schema_for!(EditFileArgs)),
        }
    }

    /// Pure parse-and-resolve, with none of the filesystem reads below —
    /// see the trait doc comment for why this must stay independent of
    /// whether `old_string` still matches the file's *current* content.
    /// `reconstruct_permission_request` calls this (not `permission_request`)
    /// specifically so it keeps working after the edit it's reconstructing
    /// already ran (Task 8 review Finding 1, security audit, 2026-09-16).
    fn permission_target(
        &self,
        arguments: &serde_json::Value,
        cwd: &Path,
    ) -> Result<(ActionKind, PermissionTarget), ToolError> {
        let args: EditFileArgs = serde_json::from_value(arguments.clone())
            .map_err(|err| ToolError::InvalidArguments(err.to_string()))?;
        if let Some(hint) = missing_leading_slash(cwd, &args.path) {
            return Err(ToolError::InvalidArguments(hint));
        }
        Ok((ActionKind::Write, PermissionTarget::Path(resolve(cwd, &args.path))))
    }

    fn permission_request(
        &self,
        arguments: &serde_json::Value,
        cwd: &Path,
    ) -> Result<PermissionRequest, ToolError> {
        let (action, target) = self.permission_target(arguments, cwd)?;
        let PermissionTarget::Path(resolved) = &target else {
            unreachable!("edit_file's permission_target always returns a Path target")
        };
        let args: EditFileArgs = serde_json::from_value(arguments.clone())
            .map_err(|err| ToolError::InvalidArguments(err.to_string()))?;

        let old_content = bounded_read::read_whole(resolved).map_err(|err| {
            ToolError::ExecutionFailed(format!("cannot edit {}: {err}", resolved.display()))
        })?;
        let new_content = apply_edit(
            &old_content,
            &args.old_string,
            &args.new_string,
            args.replace_all,
        )?;
        let preview = Some(unified_diff(
            &resolved.display().to_string(),
            &old_content,
            &new_content,
        ));
        let diff = Some(DiffContent {
            old_content: old_content.clone(),
            new_content: new_content.clone(),
        });

        Ok(PermissionRequest {
            tool_name: self.name().to_string(),
            action,
            target,
            arguments_preview: json!({ "path": args.path, "replace_all": args.replace_all }),
            preview,
            diff,
        })
    }

    async fn execute(
        &self,
        arguments: serde_json::Value,
        ctx: &ToolExecutionContext,
    ) -> Result<ToolOutput, ToolError> {
        let args: EditFileArgs = serde_json::from_value(arguments)
            .map_err(|err| ToolError::InvalidArguments(err.to_string()))?;
        let resolved = resolve(&ctx.cwd, &args.path);

        let read_path = resolved.clone();
        let old_content = tokio::task::spawn_blocking(move || bounded_read::read_whole(&read_path))
            .await
            .map_err(|err| ToolError::ExecutionFailed(format!("edit_file task failed: {err}")))?
            .map_err(|err| {
                ToolError::ExecutionFailed(format!("cannot edit {}: {err}", resolved.display()))
            })?;
        let new_content = apply_edit(
            &old_content,
            &args.old_string,
            &args.new_string,
            args.replace_all,
        )?;
        tokio::fs::write(&resolved, &new_content).await?;

        Ok(ToolOutput::Ok(format!("edited {}", resolved.display())))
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

    /// Task 8 review Finding 1 (security audit, 2026-09-16): after a
    /// successful edit, the file no longer contains `old_string` — before
    /// the fix, calling `permission_request` again with the same arguments
    /// would fail (`apply_edit`'s zero-match error path), which is exactly
    /// what made `reconstruct_permission_request` return `None` and skip
    /// eviction. `permission_target` must keep succeeding here.
    #[tokio::test]
    async fn permission_target_succeeds_after_the_edit_it_describes_already_ran() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.rs"), "fn foo() {}\n").unwrap();
        let args = json!({
            "path": "a.rs",
            "old_string": "fn foo() {}",
            "new_string": "fn foo() -> i32 { 42 }",
        });

        let tool = EditFileTool;
        // Sanity check: after the edit runs, the full permission_request
        // (which re-reads the file and re-matches old_string) now fails --
        // this is the very state reconstruct_permission_request must survive.
        tool.execute(args.clone(), &ctx(dir.path())).await.unwrap();
        assert!(
            tool.permission_request(&args, dir.path()).is_err(),
            "sanity check: permission_request is expected to fail post-execution"
        );

        let (action, target) = tool
            .permission_target(&args, dir.path())
            .expect("permission_target must succeed even though permission_request now fails");
        assert_eq!(action, ActionKind::Write);
        assert_eq!(target, PermissionTarget::Path(dir.path().join("a.rs")));
    }

    #[test]
    fn replaces_the_single_match() {
        let result =
            apply_edit("fn foo() {}\nfn bar() {}\n", "fn foo()", "fn baz()", false).unwrap();
        assert_eq!(result, "fn baz() {}\nfn bar() {}\n");
    }

    #[test]
    fn zero_matches_is_an_error() {
        let err = apply_edit("fn foo() {}\n", "fn missing()", "x", false).unwrap_err();
        assert!(matches!(err, ToolError::InvalidArguments(_)));
    }

    #[test]
    fn a_no_op_edit_is_rejected_with_guidance() {
        let err = apply_edit("fn same() {}\n", "fn same() {}", "fn same() {}", false).unwrap_err();
        let ToolError::InvalidArguments(msg) = err else {
            panic!("expected InvalidArguments")
        };
        assert!(msg.contains("identical"), "msg: {msg}");
    }

    #[test]
    fn zero_match_error_quotes_the_nearest_miss_region() {
        // The model sent slightly-wrong content (missing indentation): the
        // error must quote what the file actually says around the closest
        // partial match, so the retry can copy it verbatim.
        let content = "fn top() {}\n\nfn middle() {\n    let value = 1;\n    value + 1\n}\n";
        let err = apply_edit(
            content,
            "fn middle() {\nlet value = 1;\n}", // wrong indentation
            "x",
            false,
        )
        .unwrap_err();

        let ToolError::InvalidArguments(msg) = err else {
            panic!("expected InvalidArguments")
        };
        assert!(msg.contains("closest partial match"), "msg: {msg}");
        assert!(msg.contains("    let value = 1;"), "msg: {msg}");
    }

    #[test]
    fn zero_match_with_no_anchor_line_stays_terse() {
        let err = apply_edit("fn foo() {}\n", "completely_absent_text", "x", false).unwrap_err();
        let ToolError::InvalidArguments(msg) = err else {
            panic!("expected InvalidArguments")
        };
        assert!(msg.contains("re-read the file"), "msg: {msg}");
    }

    #[test]
    fn ambiguous_match_without_replace_all_is_an_error() {
        let err = apply_edit("a\na\n", "a", "b", false).unwrap_err();
        assert!(matches!(err, ToolError::InvalidArguments(_)));
    }

    #[test]
    fn replace_all_replaces_every_match() {
        let result = apply_edit("a\na\n", "a", "b", true).unwrap();
        assert_eq!(result, "b\nb\n");
    }

    #[test]
    fn empty_old_string_is_rejected() {
        let err = apply_edit("anything", "", "x", false).unwrap_err();
        assert!(matches!(err, ToolError::InvalidArguments(_)));
    }

    #[test]
    fn diff_carries_the_real_before_and_after_content() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.rs"), "fn foo() {}\n").unwrap();
        let args = serde_json::json!({
            "path": "a.rs",
            "old_string": "fn foo() {}",
            "new_string": "fn foo() -> i32 { 42 }",
        });

        let request = EditFileTool.permission_request(&args, dir.path()).unwrap();

        let diff = request.diff.expect("expected diff content");
        assert_eq!(diff.old_content, "fn foo() {}\n");
        assert_eq!(diff.new_content, "fn foo() -> i32 { 42 }\n");
    }

    /// `read_file` shows a Windows file's lines and a model answers with
    /// plain newlines; without this the edit could never match, and the
    /// error quoted the very text the model had sent.
    #[test]
    fn an_edit_with_plain_newlines_matches_a_windows_file_and_keeps_its_line_ends() {
        let old = "fn a() {\r\n    1\r\n}\r\n";
        let new = apply_edit(old, "fn a() {\n    1\n", "fn a() {\n    2\n    3\n", false).unwrap();
        assert_eq!(new, "fn a() {\r\n    2\r\n    3\r\n}\r\n");
        // One line needs no help matching, but its replacement does.
        let new = apply_edit(old, "    1", "    2\n    3", false).unwrap();
        assert_eq!(new, "fn a() {\r\n    2\r\n    3\r\n}\r\n");
        // Mixed line ends are left alone.
        assert_eq!(apply_edit("a\r\nb\nc\n", "b\nc", "d\ne", false).unwrap(), "a\r\nd\ne\n");
    }
}
