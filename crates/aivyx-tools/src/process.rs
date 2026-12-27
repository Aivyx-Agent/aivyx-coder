//! Process-execution helpers shared by `run_command` and `run_shell`: race a
//! concurrent, memory-bounded stdout/stderr drain against a timeout and
//! cancellation, killing the whole process group on either, then format
//! tail-truncated output.

use std::collections::VecDeque;
use std::process::ExitStatus;
use std::time::Duration;

use aivyx_types::ToolOutput;
use tokio::io::{AsyncRead, AsyncReadExt};

use crate::ToolError;

/// Per-stream cap on captured output — tail-truncated (keep the *last* N
/// bytes), not head-truncated like `grep`/`glob`'s match caps: the
/// actionable signal in build/test output (the actual failing test, the
/// final compiler error) is almost always at the end.
pub(crate) const MAX_OUTPUT_BYTES: usize = 50 * 1024;

/// A single named, pre-configured command — used both as `run_command`'s
/// full menu and as `run_shell`'s auto-allow tier (an exact `(program,
/// args)` match skips the confirmation prompt entirely).
#[derive(Debug, Clone)]
pub struct CommandSpec {
    pub name: String,
    pub program: String,
    pub args: Vec<String>,
    pub timeout: Duration,
}

/// Scrubs a command's output of secret values *before* it is cut to
/// `MAX_OUTPUT_BYTES`, so a value straddling the cut leaves no fragment.
pub struct OutputScrub<'a> {
    pub scrubber: &'a aivyx_secrets::Scrubber,
}

impl<'a> OutputScrub<'a> {
    pub fn new(scrubber: &'a aivyx_secrets::Scrubber) -> Self {
        Self { scrubber }
    }

    /// How much more than the cap a drain keeps, so a value cut at its
    /// front is recognisable as a fragment and dropped.
    fn margin(&self) -> usize {
        self.scrubber.edge_margin()
    }

    /// What a drain read, scrubbed and cut to the cap, with the true total
    /// adjusted so the truncation marker still counts what was dropped.
    fn finish(&self, (data, total): (Vec<u8>, usize)) -> (Vec<u8>, usize) {
        use aivyx_secrets::Keep;
        let drain_cut = total > data.len();
        let text = self.scrubber.scrub_str(&String::from_utf8_lossy(&data));
        let scrubbed_len = text.len();
        // A fragment of a value cut by the drain sits within the first
        // `margin` bytes (no match precedes it, so scrubbing left them alone).
        let text = if drain_cut {
            self.scrubber.strip_leading_fragment(&text, self.margin())
        } else {
            &text
        };
        let kept = self.scrubber.cut_scrubbed(text, MAX_OUTPUT_BYTES, Keep::Tail, "");
        // `total - data.len()` bytes were cut by the drain, the rest by us.
        let total = total - data.len() + scrubbed_len;
        (kept.into_bytes(), total)
    }

    /// Scrubs `text` that a reader may have cut at its start (`head_dropped`)
    /// and cuts it to `MAX_OUTPUT_BYTES`, keeping the end.
    pub(crate) fn scrub_tail(&self, text: &str, head_dropped: bool) -> String {
        use aivyx_secrets::Keep;
        let scrubbed = self.scrubber.scrub_str(text);
        let scrubbed = if head_dropped {
            self.scrubber.strip_leading_fragment(&scrubbed, self.margin())
        } else {
            &scrubbed
        };
        self.scrubber.cut_scrubbed(scrubbed, MAX_OUTPUT_BYTES, Keep::Tail, "")
    }
}

enum RunOutcome {
    /// The output is in the drains (`take_drained`).
    Exited { status: ExitStatus },
    TimedOut,
    Cancelled,
}

/// One output stream being read by its own task (see `run`).
type Drain = futures::future::MaybeDone<tokio::task::JoinHandle<(Vec<u8>, usize)>>;

/// How long a timed-out command's output may take to arrive once its
/// group is killed.
const TIMED_OUT_DRAIN_GRACE: Duration = Duration::from_secs(2);

/// What a drain read, or nothing if it hasn't finished — in which case
/// its task is stopped, so it can't outlive the call.
fn take_drained(drain: &mut Drain) -> (Vec<u8>, usize) {
    if let futures::future::MaybeDone::Future(handle) = drain {
        handle.abort();
        return Default::default();
    }
    std::pin::Pin::new(drain).take_output().and_then(Result::ok).unwrap_or_default()
}

const TIMED_OUT: &str = "command timed out after";

/// Whether a command's error says that it ran out of time, rather than that
/// it never ran.
pub fn timed_out(error: &str) -> bool {
    error.contains(TIMED_OUT)
}

/// The error a timed-out command gives the model: the timeout, then the
/// tail of what it printed until it was killed, in `format_output`'s
/// layout. A hang usually names itself there (cargo's `test … has been
/// running for over 60 seconds`, a last progress line).
fn timed_out_message(
    timeout: Duration,
    stdout: (Vec<u8>, usize),
    stderr: (Vec<u8>, usize),
) -> String {
    let lead = format!("{TIMED_OUT} {:.0}s and was killed", timeout.as_secs_f64());
    if stdout.1 == 0 && stderr.1 == 0 {
        return format!("{lead}; it printed nothing before then.");
    }
    format!(
        "{lead}. Its output until then, which may show what it was stuck on:\n--- stdout ---\n{}\n\
         --- stderr ---\n{}",
        format_stream(stdout.0, stdout.1),
        format_stream(stderr.0, stderr.1)
    )
}

/// Held by the caller of [`die_with_parent`] for as long as the command's
/// group should be watched. Dropping it (or aivyx-coder dying, which closes
/// it) tells the group's watcher to kill the group.
pub struct ParentDeathGuard {
    #[cfg(target_os = "linux")]
    _write_end: std::os::fd::OwnedFd,
    // Kept open until the guard drops: the command's children are forked
    // from this process after the pre-exec closure is registered.
    #[cfg(target_os = "linux")]
    _read_end: std::os::fd::OwnedFd,
}

/// Makes `command`'s child die when aivyx-coder does, even when coder is
/// killed outright (`SIGKILL` of its process group, as an editor stops an
/// agent server). Each command leads a process group of its own, so the
/// group kill that reaches coder never reaches it. Linux only; elsewhere a
/// no-op.
///
/// In the child, before `exec` (after the confiner's own pre-exec steps):
/// `PR_SET_PDEATHSIG` kills the command itself when coder dies (checking the
/// parent has not already gone). With `watch_group`, a small watcher process
/// left in the command's group also kills the whole group when coder is
/// gone, because a shell that did not `exec` its last command leaves that
/// command running when only the shell is killed. The watcher blocks reading
/// a pipe whose write end only coder holds (the returned guard): coder dying
/// closes it, with no polling and no pid to get reused, and it works under
/// the sandbox, which stops confined processes from signalling coder.
/// (The watcher is forked after the confiner's own pre-exec steps, which the
/// callers have already registered, so it sits in the command's sandbox and
/// group: a command that deliberately kills it only defeats this cleanup for
/// the one case of coder being killed outright.) The
/// watcher closes every other descriptor (the command's pipes and the
/// spawn's status pipe must not stay open), and it ends with the group when
/// the command is done. The death signal follows the parent *thread*: spawn
/// from a runtime worker, not a short-lived blocking-pool thread.
pub fn die_with_parent(
    command: &mut tokio::process::Command,
    watch_group: bool,
) -> Option<ParentDeathGuard> {
    #[cfg(target_os = "linux")]
    {
        use std::os::fd::{FromRawFd as _, OwnedFd};
        let mut fds = [0 as libc::c_int; 2];
        let watch = watch_group && unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } == 0;
        let (read_fd, write_fd) = (fds[0], fds[1]);
        // SAFETY: the closure runs in the forked child and uses only
        // async-signal-safe calls (prctl, getppid, fork, close, read, killpg,
        // _exit), with no allocation.
        let parent = unsafe { libc::getpid() };
        unsafe {
            command.pre_exec(move || {
                if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL as libc::c_ulong, 0, 0, 0) != 0
                    || libc::getppid() != parent
                {
                    return Err(std::io::Error::from_raw_os_error(libc::EOWNERDEAD));
                }
                if watch {
                    match libc::fork() {
                        -1 => return Err(std::io::Error::last_os_error()),
                        0 => {
                            // Keep only the read end, as descriptor 3 (the
                            // command's pipes and the spawn's status pipe must
                            // not stay open here); everything else goes.
                            if read_fd != 3 {
                                libc::dup2(read_fd, 3);
                            }
                            libc::close(0);
                            libc::close(1);
                            libc::close(2);
                            if libc::syscall(libc::SYS_close_range, 4u32, u32::MAX, 0u32) != 0 {
                                for fd in 4..4096 {
                                    libc::close(fd);
                                }
                            }
                            let mut byte = 0u8;
                            // Returns 0 (end of file) once coder, the only
                            // holder of the write end, is gone.
                            while libc::read(3, (&mut byte as *mut u8).cast(), 1) > 0 {}
                            libc::killpg(libc::getpgrp(), libc::SIGKILL);
                            libc::_exit(0);
                        }
                        _ => {}
                    }
                }
                Ok(())
            });
        }
        if watch {
            // SAFETY: both descriptors were just created by pipe2 and are
            // owned only here.
            return Some(unsafe {
                ParentDeathGuard {
                    _write_end: OwnedFd::from_raw_fd(write_fd),
                    _read_end: OwnedFd::from_raw_fd(read_fd),
                }
            });
        }
        None
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (command, watch_group);
        None
    }
}

/// Runs an already-built (and already-confined, if applicable) command,
/// returning formatted output. A non-zero exit is normal `Ok` output — a
/// failing test/build run is expected, informative verification-loop
/// information, not a tool-level failure. `Err` is reserved for the tool
/// failing to run the command at all (spawn failure, timeout, cancellation).
///
/// The command runs in its own process group, and the whole group is
/// killed as soon as the direct child exits, times out, is cancelled, or
/// this future is dropped (see `ProcessGroup`): nothing it backgrounded
/// (`cargo run &`, a daemonised grandchild) outlives the tool call, and a
/// background job still holding the stdout/stderr pipes can't keep the
/// call waiting until the timeout.
///
/// With `scrub` (a call that used secrets) the output is scrubbed of secret
/// values before it is cut to size, so a value cut by the cap leaves no
/// fragment. Pass `ctx.output_scrub().as_ref()`; there is no default, so a
/// new caller has to decide.
pub async fn run(
    mut command: tokio::process::Command,
    timeout: Duration,
    cancellation: tokio_util::sync::CancellationToken,
    scrub: Option<&OutputScrub<'_>>,
) -> Result<ToolOutput, ToolError> {
    let drain_cap = MAX_OUTPUT_BYTES + scrub.map_or(0, OutputScrub::margin);
    let finish = |drained: (Vec<u8>, usize)| match scrub {
        Some(s) => s.finish(drained),
        None => drained,
    };
    // Makes the child its own process-group leader (`LandlockConfiner`
    // already does; `NoopConfiner` doesn't), so the group can be killed
    // as a whole instead of only the direct child.
    command.process_group(0);
    let _watch = die_with_parent(&mut command, true);

    let mut child = command
        .spawn()
        .map_err(|err| ToolError::ExecutionFailed(format!("failed to start command: {err}")))?;
    let mut group = ProcessGroup::of(&child);

    // Piped handles are taken separately from `child` itself, so `child`
    // stays available for killing after the race below.
    let stdout = child.stdout.take().expect("stdout was piped");
    let stderr = child.stderr.take().expect("stderr was piped");

    // Draining concurrently with waiting (rather than after `.wait()`
    // returns) avoids a deadlock: if the child fills its stdout/stderr OS
    // pipe buffer (commonly 64KB) before exiting, it blocks writing to a
    // full pipe while we'd be blocked in `.wait()` not yet reading it.
    //
    // Must be `futures::future::join` (an actual `Future` value that stays
    // unpolled until `select!` polls it), not `tokio::join!` — that macro
    // drives both reads to completion on its own statement, before control
    // ever reaches `select!`, which would defeat the race against the
    // timeout/cancellation branches below entirely.
    //
    // Spawned rather than polled inside `select!`, so what they read
    // survives a timeout: the output up to then is what says *why* a
    // command hung. Live finding (2026-11-15, recipe bench run): the
    // model's own code looped forever, every `cargo test` was killed at
    // the timeout, and the model was told only "timed out" four times —
    // while cargo had printed `test … has been running for over 60
    // seconds`, naming the culprits.
    // `MaybeDone` keeps a finished drain's result until it is taken, so a
    // drain that finished before a timeout is neither polled again nor
    // lost.
    let mut stdout_drain =
        futures::future::maybe_done(tokio::spawn(drain_capped_tail(stdout, drain_cap)));
    let mut stderr_drain =
        futures::future::maybe_done(tokio::spawn(drain_capped_tail(stderr, drain_cap)));
    // Once the direct child exits, kill the rest of its group: whatever
    // it left behind holds no claim on the call, and killing it closes
    // any pipe ends it inherited, so the drains above can finish.
    let reap = async {
        let status = child.wait().await;
        group.kill();
        status
    };

    let outcome = tokio::select! {
        (_, status) = futures::future::join(
            futures::future::join(&mut stdout_drain, &mut stderr_drain),
            reap,
        ) => {
            let status = status
                .map_err(|err| ToolError::ExecutionFailed(format!("failed to reap command: {err}")))?;
            RunOutcome::Exited { status }
        }
        _ = tokio::time::sleep(timeout) => RunOutcome::TimedOut,
        _ = cancellation.cancelled() => RunOutcome::Cancelled,
    };
    if !matches!(outcome, RunOutcome::Exited { .. }) {
        group.kill();
        let _ = child.wait().await;
    }

    match outcome {
        RunOutcome::Exited { status } => Ok(ToolOutput::Ok(format_output(
            status,
            finish(take_drained(&mut stdout_drain)),
            finish(take_drained(&mut stderr_drain)),
        ))),
        RunOutcome::TimedOut => {
            // The group is dead, so its pipe ends are closed and the drains
            // finish; a process that escaped the group could still hold
            // one, hence the grace period rather than an unbounded wait.
            let _ = tokio::time::timeout(
                TIMED_OUT_DRAIN_GRACE,
                futures::future::join(&mut stdout_drain, &mut stderr_drain),
            )
            .await;
            Err(ToolError::ExecutionFailed(timed_out_message(
                timeout,
                finish(take_drained(&mut stdout_drain)),
                finish(take_drained(&mut stderr_drain)),
            )))
        }
        RunOutcome::Cancelled => {
            take_drained(&mut stdout_drain);
            take_drained(&mut stderr_drain);
            Err(ToolError::ExecutionFailed("command was cancelled".to_string()))
        }
    }
}

/// What the model is told when a sandboxed command fails with a
/// permission error: it can't otherwise tell a failure the sandbox
/// caused from a real bug, and "fixes" the code to work around its own
/// environment (a live run did exactly that to a project's justfile
/// search, which failed only because `/tmp` isn't listable confined).
///
/// Written as numbered rules, the instruction first: a small model (live
/// run, Qwen3.5-9B, 2026-10-21) read the earlier prose version, said in
/// its own reasoning that the sandbox was the cause, and then patched the
/// search to skip unreadable directories and edited the test anyway. It
/// was working towards "make the tests pass", so the note also says
/// leaving the failure is the right result.
pub const SANDBOX_DENIAL_NOTE: &str = "note from aivyx-coder -- SANDBOX. This command ran \
     inside aivyx-coder's sandbox and its output shows a permission error. The sandbox lets \
     commands read only the project and the system/toolchain directories (not /tmp or /, not \
     even to list them), write only the project and a private TMPDIR, and blocks some system \
     calls. A failure caused by the sandbox is NOT a bug in this project. Rules:\n\
     1. Do not change any code or test to make it pass: no skipping unreadable directories, \
     no ignoring the error, no editing the test.\n\
     2. Leave that failure as it is. It is not part of your task: leaving it failing is the \
     right result.\n\
     3. Fix any other failures, then name the sandbox-caused one in your final answer. The \
     user can widen access ([sandbox] extra_read_paths or share_system_tmp in config.toml) \
     or skip that test.";

/// The short line every other failed sandboxed run gets. A test can
/// swallow the error the sandbox caused (just's `search::tests::not_found`
/// prints only "No justfile found error was expected"), so a permission
/// error in the output can't be the only trigger. Same rule as
/// `SANDBOX_DENIAL_NOTE`, kept conditional: most failures are real.
pub const SANDBOX_FAILURE_NOTE: &str = "note from aivyx-coder -- SANDBOX. This command ran \
     inside aivyx-coder's sandbox: no reading outside the project and the system/toolchain \
     directories (not /tmp or /, not even to list them), no writing outside the project and \
     its TMPDIR. If a failure could come from that (for example a test that reads /tmp, $HOME \
     or a directory above the project), it is not a bug: do not change code or tests to get \
     around it. Leave it failing and name it in your final answer.";

/// The note a sandboxed run gets, if any: none when it succeeded,
/// `SANDBOX_DENIAL_NOTE` when it failed with a permission error in its
/// output, `SANDBOX_FAILURE_NOTE` when it failed otherwise.
pub fn sandbox_note(failed: bool, saw_permission_error: bool) -> Option<&'static str> {
    match (failed, saw_permission_error) {
        (false, _) => None,
        (true, true) => Some(SANDBOX_DENIAL_NOTE),
        (true, false) => Some(SANDBOX_FAILURE_NOTE),
    }
}

/// Whether command output mentions a permission error (`EACCES` from
/// Landlock, `EPERM` from seccomp) in any of the usual spellings.
pub fn mentions_permission_error(text: &str) -> bool {
    const MARKERS: &[&str] = &[
        "Permission denied",
        "PermissionDenied",
        "permission denied",
        "Operation not permitted",
        "os error 13",
        "EACCES",
        "EPERM",
    ];
    MARKERS.iter().any(|marker| text.contains(marker))
}

/// `run` for a command the model chose (`run_command`, `run_shell`):
/// when it ran sandboxed (`aivyx_sandbox::is_sandboxed`) and failed,
/// `sandbox_note`'s note is appended.
pub async fn run_noting_sandbox(
    command: tokio::process::Command,
    timeout: Duration,
    cancellation: tokio_util::sync::CancellationToken,
    scrub: Option<&OutputScrub<'_>>,
) -> Result<ToolOutput, ToolError> {
    let sandboxed = aivyx_sandbox::is_sandboxed(&command);
    let output = run(command, timeout, cancellation, scrub).await?;
    Ok(match output {
        ToolOutput::Ok(text) if sandboxed => match note_for_output(&text) {
            Some(note) => ToolOutput::Ok(format!("{text}\n--- {note}")),
            None => ToolOutput::Ok(text),
        },
        other => other,
    })
}

/// `sandbox_note` for `format_output`'s text: failed per its first line.
fn note_for_output(text: &str) -> Option<&'static str> {
    let failed = text.lines().next().is_some_and(|first| first.ends_with("(failed)"));
    sandbox_note(failed, mentions_permission_error(text))
}

/// `Command::output` for a confined command: spawns `command` as the
/// leader of its own process group, collects whatever stdout/stderr the
/// caller piped (an unpiped stream comes back empty; stdin is the
/// caller's to set, normally `Stdio::null()`), and kills the group as soon
/// as the direct child exits, or when this future is dropped (a timeout
/// or cancellation around it). Like `run`, it doesn't wait for a
/// background job that still holds the pipes.
pub async fn output_in_group(
    mut command: tokio::process::Command,
) -> std::io::Result<std::process::Output> {
    command.process_group(0);
    let _watch = die_with_parent(&mut command, true);
    let mut child = command.spawn()?;
    let mut group = ProcessGroup::of(&child);
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();

    let read_all = |stream: Option<Box<dyn AsyncRead + Unpin + Send>>| async move {
        let mut buf = Vec::new();
        if let Some(mut stream) = stream {
            let _ = stream.read_to_end(&mut buf).await;
        }
        buf
    };
    let reap = async {
        let status = child.wait().await;
        group.kill();
        status
    };
    let ((stdout, stderr), status) = futures::future::join(
        futures::future::join(
            read_all(stdout.map(|s| Box::new(s) as Box<dyn AsyncRead + Unpin + Send>)),
            read_all(stderr.map(|s| Box::new(s) as Box<dyn AsyncRead + Unpin + Send>)),
        ),
        reap,
    )
    .await;
    Ok(std::process::Output {
        status: status?,
        stdout,
        stderr,
    })
}

/// `output_in_group`, bounded: gives up (killing the group) after
/// `timeout` with `ErrorKind::TimedOut`, or when `cancellation` fires
/// with `ErrorKind::Interrupted`. For short confined probes (a tool's
/// preflight checks) that would otherwise wait on a hung program until
/// the whole turn is dropped.
pub async fn output_in_group_bounded(
    command: tokio::process::Command,
    timeout: Duration,
    cancellation: &tokio_util::sync::CancellationToken,
) -> std::io::Result<std::process::Output> {
    tokio::select! {
        output = tokio::time::timeout(timeout, output_in_group(command)) => {
            output.unwrap_or_else(|_| Err(std::io::ErrorKind::TimedOut.into()))
        }
        _ = cancellation.cancelled() => Err(std::io::ErrorKind::Interrupted.into()),
    }
}

/// How long a tool's confined preflight probe (`gh auth status`, `git
/// rev-parse`, `git branch --show-current`) may take.
pub(crate) const PREFLIGHT_TIMEOUT: Duration = Duration::from_secs(30);

/// The process group a spawned command leads, recorded right after
/// `spawn()` (`Child::id()` is gone once the child has been reaped).
/// `kill` sends `SIGKILL` to the whole group, once; dropping a
/// `ProcessGroup` that hasn't been killed yet kills it, so a call that
/// ends any way at all (finished, timed out, cancelled, its future
/// dropped, its owner torn down) takes everything it started with it.
///
/// The command must actually lead the group: spawned with
/// `.process_group(0)` (or `setsid()`), which `LandlockConfiner` does for
/// every confined command and the helpers here do for `NoopConfiner`
/// too. A `kill` on a pid that leads no group is a harmless `ESRCH`. Kill
/// promptly once the leader is reaped: the number is only reserved while
/// some member of the group is alive.
#[derive(Debug)]
pub struct ProcessGroup {
    pgid: Option<u32>,
}

impl ProcessGroup {
    pub fn of(child: &tokio::process::Child) -> Self {
        let pgid = child.id();
        if let Some(pgid) = pgid {
            live_groups().insert(pgid);
        }
        Self { pgid }
    }

    /// Kills the group if it hasn't been killed already.
    pub fn kill(&mut self) {
        if let Some(pgid) = self.pgid.take() {
            live_groups().remove(&pgid);
            kill_process_group(pgid);
        }
    }
}

/// Every group a `ProcessGroup` still owns, so they can be killed even when
/// the owners never get dropped — the process ending on a signal.
static LIVE_GROUPS: std::sync::Mutex<std::collections::BTreeSet<u32>> =
    std::sync::Mutex::new(std::collections::BTreeSet::new());

fn live_groups() -> std::sync::MutexGuard<'static, std::collections::BTreeSet<u32>> {
    LIVE_GROUPS.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Kills every process group a `ProcessGroup` still owns. For a process
/// about to exit on a signal (`SIGTERM`, or `SIGHUP` when its terminal
/// goes away): it never unwinds, so no `ProcessGroup` is dropped, and a
/// running command — a test binary stuck in a loop — would otherwise
/// outlive it indefinitely, reparented to init.
pub fn kill_all_process_groups() {
    let groups = std::mem::take(&mut *live_groups());
    for pgid in groups {
        kill_process_group(pgid);
    }
}

impl Drop for ProcessGroup {
    fn drop(&mut self) {
        self.kill();
    }
}

/// Sends `SIGKILL` to process group `pgid` (see `ProcessGroup`). With the
/// `sandbox-backend` feature this is `aivyx-confine`'s own
/// `kill_process_group`; without it that function is a no-op (its
/// `NoopConfiner` never makes a group), but the helpers here still put
/// every command in one, so this sends the signal itself. Failures (the
/// group is already gone) are ignored.
pub fn kill_process_group(pgid: u32) {
    #[cfg(all(feature = "sandbox-backend", target_os = "linux"))]
    {
        let _ = aivyx_sandbox::kill_process_group(pgid);
    }
    #[cfg(not(all(feature = "sandbox-backend", target_os = "linux")))]
    {
        // Same validation as aivyx-confine's: never 0 (our own group) or
        // a value that isn't a positive pid_t.
        if let Ok(pgid) = libc::pid_t::try_from(pgid)
            && pgid > 0
        {
            // SAFETY: plain syscall with a validated, positive group id.
            unsafe {
                libc::killpg(pgid, libc::SIGKILL);
            }
        }
    }
}

/// Reads `reader` to completion, keeping only the *last* `cap` bytes seen
/// (evicting older bytes as new ones arrive, via a `VecDeque` used as a
/// ring buffer) rather than accumulating everything before truncating at
/// the end. This bounds memory throughout the *entire* read — a command
/// like `yes` or `cat /dev/zero` can no longer exhaust memory in the
/// seconds before a timeout fires — while still preserving Phase 4's
/// deliberate tail-truncation behavior (the actionable signal in build/test
/// output is almost always at the end). Returns the capped bytes plus the
/// true total byte count, so the caller can still report how much was cut.
///
/// Deliberately not `.take(cap)`: that stops *reading* once the cap is hit,
/// which would leave the underlying pipe undrained — the child would then
/// block writing to a full pipe, reintroducing the exact deadlock the
/// concurrent-drain design exists to avoid. This keeps reading (and
/// discarding the oldest bytes) for as long as the child keeps producing
/// output.
async fn drain_capped_tail(mut reader: impl AsyncRead + Unpin, cap: usize) -> (Vec<u8>, usize) {
    let mut buf: VecDeque<u8> = VecDeque::with_capacity(cap.min(64 * 1024));
    let mut scratch = [0u8; 8192];
    let mut total = 0usize;

    loop {
        match reader.read(&mut scratch).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                total += n;
                buf.extend(scratch[..n].iter().copied());
                if buf.len() > cap {
                    let excess = buf.len() - cap;
                    buf.drain(0..excess);
                }
            }
        }
    }

    (buf.into_iter().collect(), total)
}

fn format_output(status: ExitStatus, stdout: (Vec<u8>, usize), stderr: (Vec<u8>, usize)) -> String {
    let verdict = if status.success() {
        "success"
    } else {
        "failed"
    };
    let code = status
        .code()
        .map(|c| c.to_string())
        .unwrap_or_else(|| "signal".to_string());
    let stdout = format_stream(stdout.0, stdout.1);
    let stderr = format_stream(stderr.0, stderr.1);
    // A clean exit with warnings read as plain success, and a model then
    // reported clippy as clean after three warnings (vaops build test,
    // 2026-10-23). `(success)` stays as it was: success checks match it.
    let warnings = match count_warnings(&stdout) + count_warnings(&stderr) {
        n if !status.success() || n == 0 => String::new(),
        1 => ", 1 warning".to_string(),
        n => format!(", {n} warnings"),
    };
    format!(
        "exit status: {code} ({verdict}){warnings}\n--- stdout ---\n{stdout}\n\
         --- stderr ---\n{stderr}"
    )
}

/// Compiler and linter warnings in `text`: lines starting `warning:`
/// (rustc, cargo, clippy) or containing `: warning:` (gcc, clang, and
/// other `file:line: warning:` tools), but not cargo's per-target
/// `warning: \`name\` (lib) generated N warnings` summaries.
fn count_warnings(text: &str) -> usize {
    text.lines()
        .map(str::trim_start)
        .filter(|line| {
            let summary = line.starts_with("warning: `")
                && line.contains("` (")
                && line.contains(") generated ");
            (line.starts_with("warning:") || line.contains(": warning:")) && !summary
        })
        .count()
}

/// `text` without terminal escape codes: colours and cursor moves (CSI),
/// hyperlinks and titles (OSC), charset switches. Test runners such as
/// Vitest colour their output even into a pipe, and the model only pays for
/// the codes: a third of one failing Vitest run was escape codes (ckl build
/// test, 2026-10-23).
fn strip_ansi(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\x1b' {
            out.push(c);
            continue;
        }
        match chars.next() {
            // CSI: parameters and intermediates, then one final byte.
            Some('[') => {
                for c in chars.by_ref() {
                    if ('\u{40}'..='\u{7e}').contains(&c) {
                        break;
                    }
                }
            }
            // OSC: up to BEL or ESC \.
            Some(']') => {
                while let Some(c) = chars.next() {
                    if c == '\x07' {
                        break;
                    }
                    if c == '\x1b' {
                        chars.next_if_eq(&'\\');
                        break;
                    }
                }
            }
            // A charset designation takes one more character.
            Some('(' | ')' | '*' | '+') => {
                chars.next();
            }
            // Any other two-character escape, or a lone ESC at the end.
            _ => {}
        }
    }
    out
}

/// Renders one already-capped stream, prefixing a truncation notice if the
/// true total (`total_bytes`) exceeded what was kept — the data itself is
/// never larger than `MAX_OUTPUT_BYTES` by the time this runs (capped
/// during collection by `drain_capped_tail`), so unlike the old
/// after-the-fact truncation this can't recompute "was it truncated" from
/// the data's own length; the caller must pass the true total along.
fn format_stream(data: Vec<u8>, total_bytes: usize) -> String {
    let text = strip_ansi(&String::from_utf8_lossy(&data));
    if total_bytes > data.len() {
        format!(
            "[... {} bytes truncated ...]\n{text}",
            total_bytes - data.len()
        )
    } else {
        text
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::process::ExitStatusExt;

    fn formatted(raw_status: i32, stdout: &str, stderr: &str) -> String {
        let stream = |s: &str| (s.as_bytes().to_vec(), s.len());
        format_output(ExitStatus::from_raw(raw_status), stream(stdout), stream(stderr))
    }

    const CLIPPY_WARNINGS: &str = "warning: `format!` in `format!` args\n   --> src/api.rs:610:23\n\
warning: this function has too many arguments (10/7)\n   --> src/db.rs:749:1\n\
warning: this function has too many arguments (9/7)\n    --> tests/api.rs:1230:1\n\
warning: `vaops` (lib) generated 2 warnings \
(run `cargo clippy --fix --lib -p vaops` to apply 1 suggestion)\n\
warning: `vaops` (test \"api\") generated 1 warning\n";

    #[test]
    fn a_successful_run_with_warnings_says_how_many() {
        let text = formatted(0, "", CLIPPY_WARNINGS);
        assert!(text.starts_with("exit status: 0 (success), 3 warnings\n"), "{text}");
        // Every existing success check looks for this exact text.
        assert!(text.contains("(success)"), "{text}");
    }

    #[test]
    fn compiler_warnings_with_a_location_prefix_count_too() {
        let gcc = "a.c:12:5: warning: unused variable 'x' [-Wunused-variable]\n";
        let text = formatted(0, gcc, "");
        assert!(text.starts_with("exit status: 0 (success), 1 warning\n"), "{text}");
    }

    #[test]
    fn no_warnings_or_a_failure_leaves_the_status_line_alone() {
        assert!(formatted(0, "ok", "").starts_with("exit status: 0 (success)\n"));
        let failed = formatted(101 << 8, "", CLIPPY_WARNINGS);
        assert!(failed.starts_with("exit status: 101 (failed)\n"), "{failed}");
    }

    #[test]
    fn colour_and_cursor_codes_are_stripped_from_output() {
        // A Vitest failure in the ckl build test: a third of the bytes the
        // model got were escape codes.
        let raw = "\x1b[1m\x1b[30m\x1b[46m RUN \x1b[49m\x1b[39m\x1b[22m \x1b[36mv5.0.5\x1b[39m\n\
                   \x1b[31m×\x1b[31m fails\x1b[39m\x1b]8;;https://x\x07link\x1b]8;;\x07\x1b(B\n";
        assert_eq!(strip_ansi(raw), " RUN  v5.0.5\n× failslink\n");
        assert_eq!(strip_ansi("plain\ttext\n"), "plain\ttext\n");
        let text = formatted(0, raw, "");
        assert!(!text.contains('\x1b'), "{text:?}");
    }

    #[test]
    fn format_stream_marks_truncation_using_the_true_total() {
        let result = format_stream(b"END_MARKER".to_vec(), MAX_OUTPUT_BYTES + 10);
        assert!(result.contains("truncated"));
        assert!(result.ends_with("END_MARKER"));
    }

    #[test]
    fn a_failure_gets_the_denial_note_only_when_it_mentions_a_permission_error() {
        let failed = |body: &str| format!("exit status: 101 (failed)\n--- stdout ---\n{body}");
        for body in [
            "Io { directory: \"/tmp\", io_error: Os { code: 13, kind: PermissionDenied } }",
            "ls: cannot open directory '/tmp': Permission denied",
            "socket: Operation not permitted",
        ] {
            assert_eq!(note_for_output(&failed(body)), Some(SANDBOX_DENIAL_NOTE), "{body}");
        }
        assert_eq!(
            note_for_output(&failed("No justfile found error was expected")),
            Some(SANDBOX_FAILURE_NOTE)
        );
        assert_eq!(
            note_for_output("exit status: 0 (success)\n--- stdout ---\nPermission denied, retried"),
            None
        );
    }

    #[test]
    fn format_stream_is_unmarked_when_nothing_was_cut() {
        let result = format_stream(b"hello".to_vec(), 5);
        assert_eq!(result, "hello");
    }

    fn sh(script: &str, cwd: &std::path::Path) -> tokio::process::Command {
        let mut command = tokio::process::Command::new("sh");
        command
            .arg("-c")
            .arg(script)
            .current_dir(cwd)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);
        command
    }

    /// Live finding (2026-11-15, recipe bench run): the model's code looped
    /// forever, and each `cargo test` that hit the timeout told it only
    /// "timed out" — not cargo's `has been running for over 60 seconds`
    /// line naming the stuck tests.
    #[tokio::test]
    async fn a_timed_out_command_returns_what_it_printed_before_the_timeout() {
        let dir = tempfile::tempdir().unwrap();
        let err = run(
            sh(
                "echo 'test tests::parses_args has been running for over 60 seconds'; \
                 echo 'warning: still busy' >&2; sleep 30",
                dir.path(),
            ),
            Duration::from_millis(500),
            tokio_util::sync::CancellationToken::new(),
            None,
        )
        .await
        .unwrap_err();
        let ToolError::ExecutionFailed(msg) = err else { panic!("expected ExecutionFailed") };
        assert!(msg.starts_with("command timed out after 0s and was killed. Its output"), "{msg}");
        assert!(
            msg.contains(
                "--- stdout ---\ntest tests::parses_args has been running for over 60 seconds"
            ),
            "{msg}"
        );
        assert!(msg.contains("--- stderr ---\nwarning: still busy"), "{msg}");
    }

    #[tokio::test]
    async fn a_silent_timed_out_command_says_it_printed_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let err = run(
            sh("sleep 30", dir.path()),
            Duration::from_millis(300),
            tokio_util::sync::CancellationToken::new(),
            None,
        )
        .await
        .unwrap_err();
        let ToolError::ExecutionFailed(msg) = err else { panic!("expected ExecutionFailed") };
        assert!(msg.ends_with("; it printed nothing before then."), "{msg}");
    }

    /// The output of a timed-out command is still capped: a hang that
    /// floods its output can't flood the model's context.
    #[tokio::test]
    async fn a_timed_out_commands_output_is_capped() {
        let dir = tempfile::tempdir().unwrap();
        let err = run(
            sh("yes flood | head -c 200000; sleep 30", dir.path()),
            Duration::from_millis(1500),
            tokio_util::sync::CancellationToken::new(),
            None,
        )
        .await
        .unwrap_err();
        let ToolError::ExecutionFailed(msg) = err else { panic!("expected ExecutionFailed") };
        assert!(msg.len() < MAX_OUTPUT_BYTES * 2 + 1024, "{} bytes", msg.len());
        assert!(msg.contains("flood"), "{msg}");
    }

    /// A background job that would write `late.txt` a second after the
    /// command returns.
    const LATE_WRITER: &str = "(sleep 1; echo late > late.txt) >/dev/null 2>&1 & echo started";

    #[tokio::test]
    async fn run_kills_a_background_job_when_the_command_finishes() {
        let dir = tempfile::tempdir().unwrap();
        let output = run(
            sh(LATE_WRITER, dir.path()),
            Duration::from_secs(20),
            tokio_util::sync::CancellationToken::new(),
            None,
        )
        .await
        .unwrap();
        let ToolOutput::Ok(text) = output else { panic!("expected Ok") };
        assert!(text.contains("started"), "{text}");

        tokio::time::sleep(Duration::from_millis(1500)).await;
        assert!(
            !dir.path().join("late.txt").exists(),
            "the background job outlived the tool call"
        );
    }

    #[tokio::test]
    async fn run_returns_when_the_command_exits_even_if_a_background_job_holds_its_pipes() {
        let dir = tempfile::tempdir().unwrap();
        let started = std::time::Instant::now();
        let output = run(
            sh("sleep 30 & echo started", dir.path()),
            Duration::from_secs(20),
            tokio_util::sync::CancellationToken::new(),
            None,
        )
        .await
        .unwrap();
        let ToolOutput::Ok(text) = output else { panic!("expected Ok") };
        assert!(text.contains("exit status: 0 (success)"), "{text}");
        assert!(text.contains("started"), "{text}");
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "waited for the background job instead of the command"
        );
    }

    #[tokio::test]
    async fn run_kills_a_background_job_when_cancelled() {
        let dir = tempfile::tempdir().unwrap();
        let cancellation = tokio_util::sync::CancellationToken::new();
        let script = "(sleep 1; echo late > late.txt) >/dev/null 2>&1 & sleep 30";
        let cancel = cancellation.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(200)).await;
            cancel.cancel();
        });
        let result = run(sh(script, dir.path()), Duration::from_secs(20), cancellation, None).await;
        assert!(result.is_err());

        tokio::time::sleep(Duration::from_millis(1500)).await;
        assert!(!dir.path().join("late.txt").exists());
    }

    #[tokio::test]
    async fn dropping_the_run_future_kills_the_process_group() {
        let dir = tempfile::tempdir().unwrap();
        let script = "(sleep 1; echo late > late.txt) >/dev/null 2>&1 & sleep 30";
        let call = run(
            sh(script, dir.path()),
            Duration::from_secs(20),
            tokio_util::sync::CancellationToken::new(),
            None,
        );
        // Dropped mid-run, the way an aborted turn drops it.
        assert!(tokio::time::timeout(Duration::from_millis(200), call).await.is_err());

        tokio::time::sleep(Duration::from_millis(1500)).await;
        assert!(!dir.path().join("late.txt").exists());
    }

    #[tokio::test]
    async fn output_in_group_collects_output_and_kills_a_background_job() {
        let dir = tempfile::tempdir().unwrap();
        let output = output_in_group(sh(LATE_WRITER, dir.path())).await.unwrap();
        assert!(output.status.success());
        assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "started");

        tokio::time::sleep(Duration::from_millis(1500)).await;
        assert!(!dir.path().join("late.txt").exists());
    }

    #[tokio::test]
    async fn output_in_group_does_not_wait_for_a_background_job_holding_its_pipes() {
        let dir = tempfile::tempdir().unwrap();
        let started = std::time::Instant::now();
        let output = output_in_group(sh("sleep 30 & echo started", dir.path()))
            .await
            .unwrap();
        assert!(output.status.success());
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    #[tokio::test]
    async fn a_command_with_the_parent_death_watcher_starts_and_runs() {
        let dir = tempfile::tempdir().unwrap();
        let out = run(
            sh("sleep 0.3; echo ran", dir.path()),
            Duration::from_secs(10),
            Default::default(),
            None,
        )
        .await;
        let text = format!("{out:?}");
        assert!(text.contains("ran"), "{text}");
    }

    /// The guard is how aivyx-coder's own death reaches the group (its fds
    /// close when it dies): dropping it must kill a command whose shell did
    /// not `exec` its last program, the grandchild included.
    #[tokio::test]
    async fn dropping_the_guard_kills_the_whole_group() {
        let dir = tempfile::tempdir().unwrap();
        let mut command = sh("sleep 297; true", dir.path());
        command.process_group(0);
        let guard = die_with_parent(&mut command, true).expect("a watcher on Linux");
        let mut child = command.spawn().unwrap();
        tokio::time::sleep(Duration::from_millis(300)).await;
        drop(guard);
        let status = tokio::time::timeout(Duration::from_secs(5), child.wait())
            .await
            .expect("the shell was not killed")
            .unwrap();
        assert!(!status.success());
        tokio::time::sleep(Duration::from_millis(300)).await;
        let left = std::process::Command::new("pgrep").args(["-f", "^sleep 297$"]).output().unwrap();
        assert!(left.stdout.is_empty(), "the grandchild survived");
    }

    #[tokio::test]
    async fn dropping_a_process_group_kills_every_member() {
        let dir = tempfile::tempdir().unwrap();
        let mut command = sh("(sleep 1; echo late > late.txt) & sleep 30", dir.path());
        command.process_group(0);
        let mut child = command.spawn().unwrap();
        let group = ProcessGroup::of(&child);
        drop(group);
        let _ = child.wait().await;

        tokio::time::sleep(Duration::from_millis(1500)).await;
        assert!(!dir.path().join("late.txt").exists());
    }

    #[tokio::test]
    async fn drain_capped_tail_bounds_memory_and_keeps_the_tail() {
        // Feed far more than `cap` through a pipe so the reader must drain
        // it across many chunks rather than in one `read_to_end`-style call.
        let (mut writer, reader) = tokio::io::duplex(4096);
        let cap = 100;
        let total_written = cap * 50;

        let write_task = tokio::spawn(async move {
            use tokio::io::AsyncWriteExt;
            for i in 0..total_written {
                let byte = b'a' + (i % 26) as u8;
                writer.write_all(&[byte]).await.unwrap();
            }
            writer.write_all(b"END").await.unwrap();
            drop(writer);
        });

        let (data, total) = drain_capped_tail(reader, cap).await;
        write_task.await.unwrap();

        assert_eq!(total, total_written + 3);
        assert_eq!(data.len(), cap);
        assert!(data.ends_with(b"END"));
    }
}

/// Shared by every capping tool's straddle tests: output shaped so that the
/// cap (or the drain's own cut) lands inside a secret's value.
#[cfg(test)]
pub(crate) mod straddle {
    use std::sync::Arc;

    pub struct Case {
        pub value: &'static str,
        /// What the output prints: the value, or an encoded form of it.
        pub form: &'static str,
        pub scrubber: Arc<aivyx_secrets::Scrubber>,
        /// Filler after the form so the cut lands `k` bytes before its end.
        pub y: usize,
    }

    /// Plain, multibyte and percent-encoded; each cut at several offsets,
    /// both at the final cap and at the drain's (cap + margin) cut. `after`
    /// is how many bytes the tool prints after the filler.
    pub fn cases(after: usize) -> Vec<Case> {
        let mut out = Vec::new();
        for (value, form) in [
            ("s3cr3t-value-123", "s3cr3t-value-123"),
            ("sécrèt-välue-ü9", "sécrèt-välue-ü9"),
            ("p@ss/w0rd!s3cret", "p%40ss%2Fw0rd%21s3cret"),
        ] {
            let scrubber = Arc::new(aivyx_secrets::Scrubber::new(&[("tok", value)]));
            let margin = scrubber.edge_margin();
            for k in [4, 9, form.len() - 2] {
                for cap in [super::MAX_OUTPUT_BYTES, super::MAX_OUTPUT_BYTES + margin] {
                    out.push(Case {
                        value,
                        form,
                        scrubber: Arc::clone(&scrubber),
                        y: cap - k - after,
                    });
                }
            }
        }
        out
    }

    /// `text` holds no 4-byte-or-longer piece of the value or its form.
    pub fn assert_clean(text: &str, case: &Case) {
        for secret in [case.value, case.form] {
            for start in (0..secret.len()).filter(|i| secret.is_char_boundary(*i)) {
                let mut end = start + 4;
                if end > secret.len() {
                    break;
                }
                while !secret.is_char_boundary(end) {
                    end += 1;
                }
                let piece = &secret[start..end];
                assert!(
                    !text.contains(piece),
                    "fragment {piece:?} of {secret:?} leaked (y = {}):\n{}",
                    case.y,
                    &text[text.len().saturating_sub(300)..]
                );
            }
        }
    }

    /// A shell script printing 60000 `x`, the form, then `y` filler.
    pub fn script(case: &Case) -> String {
        format!(
            "{{ head -c 60000 /dev/zero | tr '\\0' x; printf %s '{}'; \
             head -c {} /dev/zero | tr '\\0' y; }}",
            case.form, case.y
        )
    }
}
