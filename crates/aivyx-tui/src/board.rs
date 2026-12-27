//! Turns what the agent does into strips on the line.
//!
//! Every message is a strip whose page is the reply. Every tool call is a
//! strip under it, and what the model said just before goes in its margin.
//! Tasks, mission steps and queued messages are planned strips. An approval
//! holds the strip of the call it is about (see `approval.rs`).

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use aivyx_core::{AgentEvent, Task, TaskStatus};
use aivyx_line::tui::Scroll;
use aivyx_line::{Id, Kind, Line, Note, PageLine, State, Strip};
use aivyx_types::{
    ContentBlock, Message, MissionPlan, Role, StepStatus, ToolCall, ToolCallId, ToolOutput,
    ToolResult,
};

use crate::strips::{
    amount, call_page, command_kind, delegates, describe, ending, first_line, prose, shows_itself,
};

/// `/test` output lines kept, before the oldest start being dropped.
const TEST_LINES: usize = 200;
/// Lines of one reply kept on its page. Only an autonomous run gets there.
const REPLY_LINES: usize = 3000;
/// What the model said before a call, at most this much of it, goes in the
/// margin. Enough for a reason, too little to push the change off screen.
const REASON_CHARS: usize = 240;
/// How the gate starts a refusal that was the person's
/// (`aivyx-sandbox`'s `denial_reason`).
const PERSON_SAID_NO: &str = "the user denied this action";
/// Rows one press of an arrow key (or a third of a wheel notch) scrolls.
const STEP: usize = 3;

/// A piece of a reply, in the order it arrived.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Part {
    Said(String),
    Thought(String),
    /// A plain remark from the program.
    Note(String),
    /// Something that went wrong or needs attention.
    Warning(String),
    /// Another model's words, with whose they are.
    Voice(&'static str, String),
    Page(Vec<PageLine>),
    Output { lines: VecDeque<String>, dropped: usize },
}

struct Turn {
    id: Id,
    parts: Vec<Part>,
    running: bool,
    started: Instant,
    phase: String,
    /// Opens at its first line, not at its newest: lists and diffs.
    from_top: bool,
    dirty: bool,
    /// How it ended, when that is more than "done".
    verdict: Option<(State, String)>,
    steps: usize,
}

struct Call {
    id: ToolCallId,
    strip: Id,
    /// `None` for a call another agent made, known only by its approval.
    call: Option<ToolCall>,
    started: Instant,
    /// Waits for the calls before it.
    next: bool,
    /// What a delegated agent did.
    log: Vec<Part>,
    /// Its page is behind the log. Laid out once a frame, not once a word.
    log_dirty: bool,
}

/// A planned strip that stands for something the agent keeps a list of.
struct Planned {
    key: String,
    strip: Id,
}

struct Item {
    key: String,
    kind: Kind,
    title: String,
    state: State,
    status: String,
    page: Vec<PageLine>,
}

pub(crate) struct Board {
    pub line: Line,
    pub scroll: Scroll,
    /// The time as shown on the now line.
    pub clock: String,
    /// One remark for the row above the input box.
    pub notice: Option<String>,
    pub show_reasoning: bool,
    /// Said before the first message of this session: start-up notes.
    pub loose: Vec<Part>,
    /// Their strip, once there is anything else on the line.
    loose_strip: Option<Id>,
    /// A message was sent since this conversation was opened.
    asked: bool,
    turns: Vec<Turn>,
    calls: Vec<Call>,
    tasks: Vec<Planned>,
    mission: Vec<Planned>,
    queued: Vec<Id>,
    task_list: Vec<Task>,
    next_id: Id,
    step: usize,
    /// What the model said since the last call.
    reason: String,
    reason_used: bool,
    /// The strip open at the last frame, to notice when it changes.
    drawn: Option<Id>,
    /// Keep the newest rows of the open page in view.
    follow: bool,
}

pub(crate) fn duration(d: Duration) -> String {
    match d.as_secs() {
        s @ 0..60 => format!("{s} s"),
        s @ 60..3600 => format!("{} min {} s", s / 60, s % 60),
        s => format!("{} h {} min", s / 3600, s % 3600 / 60),
    }
}

/// The last paragraph of what was said, short enough for the margin.
fn reason(text: &str) -> Option<String> {
    let last = text.trim().rsplit("\n\n").next()?.trim();
    if last.is_empty() || last.starts_with("```") {
        return None;
    }
    let flat = last.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut cut: String = flat.chars().take(REASON_CHARS).collect();
    if cut.len() < flat.len() {
        cut.push('…');
    }
    Some(cut)
}

fn part_lines(part: &Part, show_reasoning: bool) -> Vec<PageLine> {
    let text = |t: &str| t.trim_end().lines().map(|l| PageLine::Text(l.to_string())).collect::<Vec<_>>();
    match part {
        Part::Said(t) => prose(t),
        Part::Thought(t) if show_reasoning => {
            let mut out = vec![PageLine::Text("thinking:".into())];
            out.extend(t.trim().lines().map(|l| PageLine::Text(format!("  {l}"))));
            out
        }
        Part::Thought(t) => folded_thought(t).into_iter().map(PageLine::Text).collect(),
        Part::Note(t) => text(t),
        Part::Warning(t) => t.trim_end().lines().map(|l| PageLine::Heading(l.to_string())).collect(),
        Part::Voice(who, t) => {
            let mut out = vec![PageLine::Heading((*who).to_string())];
            out.extend(prose(t));
            out
        }
        Part::Page(lines) => lines.clone(),
        Part::Output { lines, dropped } => {
            let earlier = (*dropped > 0).then(|| PageLine::Text(format!("{dropped} earlier lines")));
            earlier.into_iter().chain(lines.iter().map(|l| PageLine::Code(l.clone()))).collect()
        }
    }
}

/// Reasoning as one line: how it starts and how much more there is.
fn folded_thought(text: &str) -> Option<String> {
    const START: usize = 70;
    let mut lines = text.lines().map(str::trim).filter(|l| !l.is_empty());
    let first = lines.next()?;
    let mut start: String = first.chars().take(START).collect();
    if start.len() < first.len() {
        start.push('…');
    }
    Some(match lines.count() {
        0 => format!("thinking: {start} (Ctrl+T shows reasoning)"),
        n => format!("thinking: {start} (+{n} lines, Ctrl+T shows)"),
    })
}

/// The parts as one page, the newest `REPLY_LINES` of it.
pub(crate) fn page(parts: &[Part], show_reasoning: bool) -> Vec<PageLine> {
    let close = |p: &Part| matches!(p, Part::Thought(_) | Part::Note(_));
    let mut blocks: Vec<Vec<PageLine>> = Vec::new();
    let mut rows = 0;
    for (i, part) in parts.iter().enumerate().rev() {
        let mut lines = part_lines(part, show_reasoning);
        if lines.is_empty() {
            continue;
        }
        if !blocks.is_empty() && !(close(part) && parts.get(i + 1).is_some_and(close)) {
            lines.push(PageLine::Text(String::new()));
        }
        rows += lines.len();
        blocks.push(lines);
        if rows > REPLY_LINES {
            break;
        }
    }
    let mut out: Vec<PageLine> = blocks.into_iter().rev().flatten().collect();
    if out.len() > REPLY_LINES {
        out.drain(..out.len() - REPLY_LINES);
        out.insert(0, PageLine::Text("Earlier parts of this reply are in the saved conversation.".into()));
    }
    out
}

/// Adds streamed text to the last part, or starts a new one.
fn append(parts: &mut Vec<Part>, new: Part) {
    match (parts.last_mut(), new) {
        (Some(Part::Said(a)), Part::Said(b)) | (Some(Part::Thought(a)), Part::Thought(b)) => {
            a.push_str(&b);
        }
        (Some(Part::Voice(who, a)), Part::Voice(new, b)) if *who == new => {
            a.push_str("\n\n");
            a.push_str(&b);
        }
        (_, new) => parts.push(new),
    }
}

impl Board {
    pub fn new() -> Self {
        Self {
            line: Line::new(),
            scroll: Scroll::default(),
            clock: String::new(),
            notice: None,
            show_reasoning: false,
            loose: Vec::new(),
            loose_strip: None,
            asked: false,
            turns: Vec::new(),
            calls: Vec::new(),
            tasks: Vec::new(),
            mission: Vec::new(),
            queued: Vec::new(),
            task_list: Vec::new(),
            next_id: 0,
            step: 0,
            reason: String::new(),
            reason_used: false,
            drawn: None,
            follow: true,
        }
    }

    /// An empty line for another conversation; how it is shown stays.
    pub fn clear(&mut self) {
        *self = Self {
            clock: std::mem::take(&mut self.clock),
            show_reasoning: self.show_reasoning,
            ..Self::new()
        };
    }

    fn id(&mut self) -> Id {
        self.next_id += 1;
        self.next_id
    }

    fn number(&mut self) -> String {
        self.step += 1;
        self.step.to_string()
    }

    /// Nothing has been asked yet in this conversation.
    pub fn is_new(&self) -> bool {
        self.turns.is_empty()
    }

    pub fn is_running(&self) -> bool {
        self.turns.last().is_some_and(|t| t.running)
    }

    // ---- messages ------------------------------------------------------

    /// A message was sent: a new strip, running until `finish`.
    pub fn ask(&mut self, text: &str) {
        self.finish();
        self.notice = None;
        self.put_loose();
        self.asked = true;
        self.turn(text, text);
    }

    fn put_loose(&mut self) {
        if self.loose.is_empty() || self.asked {
            return;
        }
        let page = page(&self.loose, false);
        match self.loose_strip {
            Some(id) => self.line.update(id, |s| s.page = page),
            None => {
                let (id, when) = (self.id(), self.number());
                self.loose_strip = Some(id);
                self.line.put(Strip { when, page, ..Strip::new(id, State::Done, Kind::Check, "start-up notes") });
            }
        }
    }

    /// `whole` is what was sent; `text` the part of it the person wrote.
    fn turn(&mut self, text: &str, whole: &str) {
        let (id, when) = (self.id(), self.number());
        let command = text.starts_with('/') && !text.split_whitespace().next().unwrap_or("").get(1..).unwrap_or("").contains('/');
        let kind = if command { command_kind(text) } else { Kind::Ask };
        let title = first_line(text);
        // The whole message, when the title can't hold it.
        let parts = if whole.trim().contains('\n') { vec![Part::Note(whole.trim().to_string())] } else { Vec::new() };
        self.line.put(Strip {
            when,
            phase: Some(title.clone()),
            ..Strip::new(id, State::Running, kind, title.clone())
        });
        self.turns.push(Turn {
            id,
            dirty: !parts.is_empty(),
            parts,
            running: true,
            started: Instant::now(),
            phase: title,
            from_top: command && !matches!(command_kind(text), Kind::Check | Kind::Plan) && !text.starts_with("/council"),
            verdict: None,
            steps: 0,
        });
        self.reason.clear();
        self.line.close();
        self.follow = true;
        self.sync_tasks();
    }

    /// Adds to the reply in progress. An autonomous run goes on after a
    /// reply ended, so its strip starts running again.
    pub fn add(&mut self, part: Part) {
        let goes_on = matches!(part, Part::Said(_) | Part::Thought(_));
        if let Part::Said(t) = &part {
            if std::mem::take(&mut self.reason_used) {
                self.reason.clear();
                // A new paragraph after the calls, not a longer old one.
                if let Some(turn) = self.turns.last_mut() {
                    turn.parts.push(Part::Said(String::new()));
                }
            }
            self.reason.push_str(t);
        }
        if goes_on {
            self.resume();
        }
        // What a restored conversation says is not start-up news, and what
        // starting up says is not part of its last reply.
        match self.turns.last_mut().filter(|t| self.asked || t.running) {
            Some(turn) => {
                append(&mut turn.parts, part);
                turn.dirty = true;
            }
            None => {
                append(&mut self.loose, part);
                if !self.turns.is_empty() {
                    self.put_loose();
                }
            }
        }
    }

    fn resume(&mut self) {
        if let Some(turn) = self.turns.last_mut().filter(|t| !t.running) {
            turn.running = true;
            turn.verdict = None;
            let id = turn.id;
            self.line.update(id, |s| s.state = State::Running);
            self.sync_tasks();
        }
    }

    /// The reply in progress didn't end with the last error after all.
    pub fn goes_on(&mut self) {
        if let Some(turn) = self.turns.last_mut().filter(|t| t.running) {
            turn.verdict = None;
        }
    }

    /// A warning also shows above the input box, where it can't be missed.
    pub fn warn(&mut self, text: &str) {
        if self.asked {
            self.notice = Some(first_line(text));
        }
        self.add(Part::Warning(text.to_string()));
    }

    /// How the reply ended, shown once it has.
    pub fn verdict(&mut self, state: State, status: &str) {
        if let Some(turn) = self.turns.last_mut() {
            turn.verdict = Some((state, status.to_string()));
            if !turn.running {
                let (id, status) = (turn.id, status.to_string());
                self.line.update(id, |s| (s.state, s.status) = (state, status));
            }
        }
    }

    /// The reply ended. Does nothing when none was running.
    pub fn finish(&mut self) {
        let Some(turn) = self.turns.last_mut().filter(|t| t.running) else {
            return;
        };
        turn.running = false;
        turn.dirty = true;
        let took = turn.started.elapsed();
        let (state, status) = turn.verdict.clone().unwrap_or((State::Done, String::new()));
        let status = match status.is_empty() && state == State::Done {
            true if took.as_secs() > 0 => duration(took),
            true => self.clock.clone(),
            false => status,
        };
        let id = turn.id;
        for call in std::mem::take(&mut self.calls) {
            self.line.update(call.strip, |s| {
                (s.state, s.status) = (State::Done, "stopped".into());
                s.actions.clear();
            });
        }
        self.line.update(id, |s| (s.state, s.status) = (state, status));
        self.sync_tasks();
    }

    /// `/test` output as it streams.
    pub fn test_output(&mut self, line: String) {
        let Some(turn) = self.turns.last_mut() else { return };
        turn.dirty = true;
        if let Some(Part::Output { lines, dropped }) = turn.parts.last_mut() {
            lines.push_back(line);
            if lines.len() > TEST_LINES {
                lines.pop_front();
                *dropped += 1;
            }
        } else {
            turn.parts.push(Part::Output { lines: VecDeque::from([line]), dropped: 0 });
        }
    }

    pub fn test_finished(&mut self, summary: &str) {
        self.add(Part::Note(summary.to_string()));
        let detail = summary
            .split_once('(')
            .and_then(|(_, d)| d.strip_suffix(')'))
            .and_then(|d| d.split(',').next())
            .unwrap_or_default();
        match summary {
            s if s.starts_with("Tests passed") => self.verdict(State::Done, "passed"),
            s if s.starts_with("Tests cancelled") => self.verdict(State::Done, "stopped"),
            _ => self.verdict(State::Failed, detail),
        }
    }

    // ---- tool calls ----------------------------------------------------

    fn phase(&self) -> Option<String> {
        let task = self.task_list.iter().find(|t| t.status == TaskStatus::InProgress);
        task.map(|t| t.text.clone()).or_else(|| self.turns.last().map(|t| t.phase.clone()))
    }

    pub fn call(&mut self, call: &ToolCall) {
        self.resume();
        let (kind, title) = describe(call);
        let page = call_page(call);
        let next = self.calls.iter().any(|c| c.call.is_some());
        // One that leaves no strip behind takes no number either.
        let quiet = shows_itself(&call.name);
        let (strip, when) = (self.id(), if quiet { String::new() } else { self.number() });
        self.reason_used = true;
        let notes = reason(&self.reason)
            .map(|text| Note { line: first_change(&page), text, by_operator: false })
            .into_iter()
            .collect();
        self.line.put(Strip {
            when,
            amount: amount(&page),
            status: if next { "next".into() } else { String::new() },
            phase: self.phase(),
            page,
            notes,
            ..Strip::new(strip, State::Running, kind, title)
        });
        if let Some(turn) = self.turns.last_mut().filter(|_| !quiet) {
            turn.steps += 1;
        }
        self.calls.push(Call {
            id: call.id.clone(),
            strip,
            call: Some(call.clone()),
            started: Instant::now(),
            next,
            log: Vec::new(),
            log_dirty: false,
        });
    }

    pub fn result(&mut self, result: &ToolResult) {
        let Some(i) = self.calls.iter().position(|c| c.id == result.call_id) else {
            // A call too malformed to show: only its outcome is known.
            let end = ending(None, &result.output);
            if end.failed {
                let (id, when) = (self.id(), self.number());
                self.line.put(Strip {
                    when,
                    page: end.page,
                    phase: self.phase(),
                    ..Strip::new(id, State::Failed, Kind::Run, "a call that couldn't be read")
                });
            }
            return;
        };
        let call = self.calls.remove(i);
        let end = ending(call.call.as_ref(), &result.output);
        let refused = matches!(result.output, ToolOutput::Denied(_));
        // The gate's own words for a person's no, so that a conversation
        // opened again still tells it from a rule's.
        let by_person = matches!(&result.output, ToolOutput::Denied(why) if why.starts_with(PERSON_SAID_NO));
        let state = match (end.failed, by_person) {
            (_, true) => State::SentBack,
            (true, _) => State::Failed,
            _ => State::Done,
        };
        if state == State::Done && call.call.as_ref().is_some_and(|c| shows_itself(&c.name)) {
            self.line.remove(call.strip);
        } else {
            let took = call.started.elapsed();
            let clock = self.clock.clone();
            let log = page(&call.log, self.show_reasoning);
            self.line.update(call.strip, |s| {
                s.state = state;
                s.status = match (state, end.status) {
                    (State::Done, _) if s.signed => format!("signed {clock}").trim_end().to_string(),
                    (State::Done, _) if took.as_secs() > 1 => duration(took),
                    (State::Done, _) => clock,
                    (State::Failed, None) if refused => "refused".into(),
                    (State::SentBack, _) => String::new(),
                    (_, status) => status.unwrap_or_default(),
                };
                if !log.is_empty() {
                    s.page = log;
                }
                if !s.page.is_empty() && !end.page.is_empty() {
                    s.page.push(PageLine::Text(String::new()));
                }
                s.page.extend(end.page);
            });
        }
        // The next call in the batch starts now.
        if let Some(next) = self.calls.iter_mut().find(|c| c.next && c.call.is_some()) {
            (next.next, next.started) = (false, Instant::now());
            let id = next.strip;
            self.line.update(id, |s| s.status.clear());
        }
    }

    /// Something a delegated agent did, for the page of the call that sent
    /// it off.
    pub fn sub(&mut self, event: &AgentEvent) {
        if let AgentEvent::ToolResult(r) = event
            && self.calls.iter().any(|c| c.id == r.call_id)
        {
            return self.result(r);
        }
        let part = match event {
            AgentEvent::TextDelta(t) => Part::Said(t.clone()),
            AgentEvent::ReasoningDelta(t) => Part::Thought(t.clone()),
            AgentEvent::ToolCallDetected(c) => {
                let (kind, title) = describe(c);
                Part::Note(format!("{}: {title}", kind.word()))
            }
            AgentEvent::ToolResult(r) => {
                let end = ending(None, &r.output);
                if !end.failed {
                    return;
                }
                let first = end.page.iter().find_map(|l| match l {
                    PageLine::Code(t) if !t.trim().is_empty() => Some(t.trim().to_string()),
                    _ => None,
                });
                Part::Warning(format!("failed: {}", first.unwrap_or_default()))
            }
            AgentEvent::Error(t) | AgentEvent::Warning(t) => Part::Warning(t.clone()),
            AgentEvent::TurnPaused(t) | AgentEvent::Info(t) => Part::Note(t.clone()),
            _ => return,
        };
        let running = self
            .calls
            .iter_mut()
            .rev()
            .find(|c| !c.next && c.call.as_ref().is_some_and(|c| delegates(&c.name)));
        match running {
            Some(call) => {
                append(&mut call.log, part);
                call.log_dirty = true;
            }
            None => self.add(part),
        }
    }

    // ---- approvals -----------------------------------------------------

    /// Holds the strip an approval is about, or a new one when the call
    /// isn't on the line (another agent's, or the person's own command).
    /// `change` fills in what is asked.
    pub fn hold(&mut self, call_id: Option<&str>, new: Strip, change: impl FnOnce(&mut Strip)) -> Id {
        let known = self.calls.iter_mut().find(|c| Some(c.id.0.as_str()) == call_id);
        let id = match known {
            Some(call) => {
                call.next = false;
                call.strip
            }
            None => {
                let (id, when) = (self.id(), self.number());
                self.line.put(Strip { id, when, phase: self.phase(), ..new });
                if let Some(call_id) = call_id {
                    self.calls.push(Call {
                        id: ToolCallId(call_id.to_string()),
                        strip: id,
                        call: None,
                        started: Instant::now(),
                        next: false,
                        log: Vec::new(),
                        log_dirty: false,
                    });
                }
                id
            }
        };
        self.line.update(id, |s| {
            change(s);
            s.state = State::Held;
        });
        // Whatever was being read, this comes first.
        self.line.close();
        id
    }

    /// The answer. `None` when someone else gave it (the editor).
    pub fn answered(&mut self, id: Id, signed: Option<bool>, note: Option<&str>) {
        let clock = self.clock.clone();
        let call = self.calls.iter_mut().find(|c| c.strip == id);
        // What it takes from here is the call's own time.
        let waits = call
            .map(|c| c.started = Instant::now())
            .is_some();
        if signed.is_none() && !waits {
            self.line.remove(id);
            return;
        }
        self.line.update(id, |s| {
            s.actions.clear();
            s.signed = signed == Some(true);
            s.status.clear();
            s.state = match signed {
                Some(false) => State::SentBack,
                _ if waits => State::Running,
                _ => {
                    s.status = format!("signed {clock}").trim_end().to_string();
                    State::Done
                }
            };
            if let Some(text) = note {
                let line = first_change(&s.page);
                s.notes.push(Note { line, text: text.to_string(), by_operator: true });
            }
        });
    }

    // ---- plans ---------------------------------------------------------

    pub fn tasks(&mut self, tasks: Vec<Task>) {
        self.task_list = tasks;
        self.sync_tasks();
    }

    fn sync_tasks(&mut self) {
        let running = self.is_running();
        let total = self.task_list.len();
        let items = self.task_list.iter().map(|t| Item {
            key: format!("{} {}", t.id, t.text),
            kind: Kind::Plan,
            title: t.text.clone(),
            state: match t.status {
                TaskStatus::InProgress if running => State::Running,
                TaskStatus::Done => State::Done,
                _ => State::Planned,
            },
            status: match t.status {
                TaskStatus::Done => self.clock.clone(),
                TaskStatus::InProgress if !running => "started".into(),
                _ => format!("task {} of {total}", t.id),
            },
            page: Vec::new(),
        });
        let items = items.collect();
        let old = std::mem::take(&mut self.tasks);
        self.tasks = self.sync(old, items);
    }

    pub fn mission(&mut self, plan: &MissionPlan) {
        let total = plan.steps.len();
        let items = plan.steps.iter().map(|s| Item {
            key: format!("{} {}", s.id, s.task),
            kind: Kind::Member(s.member.clone()),
            title: s.task.clone(),
            state: match s.status {
                StepStatus::Pending => State::Planned,
                StepStatus::Verified => State::Done,
                StepStatus::Failed => State::Failed,
            },
            status: match s.status {
                StepStatus::Pending => format!("step {} of {total}", s.id),
                StepStatus::Verified => "verified".into(),
                StepStatus::Failed => "check failed".into(),
            },
            page: s.notes.iter().flat_map(|n| prose(n)).collect(),
        });
        let items = items.collect();
        let old = std::mem::take(&mut self.mission);
        self.mission = self.sync(old, items);
    }

    /// Brings a list's strips in step with the list. What was planned and
    /// is no longer on it goes; what was finished stays as a record.
    fn sync(&mut self, old: Vec<Planned>, items: Vec<Item>) -> Vec<Planned> {
        for gone in old.iter().filter(|p| !items.iter().any(|i| i.key == p.key)) {
            if self.line.get(gone.strip).is_some_and(|s| matches!(s.state, State::Planned | State::Running)) {
                self.line.remove(gone.strip);
            }
        }
        let running = self.is_running();
        let mut out = Vec::new();
        for item in items {
            let known = old.iter().find(|p| p.key == item.key).map(|p| p.strip);
            // Finished before this conversation was opened: not news.
            if known.is_none() && item.state == State::Done && !running {
                continue;
            }
            let strip = known.unwrap_or_else(|| self.id());
            let was = self.line.get(strip);
            let same = was.is_some_and(|s| s.state == item.state && s.state == State::Done);
            if !same {
                let when = match was.map(|s| s.when.clone()).filter(|w| !w.is_empty()) {
                    None if !item.state.above() => self.number(),
                    when => when.unwrap_or_default(),
                };
                self.line.put(Strip {
                    when,
                    status: item.status,
                    phase: Some(item.title.clone()),
                    page: item.page,
                    ..Strip::new(strip, item.state, item.kind, item.title)
                });
            }
            out.push(Planned { key: item.key, strip });
        }
        out
    }

    /// Messages waiting for the reply in progress to end.
    pub fn queue(&mut self, queued: &VecDeque<String>) {
        for id in std::mem::take(&mut self.queued) {
            self.line.remove(id);
        }
        for text in queued {
            let id = self.id();
            self.line.put(Strip {
                status: "queued".into(),
                page: prose(text),
                ..Strip::new(id, State::Planned, Kind::Ask, first_line(text))
            });
            self.queued.push(id);
        }
    }

    // ---- history -------------------------------------------------------

    /// Rebuilds the line from a saved conversation, so a resumed one is
    /// visible instead of starting blank with invisible context.
    pub fn restore(&mut self, history: &[Message]) {
        let clock = std::mem::take(&mut self.clock);
        for message in history {
            match message.role {
                Role::System => {}
                // Images the agent showed the model aren't something the
                // user said.
                Role::User if !message.starts_turn() => {}
                Role::User => {
                    self.finish();
                    let whole = message.text_content();
                    // Notes for the model (what `/test` said, say) go in
                    // front of the message, in brackets.
                    let said = whole.starts_with('(').then(|| whole.split_once(")\n\n")).flatten();
                    self.turn(said.map_or(whole.as_str(), |(_, said)| said), &whole);
                }
                Role::Assistant => {
                    for block in &message.content {
                        match block {
                            ContentBlock::Text(t) if !t.is_empty() => self.add(Part::Said(t.clone())),
                            ContentBlock::ToolCall(call) => self.call(call),
                            _ => {}
                        }
                    }
                }
                Role::Tool => {
                    for block in &message.content {
                        if let ContentBlock::ToolResult(r) = block {
                            self.result(r);
                        }
                    }
                }
            }
        }
        self.finish();
        self.clock = clock;
    }

    // ---- the open strip ------------------------------------------------

    /// Everything that depends on time or on what arrived since the last
    /// frame. Call before drawing.
    pub fn refresh(&mut self) {
        let show = self.show_reasoning;
        for turn in self.turns.iter_mut().filter(|t| t.dirty) {
            turn.dirty = false;
            let lines = page(&turn.parts, show);
            let steps = match turn.steps {
                0 => String::new(),
                1 => "1 step".into(),
                n => format!("{n} steps"),
            };
            self.line.update(turn.id, |s| (s.page, s.amount) = (lines, steps));
        }
        for call in self.calls.iter_mut().filter(|c| c.log_dirty) {
            call.log_dirty = false;
            let lines = page(&call.log, show);
            self.line.update(call.strip, |s| s.page = lines);
        }
        if let Some(turn) = self.turns.last() {
            let empty = self.line.get(turn.id).is_none_or(|s| s.page.is_empty());
            self.line.rest_on((!empty).then_some(turn.id));
            if turn.running {
                let status = format!("working, {}", duration(turn.started.elapsed()));
                self.line.update(turn.id, |s| s.status = status);
            }
        }
        for call in self.calls.iter().filter(|c| !c.next) {
            let took = call.started.elapsed();
            if took.as_secs() > 1 && self.line.get(call.strip).is_some_and(|s| s.state == State::Running) {
                self.line.update(call.strip, |s| s.status = duration(took));
            }
        }
        let open = self.open_id();
        if open != self.drawn {
            self.drawn = open;
            let latest = self.turns.last().filter(|t| Some(t.id) == open);
            self.follow = !self.line.is_chosen() && latest.is_some_and(|t| !t.from_top);
            self.scroll.offset = 0;
        }
        if self.follow {
            self.scroll.offset = usize::MAX;
        }
    }

    pub fn toggle_reasoning(&mut self) {
        self.show_reasoning = !self.show_reasoning;
        self.turns.iter_mut().for_each(|t| t.dirty = true);
        self.calls.iter_mut().filter(|c| !c.log.is_empty()).for_each(|c| c.log_dirty = true);
    }

    fn open_id(&self) -> Option<Id> {
        self.line.listed().map(|f| f.id).or_else(|| self.line.open().map(|s| s.id))
    }

    /// Scrolls the open page. Reading back makes it the chosen strip, which
    /// gives its page the whole window and stops it following new text.
    pub fn scroll_by(&mut self, rows: isize) {
        self.follow = false;
        let last = self.scroll.total.saturating_sub(self.scroll.shown);
        let to = self.scroll.offset.min(last).saturating_add_signed(rows);
        // The end is wherever it is once drawn: the page may have less room
        // by then, and its last line must still be on screen.
        self.scroll.offset = if rows > 0 && to >= last { usize::MAX } else { to };
        if self.line.signable().is_none()
            && !self.line.is_chosen()
            && let Some(id) = self.open_id()
        {
            self.line.choose(id);
        }
    }

    pub fn scroll_page(&mut self, down: bool) {
        if self.open_id().is_none() {
            return self.go(true);
        }
        let rows = self.scroll.shown.saturating_sub(1).max(1) as isize;
        self.scroll_by(if down { rows } else { -rows });
    }

    /// An arrow key: scrolls the open page, and at its end opens the strip
    /// after it.
    pub fn arrow(&mut self, down: bool) {
        let last = self.scroll.total.saturating_sub(self.scroll.shown);
        let at = self.scroll.offset.min(last);
        let more = if down { at < last } else { at > 0 };
        if self.open_id().is_some() && more {
            self.scroll_by(if down { STEP as isize } else { -(STEP as isize) });
        } else {
            self.go(down);
        }
    }

    /// Opens the strip under (or above) the open one.
    pub fn go(&mut self, down: bool) {
        let ids = self.line.ids();
        let at = self.open_id().and_then(|id| ids.iter().position(|i| *i == id));
        let to = match (at, down) {
            (Some(i), true) => i + 1,
            (Some(i), false) => match i.checked_sub(1) {
                Some(i) => i,
                None => return,
            },
            // Nothing open: start at the now line.
            (None, true) => self.line.planned().len() + self.line.held().len(),
            (None, false) => match self.line.planned().len().checked_sub(1) {
                Some(i) => i,
                None => return,
            },
        };
        if let Some(id) = ids.get(to) {
            self.line.choose(*id);
        }
    }

    /// Back to the newest. `false` when already there.
    pub fn close(&mut self) -> bool {
        if !self.line.is_chosen() {
            return false;
        }
        self.line.close();
        self.drawn = None;
        true
    }

    /// Enter with nothing typed: puts a listed fold's strips on the line.
    pub fn unfold(&mut self) {
        self.line.unfold();
    }

    /// Opens the latest reply as if it had been chosen, for one that is
    /// there to be read: a diff.
    pub fn choose_latest(&mut self) {
        self.refresh();
        if let Some(turn) = self.turns.last() {
            self.line.choose(turn.id);
        }
    }
}

/// The page line a margin note belongs to: the first change, or the top.
fn first_change(page: &[PageLine]) -> usize {
    page.iter()
        .position(|l| matches!(l, PageLine::Added(..) | PageLine::Removed(..)))
        .unwrap_or(0)
}
