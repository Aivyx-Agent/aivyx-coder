//! A held strip: what it says about an action before the person signs it,
//! which keys it offers, and when they count.
//!
//! This is the last thing between the model and the machine. The rules:
//! the whole target is on the page; nothing invisible is; what doesn't fit
//! is counted; keys typed for something else don't answer; and anything
//! that goes wrong is a no.

use std::path::Path;
use std::time::{Duration, Instant};

use aivyx_core::notes_command;
use aivyx_line::{Action, Id, Kind, PageLine, State, Strip};
use aivyx_sandbox::{ActionKind, InjectionFinding, PermissionRequest, PermissionTarget, escape_invisible};

use crate::permission::ModalRequest;
use crate::strips::{amount, diff_page, display_path, first_line, kind_of};

/// How long the keyboard must be quiet before a held strip takes its
/// answer. Someone typing their next message while a reply runs keeps
/// typing when one arrives; without this, the `y` in "my" signs it.
const QUIET: Duration = Duration::from_millis(600);

pub(crate) struct Approval {
    pub modal: ModalRequest,
    pub strip: Id,
    /// Keys before this moment were typed for something else.
    quiet_until: Instant,
    /// Some of the page was on screen at the last frame.
    pub on_screen: bool,
    /// Every line has been on screen.
    pub seen: bool,
    /// The page is longer than the room it has.
    pub clipped: bool,
    /// The note being written after `d`; it goes to the model with the no.
    pub note: Option<String>,
}

impl Approval {
    pub fn new(modal: ModalRequest, strip: Id, now: Instant) -> Self {
        Self { modal, strip, quiet_until: now + QUIET, on_screen: false, seen: false, clipped: false, note: None }
    }

    pub fn request(&self) -> &PermissionRequest {
        &self.modal.request
    }

    /// True when a key pressed `now` may answer. A key that comes too soon
    /// is refused and restarts the wait, so a run of typing never answers;
    /// a deliberate press after a short pause does.
    pub fn keys_ready(&mut self, now: Instant) -> bool {
        if now < self.quiet_until {
            self.quiet_until = now + QUIET;
            return false;
        }
        true
    }

    /// The other side of the gate's race (an answer in the editor) already
    /// decided this.
    pub fn is_stale(&self) -> bool {
        self.modal.reply_tx.is_closed()
    }

    pub fn may_always_allow(&self) -> bool {
        self.seen && offer_always_allow(self.request())
    }

    /// The keys to show now.
    pub fn actions(&self) -> Vec<Action> {
        if self.note.is_some() {
            return keys(&[("Enter", "send back with this note"), ("Esc", "go back")]);
        }
        actions(self.request(), self.seen, self.clipped)
    }
}

fn keys(list: &[(&str, &str)]) -> Vec<Action> {
    list.iter().map(|(k, l)| Action { key: (*k).into(), label: (*l).into() }).collect()
}

fn actions(request: &PermissionRequest, seen: bool, clipped: bool) -> Vec<Action> {
    let mut list = match request.tool_name.as_str() {
        "commit" => vec![("y", "commit"), ("e", "edit the message"), ("n", "cancel (default)")],
        "undo" => vec![("y", "undo"), ("n", "cancel (default)")],
        "redo" => vec![("y", "redo"), ("n", "cancel (default)")],
        notes_command::REVIEW_TOOL => vec![
            ("y", "approve"),
            ("r", "reject"),
            ("e", "edit the value"),
            ("n", "leave it queued (default)"),
        ],
        notes_command::CONFLICT_TOOL => vec![("y", "approve anyway"), ("n", "leave it queued (default)")],
        _ => vec![("y", "sign"), ("n", "send back (default)")],
    };
    if takes_a_note(request) {
        list.push(("d", "send back with a note"));
    }
    if clipped {
        list.push(("a", "show the end"));
    }
    if seen && offer_always_allow(request) {
        list.push(("A", "sign, and all session"));
    }
    keys(&list)
}

/// Whether "always allow" is offered: not for a target that runs code later
/// (a shell startup file, an autostart entry, a systemd user unit), so one
/// approval can't bless every future edit to a file that runs code outside
/// the sandbox (audit finding M1, 2026-10-02), and not for the one-off
/// confirmations of the person's own commands.
pub(crate) fn offer_always_allow(request: &PermissionRequest) -> bool {
    !is_field_note_review(request)
        && !aivyx_sandbox::is_one_off_command(request)
        && aivyx_sandbox::runs_code_later_for_request(request).is_none()
}

/// Approvals the model asked for take a note with a no; the /commit, /undo
/// and /redo confirmations are the person's own and don't.
pub(crate) fn takes_a_note(request: &PermissionRequest) -> bool {
    !matches!(request.tool_name.as_str(), "commit" | "undo" | "redo") && !is_field_note_review(request)
}

/// The `/notes` review and conflict confirmations: the operator's own
/// decisions, never cached, never a note to the model.
fn is_field_note_review(request: &PermissionRequest) -> bool {
    request.tool_name == notes_command::REVIEW_TOOL || request.tool_name == notes_command::CONFLICT_TOOL
}

/// What `e` on a `/commit` puts in the input box: the draft as a
/// `/commit -m "…"` command, with its double quotes escaped the way
/// `/commit -m` unescapes them.
pub(crate) fn commit_edit_input(draft: &str) -> String {
    format!("/commit -m \"{}\"", draft.replace('"', "\\\""))
}

/// Why to look twice, each as one line above the keys.
fn warnings(request: &PermissionRequest, project: Option<&Path>, flagged: Option<&InjectionFinding>) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(reason) = aivyx_sandbox::runs_code_later_for_request(request) {
        out.push(format!("runs later: this file {reason}, outside the sandbox"));
    }
    if let Some(note) = project.and_then(|p| aivyx_sandbox::outside_project_for_request(request, p)) {
        out.push(note.to_string());
    }
    if matches!(request.action, ActionKind::Network) || matches!(request.tool_name.as_str(), "git_push" | "git_pr") {
        out.push("leaves this machine".into());
    }
    if takes_a_note(request)
        && let Some(f) = flagged
    {
        out.push(format!("follows untrusted text: {} looked like a prompt injection", escape_invisible(&f.source)));
    }
    out
}

fn title(request: &PermissionRequest) -> String {
    let text = match &request.target {
        PermissionTarget::Path(path) => display_path(path),
        PermissionTarget::Command { program, args } => match (program.as_str(), args.as_slice()) {
            // The script itself; the page shows how it is run.
            ("sh", [flag, script]) if flag == "-c" => first_line(script),
            _ => aivyx_sandbox::display_command(program, args),
        },
        PermissionTarget::Other(what) => first_line(what),
        PermissionTarget::Move { from, to } => format!("{} -> {}", display_path(from), display_path(to)),
    };
    escape_invisible(&text)
}

/// Everything the person signs. Lines are split here: a newline inside one
/// would otherwise be drawn as part of it, and could hide what follows.
fn page(request: &PermissionRequest) -> Vec<PageLine> {
    let code = |text: String| text.lines().map(|l| PageLine::Code(l.to_string())).collect::<Vec<_>>();
    // A script is shown as written, not quoted into one word: what runs it
    // is said here instead.
    let script = match &request.target {
        PermissionTarget::Command { program, args } if program == "sh" => match args.as_slice() {
            [flag, script] if flag == "-c" => Some(script),
            _ => None,
        },
        _ => None,
    };
    let mut out = vec![PageLine::Text(format!(
        "{}, {}{}",
        escape_invisible(&request.tool_name),
        format!("{:?}", request.action).to_lowercase(),
        if script.is_some() { ", with sh -c:" } else { "" }
    ))];
    out.extend(code(match &request.target {
        PermissionTarget::Path(path) => escape_invisible(&display_path(path)),
        PermissionTarget::Command { program, args } => match script {
            Some(script) => escape_invisible(script),
            None => aivyx_sandbox::display_command(program, args),
        },
        PermissionTarget::Other(what) => escape_invisible(what),
        PermissionTarget::Move { from, to } => {
            escape_invisible(&format!("{} -> {}", from.display(), to.display()))
        }
    }));
    let rest = match request.preview.as_deref() {
        // A playbook's plan is not a diff: shown as written.
        Some(plan) if !plan.is_empty() && request.tool_name == "playbook_run" => code(escape_invisible(plan)),
        Some(preview) if !preview.is_empty() => {
            let named = match &request.target {
                PermissionTarget::Path(path) => Some(display_path(path)),
                _ => None,
            };
            diff_page(&escape_invisible(preview), named.as_deref())
        }
        // An empty object (a command, already shown in full) says nothing.
        _ if request.arguments_preview != serde_json::json!({}) => {
            code(escape_invisible(&format!("arguments: {}", request.arguments_preview)))
        }
        _ => Vec::new(),
    };
    if !rest.is_empty() {
        out.push(PageLine::Text(String::new()));
        out.extend(rest);
    }
    out
}

/// The strip for a request that isn't about a call already on the line.
pub(crate) fn strip(request: &PermissionRequest) -> Strip {
    let kind = kind_of(&request.tool_name).unwrap_or(match request.tool_name.as_str() {
        notes_command::REVIEW_TOOL | notes_command::CONFLICT_TOOL => Kind::Remember,
        _ => Kind::Run,
    });
    Strip::new(0, State::Held, kind, title(request))
}

/// Puts what is asked on `strip`.
pub(crate) fn describe(
    strip: &mut Strip,
    request: &PermissionRequest,
    project: Option<&Path>,
    flagged: Option<&InjectionFinding>,
) {
    strip.title = title(request);
    strip.page = page(request);
    strip.amount = amount(&strip.page);
    strip.status.clear();
    strip.warnings = warnings(request, project, flagged);
    strip.actions = actions(request, false, false);
    // The reason stands beside the first change, or the target.
    let line = strip
        .page
        .iter()
        .position(|l| matches!(l, PageLine::Added(..) | PageLine::Removed(..)))
        .unwrap_or(1);
    strip.notes.iter_mut().for_each(|n| n.line = line);
}
