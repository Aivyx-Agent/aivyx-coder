use std::path::{Path, PathBuf};
use std::sync::Arc;

use aivyx_sandbox::{ActionKind, PermissionRequest, PermissionTarget, path_is_denied};
use aivyx_types::{ToolDefinition, ToolOutput};
use async_trait::async_trait;
use grep_matcher::Matcher;
use grep_regex::RegexMatcherBuilder;
use grep_searcher::sinks::Lossy;
use grep_searcher::{BinaryDetection, SearcherBuilder};
use ignore::WalkBuilder;
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::json;

use crate::path_resolve::resolve;
use crate::{Tool, ToolError, ToolExecutionContext};

/// Caps unbounded output from a search matching far more than a model
/// could usefully act on in one turn — matches the tool-design-hygiene
/// principle already applied elsewhere in this codebase (right-sized,
/// actionable output rather than dumping everything).
const MAX_MATCHES: usize = 200;

/// The most text one search returns, whatever the number of matches.
const MAX_OUTPUT_BYTES: usize = 30_000;

/// Added to an empty result: a model otherwise takes "nothing" in `.github`
/// or a build folder for an answer about them.
pub(super) const NOT_SEARCHED: &str =
    "(hidden files and files ignored by git are not searched; to look in a hidden folder, name it as `path`)";

#[derive(Deserialize, JsonSchema)]
struct GrepArgs {
    /// Regex pattern to search for. Uses Rust `regex` crate syntax (not PCRE) — no lookaheads/lookbehinds.
    pattern: String,
    /// Directory to search, absolute or relative to the working directory. Defaults to the working directory.
    #[serde(default)]
    path: Option<String>,
    /// Case-insensitive match. Defaults to false.
    #[serde(default)]
    case_insensitive: bool,
}

/// Content search (grep-equivalent). `deny_paths` is required separately
/// from the usual `permission_request`-level check: that check only sees
/// the search *root*, which passes if the root is merely an *ancestor* of a
/// denied path rather than the denied path itself — so a walk still needs
/// its own per-entry check to avoid silently reading into a denied subtree.
pub struct GrepTool {
    deny_paths: Vec<PathBuf>,
}

impl GrepTool {
    pub fn new(deny_paths: Vec<PathBuf>) -> Self {
        Self { deny_paths }
    }
}

#[async_trait]
impl Tool for GrepTool {
    fn name(&self) -> &str {
        "grep"
    }

    fn restricted(&self, extra: &[PathBuf]) -> Option<Arc<dyn Tool>> {
        Some(Arc::new(Self::new([self.deny_paths.as_slice(), extra].concat())))
    }

    fn mutates_outside_session(&self) -> bool {
        false
    }

    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: self.name().to_string(),
            description: "Search file contents for a regex pattern (Rust regex syntax, not PCRE) under a \
                directory, defaulting to the working directory. Respects .gitignore and does not follow \
                symlinks. Returns matching lines as path:line_number:text, capped at 200 matches."
                .to_string(),
            parameters_schema: serde_json::Value::from(schemars::schema_for!(GrepArgs)),
        }
    }

    fn permission_request(
        &self,
        arguments: &serde_json::Value,
        cwd: &Path,
    ) -> Result<PermissionRequest, ToolError> {
        let args: GrepArgs = serde_json::from_value(arguments.clone())
            .map_err(|err| ToolError::InvalidArguments(err.to_string()))?;
        let root = resolve(cwd, args.path.as_deref().unwrap_or("."));

        Ok(PermissionRequest {
            tool_name: self.name().to_string(),
            action: ActionKind::Read,
            target: PermissionTarget::Path(root),
            arguments_preview: json!({ "pattern": args.pattern, "path": args.path }),
            preview: None,
            diff: None,
        })
    }

    async fn execute(
        &self,
        arguments: serde_json::Value,
        ctx: &ToolExecutionContext,
    ) -> Result<ToolOutput, ToolError> {
        let args: GrepArgs = serde_json::from_value(arguments)
            .map_err(|err| ToolError::InvalidArguments(err.to_string()))?;
        let root = resolve(&ctx.cwd, args.path.as_deref().unwrap_or("."));
        let cwd = ctx.cwd.clone();
        let deny_paths = self.deny_paths.clone();
        let cancellation = ctx.cancellation.clone();

        let handle = tokio::task::spawn_blocking(move || {
            run_grep(
                &args.pattern,
                args.case_insensitive,
                &root,
                &cwd,
                &deny_paths,
                &cancellation,
            )
        });

        // `spawn_blocking` runs on a real OS thread tokio can't forcibly
        // preempt: the call returns at once on Ctrl+C, and the walk itself
        // looks at the same token before each file and stops.
        tokio::select! {
            result = handle => {
                let output = result
                    .map_err(|err| ToolError::ExecutionFailed(format!("grep task panicked: {err}")))??;
                Ok(ToolOutput::Ok(output))
            }
            _ = ctx.cancellation.cancelled() => {
                Err(ToolError::ExecutionFailed("search was cancelled".to_string()))
            }
        }
    }
}

fn run_grep(
    pattern: &str,
    case_insensitive: bool,
    root: &Path,
    cwd: &Path,
    deny_paths: &[PathBuf],
    cancellation: &tokio_util::sync::CancellationToken,
) -> Result<String, ToolError> {
    if !root.exists() {
        return Err(ToolError::ExecutionFailed(format!("{} does not exist", root.display())));
    }
    let mut builder = RegexMatcherBuilder::new();
    builder.case_insensitive(case_insensitive);
    let matcher = builder
        .build(pattern)
        .map_err(|err| ToolError::InvalidArguments(format!("invalid regex pattern: {err}")))?;

    let mut results: Vec<String> = Vec::new();
    // Set only when an *actual* extra match is encountered beyond the cap
    // (checked before pushing, in the sink below) — not derived from
    // `results.len() >= MAX_MATCHES` after the fact, which can't tell
    // "there were exactly MAX_MATCHES matches, no more" apart from "there
    // were more". Mirrors `glob.rs`'s already-correct pattern.
    let mut truncated = false;
    let mut size = 0usize;

    // `WalkBuilder` respects .gitignore and does not follow symlinks by
    // default — reusing ripgrep's own default closes the same class of
    // symlink-based deny_paths escape that `path_resolve::resolve_symlinks`
    // fixes for single-file tools, without reimplementing it here.
    for entry in WalkBuilder::new(root).build() {
        if cancellation.is_cancelled() {
            return Err(ToolError::ExecutionFailed("search was cancelled".to_string()));
        }
        let Ok(entry) = entry else { continue };
        let path = entry.path();
        if path_is_denied(path, deny_paths) {
            continue;
        }
        if !entry.file_type().is_some_and(|ft| ft.is_file()) {
            continue;
        }

        let display_path = path.strip_prefix(cwd).unwrap_or(path).display().to_string();
        let mut searcher = SearcherBuilder::new().binary_detection(BinaryDetection::quit(0)).build();
        let sink_results = &mut results;
        let sink_truncated = &mut truncated;
        let sink_size = &mut size;
        // Errors here (permission denied) are skipped rather than
        // propagated, and a file with a NUL byte is left as binary, as grep
        // does. A line in another encoding is shown as well as it can be.
        let _ = searcher.search_path(
            &matcher,
            path,
            Lossy(|line_number, line| {
                if sink_results.len() >= MAX_MATCHES || *sink_size >= MAX_OUTPUT_BYTES {
                    *sink_truncated = true;
                    return Ok(false);
                }
                let line = line.trim_end_matches('\n');
                let at = matcher.find(line.as_bytes()).ok().flatten().map_or(0, |m| m.start());
                let shown = format!("{display_path}:{line_number}:{}", crate::bounded_read::clip_line(line, at));
                *sink_size += shown.len() + 1;
                sink_results.push(shown);
                Ok(true)
            }),
        );
        if truncated {
            break;
        }
    }

    let mut output = results.join("\n");
    if truncated {
        output.push_str(&format!(
            "\n... {0}+ matches, showing first {0} — narrow your pattern or path\n",
            results.len()
        ));
    }
    if output.is_empty() {
        output = format!("no matches found {NOT_SEARCHED}");
    }
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(pattern: &str, path: Option<&str>) -> serde_json::Value {
        json!({ "pattern": pattern, "path": path, "case_insensitive": false })
    }

    async fn run(tool: &GrepTool, dir: &Path, arguments: serde_json::Value) -> ToolOutput {
        let ctx = ToolExecutionContext {
            scrubber: None,
            cwd: dir.to_path_buf(),
            confiner: std::sync::Arc::new(aivyx_sandbox::NoopConfiner),
            cancellation: tokio_util::sync::CancellationToken::new(),
        };
        tool.execute(arguments, &ctx).await.unwrap()
    }

    #[tokio::test]
    async fn finds_a_match_in_a_nested_file() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("src")).unwrap();
        std::fs::write(
            dir.path().join("src/main.rs"),
            "fn main() {\n    needle();\n}\n",
        )
        .unwrap();

        let tool = GrepTool::new(vec![]);
        let output = run(&tool, dir.path(), args("needle", None)).await;

        let ToolOutput::Ok(text) = output else {
            panic!("expected Ok output")
        };
        assert!(text.contains("src/main.rs:2:"));
        assert!(text.contains("needle"));
    }

    #[tokio::test]
    async fn respects_gitignore() {
        let dir = tempfile::tempdir().unwrap();
        // `ignore::WalkBuilder` only honors .gitignore inside an actual git
        // repo by default (matching ripgrep's own default) — a bare `.git`
        // directory is enough to satisfy that check without a real repo.
        std::fs::create_dir(dir.path().join(".git")).unwrap();
        std::fs::write(dir.path().join(".gitignore"), "ignored.txt\n").unwrap();
        std::fs::write(dir.path().join("ignored.txt"), "needle\n").unwrap();
        std::fs::write(dir.path().join("kept.txt"), "needle\n").unwrap();

        let tool = GrepTool::new(vec![]);
        let output = run(&tool, dir.path(), args("needle", None)).await;

        let ToolOutput::Ok(text) = output else {
            panic!("expected Ok output")
        };
        assert!(text.contains("kept.txt"));
        assert!(!text.contains("ignored.txt"));
    }

    #[tokio::test]
    async fn does_not_descend_into_a_denied_subtree_even_as_an_ancestor_root() {
        // Regression test for the gap this tool closes: the search root
        // (dir.path()) is only an *ancestor* of the denied path, not the
        // denied path itself, so `permission_request`'s own check (which
        // ConfirmationGate applies to the root) would not catch this alone.
        let dir = tempfile::tempdir().unwrap();
        let secret_dir = dir.path().join("secret");
        std::fs::create_dir(&secret_dir).unwrap();
        std::fs::write(secret_dir.join("id_rsa"), "needle\n").unwrap();
        std::fs::write(dir.path().join("public.txt"), "needle\n").unwrap();

        let tool = GrepTool::new(vec![secret_dir.canonicalize().unwrap()]);
        let output = run(&tool, dir.path(), args("needle", None)).await;

        let ToolOutput::Ok(text) = output else {
            panic!("expected Ok output")
        };
        assert!(text.contains("public.txt"));
        assert!(!text.contains("id_rsa"));
        assert!(!text.contains("secret"));
    }

    #[tokio::test]
    async fn a_bare_basename_deny_paths_entry_blocks_a_nested_match() {
        let dir = tempfile::tempdir().unwrap();
        let secret_dir = dir.path().join("secret");
        std::fs::create_dir(&secret_dir).unwrap();
        std::fs::write(secret_dir.join("id_rsa"), "needle\n").unwrap();
        std::fs::write(dir.path().join("public.txt"), "needle\n").unwrap();

        let tool = GrepTool::new(vec![PathBuf::from("id_rsa")]);
        let output = run(&tool, dir.path(), args("needle", None)).await;

        let ToolOutput::Ok(text) = output else {
            panic!("expected Ok output")
        };
        assert!(text.contains("public.txt"));
        assert!(!text.contains("id_rsa"));
    }

    #[tokio::test]
    async fn does_not_follow_a_symlink_out_of_the_tree() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("secret.txt"), "needle\n").unwrap();
        std::os::unix::fs::symlink(outside.path(), dir.path().join("link")).unwrap();
        std::fs::write(dir.path().join("public.txt"), "needle\n").unwrap();

        let tool = GrepTool::new(vec![]);
        let output = run(&tool, dir.path(), args("needle", None)).await;

        let ToolOutput::Ok(text) = output else {
            panic!("expected Ok output")
        };
        assert!(text.contains("public.txt"));
        assert!(!text.contains("secret.txt"));
    }

    #[tokio::test]
    async fn exactly_max_matches_is_not_reported_as_truncated() {
        let dir = tempfile::tempdir().unwrap();
        let content = "needle\n".repeat(MAX_MATCHES);
        std::fs::write(dir.path().join("a.txt"), content).unwrap();

        let tool = GrepTool::new(vec![]);
        let output = run(&tool, dir.path(), args("needle", None)).await;

        let ToolOutput::Ok(text) = output else {
            panic!("expected Ok output")
        };
        assert_eq!(text.lines().count(), MAX_MATCHES);
        assert!(!text.contains("narrow your pattern"));
    }

    #[tokio::test]
    async fn more_than_max_matches_is_reported_as_truncated() {
        let dir = tempfile::tempdir().unwrap();
        let content = "needle\n".repeat(MAX_MATCHES + 1);
        std::fs::write(dir.path().join("a.txt"), content).unwrap();

        let tool = GrepTool::new(vec![]);
        let output = run(&tool, dir.path(), args("needle", None)).await;

        let ToolOutput::Ok(text) = output else {
            panic!("expected Ok output")
        };
        assert!(text.contains("narrow your pattern"));
    }

    #[tokio::test]
    async fn no_matches_reports_clearly_instead_of_empty_string() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "hello\n").unwrap();

        let tool = GrepTool::new(vec![]);
        let output = run(&tool, dir.path(), args("needle", None)).await;

        let ToolOutput::Ok(text) = output else {
            panic!("expected Ok output")
        };
        assert!(text.starts_with("no matches found"), "{text}");
    }

    async fn text(dir: &Path, arguments: serde_json::Value) -> String {
        match run(&GrepTool::new(vec![]), dir, arguments).await {
            ToolOutput::Ok(t) => t,
            other => panic!("{other:?}"),
        }
    }

    /// A minified bundle is one line of megabytes; two hundred of those
    /// would fill any context window.
    #[tokio::test]
    async fn a_very_long_line_is_cut_around_the_match() {
        let dir = tempfile::tempdir().unwrap();
        let line = format!("{}needle{}\n", "é".repeat(200_000), "b".repeat(200_000));
        std::fs::write(dir.path().join("app.min.js"), line).unwrap();
        let out = text(dir.path(), args("needle", None)).await;
        assert!(out.len() < 2_000, "{} bytes", out.len());
        assert!(out.contains("app.min.js:1:") && out.contains("needle"), "{out}");
    }

    #[tokio::test]
    async fn many_matches_stay_within_a_total_size() {
        let dir = tempfile::tempdir().unwrap();
        let line = format!("needle{}\n", "b".repeat(450));
        std::fs::write(dir.path().join("a.txt"), line.repeat(190)).unwrap();
        let out = text(dir.path(), args("needle", None)).await;
        assert!(out.len() < 31_000, "{} bytes", out.len());
        assert!(out.contains("narrow your pattern"), "says it was cut");
    }

    #[tokio::test]
    async fn a_line_in_another_encoding_does_not_end_the_search() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("latin1.c"), b"needle caf\xe9\nneedle two\n").unwrap();
        std::fs::write(dir.path().join("image.bin"), b"needle\0\0\x01\n").unwrap();
        let out = text(dir.path(), args("needle", None)).await;
        assert!(out.contains("latin1.c:1:needle caf") && out.contains("latin1.c:2:needle two"), "{out}");
        assert!(!out.contains("image.bin"), "{out}");
    }

    #[tokio::test]
    async fn a_missing_folder_is_an_error_not_no_matches() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ToolExecutionContext {
            scrubber: None,
            cwd: dir.path().to_path_buf(),
            confiner: std::sync::Arc::new(aivyx_sandbox::NoopConfiner),
            cancellation: tokio_util::sync::CancellationToken::new(),
        };
        let err = GrepTool::new(vec![]).execute(args("x", Some("scr")), &ctx).await.unwrap_err();
        assert!(err.to_string().contains("does not exist"), "{err}");
    }

    #[tokio::test]
    async fn no_matches_says_what_was_not_searched() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".github")).unwrap();
        std::fs::write(dir.path().join(".github/ci.yml"), "needle\n").unwrap();
        let out = text(dir.path(), args("needle", None)).await;
        assert!(out.starts_with("no matches found") && out.contains("hidden"), "{out}");
        let out = text(dir.path(), args("needle", Some(".github"))).await;
        assert!(out.contains("ci.yml:1:"), "{out}");
    }
}
