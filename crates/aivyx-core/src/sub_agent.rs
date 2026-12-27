//! What `delegate_task`, `delegate_to_specialist` and the specialist
//! sessions share: running one request on a delegated agent, and the parts
//! of its setup that differ from the lead's.

use std::sync::{Arc, Mutex};

use aivyx_sandbox::{AutonomousMode, InjectionTaint, PlanMode};
use aivyx_tools::{SetTasksTool, ToolExecutionContext, ToolExecutor, ToolRegistry};
use aivyx_types::{Task, ToolOutput};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender};

use crate::agent::{Agent, AgentEvent, EditFormat};

const CUTOFF_NOTICE: &str = "(sub-agent stopped: reached its iteration budget before finishing \
— the above is its best-effort partial result.)";
const CANCELLED_NOTICE: &str = "(sub-agent stopped: the turn was cancelled before it finished — \
the above is its best-effort partial result.)";
/// In autonomous mode only: the agent's own check for a flagged tool result
/// acts between the round trips of one turn, and a delegated agent's turns
/// are one round trip each.
const INJECTION_CUTOFF_NOTICE: &str = "(sub-agent stopped: a tool result was flagged as a \
possible prompt injection — the above is its best-effort partial result.)";
/// How many of the agent's own error lines its answer carries.
const MAX_NOTES: usize = 5;

/// A delegated agent and the events it sends.
pub(crate) struct SubAgent {
    pub agent: Agent,
    pub events: UnboundedReceiver<AgentEvent>,
}

/// What one request runs under.
pub(crate) struct Exchange<'a> {
    /// The lead's channel; the agent's events go there wrapped in
    /// `SubAgentActivity`.
    pub events_tx: &'a UnboundedSender<AgentEvent>,
    /// Round trips to the model, at least 1.
    pub max_iterations: u32,
    pub autonomous_mode: &'a AutonomousMode,
    /// The lead's own: a flag set here must also stop the lead.
    pub injection_taint: &'a InjectionTaint,
    /// What comes before the reason in an error: "sub-agent failed".
    pub failed: &'a str,
    /// The answer when there is nothing to report.
    pub empty: &'a str,
}

/// What the agent said and reported during one request.
#[derive(Default)]
struct Heard {
    /// One entry per round trip.
    said: Vec<String>,
    /// Errors it showed the user, such as "verification still failing":
    /// they aren't in its text, and the lead has to know.
    notes: Vec<String>,
}

impl Heard {
    fn take(&mut self, event: AgentEvent, lead: &UnboundedSender<AgentEvent>) {
        match &event {
            AgentEvent::TextDelta(text) => match self.said.last_mut() {
                Some(round) => round.push_str(text),
                None => self.said.push(text.clone()),
            },
            AgentEvent::Error(text) if !self.notes.contains(text) => self.notes.push(text.clone()),
            _ => {}
        }
        let _ = lead.send(AgentEvent::SubAgentActivity(Box::new(event)));
    }
}

impl SubAgent {
    /// Sends `input` and answers the agent's pauses with "continue" until it
    /// is done or out of budget. The result is what each round said, a blank
    /// line between them, then why it stopped early if it did, its error
    /// notes, and one `Changed: …` line. A failed request returns the same
    /// after the error: the work done before the failure is still there.
    pub async fn exchange(
        &mut self,
        input: String,
        ctx: &ToolExecutionContext,
        run: &Exchange<'_>,
    ) -> ToolOutput {
        let max_iterations = run.max_iterations.max(1);
        let tainted =
            || run.autonomous_mode.active() && run.injection_taint.current().is_some();
        let mut heard = Heard::default();
        // The snapshots before the first and after the last round that
        // changed files. To the agent every round is a turn of its own.
        let mut changed: Option<(String, String)> = None;
        let mut next = Some(input);
        let mut used = 0;
        let mut result = Ok(());
        while let Some(input) = next.take() {
            used += 1;
            heard.said.push(String::new());
            let marked = self.agent.undo_ledger().marks.last().cloned();
            result = {
                let turn = self.agent.run_turn(input, &ctx.cwd, ctx.cancellation.clone());
                tokio::pin!(turn);
                loop {
                    tokio::select! {
                        result = &mut turn => break result,
                        Some(event) = self.events.recv() => heard.take(event, run.events_tx),
                    }
                }
            };
            self.drain(&mut heard, run.events_tx);
            if let Some(mark) = self.agent.undo_ledger().marks.last()
                && marked.as_ref() != Some(mark)
                && let Some(after) = &mark.after_oid
            {
                let first = changed.take().map_or_else(|| mark.before_oid.clone(), |(first, _)| first);
                changed = Some((first, after.clone()));
            }
            if result.is_ok()
                && self.agent.last_turn_paused()
                && used < max_iterations
                && !ctx.cancellation.is_cancelled()
                && !tainted()
            {
                next = Some("continue".to_string());
            }
        }

        let paused = result.is_ok() && self.agent.last_turn_paused();
        let stopped = if paused && tainted() {
            Some(INJECTION_CUTOFF_NOTICE)
        } else if result.is_ok() && ctx.cancellation.is_cancelled() {
            Some(CANCELLED_NOTICE)
        } else if paused {
            // Out of budget in the middle of the work: ask where it got to,
            // so the lead gets more than whatever was said on the way.
            heard.said.push(String::new());
            self.agent.summarize_progress(&ctx.cancellation).await;
            self.drain(&mut heard, run.events_tx);
            Some(CUTOFF_NOTICE)
        } else {
            None
        };

        let Heard { mut said, mut notes } = heard;
        said.retain(|round| !round.trim().is_empty());
        // A reply that was only reasoning is not in what was streamed.
        let text = self.agent.answer_tail().complete(said.join("\n\n"));
        let mut parts = vec![text];
        parts.extend(stopped.map(str::to_string));
        if let Err(err) = &result {
            let err = err.to_string();
            notes.retain(|note| !note.contains(&err));
        }
        parts.extend(notes.into_iter().take(MAX_NOTES).map(|note| format!("(note: {note})")));
        if let Some((before, after)) = &changed {
            parts.extend(self.agent.change_summary(&ctx.cwd, before, after).await);
        }
        parts.retain(|part| !part.trim().is_empty());
        let report = parts.join("\n\n");
        match result {
            Err(err) if report.is_empty() => ToolOutput::Error(format!("{}: {err}", run.failed)),
            Err(err) => ToolOutput::Error(format!(
                "{}: {err}\n\nBefore that it reported:\n\n{report}",
                run.failed
            )),
            Ok(()) if report.is_empty() => ToolOutput::Ok(run.empty.to_string()),
            Ok(()) => ToolOutput::Ok(report),
        }
    }

    fn drain(&mut self, heard: &mut Heard, lead: &UnboundedSender<AgentEvent>) {
        while let Ok(event) = self.events.try_recv() {
            heard.take(event, lead);
        }
    }
}

/// Gives `registry` a task list of its own if it has `set_tasks`, and
/// returns the list for `Agent::new`. The lead's list says when an
/// autonomous run is finished, so nobody else may write it.
pub(crate) fn own_task_list(
    registry: &mut ToolRegistry,
    plan_mode: &PlanMode,
) -> Arc<Mutex<Vec<Task>>> {
    let tasks = Arc::default();
    if registry.get("set_tasks").is_some() {
        registry.replace(Arc::new(SetTasksTool::new(Arc::clone(&tasks), plan_mode.clone())));
    }
    tasks
}

/// `configured`, unless the agent has no tool that edits: then there is
/// nothing to teach it, and a SEARCH/REPLACE block would become a call to a
/// tool it doesn't have.
pub(crate) fn edit_format_for(executor: &ToolExecutor, configured: EditFormat) -> EditFormat {
    let edits = |name: &str| name == "edit_file" || name == "write_file";
    if executor.definitions().iter().any(|tool| edits(&tool.name)) {
        configured
    } else {
        EditFormat::Native
    }
}

#[cfg(test)]
pub(crate) mod test_support {
    use aivyx_llm::{FinishReason, StreamEvent};
    use aivyx_types::{ToolCall, ToolCallId, ToolCallSource};

    /// A reply that says `text`, then calls `name`.
    pub(crate) fn tool_response(text: &str, name: &str, arguments: serde_json::Value) -> Vec<StreamEvent> {
        vec![
            StreamEvent::TextDelta(text.to_string()),
            StreamEvent::ToolCallComplete(ToolCall {
                id: ToolCallId(format!("call-{name}")),
                name: name.to_string(),
                arguments,
                source: ToolCallSource::Native,
            }),
            StreamEvent::Done { finish_reason: FinishReason::ToolCalls },
        ]
    }
}
