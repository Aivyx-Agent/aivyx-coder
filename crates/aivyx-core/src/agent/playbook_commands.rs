//! `/playbook` on the agent: list, freeze from this session's history, and
//! run one through the executor -- the same `playbook_run` path the model
//! uses, so the plan is approved once at the prompt and every step goes
//! through the normal dispatch (deny tiers, plan mode, sandbox,
//! checkpoints, secrets, scrubbing).

use std::collections::BTreeMap;
use std::path::Path;

use aivyx_types::{ToolCall, ToolCallId, ToolCallSource, ToolOutput};
use tokio_util::sync::CancellationToken;

use super::Agent;
use crate::playbook_command::{
    FreezeRange, PlaybookCommand, PlaybookRunResult, USAGE, default_draft_name, freeze_draft, freeze_scrubber,
    recorded_calls, render_list, saved_notice,
};

const NOT_HERE: &str = "Playbooks aren't available in this session.";
/// The most of a run's report the model is told about, from the end.
const NOTE_MAX_BYTES: usize = 4096;

impl Agent {
    /// Runs one `/playbook` command; `true` only for a run that succeeded.
    pub(super) async fn run_playbook_command(
        &mut self,
        command: PlaybookCommand,
        cwd: &Path,
        cancellation: CancellationToken,
    ) -> bool {
        let Some(access) = self.playbooks.clone() else {
            self.info(NOT_HERE);
            return false;
        };
        match command {
            PlaybookCommand::Usage => self.info(USAGE),
            PlaybookCommand::List => self.info(render_list(&access.source.list())),
            PlaybookCommand::Freeze { n, name } => {
                let name = name.unwrap_or_else(|| default_draft_name(chrono::Local::now()));
                match self.freeze_last(n, &name).await {
                    Ok(toml) => match (access.save_draft)(&name, &toml) {
                        Ok(path) => self.info(saved_notice(&path, &name)),
                        Err(e) => self.info(aivyx_tools::neutralise_text(&e)),
                    },
                    Err(e) => self.info(e),
                }
            }
            PlaybookCommand::Run { name, params } => {
                let result = self.run_playbook(&name, params, cwd, cancellation).await;
                self.info(aivyx_tools::neutralise_text(&result.text));
                return result.succeeded;
            }
        }
        false
    }

    /// A draft from the last `n` tool calls of this session that ran, with
    /// every typed secret value scrubbed to its handle (refused when the
    /// secrets can't be read).
    async fn freeze_last(&self, n: usize, name: &str) -> Result<String, String> {
        let scrubber = freeze_scrubber(self.secret_store()).await?;
        freeze_draft(&recorded_calls(&self.history), FreezeRange::Last(n), name, &scrubber)
    }

    /// Runs playbook `name` with `params` as the operator asked: one
    /// `playbook_run` call through the executor (its prompt shows the plan;
    /// every step still goes through the normal dispatch). The model is
    /// told the outcome with its next message.
    pub async fn run_playbook(
        &mut self,
        name: &str,
        params: BTreeMap<String, String>,
        cwd: &Path,
        cancellation: CancellationToken,
    ) -> PlaybookRunResult {
        if self.playbooks.is_none() {
            return PlaybookRunResult { text: NOT_HERE.to_string(), succeeded: false };
        }
        self.synthetic_seq += 1;
        let call = ToolCall {
            id: ToolCallId(format!("playbook-command-{}", self.synthetic_seq)),
            name: aivyx_tools::PLAYBOOK_RUN.to_string(),
            arguments: serde_json::json!({ "name": name, "params": params }),
            source: ToolCallSource::Native,
        };
        let result = self.executor.dispatch(call, cwd, cancellation).await;
        self.report_executor_notices();
        let (text, succeeded) = match result.output {
            ToolOutput::Ok(t) => (t, true),
            ToolOutput::Error(t) | ToolOutput::Denied(t) => (t, false),
        };
        // The report quotes what the steps printed: scanned like any tool
        // result (see `record_tool_result`).
        if let Some(finding) =
            aivyx_sandbox::scan_for_injection_markers(&text, &format!("playbook {name}"))
        {
            self.injection_taint.flag(finding);
        }
        self.pending_notes.push(run_note(name, &text));
        PlaybookRunResult { text, succeeded }
    }
}

/// What the model is told about a run the operator started: the end of
/// its report (already scrubbed by the executor).
fn run_note(name: &str, text: &str) -> String {
    let mut start = text.len().saturating_sub(NOTE_MAX_BYTES);
    while !text.is_char_boundary(start) {
        start += 1;
    }
    format!("The user ran playbook {name} (/playbook run). Its report: {}", &text[start..])
}
