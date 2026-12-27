use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use aivyx_core::notes_command;
use aivyx_core::{Agent, AgentEvent, SessionState, SpecialistSessionSummary, Task, TaskStatus};
use aivyx_line::State;
use aivyx_line::palette::{Depth, Theme};
use aivyx_line::tui::{InputBox, LineView, MIN_WIDTH, Styles};
use aivyx_sandbox::{InjectionFinding, InjectionTaint, PlanMode, UserResponse};
use aivyx_types::ToolOutput;
use crossterm::event::{Event as CtEvent, EventStream, KeyCode, KeyEventKind, KeyModifiers};
use futures::{Stream, StreamExt};
use ratatui::layout::{Alignment, Rect};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Paragraph, Wrap};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use tui_textarea::TextArea;

use crate::approval::{self, Approval, commit_edit_input, takes_a_note};
use crate::board::{Board, Part};
use crate::help::{HelpSetup, help_text, welcome};
use crate::input::{
    SlashInput, classify_slash, command_with_room, complete_slash, enter_is_part_of_paste,
};
use crate::permission::{ModalRequest, PermissionModalReceiver};
use crate::strips::{changes_page, files_a_call_changes};
use crate::terminal::TerminalGuard;

/// The most rows the input box grows to; past that it scrolls.
const INPUT_ROWS: u16 = 6;

/// U3: the exact marker sent when an interactive
/// (non-autonomous) streaming turn is cancelled mid-stream (Ctrl+C) -- a
/// partial assistant answer otherwise looks identical to a complete one.
/// Routed through `agent.notify()` (`AgentEvent::Error`, the one existing
/// background-task → screen bridge) and recognized by exact text in
/// `handle_agent_event`, which marks the strip "stopped" rather than failed.
const CANCELLED_TURN_MARKER: &str = "— stopped (Ctrl+C)";

/// B2 part 2's decision function: whether a just-completed turn should
/// show the "nothing was changed" plan-mode reminder, and what it says.
/// `had_model_activity` is `false` for a command-only turn that calls
/// `run_turn` but never touches the model (`/models`, an unconfigured
/// `/council`, etc.) -- those must not get the reminder, since nothing
/// about them is explained by plan mode being on. `cancelled` is `true`
/// when the user Ctrl+C'd this turn (fix round 1, Important): a cancelled
/// turn already gets U3's own `CANCELLED_TURN_MARKER` line, and showing
/// both made it look like two different things happened to the same
/// reply -- the plan-mode reminder is suppressed in that case.
fn plan_mode_turn_notice(
    plan_mode_active: bool,
    had_model_activity: bool,
    cancelled: bool,
) -> Option<&'static str> {
    if plan_mode_active && had_model_activity && !cancelled {
        Some("Plan mode — nothing was changed. Press Ctrl+P to approve the plan and start.")
    } else {
        None
    }
}

/// B2 part 3's auto-sent instruction when Ctrl+P approves a pending plan —
/// shown in the transcript as a normal user turn, exactly as if typed.
const PLAN_APPROVED_MESSAGE: &str = "The plan is approved. Carry it out now, task by task.";

/// B2 part 3's decision function: whether turning plan mode OFF should
/// also auto-send `PLAN_APPROVED_MESSAGE`, starting execution immediately
/// instead of leaving the user to type the same thing themselves. Fires
/// only on the specific transition this exists for: plan mode *was* on
/// (so this toggle just turned it off), there's a plan to carry out, and
/// no turn is currently running to interrupt. A plan is a pending task
/// list *or* a plan-mode reply since plan mode last changed: a small model
/// often gives its plan as text and asks "do you approve?", and the
/// reminder under it says Ctrl+P approves (audit 6, 2026-10-19). With
/// neither, just the toggle notice.
fn plan_approval_message(
    plan_mode_was_on: bool,
    has_plan: bool,
    turn_idle: bool,
) -> Option<&'static str> {
    if plan_mode_was_on && has_plan && turn_idle {
        Some(PLAN_APPROVED_MESSAGE)
    } else {
        None
    }
}

/// Interactive mode's counterpart to `injection_detected_notice`: no
/// iteration count (interactive mode has no bounded driver loop) and no
/// "stopped" framing, since interactive mode never halts on this — it
/// only tells the operator that flagged content entered context at some
/// point this session, having already been ingested and acted on. See
/// the `injection_taint.current()` peek in `run()`'s interactive branch
/// for why this is a passive notice rather than a gate.
fn interactive_injection_notice(finding: &InjectionFinding) -> String {
    format!(
        "note: content from {} was flagged as a likely prompt injection this session \
         (matched \"{}\"): \"{}\"",
        finding.source, finding.matched_pattern, finding.excerpt
    )
}
/// The colours this terminal can show.
fn terminal_depth() -> Depth {
    let var = |name| std::env::var(name).ok();
    Depth::detect(
        var("NO_COLOR").as_deref(),
        var("COLORTERM").as_deref(),
        var("TERM").as_deref(),
    )
}

/// One strip on the now line, printed before the screen opens and left in
/// the terminal afterwards.
fn startup_banner(depth: Depth) -> String {
    use aivyx_line::palette::{INK, NOW, SIGNAL, Token};
    use crossterm::style::{Color, Stylize};

    let text = format!(" aivyx-coder │ v{} │ local models only ", env!("CARGO_PKG_VERSION"));
    let width = text.chars().count();
    let colour = |t: Token| match depth {
        Depth::True => {
            let (r, g, b) = t.rgb(Theme::Dark);
            Some(Color::Rgb { r, g, b })
        }
        Depth::Indexed => Some(Color::AnsiValue(t.index(Theme::Dark))),
        _ => None,
    };
    match (colour(INK), colour(SIGNAL), colour(NOW)) {
        (Some(ink), Some(signal), Some(now)) => format!(
            "    {}\n{}\n",
            text.with(ink).on(signal),
            " ".repeat(width + 4).on(now)
        ),
        _ => format!("    {text}\n{}\n", "─".repeat(width + 4)),
    }
}

/// Owns the ratatui render loop. Takes an already-constructed `Agent` (the
/// caller built it with the `LlmBackend` + `ToolExecutor` it wants) and the
/// receiving half of the channel that `Agent` was constructed with; `run`
/// drives the agent on a background task and renders its events live.
/// `repl_resize` (Real PTY feature) tips this over clippy's default
/// argument-count threshold of 7 — each parameter is a distinct
/// frontend-level collaborator with no natural grouping.
#[allow(clippy::too_many_arguments)]
pub async fn run(
    mut agent: Agent,
    mut agent_events_rx: mpsc::UnboundedReceiver<AgentEvent>,
    cwd: PathBuf,
    mut permission_rx: PermissionModalReceiver,
    restored: Option<SessionState>,
    plan_mode: PlanMode,
    autonomous: Option<aivyx_core::autonomous::AutonomousRun>,
    repl_resize: std::sync::Arc<dyn aivyx_sandbox::ResizeTarget>,
    theme: Theme,
) -> anyhow::Result<()> {
    let (input_tx, mut input_rx) = mpsc::unbounded_channel::<String>();
    // One `()` per input the agent task has finished with, so the render
    // loop knows when to send the next queued message.
    let (input_done_tx, mut input_done_rx) = mpsc::unbounded_channel::<()>();
    let active_cancellation: Arc<Mutex<Option<CancellationToken>>> = Arc::new(Mutex::new(None));

    // Computed from `agent` before it moves into the background task below
    // — there is no other point after this where the render loop (which
    // owns `app`) still has access to it.
    let tests_line = aivyx_core::test_detect::status_line(agent.tests());
    let sessions_saved = agent.session_store().is_some();
    let configured_model = short_model_name(agent.model_id());
    let mut app = App::new(restored, plan_mode);
    let depth = terminal_depth();
    app.styles = Styles::new(theme, depth);
    app.injection = Some(agent.injection_taint());
    app.tests_line = tests_line;
    app.sessions_saved = sessions_saved;
    app.configured_model = configured_model;
    app.setup = HelpSetup {
        council: agent.has_council(),
        architect: agent.has_architect(),
        tests: agent.tests().is_some(),
        routing: agent.has_router(),
    };
    // Read before `autonomous` moves into the background task below --
    // there is no other point after this where it's still available.
    app.autonomous = autonomous.is_some();
    app.project = cwd.canonicalize().ok().or_else(|| Some(cwd.clone()));
    if let Some(auto) = autonomous.as_ref() {
        // The autonomous driver below calls `agent.run_turn` directly,
        // never `push_user_message` -- without this, the goal never
        // becomes a strip, and nothing says what the run is about.
        app.seed_autonomous_goal(auto.goal.clone());
    }
    if autonomous.is_some()
        && let Some(t) = agent.tests()
    {
        app.board.add(Part::Note(t.auto_line()));
    }

    let background_cancellation = Arc::clone(&active_cancellation);
    let mut agent_task = tokio::spawn(async move {
        if let Some(autonomous) = autonomous {
            // Autonomous mode drives itself; it never waits on input_rx.
            // Ctrl+C cancels the running turn through `background_cancellation`.
            let stop = CancellationToken::new();
            let end = aivyx_core::autonomous::drive(
                &mut agent,
                &autonomous,
                &cwd,
                &stop,
                &background_cancellation,
                &mut |_| {},
            )
            .await;
            for line in run_end_lines(end.outcome, end.notice) {
                agent.notify(line);
            }
        } else {
            while let Some(input) = input_rx.recv().await {
                if aivyx_core::commands::parse_slash_command(&input, "/clear").is_some() {
                    // AgentState tier: never touches run_turn, never calls
                    // the model. Order matters — clear_conversation's own
                    // ConversationCleared event must be emitted (and thus
                    // received by the render loop) before this info
                    // notice's Info event, or the confirmation message
                    // would be wiped by the clear that follows it. mpsc
                    // channels preserve send order, so calling these
                    // sequentially here is sufficient.
                    agent.clear_conversation();
                    agent.info("New conversation — the previous one is in /sessions.");
                    let _ = input_done_tx.send(());
                    continue;
                }
                let cancellation = CancellationToken::new();
                *background_cancellation.lock().unwrap() = Some(cancellation.clone());
                let _ = agent.run_turn(input, &cwd, cancellation.clone()).await;
                *background_cancellation.lock().unwrap() = None;

                // U3: Ctrl+C mid-stream must not leave a partial answer
                // looking like a complete one.
                if cancellation.is_cancelled() {
                    agent.notify(CANCELLED_TURN_MARKER);
                }

                // Peek — never take() — the shared taint flag after every
                // interactive turn too, not just autonomous mode's gate and
                // driver loop. `record_tool_result` scans and flags this
                // regardless of mode, so the cost is paid here either way;
                // until now nothing in interactive mode ever surfaced the
                // result. Interactive mode has no pause-and-resume flow to
                // clear the flag the way autonomous mode's `.take()` above
                // does, and the operator has already seen (and chosen to
                // continue past) every action this session took, so simply
                // naming the flagged source each turn — not blocking on it
                // — is the right interactive-mode behavior.
                if let Some(finding) = agent.injection_taint().current() {
                    agent.notify(interactive_injection_notice(&finding));
                }
                let _ = input_done_tx.send(());
            }
        }
    });

    print!("{}", startup_banner(depth));
    use std::io::Write as _;
    std::io::stdout().flush().ok();

    let mut guard = TerminalGuard::init()?;
    let mut crossterm_events = EventStream::new();
    // Once the agent task returns (an `--auto` run that stopped) both
    // channels are closed and `recv()` is ready forever with `None`; stop
    // polling them, or the loop redraws at 100% CPU until the user quits.
    let mut agent_events_open = true;
    let mut permissions_open = true;
    let mut agent_task_open = true;

    'session: loop {
        guard.terminal().draw(|frame| app.render(frame))?;

        let redraw_after = app.redraw_after();
        tokio::select! {
            events = pressed(&mut crossterm_events) => {
                let Some(events) = events else { break };
                for event in events {
                    let event = event?;

                    // A paste (with bracketed paste, one event) goes into the
                    // input box as text: never to an open prompt, and its line
                    // breaks don't send it.
                    if let CtEvent::Paste(text) = &event {
                        app.paste(text);
                        continue;
                    }

                    if let CtEvent::Key(key) = &event
                        && key.kind == KeyEventKind::Press
                    {
                        let now = Instant::now();
                        let previous_key = app.last_key_at.replace(now);
                        if app.approval.is_some() {
                            let ctrl_c =
                                key.code == KeyCode::Char('c') && key.modifiers == KeyModifiers::CONTROL;
                            if ctrl_c {
                                app.ctrl_c(&active_cancellation);
                            } else {
                                app.approval_key(key.code, key.modifiers, now);
                            }
                            continue;
                        }

                        match (key.code, key.modifiers) {
                            (KeyCode::Char('c'), KeyModifiers::CONTROL) => {
                                if app.ctrl_c(&active_cancellation) {
                                    break 'session;
                                }
                                continue;
                            }
                            (KeyCode::Enter, KeyModifiers::NONE) => {
                                if enter_is_part_of_paste(previous_key, now) {
                                    app.input.insert_newline();
                                    continue;
                                }
                                let text = app.take_input();
                                match classify_slash(&text) {
                                    SlashInput::Complete(name) => {
                                        // The hint below the box says what it does;
                                        // a second Enter runs it.
                                        app.set_input(&command_with_room(name));
                                        continue;
                                    }
                                    SlashInput::Unknown(word) => {
                                        app.set_input(&text);
                                        app.board.notice =
                                            Some(format!("{word} isn't a command. /help lists them."));
                                        continue;
                                    }
                                    SlashInput::Message | SlashInput::Command => {}
                                }
                                if text.is_empty() {
                                    app.board.unfold();
                                } else {
                                    if aivyx_core::commands::parse_slash_command(&text, "/quit").is_some() {
                                        break 'session;
                                    }
                                    if aivyx_core::commands::parse_slash_command(&text, "/help").is_some() {
                                        app.show_help();
                                    } else if (aivyx_core::commands::parse_slash_command(&text, "/test")
                                        .is_some()
                                        || aivyx_core::commands::parse_slash_command(&text, "/resume")
                                            .is_some())
                                        && active_cancellation.lock().unwrap().is_some()
                                    {
                                        app.board.notice = Some(
                                            "Wait for the reply to finish (or press Ctrl+C) first."
                                                .to_string(),
                                        );
                                    } else if app.refuse_input(&text) {
                                        // Nothing reads `input_tx`.
                                    } else if app.inputs_in_flight > 0 {
                                        // Sent when the reply in progress ends.
                                        app.queued.push_back(text);
                                        app.board.queue(&app.queued);
                                    } else {
                                        app.push_user_message(text.clone());
                                        app.inputs_in_flight += 1;
                                        let _ = input_tx.send(text);
                                    }
                                }
                                continue;
                            }
                            (KeyCode::Char('p'), KeyModifiers::CONTROL) => {
                                if let Some(message) = app.toggle_plan_mode_and_maybe_approve() {
                                    app.inputs_in_flight += 1;
                                    let _ = input_tx.send(message);
                                }
                                continue;
                            }
                            (KeyCode::Char('t'), KeyModifiers::CONTROL) => {
                                app.board.toggle_reasoning();
                                continue;
                            }
                            (KeyCode::Tab, KeyModifiers::NONE) => {
                                let text = app.input.lines().join("\n");
                                if let Some(completed) = complete_slash(&text) {
                                    app.set_input(&completed);
                                }
                                continue;
                            }
                            // Reading along the line. ↑/↓ do it while the
                            // message is one line (in a longer one they move the
                            // cursor); terminals that turn the mouse wheel into
                            // ↑/↓ read with it too.
                            (KeyCode::PageUp, _) => {
                                app.board.scroll_page(false);
                                continue;
                            }
                            (KeyCode::PageDown, _) => {
                                app.board.scroll_page(true);
                                continue;
                            }
                            (KeyCode::Up | KeyCode::Down, KeyModifiers::CONTROL) => {
                                app.board.go(key.code == KeyCode::Down);
                                continue;
                            }
                            (KeyCode::Up | KeyCode::Down, KeyModifiers::NONE)
                                if app.input.lines().len() == 1 =>
                            {
                                app.board.arrow(key.code == KeyCode::Down);
                                continue;
                            }
                            (KeyCode::Esc, KeyModifiers::NONE) | (KeyCode::End, KeyModifiers::CONTROL)
                                if app.board.close() =>
                            {
                                continue;
                            }
                            (KeyCode::Esc, KeyModifiers::NONE) if app.take_back_queued() => {
                                continue;
                            }
                            _ => {}
                        }
                    }

                    if let CtEvent::Resize(cols, rows) = &event {
                        repl_resize.resize(*cols, *rows);
                    }

                    app.input.input(event);
                }
            }
            maybe_agent_event = agent_events_rx.recv(), if agent_events_open => {
                match maybe_agent_event {
                    Some(event) => {
                        app.handle_agent_event(event);
                        agent_events_open = drain_agent_events(&mut app, &mut agent_events_rx);
                    }
                    None => {
                        agent_events_open = false;
                        app.mark_autonomous_finished();
                    }
                }
            }
            // It returns when an `--auto` run ends, which the closed event
            // channel says; otherwise only by crashing.
            ended = &mut agent_task, if agent_task_open => {
                agent_task_open = false;
                if let Err(err) = ended {
                    if agent_events_open {
                        agent_events_open = drain_agent_events(&mut app, &mut agent_events_rx);
                    }
                    *active_cancellation.lock().unwrap() = None;
                    app.agent_crashed(&crash_text(err));
                }
            }
            Some(()) = input_done_rx.recv() => {
                let (open, next) = finish_input(&mut app, &mut agent_events_rx, agent_events_open);
                agent_events_open = open;
                if let Some(next) = next {
                    let _ = input_tx.send(next);
                }
            }
            maybe_modal = permission_rx.recv(), if permissions_open => {
                match maybe_modal {
                    Some(modal) => {
                        // The call it asks about was announced before the
                        // gate was asked, on the other channel: put that
                        // strip on the line first, so it is the one held.
                        if agent_events_open {
                            agent_events_open = drain_agent_events(&mut app, &mut agent_events_rx);
                        }
                        app.open_permission(modal);
                    }
                    None => permissions_open = false,
                }
            }
            _ = async {
                match app.approval.as_mut() {
                    Some(approval) => approval.modal.reply_tx.closed().await,
                    None => std::future::pending().await,
                }
            } => {
                // The other side of the gate's race (an editor-approval
                // response) already answered this decision — the strip
                // must not wait for a keypress to move on. Do NOT send a
                // reply here: the decision was already made.
                app.drop_stale_approval();
            }
            // Times on the line move on even when nothing happens.
            _ = tokio::time::sleep(redraw_after) => {}
        }
    }

    // Back on the normal screen, which the alternate one hid: what the
    // session left behind.
    drop(guard);
    for panic in crate::terminal::take_background_panics() {
        eprintln!("{panic}");
    }
    if let Some(summary) = app.exit_summary() {
        println!("{summary}");
    }
    Ok(())
}

/// Every key already pressed, so they go into one frame: drawing after each
/// would let them pile up behind a slow frame and look pasted. Polls with the
/// task's own waker to the end, because the stream wakes only the last one
/// that found it empty.
async fn pressed<S: Stream + Unpin>(keys: &mut S) -> Option<Vec<S::Item>> {
    use std::task::Poll;
    let mut got = Vec::new();
    std::future::poll_fn(|cx| {
        loop {
            match keys.poll_next_unpin(cx) {
                Poll::Ready(Some(event)) => got.push(event),
                Poll::Pending if got.is_empty() => return Poll::Pending,
                Poll::Ready(None) if got.is_empty() => return Poll::Ready(None),
                _ => return Poll::Ready(Some(std::mem::take(&mut got))),
            }
        }
    })
    .await
}

/// What the screen is told when an autonomous run ends.
fn run_end_lines(outcome: aivyx_core::autonomous::Outcome, notice: String) -> Vec<String> {
    match outcome {
        // Without the marker the notice would read as a failure.
        aivyx_core::autonomous::Outcome::Cancelled => vec![CANCELLED_TURN_MARKER.into(), notice],
        _ => vec![notice],
    }
}

/// What the agent's task said when it panicked.
fn crash_text(err: tokio::task::JoinError) -> String {
    let text = err.to_string();
    let Ok(payload) = err.try_into_panic() else { return text };
    let said = payload.downcast_ref::<String>().cloned();
    said.or_else(|| payload.downcast_ref::<&str>().map(|s| s.to_string())).unwrap_or(text)
}

/// Handles every agent event already queued, so the next frame shows them
/// all. Drawing once per event (one per streamed token) let a long `--auto`
/// run fall minutes behind a fast model, since a frame's cost grows with
/// the transcript, and the run's end showed only once the queue had been
/// drawn through. Returns `false` once the channel has closed.
fn drain_agent_events(app: &mut App, rx: &mut mpsc::UnboundedReceiver<AgentEvent>) -> bool {
    loop {
        match rx.try_recv() {
            Ok(event) => app.handle_agent_event(event),
            Err(mpsc::error::TryRecvError::Empty) => return true,
            Err(mpsc::error::TryRecvError::Disconnected) => {
                app.mark_autonomous_finished();
                return false;
            }
        }
    }
}

/// The agent is done with an input: the next queued message, now on the
/// line, to send. Also whether the event channel is still open. What the
/// agent said about that input came on the event channel, and goes on its
/// strip first: the next message's must not get the last one's ending.
fn finish_input(
    app: &mut App,
    rx: &mut mpsc::UnboundedReceiver<AgentEvent>,
    open: bool,
) -> (bool, Option<String>) {
    let open = open && drain_agent_events(app, rx);
    app.inputs_in_flight = app.inputs_in_flight.saturating_sub(1);
    if app.inputs_in_flight > 0 {
        return (open, None);
    }
    // A turn that failed ends without `TurnComplete`.
    app.end_of_reply();
    let next = app.queued.pop_front();
    if let Some(next) = &next {
        app.board.queue(&app.queued);
        app.push_user_message(next.clone());
        app.inputs_in_flight += 1;
    }
    (open, next)
}

pub(crate) struct App {
    pub(crate) board: Board,
    input: TextArea<'static>,
    styles: Styles,
    streaming_active: bool,
    /// The held strip the keys answer, while there is one.
    approval: Option<Approval>,
    /// Whether content that looked like a prompt injection came in; an
    /// approval says so.
    injection: Option<InjectionTaint>,
    /// When the last key was pressed: an Enter right behind another key is
    /// part of a paste (from a terminal without bracketed paste), not a
    /// send.
    last_key_at: Option<Instant>,
    /// Whether conversations are saved (a state directory exists), so the
    /// exit summary can offer `--resume`.
    sessions_saved: bool,
    /// A message was sent this session.
    sent_any: bool,
    /// File-changing tool calls not yet answered: the files each touches.
    file_calls: std::collections::HashMap<aivyx_types::ToolCallId, Vec<String>>,
    /// Files the model's own file tools changed this session.
    changed_files: std::collections::BTreeSet<String>,
    /// Inputs sent to the agent task that it hasn't finished with yet.
    inputs_in_flight: usize,
    /// Messages written while a reply was running, oldest first; each is
    /// sent when the input before it is done.
    queued: std::collections::VecDeque<String>,
    /// Latest `(used, limit)` context-token counts from the backend, shown
    /// in the row above the input box. `None` until the first response reports usage.
    context_usage: Option<(u32, u32)>,
    /// Field-note proposals waiting for this project's targets (badge).
    field_note_proposals: usize,
    /// The agent's task list; its strips are the board's.
    tasks: Vec<Task>,
    /// Specialist sessions that are open, named in the row above the input
    /// box. Empty until the first `spawn_specialist` call.
    open_specialist_sessions: Vec<SpecialistSessionSummary>,
    /// Shared with the gate (enforcement) and the agent (tool filtering +
    /// system-prompt note); the TUI owns the only toggle.
    plan_mode: PlanMode,
    /// Set by `push_user_message` (a new turn is starting) to `false`, then
    /// to `true` the first time this turn produces any real model output
    /// or action (`TextDelta`/`ReasoningDelta`/`ToolCallDetected`/
    /// `ToolResult`/`CouncilNote`/`ArchitectNote`/`SubAgentActivity`).
    /// Read at `TurnComplete` (B2 part 2) to tell a real model turn from a
    /// command-only one (`/models`, an unconfigured `/council`, etc.,
    /// which call `run_turn` but never touch the model) -- the plan-mode
    /// "nothing was changed" notice must only follow the former.
    turn_had_model_activity: bool,
    /// The model answered a turn in plan mode since plan mode last changed
    /// — what Ctrl+P approves when there's no task list.
    plan_presented: bool,
    /// Set `true` the moment Ctrl+C cancels an in-flight turn (the render
    /// loop's key handler, synchronously -- well before the background
    /// task's `run_turn` call returns and its events reach here), reset to
    /// `false` by `push_user_message` at the start of the next turn (fix
    /// round 1, Important). The background task only learns of the
    /// cancellation *after* `run_turn` returns and reports it via
    /// `agent.notify(CANCELLED_TURN_MARKER)` -- which arrives strictly
    /// after that turn's own `TurnComplete` (cancellation still runs the
    /// turn loop to a normal `TurnComplete`, it just stops early) -- so
    /// `TurnComplete`'s own handler can't yet see "this turn was
    /// cancelled" from the event stream alone; this flag is read there
    /// instead to suppress `plan_mode_turn_notice` for a cancelled turn.
    cancel_requested: bool,
    /// Whether the message that started the current turn was `/test` --
    /// set by `push_user_message`, read when a cancelled turn's generic
    /// `CANCELLED_TURN_MARKER` arrives (see that `AgentEvent::Error` arm in
    /// `handle_agent_event`). A cancelled `/test` already gets its own
    /// specific "Tests cancelled" line (`AgentEvent::TestFinished`'s
    /// `Outcome::Cancelled` summary, `aivyx-core`'s `test_command.rs`) --
    /// without this flag, the generic marker rendered too, so a cancelled
    /// `/test` showed both lines for what the user experienced as one
    /// cancellation.
    turn_is_test_command: bool,
    /// The model the router last moved this conversation to, shown in the
    /// row above the input box. `None` until routing reports a choice (always `None`
    /// with routing off).
    routed_model: Option<String>,
    /// The configured model's short name, shown in the row above the input box until
    /// routing names the model a turn really used.
    configured_model: String,
    /// `aivyx_core::test_detect::status_line(agent.tests())`, computed once
    /// in `run()` before `agent` moves into the background task — shown in
    /// the welcome hint and appended to `/help`. Defaults to an empty
    /// string here; `run()` always overwrites it before the first render.
    tests_line: String,
    /// Which optional commands are set up, for `/help`'s notes.
    setup: HelpSetup,
    /// Whether this run was started with `--auto` — `run()` sets this from
    /// `autonomous.is_some()` before that `Option` moves into the
    /// background task, since nothing after that point can still ask it.
    /// Changes what the now line says: there is no input box to type
    /// into and no per-call approval, so it must stop describing a
    /// human-driven session. (The welcome hint never shows in such a run --
    /// see `seed_autonomous_goal`.)
    autonomous: bool,
    /// An `--auto` run's agent task has returned (goal achieved, budget
    /// exhausted, cancelled, injection): its channels are closed, so the
    /// status line must stop claiming it is running and typed text has
    /// nowhere to go. Set by `mark_autonomous_finished`.
    autonomous_finished: bool,
    /// The agent's task is gone: nothing will answer any more.
    crashed: bool,
    /// The project folder, for the "outside the project" note on approvals.
    project: Option<std::path::PathBuf>,
}

impl App {
    pub(crate) fn new(restored: Option<SessionState>, plan_mode: PlanMode) -> Self {
        let mut board = Board::new();
        let tasks = match restored {
            Some(state) => {
                board.restore(&state.history);
                board.tasks(state.tasks.clone());
                // Resuming a session is routine, not a warning.
                board.notice = Some(format!(
                    "resumed previous session ({} messages restored)",
                    state.history.len()
                ));
                state.tasks
            }
            None => Vec::new(),
        };
        Self {
            board,
            input: TextArea::default(),
            styles: Styles::new(Theme::Dark, Depth::True),
            streaming_active: false,
            approval: None,
            injection: None,
            last_key_at: None,
            sessions_saved: false,
            sent_any: false,
            file_calls: std::collections::HashMap::new(),
            changed_files: std::collections::BTreeSet::new(),
            inputs_in_flight: 0,
            queued: std::collections::VecDeque::new(),
            context_usage: None,
            field_note_proposals: 0,
            routed_model: None,
            configured_model: String::new(),
            tasks,
            open_specialist_sessions: Vec::new(),
            plan_mode,
            turn_had_model_activity: false,
            plan_presented: false,
            cancel_requested: false,
            turn_is_test_command: false,
            tests_line: String::new(),
            setup: HelpSetup::default(),
            autonomous: false,
            autonomous_finished: false,
            crashed: false,
            project: None,
        }
    }

    /// Records that the agent's event channel closed. Only meaningful for
    /// an `--auto` run, whose background task returns when the run stops;
    /// an interactive session's channel never closes before the TUI quits.
    fn mark_autonomous_finished(&mut self) {
        if self.autonomous {
            self.autonomous_finished = true;
            self.end_of_reply();
        }
    }

    fn end_of_reply(&mut self) {
        self.streaming_active = false;
        self.board.finish();
    }

    /// The agent is working on something, whatever the last event said:
    /// an error is often a remark on a turn that goes on.
    fn agent_busy(&self) -> bool {
        self.inputs_in_flight > 0 || (self.autonomous && !self.autonomous_finished)
    }

    /// Ctrl+C: stops what runs. `true` when nothing does, so it quits.
    fn ctrl_c(&mut self, active: &Mutex<Option<CancellationToken>>) -> bool {
        let asked = self.approval.is_some();
        self.resolve_permission(UserResponse::Deny(None));
        let Some(cancellation) = active.lock().unwrap().clone() else {
            return !asked;
        };
        let again = cancellation.is_cancelled();
        cancellation.cancel();
        self.cancel_requested = true;
        // Stopping usually means rethinking: what was queued goes back to
        // the box.
        self.unqueue_all();
        if again {
            self.board.notice = Some("Still stopping. /quit leaves at once.".to_string());
        }
        false
    }

    /// The agent's task panicked: nothing that waits for it will ever end.
    fn agent_crashed(&mut self, why: &str) {
        self.crashed = true;
        self.inputs_in_flight = 0;
        self.resolve_permission(UserResponse::Deny(None));
        self.unqueue_all();
        if self.board.is_running() {
            self.board.verdict(State::Failed, "crashed");
        }
        self.board.warn(&format!("aivyx-coder crashed: {why}"));
        self.end_of_reply();
    }

    /// Called for Enter on non-empty text that no local command handled.
    /// In an autonomous run, and after a crash, nothing reads the input
    /// channel, so the text would be silently lost: it goes back in the box,
    /// a notice says why, and this returns `true` (do not send).
    fn refuse_input(&mut self, text: &str) -> bool {
        let why = if self.crashed {
            "the agent has stopped; quit (Ctrl+C) and start aivyx-coder again to keep working"
        } else if self.autonomous_finished {
            "the autonomous run has ended; quit (Ctrl+C) and start aivyx-coder again to keep working"
        } else if self.autonomous {
            "an autonomous run takes no messages; Ctrl+C stops it"
        } else {
            return false;
        };
        self.set_input(text);
        self.board.notice = Some(why.to_string());
        true
    }

    /// Holds the strip an approval is about.
    fn open_permission(&mut self, modal: ModalRequest) {
        // Calls ask one at a time. Should two ever overlap, the first is
        // refused in plain sight rather than dropped.
        self.resolve_permission(UserResponse::Deny(None));
        let flagged = self.injection.as_ref().and_then(InjectionTaint::current);
        let request = &modal.request;
        let id = self.board.hold(modal.call_id.as_deref(), approval::strip(request), |s| {
            approval::describe(s, request, self.project.as_deref(), flagged.as_ref());
        });
        self.approval = Some(Approval::new(modal, id, Instant::now()));
    }

    /// A key while a strip is held. Everything not named here is dropped:
    /// no accidental approval, and nothing leaks into the input box.
    fn approval_key(&mut self, code: KeyCode, modifiers: KeyModifiers, now: Instant) {
        let Some(approval) = self.approval.as_mut() else {
            return;
        };
        if !approval.keys_ready(now) {
            return self.keep_early_key(code, modifiers);
        }
        if approval.note.is_some() {
            return self.note_key(code, modifiers);
        }
        let on_screen = approval.on_screen;
        match (code, modifiers) {
            // Nobody signs what a tiny window can't show.
            (KeyCode::Char('y'), KeyModifiers::NONE) if on_screen => {
                self.resolve_permission(UserResponse::Allow);
            }
            // `a` shows the end, which counts as having seen it once it is
            // drawn. It never grants anything.
            (KeyCode::Char('a'), KeyModifiers::NONE) | (KeyCode::End, _) => {
                self.board.scroll_by(isize::MAX / 2);
            }
            (KeyCode::Char('A'), KeyModifiers::NONE | KeyModifiers::SHIFT) => {
                self.approval_always_allow();
            }
            (KeyCode::Char('d'), KeyModifiers::NONE) => self.start_deny_note(),
            // Only /commit and /notes strips have an `e`: cancel it and put
            // the text in the input box.
            (KeyCode::Char('e'), KeyModifiers::NONE) => {
                if !self.edit_commit_message() {
                    self.edit_field_note();
                }
            }
            // Only the /notes review has an `r`: reject.
            (KeyCode::Char('r'), KeyModifiers::NONE) => self.reject_field_note(),
            (KeyCode::Char('n') | KeyCode::Esc | KeyCode::Enter, KeyModifiers::NONE) => {
                self.resolve_permission(UserResponse::Deny(None));
            }
            // Scrolling a long command or diff.
            (KeyCode::Down | KeyCode::Char('j'), KeyModifiers::NONE) => self.board.scroll_by(1),
            (KeyCode::Up | KeyCode::Char('k'), KeyModifiers::NONE) => self.board.scroll_by(-1),
            (KeyCode::PageDown, _) => self.board.scroll_by(10),
            (KeyCode::PageUp, _) => self.board.scroll_by(-10),
            (KeyCode::Home, _) => self.board.scroll_by(isize::MIN / 2),
            _ => {}
        }
    }

    fn toggle_plan_mode(&mut self) {
        let active = self.plan_mode.toggle();
        // *When* the mode flipped relative to the conversation matters when
        // reading a session back, so it goes on the strip too.
        let text = if active {
            "plan mode ON: write/execute tools withheld until you approve (Ctrl+P)"
        } else {
            "plan mode OFF: full tool access restored"
        };
        if !self.board.is_new() {
            self.board.add(Part::Note(text.to_string()));
        }
        self.board.notice = Some(text.to_string());
    }

    /// Toggles plan mode, and — per `plan_approval_message` (B2 part 3) —
    /// when that turns it OFF with a plan and no turn running, also sends
    /// `PLAN_APPROVED_MESSAGE` as a user turn and returns it so the caller
    /// can forward it to the agent exactly like a typed message.
    fn toggle_plan_mode_and_maybe_approve(&mut self) -> Option<String> {
        let was_on = self.plan_mode.active();
        let has_plan =
            self.plan_presented || self.tasks.iter().any(|t| t.status == TaskStatus::Pending);
        self.plan_presented = false;
        self.toggle_plan_mode();
        // An autonomous run reads no messages, before or after its end.
        let turn_idle =
            !self.streaming_active && !self.agent_busy() && !self.autonomous && !self.crashed;
        let message = plan_approval_message(was_on, has_plan, turn_idle)?;
        self.push_user_message(message.to_string());
        Some(message.to_string())
    }

    fn resolve_permission(&mut self, response: UserResponse) {
        // Answered in the editor since the last frame: too late to decide.
        self.drop_stale_approval();
        let Some(approval) = self.approval.take() else {
            return;
        };
        let signed = !matches!(response, UserResponse::Deny(_));
        let own = !takes_a_note(approval.request());
        // The person's own words only: `/notes` answers with set phrases.
        let note = match &response {
            UserResponse::Deny(Some(note)) if !own => Some(note.clone()),
            _ => None,
        };
        self.board.answered(approval.strip, Some(signed), note.as_deref());
        if own && !signed {
            self.board.line.update(approval.strip, |s| {
                (s.state, s.status) = (State::Done, "cancelled".into());
            });
        }
        let _ = approval.modal.reply_tx.send(response);
    }

    /// The editor answered first: the strip goes on without this keyboard.
    fn drop_stale_approval(&mut self) {
        if let Some(approval) = self.approval.take_if(|a| a.is_stale()) {
            self.board.answered(approval.strip, None, None);
        }
    }

    /// `A` (Shift+a) on a held strip: Always Allow. Not offered (and not
    /// honored, even if typed blind) for a target `offer_always_allow`
    /// flags, nor for a command or diff that doesn't fit, until the whole
    /// of it has been on screen.
    fn approval_always_allow(&mut self) {
        if self.approval.as_ref().is_some_and(Approval::may_always_allow) {
            self.resolve_permission(UserResponse::AllowAlways);
        }
    }

    /// `e` on a `/commit`: cancel it (the agent unstages what it staged) and
    /// put `/commit -m "<draft>"` in the input box to edit and send. Returns
    /// `false`, doing nothing, for any other strip.
    fn edit_commit_message(&mut self) -> bool {
        let Some(request) = self.approval.as_ref().map(Approval::request) else {
            return false;
        };
        if request.tool_name != "commit" {
            return false;
        }
        let draft = request.arguments_preview["message"].as_str().unwrap_or_default().to_string();
        self.resolve_permission(UserResponse::Deny(None));
        self.offer_input(&commit_edit_input(&draft), &format!("Draft: {draft}"));
        true
    }

    /// `r` on a `/notes` review: reject the proposal. Does nothing for any
    /// other strip.
    fn reject_field_note(&mut self) {
        if self.approval.as_ref().is_some_and(|a| a.request().tool_name == notes_command::REVIEW_TOOL) {
            self.resolve_permission(UserResponse::Deny(Some(notes_command::REJECT_NOTE.to_string())));
        }
    }

    /// `e` on a `/notes` review: stop the review and put
    /// `/notes approve N <value>` in the input box to edit. Returns `false`,
    /// doing nothing, for any other strip.
    fn edit_field_note(&mut self) -> bool {
        let Some(request) = self.approval.as_ref().map(Approval::request) else {
            return false;
        };
        if request.tool_name != notes_command::REVIEW_TOOL {
            return false;
        }
        let args = &request.arguments_preview;
        let id = args["id"].as_u64().unwrap_or_default();
        let value = args["value"].as_str().unwrap_or_default().to_string();
        self.resolve_permission(UserResponse::Deny(Some(notes_command::EDIT_NOTE.to_string())));
        let command = notes_command::edit_input(id, &value);
        self.offer_input(&command, &format!("To edit: {command}"));
        true
    }

    /// Text to edit in the input box, or, when something is being typed
    /// there, on the strip instead: never discard what the person wrote.
    fn offer_input(&mut self, text: &str, otherwise: &str) {
        if self.input.is_empty() {
            self.set_input(text);
        } else {
            self.board.notice = Some(otherwise.to_string());
            self.board.add(Part::Note(otherwise.to_string()));
        }
    }

    fn take_input(&mut self) -> String {
        let text = self.input.lines().join("\n");
        self.input = TextArea::default();
        text.trim().to_string()
    }

    /// A key typed before a held strip was ready for it: the user was
    /// writing a message, so a letter goes into the input box rather than
    /// being lost. Anything else is dropped.
    fn keep_early_key(&mut self, code: KeyCode, modifiers: KeyModifiers) {
        match (code, modifiers) {
            (KeyCode::Char(c), KeyModifiers::NONE | KeyModifiers::SHIFT) => self.input.insert_char(c),
            (KeyCode::Backspace, KeyModifiers::NONE) => {
                self.input.delete_char();
            }
            _ => {}
        }
    }

    /// `d` on a held strip: start writing why not.
    fn start_deny_note(&mut self) {
        if let Some(a) = self.approval.as_mut().filter(|a| takes_a_note(a.request())) {
            a.note = Some(String::new());
        }
    }

    /// A key while writing the note: Enter sends the strip back with it,
    /// Esc goes back to the strip's keys, the rest edit it.
    fn note_key(&mut self, code: KeyCode, modifiers: KeyModifiers) {
        let Some(note) = self.approval.as_mut().map(|a| &mut a.note) else {
            return;
        };
        match (code, modifiers) {
            (KeyCode::Enter, _) => {
                let note = note.take().filter(|n| !n.trim().is_empty());
                self.resolve_permission(UserResponse::Deny(note));
            }
            (KeyCode::Esc, _) => *note = None,
            (KeyCode::Backspace, _) => {
                note.as_mut().map(String::pop);
            }
            (KeyCode::Char(c), KeyModifiers::NONE | KeyModifiers::SHIFT) => {
                if let Some(note) = note {
                    note.push(c);
                }
            }
            _ => {}
        }
    }

    /// Printed after the TUI closes, when a message was sent: how to come
    /// back to the conversation, and which files the model's own file tools
    /// changed. Commands it ran may have changed others, which this can't
    /// see, so it says where to look.
    fn exit_summary(&self) -> Option<String> {
        if !self.sent_any {
            return None;
        }
        let mut lines = Vec::new();
        if self.sessions_saved {
            lines.push("Conversation saved. To continue it: aivyx-coder --resume".to_string());
        }
        if !self.changed_files.is_empty() {
            const SHOWN: usize = 10;
            // Printed on the plain terminal, which obeys what a name holds.
            let names: Vec<_> =
                self.changed_files.iter().take(SHOWN).map(|f| aivyx_line::visible(f)).collect();
            let more = self.changed_files.len().saturating_sub(SHOWN);
            let more = if more > 0 { format!(" and {more} more") } else { String::new() };
            lines.push(format!("Files it changed: {}{more}", names.join(", ")));
            lines.push("(commands it ran may have changed others; `git status` shows everything)".to_string());
        }
        (!lines.is_empty()).then(|| lines.join("\n"))
    }

    /// Esc with an empty box: the last queued message back into it, to edit
    /// or drop. False (key not used) when there is nothing to take back.
    fn take_back_queued(&mut self) -> bool {
        if !self.input.is_empty() {
            return false;
        }
        let Some(text) = self.queued.pop_back() else {
            return false;
        };
        self.board.queue(&self.queued);
        self.set_input(&text);
        true
    }

    /// Every queued message back into the input box (after what is already
    /// there), one paragraph each.
    fn unqueue_all(&mut self) {
        if self.queued.is_empty() {
            return;
        }
        let mut parts: Vec<String> = Vec::new();
        let current = self.input.lines().join("\n");
        if !current.trim().is_empty() {
            parts.push(current);
        }
        parts.extend(self.queued.drain(..));
        self.board.queue(&self.queued);
        self.set_input(&parts.join("\n\n"));
        self.board.notice = Some("Queued messages are back in the box; Enter sends them.".to_string());
    }

    /// Replaces the input box's text, cursor at the end.
    fn set_input(&mut self, text: &str) {
        self.input = TextArea::default();
        self.input.insert_str(text);
    }

    /// Puts a paste into the input box as one block, its line breaks kept
    /// — or, while a note is being written, into the note as one line.
    /// Never an answer to a held strip.
    fn paste(&mut self, text: &str) {
        if let Some(note) = self.approval.as_mut().and_then(|a| a.note.as_mut()) {
            note.push_str(&text.split_whitespace().collect::<Vec<_>>().join(" "));
            return;
        }
        self.input.insert_str(text.replace("\r\n", "\n").replace('\r', "\n"));
    }

    fn push_user_message(&mut self, text: String) {
        self.sent_any = true;
        self.turn_is_test_command =
            aivyx_core::commands::parse_slash_command(&text, "/test").is_some();
        self.board.ask(&text);
        self.streaming_active = true;
        self.turn_had_model_activity = false;
        self.cancel_requested = false;
    }

    /// Puts an autonomous (`--auto`) run's goal on the line exactly as if it
    /// had been typed. `run()` calls this once, before the background task
    /// starts: the autonomous driver calls `agent.run_turn` directly and
    /// never goes through `push_user_message`. The two lines such a run
    /// needs to say before anything happens follow it: nothing waits for
    /// approval, and how to stop it.
    fn seed_autonomous_goal(&mut self, goal: String) {
        self.sent_any = true;
        self.board.ask(&goal);
        self.board.add(Part::Note(
            "Autonomous run — edits and pre-approved commands are approved automatically."
                .to_string(),
        ));
        self.board.add(Part::Note("Ctrl+C stops the run.".to_string()));
    }

    /// `/help`, as a strip with the list on its page.
    fn show_help(&mut self) {
        // During a reply it must not end that reply's strip.
        if self.board.is_running() {
            self.board.notice = Some("/help waits until the reply has ended (Ctrl+C stops it).".into());
            return;
        }
        self.board.ask("/help");
        self.board.add(Part::Note(help_text(&self.tests_line, self.setup)));
        self.board.finish();
        self.board.choose_latest();
    }

    /// Slash-command suggestions for the input box's current
    /// (uncommitted) content — shown while the user is still composing a
    /// command name: starts with `/`, no whitespace yet. Empty once a
    /// space appears or the text doesn't start with `/`.
    fn command_hint_matches(&self) -> Vec<&'static aivyx_core::commands::CommandInfo> {
        let text = self.input.lines().join("\n");
        if !text.starts_with('/') || text.contains(char::is_whitespace) {
            return Vec::new();
        }
        aivyx_core::commands::COMMANDS
            .iter()
            .filter(|c| c.name.starts_with(text.as_str()))
            .collect()
    }

    /// The reset shared by `ConversationCleared` and `SessionSwitched`: both
    /// leave the agent holding a different conversation than the line shows.
    fn reset_conversation_display(&mut self) {
        self.board.clear();
        self.tasks.clear();
        self.open_specialist_sessions.clear();
        self.context_usage = None;
        self.streaming_active = false;
        self.routed_model = None;
        self.plan_presented = false;
        self.file_calls.clear();
        // Still waiting, and still to be sent.
        self.board.queue(&self.queued);
    }

    /// The model did something: a real turn, and a busy one. The autonomous
    /// driver never calls `push_user_message`, the only other place that
    /// sets `streaming_active`. An error before this was a remark, not the
    /// end.
    fn model_is_active(&mut self) {
        self.turn_had_model_activity = true;
        if self.agent_busy() {
            self.streaming_active = true;
            self.board.goes_on();
        }
    }

    pub(crate) fn handle_agent_event(&mut self, event: AgentEvent) {
        match event {
            AgentEvent::TextDelta(text) => {
                self.model_is_active();
                self.board.add(Part::Said(text));
            }
            AgentEvent::ReasoningDelta(text) => {
                self.model_is_active();
                self.board.add(Part::Thought(text));
            }
            AgentEvent::ToolCallDetected(call) => {
                self.model_is_active();
                self.board.call(&call);
                let files = files_a_call_changes(&call.name, &call.arguments);
                if !files.is_empty() {
                    self.file_calls.insert(call.id.clone(), files);
                }
            }
            AgentEvent::ToolResult(result) => {
                self.model_is_active();
                if let Some(files) = self.file_calls.remove(&result.call_id)
                    && matches!(result.output, ToolOutput::Ok(_))
                {
                    self.changed_files.extend(files);
                }
                self.board.result(&result);
            }
            AgentEvent::TurnComplete => {
                if let Some(notice) = plan_mode_turn_notice(
                    self.plan_mode.active(),
                    self.turn_had_model_activity,
                    self.cancel_requested,
                ) {
                    self.board.add(Part::Note(notice.to_string()));
                    self.board.notice = Some(notice.to_string());
                    self.plan_presented = true;
                }
                self.end_of_reply();
                self.turn_had_model_activity = false;
            }
            AgentEvent::Error(message) if message == CANCELLED_TURN_MARKER => {
                // A cancelled `/test` already says "Tests cancelled". See
                // `turn_is_test_command`'s doc comment.
                if !self.turn_is_test_command {
                    self.board.add(Part::Note(message));
                }
                self.board.verdict(State::Done, "stopped");
                self.end_of_reply();
            }
            AgentEvent::Error(message) => {
                // After the reply ended it is a remark on it, not its end.
                if self.board.is_running() {
                    self.board.verdict(State::Failed, "");
                }
                self.board.warn(&message);
                // While the agent is on it, `TurnComplete` or
                // `finish_input` says when it ends.
                if !self.agent_busy() {
                    self.end_of_reply();
                }
            }
            // Nothing failed: sending another message goes on from here.
            AgentEvent::TurnPaused(message) => {
                self.board.add(Part::Note(message));
                self.board.verdict(State::Done, "paused");
                self.end_of_reply();
            }
            AgentEvent::ContextUsage { used, limit } => {
                self.context_usage = Some((used, limit));
            }
            AgentEvent::TasksUpdated(tasks) => {
                self.board.tasks(tasks.clone());
                self.tasks = tasks;
            }
            AgentEvent::FieldNoteProposals(n) => {
                self.field_note_proposals = n;
            }
            AgentEvent::MissionsUpdated(plan) => self.board.mission(&plan),
            AgentEvent::SpecialistSessionsUpdated(sessions) => {
                self.open_specialist_sessions = sessions;
            }
            AgentEvent::ConversationCleared => {
                self.reset_conversation_display();
            }
            AgentEvent::CouncilNote(text) => {
                self.model_is_active();
                self.board.add(Part::Voice("Council", text));
            }
            AgentEvent::ArchitectNote(text) => {
                self.model_is_active();
                self.board.add(Part::Voice("Architect", text));
            }
            AgentEvent::SubAgentActivity(inner) => {
                self.model_is_active();
                self.board.sub(&inner);
            }
            AgentEvent::ModelRouted { model, reason } => {
                self.board.add(Part::Note(format!("routing → {model}: {reason}")));
                self.routed_model = Some(model);
            }
            // Not a turn boundary: the change summary arrives after
            // `TurnComplete`, so this must not touch `streaming_active`.
            AgentEvent::Info(text) => self.board.add(Part::Note(text)),
            // A notice, but the turn goes on: `streaming_active` stays.
            AgentEvent::Warning(text) => self.board.warn(&text),
            AgentEvent::ShowDiff { title, text } => {
                self.board.add(Part::Note(title));
                self.board.add(Part::Page(changes_page(&text)));
                // Never takes the place of a strip that waits.
                if self.approval.is_none() {
                    self.board.choose_latest();
                }
            }
            AgentEvent::TestOutput(line) => self.board.test_output(line),
            AgentEvent::TestFinished { summary, .. } => self.board.test_finished(&summary),
            // `/resume N`'s in-process switch: reset exactly as
            // `ConversationCleared` does, then rebuild from the switched-to
            // conversation's own history and tasks. The agent's own `Info`
            // event (the "Resumed conversation…" line) follows this one.
            AgentEvent::SessionSwitched { history, tasks } => {
                self.reset_conversation_display();
                self.board.restore(&history);
                self.board.tasks(tasks.clone());
                self.tasks = tasks;
            }
        }
    }

    /// How long until times on screen are out of date.
    fn redraw_after(&self) -> Duration {
        Duration::from_secs(if self.streaming_active { 1 } else { 15 })
    }

    /// What the now line says when nothing waits.
    fn status(&self) -> String {
        let busy = self.streaming_active;
        if self.crashed {
            "the agent has stopped, Ctrl+C quits".into()
        } else if self.autonomous_finished {
            "the autonomous run has finished, Ctrl+C quits".into()
        } else if self.plan_mode.active() {
            let stop = if busy { ", Ctrl+C stops" } else { ", Ctrl+P approves the plan" };
            format!("planning, nothing will be changed{stop}")
        } else if self.autonomous {
            "autonomous run, Ctrl+C stops".into()
        } else if busy {
            "working, Ctrl+C stops".into()
        } else {
            "nothing needs you".into()
        }
    }

    /// The row above the input box, right side: what the session runs on.
    fn facts(&self) -> Vec<Span<'static>> {
        let (quiet, loud) = (self.styles.quiet, self.styles.heading);
        let mut out: Vec<Span> = Vec::new();
        let mut push = |text: String, style| {
            if !out.is_empty() {
                out.push(Span::styled("   ", quiet));
            }
            out.push(Span::styled(text, style));
        };
        match self.field_note_proposals {
            0 => {}
            1 => push("1 field-note proposal (/notes)".into(), quiet),
            n => push(format!("{n} field-note proposals (/notes)"), quiet),
        }
        if !self.open_specialist_sessions.is_empty() {
            let members: Vec<&str> =
                self.open_specialist_sessions.iter().map(|s| s.member.as_str()).collect();
            push(format!("open: {}", members.join(", ")), quiet);
        }
        if let Some((used, limit)) = self.context_usage {
            let pct = (used as f64 / limit.max(1) as f64 * 100.0).round() as u32;
            let text = format!("ctx {}/{} ({pct}%)", format_tokens(used), format_tokens(limit));
            // Past this, making room is close: say so before the model
            // quietly forgets the start of the conversation.
            if pct >= 85 {
                push(format!("{text}, nearly full"), loud);
            } else {
                push(text, quiet);
            }
        }
        if let Some(model) = &self.routed_model {
            push(format!("model {model}"), quiet);
        } else if !self.configured_model.is_empty() {
            push(self.configured_model.clone(), quiet);
        }
        out
    }

    fn hints(&self) -> &'static str {
        if self.approval.is_some() {
            ""
        } else if self.board.line.listed().is_some() {
            "enter unfolds   esc back to now"
        } else if self.board.line.is_chosen() {
            "ctrl+down next strip   esc back to now"
        } else if !self.queued.is_empty() {
            "esc takes back the last queued message"
        } else {
            "up and down open strips   /help"
        }
    }

    pub(crate) fn render(&mut self, frame: &mut ratatui::Frame) {
        // An answer from the editor may have landed in this same tick: never
        // draw a strip as waiting once it is decided.
        self.drop_stale_approval();
        self.board.clock = chrono::Local::now().format("%H:%M").to_string();
        self.board.refresh();

        let screen = frame.area();
        frame.render_widget(Block::new().style(self.styles.board), screen);
        // A margin, where it doesn't cost a field.
        let inset = if matches!(screen.width, 84..100 | 104..) { 2 } else { 0 };
        let above = u16::from(screen.height >= 30);
        let area = Rect {
            x: screen.x + inset,
            y: screen.y + above,
            width: screen.width - 2 * inset,
            height: screen.height - above,
        };

        let draft = self.input.lines().join("\n");
        let (row, col) = self.input.cursor();
        let before: usize = self.input.lines().iter().take(row).map(|l| l.chars().count() + 1).sum();
        let note = self.approval.as_ref().and_then(|a| a.note.clone());
        let input = match &note {
            Some(note) => InputBox {
                styles: &self.styles,
                label: "Why not?",
                text: note,
                cursor: note.chars().count(),
            },
            None => InputBox {
                styles: &self.styles,
                label: "Write a strip",
                text: &draft,
                cursor: before + col,
            },
        };
        let input_rows = input.height(area.width).clamp(1, INPUT_ROWS).min(area.height);
        let input_area = Rect {
            y: area.bottom() - input_rows,
            height: input_rows,
            ..area
        };
        let info_rows = u16::from(area.height > input_rows + 1);
        let info_area = Rect {
            y: input_area.y - info_rows,
            height: info_rows,
            ..area
        };
        let line_area = Rect {
            height: info_area.y - area.y,
            ..area
        };
        frame.render_widget(input, input_area);

        self.render_line(frame, line_area);
        if self.board.line.ids().is_empty() {
            self.render_welcome(frame, line_area);
        }

        // A remark comes before the facts, the facts before the hints.
        let facts = Line::from(self.facts());
        let room = (area.width as usize).saturating_sub(facts.width() + 2);
        let (left, style, facts) = match &self.board.notice {
            Some(n) => {
                let fits = aivyx_line::visible(n).chars().count() <= room;
                (n.as_str(), self.styles.heading, fits.then_some(facts))
            }
            None if self.hints().len() > room => ("", self.styles.quiet, Some(facts)),
            None => (self.hints(), self.styles.quiet, Some(facts)),
        };
        let left = aivyx_line::visible(left).into_owned();
        frame.render_widget(Paragraph::new(left).style(style), info_area);
        if let Some(facts) = facts {
            let width = (facts.width() as u16).min(info_area.width);
            let right = Rect { x: info_area.right() - width, width, ..info_area };
            frame.render_widget(Paragraph::new(facts).alignment(Alignment::Right), right);
        }

        let matches = self.command_hint_matches();
        if !matches.is_empty() && self.approval.is_none() {
            let rows = (matches.len() as u16).min(info_area.bottom().saturating_sub(area.y));
            let lines: Vec<Line> = matches
                .iter()
                .take(rows as usize)
                .map(|c| {
                    Line::from(vec![
                        Span::styled(format!(" {:<13}", c.name), self.styles.well.patch(bold())),
                        Span::styled(c.description, self.styles.well),
                    ])
                })
                .collect();
            let popup = Rect { y: info_area.bottom() - rows, height: rows, ..area };
            frame.render_widget(ratatui::widgets::Clear, popup);
            frame.render_widget(Paragraph::new(lines).style(self.styles.well), popup);
        }
    }

    /// The strips. What a held strip offers depends on whether all of it is
    /// on screen, which only drawing it tells, so it is drawn again when
    /// that changes the keys.
    fn render_line(&mut self, frame: &mut ratatui::Frame, area: Rect) {
        let status = self.status();
        for again in [false, true] {
            if again {
                // Styles add up: without this, bold and struck-out cells of
                // the first drawing show through.
                frame.render_widget(ratatui::widgets::Clear, area);
                frame.render_widget(Block::new().style(self.styles.board), area);
            }
            if let Some(a) = &self.approval {
                let actions = a.actions();
                self.board.line.update(a.strip, |s| s.actions = actions);
            }
            let view = LineView {
                line: &self.board.line,
                styles: &self.styles,
                clock: &self.board.clock,
                status: &status,
                hints: "",
            };
            // Set by drawing; stays at nothing shown when there's no room.
            (self.board.scroll.total, self.board.scroll.shown) = (0, 0);
            frame.render_stateful_widget(view, area, &mut self.board.scroll);
            let Some(a) = self.approval.as_mut() else { return };
            let scroll = self.board.scroll;
            let open = self.board.line.signable().is_some_and(|s| s.id == a.strip);
            let was = (a.seen, a.clipped);
            a.clipped = scroll.shown < scroll.total;
            a.on_screen = open && scroll.shown > 0;
            a.seen |= a.on_screen && scroll.offset + scroll.shown >= scroll.total;
            if was == (a.seen, a.clipped) {
                return;
            }
            // More keys can take a row from the page: at its end, stay at
            // its end, or the last line would slip out of view again.
            if scroll.offset + scroll.shown >= scroll.total && scroll.offset > 0 {
                self.board.scroll.offset = usize::MAX;
            }
        }
    }

    /// Under the line until the first message: start-up notes, then what
    /// to type.
    fn render_welcome(&self, frame: &mut ratatui::Frame, area: Rect) {
        if area.width < MIN_WIDTH || area.height < 4 {
            return;
        }
        let mut lines: Vec<Line> = Vec::new();
        for part in &self.board.loose {
            let (text, style) = match part {
                Part::Warning(t) => (t, self.styles.heading),
                Part::Note(t) => (t, self.styles.text),
                _ => continue,
            };
            lines.extend(text.lines().map(|l| Line::styled(aivyx_line::visible(l).into_owned(), style)));
        }
        if !lines.is_empty() {
            lines.push(Line::default());
        }
        lines.extend(welcome(&self.tests_line).into_iter().map(|l| Line::styled(l, self.styles.quiet)));
        let under = Rect { x: area.x + 1, y: area.y + 2, width: area.width - 2, height: area.height - 2 };
        frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), under);
    }
}

fn bold() -> ratatui::style::Style {
    ratatui::style::Style::new().add_modifier(ratatui::style::Modifier::BOLD)
}

/// Compact token count for the status line: `6.1k`, `512`, `128.0k`.
fn format_tokens(n: u32) -> String {
    if n >= 1000 {
        format!("{:.1}k", n as f64 / 1000.0)
    } else {
        n.to_string()
    }
}

/// A model id as the status line shows it: no folder, no `.gguf`
/// (`/models/Qwen3.8-27B-UD-Q4_K_XL.gguf` → `Qwen3.8-27B-UD-Q4_K_XL`).
fn short_model_name(model: &str) -> String {
    let name = model.rsplit('/').next().unwrap_or(model);
    name.strip_suffix(".gguf").unwrap_or(name).to_string()
}

#[cfg(test)]
mod tests;
