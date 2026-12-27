//! `aivyx-coder playbook …`: the operator's playbooks (fixed, checked
//! sequences of tool calls in `~/.config/aivyx-coder/playbooks`). `list`,
//! `show` and `check` read the files; `freeze` drafts one from a saved
//! session's tool calls; `run` builds this project's agent (the same tools,
//! gate, sandbox and checkpoints a session has) and runs the playbook with
//! no model: the plan is shown and asked for once at the terminal, and each
//! step goes through the normal dispatch. Everything printed from a file or
//! a report is neutralised, line by line.

use std::sync::Arc;

use aivyx_core::playbook_command::{
    FreezeRange, freeze_draft, freeze_scrubber, params, recorded_calls, saved_notice,
};
use aivyx_sandbox::{PermissionPrompter, PermissionRequest, PermissionTarget, UserResponse};
use aivyx_tools::{neutralise_line, neutralise_text};

use crate::playbooks::{Entry, PlaybookLibrary};

#[derive(clap::Subcommand, Debug)]
pub enum PlaybookAction {
    /// Your playbooks, with any problems that stop one running
    List,
    /// Print a playbook file
    Show { name: String },
    /// Check a playbook: problems stop it running, warnings don't
    Check { name: String },
    /// Run a playbook with no model (shows the plan and asks first)
    Run {
        name: String,
        /// The playbook's params, as param=value
        params: Vec<String>,
        /// Approve the plan without asking (a step that must ask still asks)
        #[arg(long)]
        yes: bool,
    },
    /// Save a session's tool calls as a draft playbook
    Freeze {
        /// The session: its number in /sessions (1 = newest) or its id
        #[arg(long)]
        session: String,
        /// Freeze its last N tool calls
        #[arg(long, value_name = "N", conflicts_with_all = ["from", "to"])]
        last: Option<usize>,
        /// Freeze calls I to J (numbered from 1, oldest first)
        #[arg(long, value_name = "I", requires = "to")]
        from: Option<usize>,
        /// Up to call J (with --from)
        #[arg(long, value_name = "J", requires = "from")]
        to: Option<usize>,
        /// The draft's name (never replaces an existing playbook)
        #[arg(long, value_name = "NAME")]
        out: String,
    },
}

pub async fn run(cli: &crate::Cli, action: &PlaybookAction) -> anyhow::Result<()> {
    let library = PlaybookLibrary::current();
    match action {
        PlaybookAction::List => crate::print_out(&render_list(&library.list()))?,
        PlaybookAction::Show { name } => {
            let text = library.text(name).map_err(|e| anyhow::anyhow!(neutralise_text(&e)))?;
            crate::print_out(&format!("{}\n", neutralise_text(&text)))?;
        }
        PlaybookAction::Check { name } => {
            let pb = library.load(name).map_err(|e| anyhow::anyhow!(neutralise_text(&e)))?;
            let problems: Vec<String> = library
                .problems(&pb, &offline_known_tool, &|_| true)
                .iter()
                .map(ToString::to_string)
                .collect();
            let mut settings = aivyx_config::Settings::load_existing()?.unwrap_or_default();
            crate::apply_pack_layer(&mut settings);
            let warnings = crate::playbooks::warnings(&pb, &settings.permissions.allowed_commands);
            crate::print_out(&render_check(name, &problems, &warnings))?;
            if !problems.is_empty() {
                anyhow::bail!("{} has problems", neutralise_line(name));
            }
        }
        PlaybookAction::Freeze { session, last, from, to, out } => {
            let range = match (last, from, to) {
                (Some(n), None, None) => FreezeRange::Last(*n),
                (None, Some(from), Some(to)) => FreezeRange::Span { from: *from, to: *to },
                _ => anyhow::bail!("freeze takes either --last N or both --from I and --to J"),
            };
            crate::print_out(&freeze(&library, session, range, out).await.map_err(|e| anyhow::anyhow!(e))?)?;
        }
        PlaybookAction::Run { name, params: pairs, yes } => {
            let params = params(pairs).map_err(|e| anyhow::anyhow!(e))?;
            run_playbook(cli, name, params, *yes).await?;
        }
    }
    Ok(())
}

/// Tool names `check` knows without a session: every aivyx-coder tool but
/// the playbook tools (a playbook can't start another), and any MCP tool
/// (`mcp__server__tool`; checked when it runs).
fn offline_known_tool(name: &str) -> bool {
    (crate::packs::CODER_TOOLS.contains(&name) && !aivyx_tools::is_playbook_tool(name))
        || name.starts_with("mcp__")
}

fn render_list(entries: &[Entry]) -> String {
    if entries.is_empty() {
        return "No playbooks yet: write one as <name>.toml in ~/.config/aivyx-coder/playbooks, \
                or freeze a session's calls with `aivyx-coder playbook freeze`.\n"
            .to_string();
    }
    let mut out = String::new();
    for e in entries {
        out.push_str(&neutralise_line(&e.name));
        if e.unattended {
            out.push_str("  (unattended)");
        }
        if let Some(first) = e.description.lines().next().filter(|l| !l.trim().is_empty()) {
            out.push_str(&format!("  {}", neutralise_line(first.trim())));
        }
        out.push('\n');
        for p in &e.problems {
            for line in p.lines() {
                out.push_str(&format!("    problem: {}\n", neutralise_line(line)));
            }
        }
    }
    out
}

fn render_check(name: &str, problems: &[String], warnings: &[String]) -> String {
    let name = neutralise_line(name);
    let mut out = if problems.is_empty() {
        format!("{name} is ready to run.\n")
    } else {
        format!(
            "{name} can't run ({} problem{}):\n",
            problems.len(),
            if problems.len() == 1 { "" } else { "s" }
        )
    };
    for p in problems {
        out.push_str(&format!("  - {}\n", neutralise_line(p)));
    }
    for w in warnings {
        out.push_str(&format!("warning: {}\n", neutralise_line(w)));
    }
    out.push_str("(MCP tool names and field-note targets are checked when it runs.)\n");
    out
}

/// A conversation id as `SessionStore` names its files (digits, hex and
/// `-`), so a typed id can't name a path outside the store.
fn is_session_id(s: &str) -> bool {
    !s.is_empty() && s.len() <= 64 && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
}

/// The draft from `range` of session `session`'s tool calls, saved as
/// playbook `out`; the message says where and what to do next.
async fn freeze(
    library: &PlaybookLibrary,
    session: &str,
    range: FreezeRange,
    out: &str,
) -> Result<String, String> {
    let cwd = std::env::current_dir()
        .and_then(|d| d.canonicalize())
        .map_err(|e| format!("can't read the current directory: {e}"))?;
    let store = aivyx_core::session::SessionStore::for_project(&cwd)
        .ok_or("no state directory, so no saved sessions")?;
    let id = resolve_session(&store.list(), session)?;
    let state = store.load(&id).ok_or_else(|| {
        format!("no saved session {} for this project", neutralise_line(session))
    })?;
    let secrets: Option<Arc<dyn aivyx_secrets::SecretStore>> =
        crate::secret_store::store_dirs().map(|(config, state)| {
            Arc::new(crate::secret_store::CoderSecretStore::open(&config, &state))
                as Arc<dyn aivyx_secrets::SecretStore>
        });
    let scrubber = freeze_scrubber(secrets.as_ref()).await?;
    let toml = freeze_draft(&recorded_calls(&state.history), range, out, &scrubber)?;
    let path = library.save_draft(out, &toml).map_err(|e| neutralise_text(&e))?;
    Ok(format!("{}\n", saved_notice(&path, out)))
}

/// The id `session` names: a number from `/sessions` (1 = newest), or an id.
fn resolve_session(
    metas: &[aivyx_core::session::SessionMeta],
    session: &str,
) -> Result<String, String> {
    if let Ok(n) = session.parse::<usize>()
        && n >= 1
        && n <= metas.len()
    {
        return Ok(metas[n - 1].id.clone());
    }
    if is_session_id(session) && !session.chars().all(|c| c.is_ascii_digit()) {
        return Ok(session.to_string());
    }
    Err(format!(
        "no saved session {} for this project: give its number in /sessions (1 = newest) or its id",
        neutralise_line(session)
    ))
}

/// Builds this project's agent with a terminal prompter and runs the
/// playbook through it; the report goes to stdout, and a run that didn't
/// succeed exits non-zero.
async fn run_playbook(
    cli: &crate::Cli,
    name: &str,
    params: std::collections::BTreeMap<String, String>,
    yes: bool,
) -> anyhow::Result<()> {
    let Some(mut settings) = aivyx_config::Settings::load_existing()? else {
        anyhow::bail!("no config.toml yet: run `aivyx-coder --setup` first");
    };
    // SIGTERM/SIGHUP kill every step's process group before exiting, as in
    // the main agent (a signal exit drops nothing). Ctrl+C (SIGINT) cancels
    // the run instead (below).
    crate::spawn_exit_signal_handler(None);
    let pack = crate::apply_pack_layer(&mut settings);
    let _tracing_guard = crate::init_tracing()?;
    let cancel = tokio_util::sync::CancellationToken::new();
    let prompter: Arc<dyn PermissionPrompter> = Arc::new(TerminalPrompter { yes, cancel: cancel.clone() });
    let mut built = crate::agent_builder::build_agent(cli, &settings, prompter, pack.as_ref()).await?;
    // Only warnings matter here (no sandbox on this build, checkpoints
    // refused); the rest is about the model, which a run doesn't use.
    let mut events = built.events_rx;
    let printer = tokio::spawn(async move {
        while let Some(event) = events.recv().await {
            if let aivyx_core::AgentEvent::Warning(w) = event {
                eprintln!("warning: {}", neutralise_text(&w));
            }
        }
    });
    let on_signal = cancel.clone();
    tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            on_signal.cancel();
        }
    });
    let result = built.agent.run_playbook(name, params, &built.cwd, cancel).await;
    // The printer ends because dropping the agent drops every `events_tx`
    // clone (the agent and its collaborators hold the only ones), which
    // closes the channel. Anything new that keeps a clone alive past this
    // point would make `playbook run` hang here.
    drop(built.agent);
    let _ = printer.await;
    aivyx_tools::kill_all_process_groups();
    crate::print_out(&format!("{}\n", neutralise_text(&result.text)))?;
    if !result.succeeded {
        anyhow::bail!("playbook {} did not succeed", neutralise_line(name));
    }
    Ok(())
}

/// Asks at the terminal (stderr, then a line from stdin). With no terminal
/// the answer is no. `yes` approves a playbook's plan without asking; a
/// step that must ask on its own still asks. `cancel` (Ctrl+C) answers an
/// open question with no.
struct TerminalPrompter {
    yes: bool,
    cancel: tokio_util::sync::CancellationToken,
}

#[async_trait::async_trait]
impl PermissionPrompter for TerminalPrompter {
    async fn prompt(&self, request: &PermissionRequest) -> UserResponse {
        eprintln!("{}", describe(request));
        if self.yes && request.tool_name == aivyx_tools::PLAYBOOK_RUN {
            eprintln!("Approved (--yes).");
            return UserResponse::Allow;
        }
        use std::io::IsTerminal;
        if !std::io::stdin().is_terminal() {
            eprintln!("Denied: no terminal to ask.");
            return UserResponse::Deny(Some("no one could be asked (no terminal)".into()));
        }
        let read = tokio::task::spawn_blocking(|| {
            use std::io::Write;
            eprint!("Allow? [y/N] ");
            let _ = std::io::stderr().flush();
            let mut line = String::new();
            std::io::stdin().read_line(&mut line).map(|_| line)
        });
        // The thread reading the line can't be stopped; `main` doesn't wait
        // for it.
        let answer = tokio::select! {
            answer = read => answer,
            () = self.cancel.cancelled() => {
                return UserResponse::Deny(Some("cancelled with Ctrl+C".into()));
            }
        };
        match answer {
            Ok(Ok(line)) if matches!(line.trim(), "y" | "Y" | "yes") => UserResponse::Allow,
            _ => UserResponse::Deny(None),
        }
    }
}

/// What the prompt shows: the tool and its target, then the plan (a run)
/// or the arguments, every line neutralised.
fn describe(request: &PermissionRequest) -> String {
    let target = match &request.target {
        PermissionTarget::Path(p) => format!("path {}", p.display()),
        PermissionTarget::Move { from, to } => format!("move {} -> {}", from.display(), to.display()),
        PermissionTarget::Command { program, args } => {
            format!("command {program} {}", args.join(" "))
        }
        PermissionTarget::Other(o) => o.clone(),
    };
    let body = match &request.preview {
        Some(preview) => preview.clone(),
        None => serde_json::to_string_pretty(&request.arguments_preview).unwrap_or_default(),
    };
    format!(
        "\n{}: {}\n{}",
        neutralise_line(&request.tool_name),
        neutralise_line(&target),
        neutralise_text(&body)
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    fn parse(args: &[&str]) -> Result<PlaybookAction, clap::Error> {
        let mut full = vec!["aivyx-coder", "playbook"];
        full.extend_from_slice(args);
        match crate::Cli::try_parse_from(full)?.command {
            Some(crate::Command::Playbook { action }) => Ok(action),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn every_verb_parses() {
        assert!(matches!(parse(&["list"]).unwrap(), PlaybookAction::List));
        assert!(matches!(parse(&["show", "p"]).unwrap(), PlaybookAction::Show { name } if name == "p"));
        assert!(matches!(parse(&["check", "p"]).unwrap(), PlaybookAction::Check { name } if name == "p"));
        match parse(&["run", "p", "host=nas01", "note=a=b", "--yes"]).unwrap() {
            PlaybookAction::Run { name, params, yes } => {
                assert_eq!(name, "p");
                assert_eq!(params, ["host=nas01", "note=a=b"]);
                assert!(yes);
            }
            other => panic!("{other:?}"),
        }
        match parse(&["freeze", "--session", "2", "--last", "3", "--out", "probe"]).unwrap() {
            PlaybookAction::Freeze { session, last, from, to, out } => {
                assert_eq!((session.as_str(), last, from, to, out.as_str()), ("2", Some(3), None, None, "probe"));
            }
            other => panic!("{other:?}"),
        }
        assert!(matches!(
            parse(&["freeze", "--session", "s", "--from", "2", "--to", "4", "--out", "p"]).unwrap(),
            PlaybookAction::Freeze { from: Some(2), to: Some(4), last: None, .. }
        ));
    }

    #[test]
    fn wrong_shapes_are_errors() {
        for bad in [
            &[][..],
            &["show"],
            &["check", "a", "b"],
            &["run"],
            &["frobnicate"],
            &["freeze", "--session", "s", "--last", "2"],
            &["freeze", "--last", "2", "--out", "p"],
            &["freeze", "--session", "s", "--from", "1", "--out", "p"],
            &["freeze", "--session", "s", "--last", "2", "--from", "1", "--to", "2", "--out", "p"],
            &["freeze", "--session", "s", "--last", "x", "--out", "p"],
        ] {
            assert!(parse(bad).is_err(), "{bad:?}");
        }
        // Params are checked before anything runs.
        assert!(params(&["host"]).is_err());
        assert!(params(&["=v"]).is_err());
        assert!(params(&["a=1", "a=2"]).unwrap_err().contains("twice"));
    }

    #[test]
    fn list_and_check_are_neutralised() {
        let entries = vec![
            Entry {
                name: "deploy".into(),
                description: "Deploy\u{1b}[2J it\nmore".into(),
                unattended: true,
                problems: vec![],
            },
            Entry {
                name: "broken".into(),
                description: String::new(),
                unattended: false,
                problems: vec!["not a playbook: at line 3\n  | evil\u{202e}line".into()],
            },
        ];
        let out = render_list(&entries);
        assert!(!out.contains('\u{1b}') && !out.contains('\u{202e}'), "{out:?}");
        assert!(out.contains("deploy  (unattended)  Deploy"), "{out}");
        assert!(out.contains("    problem: not a playbook: at line 3\n    problem:   | evil"), "{out}");
        assert!(render_list(&[]).starts_with("No playbooks yet"));

        let out = render_check("x", &[], &["step 1: \u{1b}[31mred".into()]);
        assert!(out.starts_with("x is ready to run.\nwarning: step 1:"), "{out}");
        assert!(!out.contains('\u{1b}'), "{out:?}");
        let out = render_check("x", &["step 1: the check is still TODO".into()], &[]);
        assert!(out.starts_with("x can't run (1 problem):\n  - step 1"), "{out}");
    }

    #[test]
    fn offline_check_knows_coder_tools_but_not_playbook_tools() {
        assert!(offline_known_tool("run_shell"));
        assert!(offline_known_tool("mcp__gh__issues"));
        assert!(!offline_known_tool("playbook_run"));
        assert!(!offline_known_tool("playbook_list"));
        assert!(!offline_known_tool("shell.exec"));
    }

    #[test]
    fn a_session_is_named_by_its_number_or_its_id_never_a_path() {
        let meta = |id: &str| aivyx_core::session::SessionMeta { id: id.into(), ..Default::default() };
        let metas = [meta("1700000000002-bbbbbbbb"), meta("1700000000001-aaaaaaaa")];
        assert_eq!(resolve_session(&metas, "1").unwrap(), "1700000000002-bbbbbbbb");
        assert_eq!(resolve_session(&metas, "2").unwrap(), "1700000000001-aaaaaaaa");
        assert_eq!(resolve_session(&metas, "1700000000001-aaaaaaaa").unwrap(), "1700000000001-aaaaaaaa");
        for bad in ["0", "3", "../x", "a/b", "", "x\u{1b}"] {
            assert!(resolve_session(&metas, bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn the_prompt_neutralises_the_plan() {
        let request = PermissionRequest {
            tool_name: "playbook_run".into(),
            action: aivyx_sandbox::ActionKind::Execute,
            target: PermissionTarget::Other("playbook x".into()),
            arguments_preview: serde_json::json!({}),
            preview: Some("Run playbook x:\n1. run_shell {\"command\":\"a\u{1b}[2J\"}".into()),
            diff: None,
        };
        let shown = describe(&request);
        assert!(!shown.contains('\u{1b}'), "{shown:?}");
        assert!(shown.contains("playbook_run: playbook x\nRun playbook x:\n1. run_shell"), "{shown}");
    }

    /// A session file as `SessionStore` saves it: the freeze reads its
    /// history's calls as the model wrote them (handles kept), drafts them
    /// with TODO checks and saves the draft owner-only.
    #[test]
    fn freeze_reads_a_session_file() {
        let tmp = tempfile::tempdir().unwrap();
        let store = aivyx_core::session::SessionStore::new(tmp.path().join("sessions"));
        let call = |id: &str, cmd: &str| aivyx_types::Message {
            role: aivyx_types::Role::Assistant,
            content: vec![aivyx_types::ContentBlock::ToolCall(aivyx_types::ToolCall {
                id: aivyx_types::ToolCallId(id.into()),
                name: "run_shell".into(),
                arguments: serde_json::json!({ "command": cmd }),
                source: aivyx_types::ToolCallSource::Native,
            })],
            tool_call_id: None,
        };
        let ok = |id: &str| aivyx_types::Message {
            role: aivyx_types::Role::Tool,
            content: vec![aivyx_types::ContentBlock::ToolResult(aivyx_types::ToolResult {
                call_id: aivyx_types::ToolCallId(id.into()),
                output: aivyx_types::ToolOutput::Ok("ok".into()),
            })],
            tool_call_id: Some(aivyx_types::ToolCallId(id.into())),
        };
        let mut state = aivyx_core::session::SessionState::new(
            vec![call("a", "echo {{secret:pw}}"), ok("a"), call("b", "date"), ok("b")],
            vec![],
            false,
            vec![],
        );
        state.meta.id = "1700000000001-aaaaaaaa".into();
        store.save(&state).unwrap();
        let loaded = store.load(&resolve_session(&store.list(), "1").unwrap()).unwrap();
        let toml = freeze_draft(
            &recorded_calls(&loaded.history),
            FreezeRange::Last(2),
            "probe",
            &aivyx_secrets::Scrubber::default(),
        )
        .unwrap();
        let library = PlaybookLibrary::open(tmp.path());
        let path = library.save_draft("probe", &toml).unwrap();
        let pb = library.load("probe").unwrap();
        assert_eq!(pb.steps[0].input, serde_json::json!({ "command": "echo {{secret:pw}}" }));
        assert!(!pb.unattended);
        assert!(
            library.problems(&pb, &offline_known_tool, &|_| true).iter().all(|p| matches!(
                p,
                aivyx_playbooks::Problem::CheckTodo { .. }
            ))
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        // Never over an existing playbook.
        assert!(library.save_draft("probe", &toml).unwrap_err().contains("already exists"));
    }
}
