use std::path::Path;
use std::sync::Arc;

use aivyx_sandbox::PermissionRequest;
use aivyx_types::{ToolDefinition, ToolOutput};
use async_trait::async_trait;
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::json;

use crate::lsp::LspClient;
use crate::{Tool, ToolError, ToolExecutionContext};

#[derive(Deserialize, JsonSchema)]
struct GoToDefinitionArgs {
    /// Path to the file, relative to the working directory.
    path: String,
    /// 1-indexed line number of the symbol.
    line: u32,
    /// 1-indexed column number of the symbol.
    column: u32,
}

/// Exact symbol resolution via rust-analyzer: resolves the symbol at a
/// position to its actual definition site, which the repo map's ranked
/// static symbol list can't do when several candidates share a name.
pub struct GoToDefinitionTool {
    lsp: Arc<LspClient>,
}

impl GoToDefinitionTool {
    pub fn new(lsp: Arc<LspClient>) -> Self {
        Self { lsp }
    }
}

#[async_trait]
impl Tool for GoToDefinitionTool {
    fn name(&self) -> &str {
        "go_to_definition"
    }

    fn mutates_outside_session(&self) -> bool {
        false
    }

    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: self.name().to_string(),
            description: "Resolve the symbol at a file position (1-indexed line/column) to its \
                actual definition site via rust-analyzer. Use this when the repo map's symbol \
                list isn't enough to tell which exact definition a call site resolves to. \
                Returns path:line:text, or a message if nothing was found."
                .to_string(),
            parameters_schema: serde_json::Value::from(schemars::schema_for!(GoToDefinitionArgs)),
        }
    }

    fn permission_request(
        &self,
        arguments: &serde_json::Value,
        cwd: &Path,
    ) -> Result<PermissionRequest, ToolError> {
        let args: GoToDefinitionArgs = serde_json::from_value(arguments.clone())
            .map_err(|err| ToolError::InvalidArguments(err.to_string()))?;
        Ok(self.lsp.permission_request(
            self.name(),
            crate::path_resolve::resolve(cwd, &args.path),
            json!({ "path": args.path, "line": args.line, "column": args.column }),
        ))
    }

    async fn execute(
        &self,
        arguments: serde_json::Value,
        ctx: &ToolExecutionContext,
    ) -> Result<ToolOutput, ToolError> {
        let args: GoToDefinitionArgs = serde_json::from_value(arguments)
            .map_err(|err| ToolError::InvalidArguments(err.to_string()))?;
        let text = self
            .lsp
            .go_to_definition(&ctx.cwd, &ctx.confiner, &args.path, args.line, args.column)
            .await?;
        Ok(ToolOutput::Ok(text))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aivyx_sandbox::{ActionKind, PermissionTarget};
    use std::time::Duration;

    async fn ctx(dir: &Path) -> ToolExecutionContext {
        ToolExecutionContext {
            scrubber: None,
            cwd: dir.to_path_buf(),
            confiner: Arc::new(aivyx_sandbox::NoopConfiner),
            cancellation: tokio_util::sync::CancellationToken::new(),
        }
    }

    #[tokio::test]
    async fn starting_rust_analyzer_is_asked_first_then_queries_are_reads() {
        // rust-analyzer runs the project's build scripts and proc macros:
        // repo code, so starting it is approved like a command (once — it
        // stays running for the session).
        let dir = tempfile::tempdir().unwrap();
        let lsp = Arc::new(LspClient::new(Duration::from_secs(5)));
        let tool = GoToDefinitionTool::new(Arc::clone(&lsp));
        let args = json!({"path": "src/lib.rs", "line": 3, "column": 5});

        let first = tool.permission_request(&args, dir.path()).unwrap();
        assert_eq!(first.action, ActionKind::Execute);
        assert_eq!(
            first.target,
            PermissionTarget::Command { program: "rust-analyzer".into(), args: vec![] }
        );
        assert!(first.preview.unwrap().contains("build scripts"));

        // Once a server is running, a query is just a read of the file.
        let (client_reader, _server_writer) = tokio::io::duplex(4096);
        let (_server_reader, client_writer) = tokio::io::duplex(4096);
        lsp.wire_for_test(client_reader, client_writer).await;
        let later = tool.permission_request(&args, dir.path()).unwrap();
        assert_eq!(later.action, ActionKind::Read);
        assert_eq!(
            later.target,
            PermissionTarget::Path(dir.path().canonicalize().unwrap().join("src/lib.rs"))
        );
    }

    #[tokio::test]
    async fn execute_returns_ok_output_with_the_lsp_clients_result() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("lib.rs"), "fn fib(n: u64) -> u64 { n }\n").unwrap();

        // `with_program` (not `LspClient::new`) with a name that can never
        // exist — deterministic regardless of whether the test machine
        // happens to have a real rust-analyzer on PATH. This test only
        // needs to prove `execute()` propagates whatever `LspClient`
        // returns rather than swallowing it, so it asserts on the error
        // shape rather than requiring (or forbidding) the real binary.
        let lsp = Arc::new(LspClient::with_program(
            "definitely-not-a-real-binary-xyz",
            Duration::from_secs(5),
        ));
        let tool = GoToDefinitionTool::new(lsp);
        let ctx = ctx(dir.path()).await;

        let err = tool
            .execute(json!({"path": "lib.rs", "line": 1, "column": 4}), &ctx)
            .await
            .unwrap_err();
        assert!(matches!(err, ToolError::ExecutionFailed(_)));
    }
}
