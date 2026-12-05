//! `/notes`: the operator reviews the agent's field-note proposals for this
//! project's granted targets, one at a time, in the same approval modal tool
//! calls use (`y` approve, `r` reject, `e` edit the value, `n` leave it
//! queued). `/notes approve N [value]` and `/notes reject N` act on one.
//! Never a model turn: the operator's answers go straight to the store.

use std::sync::Arc;

use aivyx_fieldnotes::{Notebook, NotesStore, Op, OpResult, Proposal, Refusal, Visibility, now_secs};
use aivyx_sandbox::{ActionKind, PermissionRequest, PermissionTarget, UserResponse};

use crate::agent::{Agent, AgentEvent};

/// The modal for one proposal. Frontends give it its own keys.
pub const REVIEW_TOOL: &str = "field_note";
/// The "it changed since it was proposed; approve anyway?" modal.
pub const CONFLICT_TOOL: &str = "field_note_conflict";
/// The answer a frontend sends for "reject" (`r`). A control character, so
/// no typed note can be mistaken for it.
pub const REJECT_NOTE: &str = "\u{1}field-note:reject";

const USAGE: &str = "Usage: /notes, /notes approve N [value], /notes reject N";
/// `/notes approve`/`reject` in a session with no operator to ask.
const OPERATOR_ONLY: &str = "Only the operator approves or rejects field notes, and this session \
     has no one to ask (an autonomous run, or no prompt). Use `/notes` in an interactive \
     session, or `aivyx-coder notes approve N` / `reject N` in a terminal.";
/// `/notes` in a run started with `AIVYX_CODER_NO_FIELD_NOTES` set.
const OFF_FOR_THIS_RUN: &str = "Field notes are not available in this run: \
     AIVYX_CODER_NO_FIELD_NOTES is set (aivyx-coder sets it on the commands it runs, and \
     programs that start coder as a worker set it). Run `aivyx-coder notes` yourself in a \
     terminal.";

/// What the session needs to review proposals: the store, the targets this
/// project is granted, and the secret store values are checked against.
#[derive(Clone)]
pub struct FieldNotesAccess {
    pub store: Arc<dyn NotesStore>,
    pub visible: Visibility,
    pub secrets: Option<Arc<dyn aivyx_secrets::SecretStore>>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum NotesCommand {
    Review,
    Approve { id: u64, value: Option<String> },
    Reject { id: u64 },
    Usage,
}

/// `Some` when `user_input` is a `/notes` command.
pub fn parse(user_input: &str) -> Option<NotesCommand> {
    let rest = crate::commands::parse_slash_command(user_input, "/notes")?;
    let rest = rest.trim();
    if rest.is_empty() {
        return Some(NotesCommand::Review);
    }
    let (verb, rest) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
    let (id, value) = rest.trim().split_once(char::is_whitespace).unwrap_or((rest.trim(), ""));
    let Ok(id) = id.parse::<u64>() else {
        return Some(NotesCommand::Usage);
    };
    let value = value.trim();
    Some(match verb {
        "approve" => NotesCommand::Approve {
            id,
            value: (!value.is_empty()).then(|| value.to_string()),
        },
        "reject" if value.is_empty() => NotesCommand::Reject { id },
        _ => NotesCommand::Usage,
    })
}

/// A refused approve or reject. A re-proposal for the same fact replaces
/// the pending one under a new id, so an id can vanish mid-review.
fn refused(r: Refusal) -> Outcome {
    match r {
        Refusal::UnknownProposal(id) => Outcome::Gone(id),
        r => Outcome::Failed(r.to_string()),
    }
}

/// Why there is no proposal `id` to act on.
fn gone(id: u64) -> String {
    format!(
        "No proposal #{id} here: it doesn't exist, was replaced by a newer proposal for the \
         same fact, or was already reviewed. Run /notes to see the queue."
    )
}

/// Control characters shown as spaces.
fn plain(s: &str) -> String {
    s.chars().map(|c| if c.is_control() { ' ' } else { c }).collect()
}

/// Proposals for targets this session may see, oldest first.
pub fn visible_queue<'a>(nb: &'a Notebook, visible: &Visibility) -> Vec<&'a Proposal> {
    nb.queue.iter().filter(|p| visible.allows(&p.target)).collect()
}

/// The text of one proposal's review modal.
pub fn review_text(p: &Proposal, target_exists: bool) -> String {
    let mut out = format!("{}.{} = {}\n", p.target, p.key, plain(&p.value));
    match &p.citation {
        Some(c) => out.push_str(&format!("cited: seen in {} output\n", plain(&c.tool))),
        None => out.push_str("uncited: not seen in a recent tool output\n"),
    }
    for flag in &p.flags {
        out.push_str(&format!("FLAG (looks like a prompt injection): {}\n", plain(flag)));
    }
    if !p.reason.is_empty() {
        out.push_str(&format!("reason: {}\n", plain(&p.reason)));
    }
    match &p.base {
        Some(b) => out.push_str(&format!("current value: {}\n", plain(b))),
        None if target_exists => out.push_str("new fact\n"),
        None => out.push_str("new fact on a new target\n"),
    }
    out
}

fn review_request(p: &Proposal, target_exists: bool) -> PermissionRequest {
    PermissionRequest {
        tool_name: REVIEW_TOOL.to_string(),
        action: ActionKind::Internal,
        target: PermissionTarget::Other(format!("field note #{}: {}.{}", p.id, p.target, p.key)),
        arguments_preview: serde_json::json!({ "id": p.id, "value": p.value }),
        preview: Some(review_text(p, target_exists)),
        diff: None,
    }
}

fn conflict_request(id: u64, proposed: &str, current: Option<&str>) -> PermissionRequest {
    let preview = match current {
        Some(c) => format!(
            "This fact changed since #{id} was proposed.\nproposed: {}\ncurrent:  {}\n",
            plain(proposed),
            plain(c)
        ),
        None => format!(
            "This fact was removed since #{id} was proposed.\nproposed: {}\n",
            plain(proposed)
        ),
    };
    PermissionRequest {
        tool_name: CONFLICT_TOOL.to_string(),
        action: ActionKind::Internal,
        target: PermissionTarget::Other(format!("field note #{id}")),
        arguments_preview: serde_json::json!({ "id": id }),
        preview: Some(preview),
        diff: None,
    }
}

/// How one review ended.
#[derive(Debug, PartialEq, Eq)]
enum Outcome {
    Approved,
    Rejected,
    Left,
    /// The operator chose to edit the value: the review stops (the frontend
    /// put `/notes approve N <value>` in the input box).
    Editing,
    /// No such proposal (any more): never existed, replaced, or reviewed.
    Gone(u64),
    Failed(String),
}

impl Agent {
    async fn notes_scrubber(&self, access: &FieldNotesAccess) -> Result<aivyx_secrets::Scrubber, String> {
        match &access.secrets {
            None => Ok(aivyx_secrets::Scrubber::default()),
            Some(s) => aivyx_fieldnotes::scrubber_from(s.as_ref())
                .await
                .map_err(|_| "the secret store could not be read to check the value".to_string()),
        }
    }

    /// Approve `id`; a conflict asks "approve anyway?" in the modal.
    async fn approve_note(&self, access: &FieldNotesAccess, id: u64, value: Option<String>) -> Outcome {
        let scrubber = match self.notes_scrubber(access).await {
            Ok(s) => s,
            Err(e) => return Outcome::Failed(e),
        };
        let op = |force| Op::Approve { id, value: value.clone(), force };
        match access.store.apply(op(false), &scrubber, now_secs()).await {
            Err(_) => Outcome::Failed("the field notes file could not be read or written".into()),
            Ok(Ok(_)) => Outcome::Approved,
            Ok(Err(Refusal::Conflict { current })) => {
                let proposed = match access.store.load().await {
                    Ok(nb) => nb
                        .queue
                        .iter()
                        .find(|p| p.id == id)
                        .map(|p| value.clone().unwrap_or_else(|| p.value.clone()))
                        .unwrap_or_default(),
                    Err(_) => value.clone().unwrap_or_default(),
                };
                let Some(prompter) = self.command_prompter() else {
                    return Outcome::Failed(format!(
                        "#{id} changed since it was proposed; approve it with `aivyx-coder notes approve {id} --force`"
                    ));
                };
                let request = conflict_request(id, &proposed, current.as_deref());
                if !matches!(prompter.prompt(&request).await, UserResponse::Allow | UserResponse::AllowAlways) {
                    return Outcome::Left;
                }
                match access.store.apply(op(true), &scrubber, now_secs()).await {
                    Ok(Ok(_)) => Outcome::Approved,
                    Ok(Err(r)) => refused(r),
                    Err(_) => Outcome::Failed("the field notes file could not be read or written".into()),
                }
            }
            Ok(Err(r)) => refused(r),
        }
    }

    async fn reject_note(&self, access: &FieldNotesAccess, id: u64) -> Outcome {
        let none = aivyx_secrets::Scrubber::default();
        match access.store.apply(Op::Reject { id }, &none, now_secs()).await {
            Ok(Ok(OpResult::Rejected { .. })) | Ok(Ok(_)) => Outcome::Rejected,
            Ok(Err(r)) => refused(r),
            Err(_) => Outcome::Failed("the field notes file could not be read or written".into()),
        }
    }

    /// Whether `id` is a proposal for a target this session may see.
    async fn note_is_visible(&self, access: &FieldNotesAccess, id: u64) -> bool {
        access.store.load().await.is_ok_and(|nb| {
            nb.queue.iter().any(|p| p.id == id && access.visible.allows(&p.target))
        })
    }

    pub(crate) async fn run_notes_command(&self, command: NotesCommand) {
        if self.field_notes_off() {
            self.info(OFF_FOR_THIS_RUN);
            return;
        }
        let Some(access) = self.field_notes().cloned() else {
            self.info(
                "No field-note targets are granted to this project. Grant some in \
                 [[field_notes.projects]] (see `aivyx-coder notes --help`).",
            );
            return;
        };
        // Only the operator approves or rejects. An autonomous run's goal
        // (or a spawned worker's model-written brief) can be `/notes approve
        // N`, and a session with no command prompter has no one to ask.
        let unattended = self.autonomous_active() || self.command_prompter().is_none();
        match command {
            NotesCommand::Usage => self.info(USAGE),
            NotesCommand::Approve { .. } | NotesCommand::Reject { .. } if unattended => {
                self.info(OPERATOR_ONLY)
            }
            NotesCommand::Review if unattended => self.review_notes(&access, None).await,
            NotesCommand::Review => {
                self.review_notes(&access, self.command_prompter().cloned()).await
            }
            NotesCommand::Approve { id, value } => {
                if !self.note_is_visible(&access, id).await {
                    self.info(gone(id));
                } else {
                    self.report_one(id, self.approve_note(&access, id, value).await);
                }
            }
            NotesCommand::Reject { id } => {
                if !self.note_is_visible(&access, id).await {
                    self.info(gone(id));
                } else {
                    self.report_one(id, self.reject_note(&access, id).await);
                }
            }
        }
        self.emit_field_note_count().await;
    }

    fn report_one(&self, id: u64, outcome: Outcome) {
        match outcome {
            Outcome::Approved => self.info(format!("Approved #{id}.")),
            Outcome::Rejected => self.info(format!("Rejected #{id}.")),
            Outcome::Left | Outcome::Editing => self.info(format!("#{id} is still in the queue.")),
            Outcome::Gone(gone_id) => self.info(gone(gone_id)),
            Outcome::Failed(e) => self.info(format!("#{id}: {e}")),
        }
    }

    /// Reviews the queue in the modal, or only lists it with no `prompter`.
    async fn review_notes(
        &self,
        access: &FieldNotesAccess,
        prompter: Option<Arc<dyn aivyx_sandbox::PermissionPrompter>>,
    ) {
        let nb = match access.store.load().await {
            Ok(nb) => nb,
            Err(_) => {
                self.info("The field notes file could not be read.");
                return;
            }
        };
        let queue: Vec<Proposal> = visible_queue(&nb, &access.visible).into_iter().cloned().collect();
        if queue.is_empty() {
            self.info("No field-note proposals waiting for this project's targets.");
            return;
        }
        let Some(prompter) = prompter else {
            // No way to ask here: list them, and say how to act.
            let mut text = String::new();
            for p in &queue {
                text.push_str(&format!("#{} {}", p.id, review_text(p, nb.targets.contains_key(&p.target))));
            }
            text.push_str("Approve or reject with `aivyx-coder notes approve N` / `reject N`.");
            self.info(text);
            return;
        };
        let (mut approved, mut rejected, mut left) = (0, 0, 0);
        for p in &queue {
            let request = review_request(p, nb.targets.contains_key(&p.target));
            let outcome = match prompter.prompt(&request).await {
                UserResponse::Allow | UserResponse::AllowAlways => {
                    self.approve_note(access, p.id, None).await
                }
                UserResponse::Deny(Some(note)) if note == REJECT_NOTE => {
                    self.reject_note(access, p.id).await
                }
                UserResponse::Deny(Some(note)) if note == EDIT_NOTE => Outcome::Editing,
                UserResponse::Deny(_) => Outcome::Left,
            };
            match outcome {
                Outcome::Approved => approved += 1,
                Outcome::Rejected => rejected += 1,
                Outcome::Left => left += 1,
                Outcome::Editing => {
                    left += queue.len() - (approved + rejected + left);
                    break;
                }
                Outcome::Gone(id) => {
                    left += 1;
                    self.info(gone(id));
                }
                Outcome::Failed(e) => {
                    left += 1;
                    self.info(format!("#{}: {e}", p.id));
                }
            }
        }
        self.info(format!(
            "Field notes: {approved} approved, {rejected} rejected, {left} left in the queue."
        ));
    }

    /// The proposals for this project's targets still waiting, for the
    /// end-of-run report. Empty when field notes aren't wired or the file
    /// can't be read.
    pub async fn pending_field_notes(&self) -> Vec<crate::run_facts::PendingNote> {
        let Some(access) = self.field_notes() else {
            return Vec::new();
        };
        let Ok(nb) = access.store.load().await else {
            return Vec::new();
        };
        visible_queue(&nb, &access.visible)
            .into_iter()
            .map(|p| crate::run_facts::PendingNote {
                id: p.id,
                target: p.target.clone(),
                key: p.key.clone(),
                cited: p.citation.is_some(),
            })
            .collect()
    }

    /// Tells the frontend how many proposals wait for this project's
    /// targets (the status-line badge). Silent when field notes aren't
    /// wired or the file can't be read.
    pub(crate) async fn emit_field_note_count(&self) {
        let Some(access) = self.field_notes() else {
            return;
        };
        if let Ok(nb) = access.store.load().await {
            self.emit(AgentEvent::FieldNoteProposals(visible_queue(&nb, &access.visible).len()));
        }
    }
}

/// The answer a frontend sends for "edit the value" (`e`): the review stops
/// and the frontend puts `/notes approve N <value>` in the input box.
pub const EDIT_NOTE: &str = "\u{1}field-note:edit";

/// What `e` puts in the input box for proposal `id` with `value`.
pub fn edit_input(id: u64, value: &str) -> String {
    format!("/notes approve {id} {value}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_the_commands() {
        assert_eq!(parse("/notes"), Some(NotesCommand::Review));
        assert_eq!(parse("  /notes  "), Some(NotesCommand::Review));
        assert_eq!(parse("/notes approve 3"), Some(NotesCommand::Approve { id: 3, value: None }));
        assert_eq!(
            parse("/notes approve 3 192.0.2.10 port 22"),
            Some(NotesCommand::Approve { id: 3, value: Some("192.0.2.10 port 22".into()) })
        );
        assert_eq!(parse("/notes reject 4"), Some(NotesCommand::Reject { id: 4 }));
        assert_eq!(parse("/notes reject 4 extra"), Some(NotesCommand::Usage));
        assert_eq!(parse("/notes approve x"), Some(NotesCommand::Usage));
        assert_eq!(parse("/notes frob 1"), Some(NotesCommand::Usage));
        assert_eq!(parse("/notesx"), None);
        assert_eq!(parse("tell me about /notes"), None);
    }

    #[test]
    fn the_answers_are_not_typeable_notes() {
        assert!(REJECT_NOTE.starts_with('\u{1}') && EDIT_NOTE.starts_with('\u{1}'));
        assert_ne!(REJECT_NOTE, EDIT_NOTE);
    }

    #[test]
    fn edit_input_is_an_approve_command() {
        assert_eq!(edit_input(7, "10.0.0.1"), "/notes approve 7 10.0.0.1");
        assert_eq!(
            parse(&edit_input(7, "10.0.0.1")),
            Some(NotesCommand::Approve { id: 7, value: Some("10.0.0.1".into()) })
        );
    }
}
