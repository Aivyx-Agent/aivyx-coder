//! What aivyx-coder refuses the model is reported to Aivyx Wardcorn, each time
//! exactly once, and nothing else is.
#![cfg(target_os = "linux")]

use std::path::{Path, PathBuf};
use std::sync::Arc;

use aivyx_report::{Kind, Listener, Reporter};
use aivyx_sandbox::{
    AutonomousMode, ConfirmationGate, NoopConfiner, PermissionPrompter, PermissionRequest,
    PlanMode, UserResponse,
};
use aivyx_tools::{
    GenerateImageTool, GenerateThreeDTool, GitCommitTool, GlobTool, GrepTool, MoveFileTool,
    ReadFileTool, ToolExecutor, ToolRegistry, UpscaleImageTool, WriteFileTool,
};
use aivyx_types::{ToolCall, ToolCallId, ToolCallSource};
use aivyx_vision_core::{FakeGenerationProvider, VisionError};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

fn images() -> FakeGenerationProvider {
    FakeGenerationProvider::with_image_result(Err(VisionError::GenerationTimeout))
}

struct SaysNo;
#[async_trait::async_trait]
impl PermissionPrompter for SaysNo {
    async fn prompt(&self, _: &PermissionRequest) -> UserResponse {
        UserResponse::Deny(None)
    }
}

/// The reports that arrived since the last call.
fn arrived(wardcorn: &Listener) -> Vec<(Kind, PathBuf, String)> {
    let mut all = Vec::new();
    while let Some(sender) = wardcorn.accept().unwrap() {
        let r = sender.read().unwrap().unwrap();
        all.push((r.kind, PathBuf::from(r.path), r.tool));
    }
    all
}

fn executor(cwd: &Path) -> ToolExecutor {
    let deny = vec![cwd.join("secret"), PathBuf::from(".env")];
    let gate = ConfirmationGate::new(
        Arc::new(SaysNo),
        deny.clone(),
        vec![],
        PlanMode::new(),
        AutonomousMode::new(),
        cwd.to_path_buf(),
        false,
    );
    let images = Arc::new(images());
    let mut tools = ToolRegistry::new();
    tools.register(Arc::new(ReadFileTool));
    tools.register(Arc::new(WriteFileTool));
    tools.register(Arc::new(GrepTool::new(deny.clone())));
    tools.register(Arc::new(GlobTool::new(deny.clone())));
    tools.register(Arc::new(MoveFileTool::new(deny.clone())));
    tools.register(Arc::new(GitCommitTool::new(deny.clone())));
    tools.register(Arc::new(GenerateImageTool::new(images.clone(), deny.clone())));
    tools.register(Arc::new(UpscaleImageTool::new(images.clone(), deny.clone())));
    tools.register(Arc::new(GenerateThreeDTool::new(images, deny)));
    ToolExecutor::new(tools, Arc::new(gate), Arc::new(NoopConfiner))
}

#[tokio::test]
async fn every_refusal_is_reported_once_and_nothing_else_is() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().canonicalize().unwrap().join("project");
    std::fs::create_dir_all(cwd.join("secret")).unwrap();
    std::fs::create_dir_all(cwd.join("app/deep")).unwrap();
    std::fs::create_dir_all(cwd.join(".git/hooks")).unwrap();
    for file in ["secret/key", "app/deep/.env", ".env", "a.txt"] {
        std::fs::write(cwd.join(file), "TOKEN=1\n").unwrap();
    }
    std::os::unix::fs::symlink(cwd.join("secret/key"), cwd.join("link")).unwrap();
    let socket = dir.path().join("socket");
    let wardcorn = Listener::bind(&socket).unwrap();
    let executor = executor(&cwd);
    let call = async |tool: &str, arguments: Value| {
        let call = ToolCall {
            id: ToolCallId("c".into()),
            name: tool.into(),
            arguments,
            source: ToolCallSource::Native,
        };
        let result = executor.dispatch(call, &cwd, CancellationToken::new()).await;
        format!("{result:?}")
    };

    // Before `main` turned it on, and so in every other test.
    call("read_file", json!({"path": "secret/key"})).await;
    assert_eq!(arrived(&wardcorn), []);
    assert!(aivyx_report::report_to(Reporter::to(&socket)));

    use Kind::{RefusedRead as Read, RefusedWrite as Write};
    let refused = [
        ("read_file", json!({"path": "secret/key"}), Read, "secret/key"),
        ("read_file", json!({"path": "link"}), Read, "secret/key"),
        ("grep", json!({"pattern": "TOKEN", "path": "secret"}), Read, "secret"),
        ("write_file", json!({"path": ".env", "content": "x"}), Write, ".env"),
        (
            "write_file",
            json!({"path": ".git/hooks/pre-commit", "content": "x"}),
            Write,
            ".git/hooks/pre-commit",
        ),
        ("move_file", json!({"from": "a.txt", "to": "secret/a"}), Write, "secret/a"),
        ("move_file", json!({"from": "app", "to": "app2"}), Write, "app/deep/.env"),
        ("move_file", json!({"from": "a.txt", "to": ".git/config"}), Write, ".git/config"),
        ("git_commit", json!({"message": "m", "paths": ["a.txt", ".env"]}), Read, ".env"),
    ];
    for (tool, arguments, kind, path) in refused {
        let result = call(tool, arguments.clone()).await;
        let expected = [(kind, cwd.join(path), tool.to_string())];
        assert_eq!(arrived(&wardcorn), expected, "{tool} {arguments}: {result}");
    }

    for (tool, arguments) in [
        ("read_file", json!({"path": "a.txt"})),
        ("read_file", json!({"path": "missing"})),
        // These pass over the secrets by themselves.
        ("grep", json!({"pattern": "TOKEN"})),
        ("glob", json!({"pattern": "**/*"})),
        // The user says no.
        ("write_file", json!({"path": "b.txt", "content": "x"})),
        ("move_file", json!({"from": "a.txt", "to": "b.txt"})),
    ] {
        let result = call(tool, arguments).await;
        assert_eq!(arrived(&wardcorn), [], "{tool}: {result}");
    }

    // These check the pictures themselves, once they were approved.
    let images = Arc::new(images());
    let deny = vec![cwd.join("secret")];
    let ctx = aivyx_tools::ToolExecutionContext {
        scrubber: None,
        cwd: cwd.clone(),
        confiner: Arc::new(NoopConfiner),
        cancellation: CancellationToken::new(),
    };
    let tools: [(Arc<dyn aivyx_tools::Tool>, Value); 4] = [
        (
            Arc::new(GenerateImageTool::new(images.clone(), deny.clone())),
            json!({"prompt": "p", "reference_image": "secret/key"}),
        ),
        (
            Arc::new(GenerateImageTool::new(images.clone(), deny.clone())),
            json!({"prompt": "p", "reference_image": "a.txt", "mask_image": "secret/key"}),
        ),
        (
            Arc::new(UpscaleImageTool::new(images.clone(), deny.clone())),
            json!({"image": "secret/key"}),
        ),
        (
            Arc::new(GenerateThreeDTool::new(images, deny)),
            json!({"prompt": "p", "reference_image": "secret/key"}),
        ),
    ];
    for (tool, arguments) in tools {
        let _ = tool.execute(arguments, &ctx).await;
        let expected = [(Read, cwd.join("secret/key"), tool.name().to_string())];
        assert_eq!(arrived(&wardcorn), expected);
    }
}
