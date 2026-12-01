//! `field_notes_read` and `field_notes_propose`: the model's two doors into
//! the operator-approved field notes. The model reads approved facts and can
//! only queue proposals; approval, rejection and removal are the operator's
//! (CLI), never a tool. The product-independent logic lives in
//! `aivyx_fieldnotes::tool`; these wrap it in the coder's `Tool` trait.

use std::path::Path;
use std::sync::Arc;

use aivyx_fieldnotes::tool::{
    PROPOSE_DESCRIPTION, READ_DESCRIPTION, propose_schema, read_schema, run_propose, run_read,
};
use aivyx_fieldnotes::{CitationLog, NotesStore, Visibility, now_secs, scrubber_from};
use aivyx_sandbox::{ActionKind, PermissionRequest, PermissionTarget};
use aivyx_secrets::{Scrubber, SecretStore};
use aivyx_types::{ToolDefinition, ToolOutput};
use async_trait::async_trait;
use serde_json::json;

use crate::{Tool, ToolError, ToolExecutionContext};

/// The model-supplied string `name` of `arguments`, or `"?"` when it is
/// missing (the call itself is refused later, with a proper message).
fn arg<'a>(arguments: &'a serde_json::Value, name: &str) -> &'a str {
    arguments.get(name).and_then(|v| v.as_str()).unwrap_or("?")
}

pub struct FieldNotesReadTool {
    store: Arc<dyn NotesStore>,
    visible: Visibility,
}

impl FieldNotesReadTool {
    pub fn new(store: Arc<dyn NotesStore>, visible: Visibility) -> Self {
        Self { store, visible }
    }
}

#[async_trait]
impl Tool for FieldNotesReadTool {
    fn name(&self) -> &str {
        "field_notes_read"
    }

    fn mutates_outside_session(&self) -> bool {
        false
    }

    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: self.name().to_string(),
            description: READ_DESCRIPTION.to_string(),
            parameters_schema: read_schema(),
        }
    }

    fn permission_request(
        &self,
        arguments: &serde_json::Value,
        _cwd: &Path,
    ) -> Result<PermissionRequest, ToolError> {
        Ok(PermissionRequest {
            tool_name: self.name().to_string(),
            action: ActionKind::Read,
            target: PermissionTarget::Other(format!("field_notes_read {}", arg(arguments, "target"))),
            arguments_preview: json!({ "target": arg(arguments, "target") }),
            preview: None,
            diff: None,
        })
    }

    async fn execute(
        &self,
        arguments: serde_json::Value,
        _ctx: &ToolExecutionContext,
    ) -> Result<ToolOutput, ToolError> {
        run_read(self.store.as_ref(), &self.visible, &arguments, now_secs())
            .await
            .map(ToolOutput::Ok)
            .map_err(|refusal| ToolError::ExecutionFailed(refusal.to_string()))
    }
}

pub struct FieldNotesProposeTool {
    store: Arc<dyn NotesStore>,
    log: Arc<CitationLog>,
    visible: Visibility,
    /// Where the scrubber's values come from; `None` = nothing to scrub.
    secrets: Option<Arc<dyn SecretStore>>,
    session: String,
}

impl FieldNotesProposeTool {
    pub fn new(
        store: Arc<dyn NotesStore>,
        log: Arc<CitationLog>,
        visible: Visibility,
        secrets: Option<Arc<dyn SecretStore>>,
        session: String,
    ) -> Self {
        Self { store, log, visible, secrets, session }
    }
}

#[async_trait]
impl Tool for FieldNotesProposeTool {
    fn name(&self) -> &str {
        "field_notes_propose"
    }

    /// A proposal only joins the operator's approval queue: nothing in the
    /// project changes, so there is nothing to checkpoint.
    fn mutates_outside_session(&self) -> bool {
        false
    }

    /// The handle in a proposed value is the point: it is stored as the
    /// handle, never resolved, and a value the scrubber would change is
    /// refused.
    fn keeps_secret_handles(&self) -> bool {
        true
    }

    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: self.name().to_string(),
            description: PROPOSE_DESCRIPTION.to_string(),
            parameters_schema: propose_schema(),
        }
    }

    fn permission_request(
        &self,
        arguments: &serde_json::Value,
        _cwd: &Path,
    ) -> Result<PermissionRequest, ToolError> {
        let (target, key) = (arg(arguments, "target"), arg(arguments, "key"));
        Ok(PermissionRequest {
            tool_name: self.name().to_string(),
            // `Internal`, not `memory_write`'s `PersistentMemory`: a proposal
            // only joins the operator's approval queue and is not a fact (nor
            // shown to the model) until the operator approves it there. That
            // approval is the gate, so the call itself asks nothing and works
            // under `--auto`, where proposals wait for the end-of-run report.
            // The queue cap and the crate's checks bound what it can add.
            action: ActionKind::Internal,
            target: PermissionTarget::Other(format!("field_notes_propose {target}.{key}")),
            arguments_preview: json!({ "target": target, "key": key }),
            preview: Some(arg(arguments, "value").to_string()),
            diff: None,
        })
    }

    async fn execute(
        &self,
        arguments: serde_json::Value,
        _ctx: &ToolExecutionContext,
    ) -> Result<ToolOutput, ToolError> {
        let scrubber = match &self.secrets {
            Some(store) => scrubber_from(store.as_ref())
                .await
                // No backend text: it could quote a secret.
                .map_err(|_| ToolError::ExecutionFailed("field notes are unavailable".to_string()))?,
            None => Scrubber::default(),
        };
        run_propose(
            self.store.as_ref(),
            &self.log,
            &self.visible,
            &scrubber,
            &arguments,
            &self.session,
            now_secs(),
        )
        .await
        .map(ToolOutput::Ok)
        .map_err(|refusal| ToolError::ExecutionFailed(refusal.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aivyx_fieldnotes::MemoryStore;

    fn ctx() -> ToolExecutionContext {
        ToolExecutionContext {
            scrubber: None,
            cwd: std::env::temp_dir(),
            confiner: Arc::new(aivyx_sandbox::NoopConfiner),
            cancellation: tokio_util::sync::CancellationToken::new(),
        }
    }

    fn propose_tool(visible: Visibility) -> (FieldNotesProposeTool, Arc<MemoryStore>, Arc<CitationLog>) {
        let store = Arc::new(MemoryStore::default());
        let log = Arc::new(CitationLog::default());
        let tool = FieldNotesProposeTool::new(
            Arc::clone(&store) as Arc<dyn NotesStore>,
            Arc::clone(&log),
            visible,
            None,
            "s1".to_string(),
        );
        (tool, store, log)
    }

    fn args(target: &str, value: &str) -> serde_json::Value {
        json!({ "target": target, "key": "address", "value": value, "kind": "host" })
    }

    #[tokio::test]
    async fn propose_for_an_ungranted_target_is_refused_not_visible() {
        let (tool, store, _) = propose_tool(Visibility::Only(vec!["web".into()]));
        let err = tool.execute(args("db", "10.0.0.2"), &ctx()).await.unwrap_err();
        assert!(err.to_string().contains("not visible here"), "{err}");
        assert!(store.load().await.unwrap().queue.is_empty());
        // A brand-new target is no way round the grant.
        let err = tool.execute(args("brand-new", "10.0.0.9"), &ctx()).await.unwrap_err();
        assert!(err.to_string().contains("not visible here"), "{err}");
        assert!(store.load().await.unwrap().queue.is_empty());
    }

    #[tokio::test]
    async fn propose_for_a_granted_target_queues_and_read_never_shows_the_queue() {
        let (tool, store, _) = propose_tool(Visibility::Only(vec!["web".into()]));
        let out = tool.execute(args("web", "10.0.0.2"), &ctx()).await.unwrap();
        assert!(matches!(&out, ToolOutput::Ok(s) if s.contains("queued")), "{out:?}");
        assert_eq!(store.load().await.unwrap().queue.len(), 1);
        let read = FieldNotesReadTool::new(store, Visibility::Only(vec!["web".into()]));
        let err = read.execute(json!({ "target": "web" }), &ctx()).await;
        // Nothing is approved yet, so the target is unknown; the pending
        // value is never shown.
        assert!(!format!("{err:?}").contains("10.0.0.2"));
    }

    #[tokio::test]
    async fn read_of_an_ungranted_target_is_refused() {
        let store = Arc::new(MemoryStore::default());
        let read = FieldNotesReadTool::new(store, Visibility::Only(vec!["web".into()]));
        let err = read.execute(json!({ "target": "db" }), &ctx()).await.unwrap_err();
        assert!(err.to_string().contains("not visible here"), "{err}");
    }

    #[tokio::test]
    async fn a_secret_value_is_refused_and_never_echoed() {
        let secrets = aivyx_secrets::MemoryStore::default();
        SecretStore::set(
            &secrets,
            "pw",
            aivyx_secrets::SecretValue::new("hunter2-secret".into()).unwrap(),
            aivyx_secrets::Binding { tools: vec!["run_shell".into()], ..Default::default() },
        )
        .await
        .unwrap();
        let store = Arc::new(MemoryStore::default());
        let tool = FieldNotesProposeTool::new(
            store.clone(),
            Arc::new(CitationLog::default()),
            Visibility::Only(vec!["web".into()]),
            Some(Arc::new(secrets)),
            "s1".to_string(),
        );
        let err = tool.execute(args("web", "hunter2-secret"), &ctx()).await.unwrap_err();
        assert!(!err.to_string().contains("hunter2-secret"), "{err}");
        assert!(store.load().await.unwrap().queue.is_empty());
    }

    #[test]
    fn tiers_read_is_read_only_and_propose_is_internal() {
        let (propose, store, _) = propose_tool(Visibility::All);
        let read = FieldNotesReadTool::new(store, Visibility::All);
        let a = json!({ "target": "web", "key": "address", "value": "x" });
        assert!(!read.mutates_outside_session());
        assert!(!propose.mutates_outside_session());
        assert_eq!(read.permission_request(&a, Path::new("/")).unwrap().action, ActionKind::Read);
        assert_eq!(
            propose.permission_request(&a, Path::new("/")).unwrap().action,
            ActionKind::Internal
        );
    }
}
