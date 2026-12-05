//! `aivyx-coder notes` -- the operator's field notes: targets, facts, the
//! proposal queue, export and import. The agent can only read facts and
//! propose new ones; everything here is the operator's.

use std::io::{BufRead, IsTerminal, Write};
use std::path::{Path, PathBuf};

use aivyx_fieldnotes::{
    DAY_SECS, MAX_TTL_DAYS, Notebook, NotesStore, Op, OpResult, Refusal, Source, StoreError,
    TargetKind, Visibility, export, now_secs, parse_import, ymd,
};
use aivyx_secrets::Scrubber;

/// An import file larger than this is refused before it is parsed.
const MAX_IMPORT_BYTES: u64 = 1024 * 1024;

#[derive(clap::Subcommand, Debug, PartialEq)]
pub(crate) enum NotesAction {
    /// Targets with their fact and stale counts, and the queue size
    List,
    /// A target's facts with source, check date and expiry
    Show { target: String },
    /// Add a target, or change its kind, description or default expiry
    Add {
        target: String,
        /// host, service, repo, api, device or other
        #[arg(long, default_value = "other")]
        kind: String,
        /// One line the agent sees with the target's facts
        #[arg(long)]
        description: Option<String>,
        /// Days before a new fact goes stale: 1 to 3650 (default 90)
        #[arg(
            long = "ttl-days",
            value_name = "DAYS",
            value_parser = clap::value_parser!(u32).range(1..=i64::from(MAX_TTL_DAYS))
        )]
        ttl_days: Option<u32>,
    },
    /// Set a fact on a target
    Set { target: String, key: String, value: String },
    /// Remove a fact, or a whole target with its facts (that asks first)
    Rm {
        target: String,
        key: Option<String>,
        /// Remove a whole target without asking
        #[arg(long)]
        yes: bool,
    },
    /// When a fact goes stale: in N days, or never
    #[command(group(clap::ArgGroup::new("when").required(true).args(["days", "never"])))]
    Expiry {
        target: String,
        key: String,
        #[arg(long, value_name = "N")]
        days: Option<u32>,
        #[arg(long)]
        never: bool,
    },
    /// Proposals from the agent waiting for review
    Queue,
    /// Approve a proposal, optionally with an edited value
    Approve {
        id: u64,
        /// Approve this value instead of the proposed one
        #[arg(long)]
        value: Option<String>,
        /// Approve even if the fact changed since it was proposed
        #[arg(long)]
        force: bool,
    },
    /// Reject a proposal
    Reject { id: u64 },
    /// Print the notes as TOML (all targets, or the ones named)
    Export {
        #[arg(long = "target", value_name = "TARGET")]
        targets: Vec<String>,
    },
    /// Import notes exported by aivyx-coder or Aivyx PA (shows the changes first)
    Import {
        file: PathBuf,
        /// Import without asking
        #[arg(long)]
        yes: bool,
    },
}

impl NotesAction {
    /// Whether the action changes the notebook: the operator's alone, so
    /// refused in a spawned worker's run (`notes_store::NO_FIELD_NOTES_ENV`).
    fn changes_notes(&self) -> bool {
        !matches!(
            self,
            NotesAction::List
                | NotesAction::Show { .. }
                | NotesAction::Queue
                | NotesAction::Export { .. }
        )
    }

    /// Whether the action can store text, so values must be checked against
    /// the secrets (reading the secret store only when needed).
    fn writes_text(&self) -> bool {
        matches!(
            self,
            NotesAction::Add { .. }
                | NotesAction::Set { .. }
                | NotesAction::Approve { .. }
                | NotesAction::Import { .. }
        )
    }
}

/// Refuses a change to the notebook when field notes are `off` for this run
/// (a command coder's agent runs, or a worker another program spawned: only
/// the operator changes notes). Reading stays allowed.
fn refuse_for_worker(action: &NotesAction, off: bool) -> Result<(), String> {
    if off && action.changes_notes() {
        return Err(format!(
            "{} is set (aivyx-coder sets it on the commands it runs, and programs that start \
             coder as a worker set it), so field notes can't be changed from here; run \
             `aivyx-coder notes` yourself in a terminal",
            crate::notes_store::NO_FIELD_NOTES_ENV
        ));
    }
    Ok(())
}

/// A refusal as the operator reads it: an unknown proposal id may simply
/// have been replaced by a newer proposal for the same fact (it gets a new
/// id) or reviewed elsewhere.
fn refusal_message(r: &Refusal) -> String {
    match r {
        Refusal::UnknownProposal(id) => format!(
            "No proposal #{id} here: it doesn't exist, was replaced by a newer proposal for the \
             same fact, or was already reviewed. Run `aivyx-coder notes queue` to see the queue."
        ),
        r => r.to_string(),
    }
}

/// Control characters shown as spaces, so a value can't move the terminal.
fn printable(s: &str) -> String {
    s.chars().map(|c| if c.is_control() { ' ' } else { c }).collect()
}

fn store_message(err: &StoreError) -> String {
    match err {
        StoreError::Corrupt(_) => {
            "the field notes file is damaged; it was left as it is (see `aivyx-coder notes --help`)"
                .to_string()
        }
        StoreError::Backend(_) => "the field notes file could not be read or written".to_string(),
    }
}

async fn apply(
    store: &dyn NotesStore,
    scrubber: &Scrubber,
    op: Op,
) -> Result<Result<OpResult, Refusal>, String> {
    store.apply(op, scrubber, now_secs()).await.map_err(|e| store_message(&e))
}

async fn apply_ok(store: &dyn NotesStore, scrubber: &Scrubber, op: Op) -> Result<OpResult, String> {
    apply(store, scrubber, op).await?.map_err(|r| refusal_message(&r))
}

async fn load(store: &dyn NotesStore) -> Result<Notebook, String> {
    store.load().await.map_err(|e| store_message(&e))
}

fn source_label(source: &Source) -> String {
    match source {
        Source::Operator => "operator".to_string(),
        Source::Agent { tool: Some(tool), .. } => format!("agent, cited {}", printable(tool)),
        Source::Agent { tool: None, .. } => "agent, uncited".to_string(),
        Source::Import { file } => format!("import {}", printable(file)),
    }
}

fn render_list(nb: &Notebook, now: u64) -> String {
    if nb.targets.is_empty() && nb.queue.is_empty() {
        return "No field notes yet. Add a target with `aivyx-coder notes add NAME --kind host`.\n"
            .to_string();
    }
    let mut out = String::new();
    for (name, t) in &nb.targets {
        let n = t.facts.len();
        let stale = t.facts.values().filter(|f| f.is_stale(now)).count();
        let facts = if n == 1 { "1 fact".to_string() } else { format!("{n} facts") };
        let stale = if stale > 0 { format!(", {stale} stale") } else { String::new() };
        out.push_str(&format!("{name} ({}): {facts}{stale}\n", t.kind.as_str()));
    }
    match nb.queue.len() {
        0 => {}
        1 => out.push_str("1 proposal waiting (`aivyx-coder notes queue`)\n"),
        n => out.push_str(&format!("{n} proposals waiting (`aivyx-coder notes queue`)\n")),
    }
    out
}

fn render_show(nb: &Notebook, target: &str, now: u64) -> Result<String, String> {
    let t = nb
        .targets
        .get(target)
        .ok_or_else(|| format!("no target named {}", printable(target)))?;
    // `ttl_days` clamps a stored value to the range ops accept, so this is
    // the TTL new facts really get.
    let mut out = format!("{target} ({}, facts stale after {} days)\n", t.kind.as_str(), t.ttl_days());
    if let Some(d) = &t.description {
        out.push_str(&format!("  {}\n", printable(d)));
    }
    if t.facts.is_empty() {
        out.push_str("  (no facts yet)\n");
    }
    for (key, f) in &t.facts {
        let expiry = match f.expires_at {
            Some(e) => format!("expires {}", ymd(e)),
            None => "never expires".to_string(),
        };
        let stale = if f.is_stale(now) { ", STALE" } else { "" };
        out.push_str(&format!(
            "  {key} = {}  [{}, checked {}, {expiry}{stale}]\n",
            printable(&f.value),
            source_label(&f.source),
            ymd(f.checked_at)
        ));
    }
    Ok(out)
}

fn render_queue(nb: &Notebook) -> String {
    if nb.queue.is_empty() {
        return "No proposals waiting.\n".to_string();
    }
    let mut out = String::new();
    for p in &nb.queue {
        out.push_str(&format!("#{} {}.{} = {}\n", p.id, p.target, p.key, printable(&p.value)));
        match &p.citation {
            Some(c) => out.push_str(&format!("   cited: {}\n", printable(&c.tool))),
            None => out.push_str("   uncited: not seen in a recent tool output\n"),
        }
        for flag in &p.flags {
            out.push_str(&format!("   FLAG: {}\n", printable(flag)));
        }
        if !p.reason.is_empty() {
            out.push_str(&format!("   reason: {}\n", printable(&p.reason)));
        }
        if let Some(e) = &p.evidence {
            out.push_str(&format!("   evidence: {}\n", printable(e)));
        }
        match &p.base {
            Some(b) => out.push_str(&format!("   current value: {}\n", printable(b))),
            None if nb.targets.contains_key(&p.target) => out.push_str("   new fact\n"),
            None => out.push_str("   new fact on a new target\n"),
        }
    }
    out
}

/// One `notes` action against `store`. `confirm` asks a yes/no question
/// (false when nobody can answer); `read` reads an import file. Returns
/// what to print.
pub(crate) async fn execute(
    store: &dyn NotesStore,
    scrubber: &Scrubber,
    action: NotesAction,
    confirm: &mut dyn FnMut(&str) -> bool,
    read: &dyn Fn(&Path) -> Result<String, String>,
) -> Result<String, String> {
    let now = now_secs();
    match action {
        NotesAction::List => Ok(render_list(&load(store).await?, now)),
        NotesAction::Show { target } => render_show(&load(store).await?, &target, now),
        NotesAction::Queue => Ok(render_queue(&load(store).await?)),
        NotesAction::Add { target, kind, description, ttl_days } => {
            let kind = TargetKind::parse(&kind).ok_or_else(|| Refusal::BadKind.to_string())?;
            apply_ok(
                store,
                scrubber,
                Op::UpsertTarget { name: target.clone(), kind, description, default_ttl_days: ttl_days },
            )
            .await?;
            Ok(format!("Target {target} saved.\n"))
        }
        NotesAction::Set { target, key, value } => {
            apply_ok(store, scrubber, Op::SetFact { target: target.clone(), key: key.clone(), value })
                .await?;
            Ok(format!("{target}.{key} set.\n"))
        }
        NotesAction::Rm { target, key: Some(key), .. } => {
            apply_ok(store, scrubber, Op::RemoveFact { target: target.clone(), key: key.clone() })
                .await?;
            Ok(format!("{target}.{key} removed.\n"))
        }
        NotesAction::Rm { target, key: None, yes } => {
            let nb = load(store).await?;
            let n = nb
                .targets
                .get(&target)
                .ok_or_else(|| format!("no target named {}", printable(&target)))?
                .facts
                .len();
            if !yes && !confirm(&format!("Remove target {target} and its {n} facts?")) {
                return Err(format!("{target} was not removed"));
            }
            apply_ok(store, scrubber, Op::RemoveTarget { name: target.clone() }).await?;
            Ok(format!("Target {target} removed.\n"))
        }
        NotesAction::Expiry { target, key, days, never } => {
            let expires_at = if never { None } else { days.map(|d| now + u64::from(d) * DAY_SECS) };
            apply_ok(
                store,
                scrubber,
                Op::SetExpiry { target: target.clone(), key: key.clone(), expires_at },
            )
            .await?;
            Ok(match expires_at {
                Some(e) => format!("{target}.{key} goes stale on {}.\n", ymd(e)),
                None => format!("{target}.{key} never goes stale.\n"),
            })
        }
        NotesAction::Approve { id, value, force } => {
            let op = |force| Op::Approve { id, value: value.clone(), force };
            match apply(store, scrubber, op(force)).await? {
                Ok(r) => Ok(approved(id, &r)),
                Err(Refusal::Conflict { current }) => {
                    let proposed = load(store)
                        .await?
                        .queue
                        .iter()
                        .find(|p| p.id == id)
                        .map(|p| value.clone().unwrap_or_else(|| p.value.clone()))
                        .unwrap_or_default();
                    let question = match &current {
                        Some(c) => format!(
                            "#{id} has changed since it was proposed.\n  proposed: {}\n  current:  {}\nApprove anyway?",
                            printable(&proposed),
                            printable(c)
                        ),
                        None => format!(
                            "The fact was removed since #{id} was proposed.\n  proposed: {}\nApprove anyway?",
                            printable(&proposed)
                        ),
                    };
                    if !confirm(&question) {
                        return Err(format!(
                            "#{id} was left in the queue (it changed since it was proposed; \
                             approve with --force to accept it anyway)"
                        ));
                    }
                    let r = apply(store, scrubber, op(true)).await?.map_err(|r| refusal_message(&r))?;
                    Ok(approved(id, &r))
                }
                Err(refusal) => Err(refusal_message(&refusal)),
            }
        }
        NotesAction::Reject { id } => match apply_ok(store, scrubber, Op::Reject { id }).await? {
            OpResult::Rejected { target, key } => Ok(format!("Rejected #{id} ({target}.{key}).\n")),
            _ => Ok(format!("Rejected #{id}.\n")),
        },
        NotesAction::Export { targets } => {
            let nb = load(store).await?;
            if let Some(missing) = targets.iter().find(|t| !nb.targets.contains_key(*t)) {
                return Err(format!("no target named {}", printable(missing)));
            }
            let visible = if targets.is_empty() { Visibility::All } else { Visibility::Only(targets) };
            Ok(export(&nb, &visible))
        }
        NotesAction::Import { file, yes } => {
            let text = read(&file)?;
            let nb = load(store).await?;
            let diff = parse_import(&text, &nb, scrubber).map_err(|r| r.to_string())?;
            let mut preview = String::new();
            for t in &diff.new_targets {
                preview.push_str(&format!("+ target {} ({})", t.name, t.kind.as_str()));
                if let Some(d) = &t.description {
                    preview.push_str(&format!(": {}", printable(d)));
                }
                if let Some(days) = t.default_ttl_days {
                    preview.push_str(&format!(", facts stale after {days} days"));
                }
                preview.push('\n');
            }
            for (target, key, value) in &diff.added {
                preview.push_str(&format!("+ {target}.{key} = {}\n", printable(value)));
            }
            for (target, key, old, new) in &diff.changed {
                preview.push_str(&format!(
                    "~ {target}.{key}: {} -> {}\n",
                    printable(old),
                    printable(new)
                ));
            }
            if diff.added.is_empty() && diff.changed.is_empty() && diff.new_targets.is_empty() {
                return Ok(format!("Nothing to import ({} facts already the same).\n", diff.unchanged));
            }
            preview.push_str(&format!("{} unchanged\n", diff.unchanged));
            if !yes && !confirm(&format!("{preview}Import these changes?")) {
                return Err("nothing was imported".to_string());
            }
            let label = file
                .file_name()
                .map(|n| n.to_string_lossy().chars().take(200).collect::<String>())
                .filter(|n| !n.is_empty())
                .unwrap_or_else(|| "import".to_string());
            match apply_ok(store, scrubber, Op::Import { toml: text, file: label }).await? {
                OpResult::Imported { summary } => Ok(format!(
                    "{} added, {} changed, {} unchanged, {} new targets.\n",
                    summary.added, summary.changed, summary.unchanged, summary.new_targets
                )),
                _ => Ok("Imported.\n".to_string()),
            }
        }
    }
}

fn approved(id: u64, r: &OpResult) -> String {
    match r {
        OpResult::Approved { target, key } => format!("Approved #{id} ({target}.{key}).\n"),
        _ => format!("Approved #{id}.\n"),
    }
}

/// A y/N question on the terminal; no terminal means no.
fn ask(question: &str) -> bool {
    let stdin = std::io::stdin();
    if !stdin.is_terminal() {
        return false;
    }
    print!("{question} [y/N] ");
    let _ = std::io::stdout().flush();
    let mut line = String::new();
    if stdin.lock().read_line(&mut line).is_err() {
        return false;
    }
    matches!(line.trim(), "y" | "Y" | "yes" | "Yes")
}

fn read_import(path: &Path) -> Result<String, String> {
    let meta = std::fs::metadata(path).map_err(|_| format!("cannot read {}", path.display()))?;
    if meta.len() > MAX_IMPORT_BYTES {
        return Err(format!("{} is larger than 1 MiB", path.display()));
    }
    std::fs::read_to_string(path).map_err(|_| format!("cannot read {} as UTF-8 text", path.display()))
}

pub(crate) async fn run(action: NotesAction) -> anyhow::Result<()> {
    refuse_for_worker(&action, crate::notes_store::off_for_this_run()).map_err(anyhow::Error::msg)?;
    let Some(dir) = crate::notes_store::data_dir() else {
        anyhow::bail!("no home directory found, so there is nowhere to keep field notes");
    };
    let store = crate::notes_store::CoderNotesStore::open(&dir);
    let scrubber = if action.writes_text() {
        let Some((config_dir, state_dir)) = crate::secret_store::store_dirs() else {
            anyhow::bail!("no home directory found");
        };
        let secrets = crate::secret_store::CoderSecretStore::open(&config_dir, &state_dir);
        let scrubber = aivyx_fieldnotes::scrubber_from(&secrets).await.map_err(|_| {
            anyhow::anyhow!(
                "the secret store could not be read to check this value against your secrets"
            )
        })?;
        if let Some(note) = secrets.take_note() {
            eprintln!("{note}");
        }
        scrubber
    } else {
        Scrubber::default()
    };
    match execute(&store, &scrubber, action, &mut ask, &read_import).await {
        Ok(text) => {
            print!("{text}");
            Ok(())
        }
        Err(message) => anyhow::bail!(message),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aivyx_fieldnotes::{CitationLog, MemoryStore};
    use clap::Parser;
    use serde_json::json;

    #[derive(Parser, Debug)]
    struct Probe {
        #[command(subcommand)]
        action: NotesAction,
    }

    fn parse(args: &[&str]) -> Result<NotesAction, clap::Error> {
        let mut all = vec!["probe"];
        all.extend_from_slice(args);
        Probe::try_parse_from(all).map(|p| p.action)
    }

    fn none() -> Scrubber {
        Scrubber::default()
    }

    async fn run_on(store: &MemoryStore, args: &[&str], answer: bool) -> Result<String, String> {
        let mut confirm = |_: &str| answer;
        execute(store, &none(), parse(args).unwrap(), &mut confirm, &|_| Err("no files".into())).await
    }

    async fn seeded() -> MemoryStore {
        let store = MemoryStore::default();
        run_on(&store, &["add", "vm", "--kind", "host", "--description", "test VM"], false)
            .await
            .unwrap();
        run_on(&store, &["set", "vm", "ssh_user", "ubuntu"], false).await.unwrap();
        store
    }

    /// Queue a proposal for `vm.key = value` the way the agent's tool does.
    async fn propose(store: &MemoryStore, key: &str, value: &str) {
        aivyx_fieldnotes::tool::run_propose(
            store,
            &CitationLog::default(),
            &Visibility::All,
            &none(),
            &json!({ "target": "vm", "key": key, "value": value }),
            "s",
            now_secs(),
        )
        .await
        .unwrap();
    }

    #[test]
    fn parses_every_verb() {
        assert_eq!(parse(&["list"]).unwrap(), NotesAction::List);
        assert!(matches!(parse(&["add", "vm"]).unwrap(), NotesAction::Add { kind, .. } if kind == "other"));
        assert!(matches!(
            parse(&["rm", "vm", "--yes"]).unwrap(),
            NotesAction::Rm { key: None, yes: true, .. }
        ));
        assert!(matches!(
            parse(&["expiry", "vm", "k", "--days", "7"]).unwrap(),
            NotesAction::Expiry { days: Some(7), never: false, .. }
        ));
        assert!(parse(&["expiry", "vm", "k"]).is_err(), "days or never is required");
        assert!(parse(&["expiry", "vm", "k", "--days", "7", "--never"]).is_err());
        assert!(matches!(
            parse(&["approve", "3", "--value", "x", "--force"]).unwrap(),
            NotesAction::Approve { id: 3, force: true, .. }
        ));
        assert!(matches!(
            parse(&["export", "--target", "a", "--target", "b"]).unwrap(),
            NotesAction::Export { targets } if targets == ["a", "b"]
        ));
        assert!(parse(&["approve", "x"]).is_err());
    }

    #[test]
    fn ttl_days_must_be_1_to_3650() {
        assert!(matches!(
            parse(&["add", "vm", "--ttl-days", "3650"]).unwrap(),
            NotesAction::Add { ttl_days: Some(3650), .. }
        ));
        assert!(parse(&["add", "vm", "--ttl-days", "1"]).is_ok());
        for bad in ["0", "3651", "4294967295"] {
            assert!(parse(&["add", "vm", "--ttl-days", bad]).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_spawned_worker_cannot_change_notes_but_can_read_them() {
        for args in [
            &["add", "vm"][..],
            &["set", "vm", "k", "v"],
            &["rm", "vm", "k"],
            &["expiry", "vm", "k", "--never"],
            &["approve", "1"],
            &["reject", "1"],
            &["import", "x.toml"],
        ] {
            let action = parse(args).unwrap();
            let err = refuse_for_worker(&action, true).unwrap_err();
            assert!(err.contains("AIVYX_CODER_NO_FIELD_NOTES"), "{err}");
            assert!(refuse_for_worker(&action, false).is_ok(), "{args:?}");
        }
        for args in [&["list"][..], &["show", "vm"], &["queue"], &["export"]] {
            assert!(refuse_for_worker(&parse(args).unwrap(), true).is_ok(), "{args:?}");
        }
        // `run` applies it before touching the store.
        let src = include_str!("notes_cli.rs");
        assert!(src.contains(concat!("refuse_for_worker(&action, ", "crate::notes_store::off_for_this_run())")));
    }

    #[tokio::test]
    async fn a_replaced_proposal_id_says_so() {
        let store = seeded().await;
        propose(&store, "address", "10.0.0.5").await;
        // A new proposal for the same fact replaces #1 with #2.
        propose(&store, "address", "10.0.0.6").await;
        for verb in ["approve", "reject"] {
            let err = run_on(&store, &[verb, "1"], false).await.unwrap_err();
            assert!(err.contains("No proposal #1 here") && err.contains("replaced"), "{err}");
        }
        assert!(run_on(&store, &["approve", "2"], false).await.unwrap().contains("Approved #2"));
        assert_eq!(store.load().await.unwrap().targets["vm"].facts["address"].value, "10.0.0.6");
    }

    #[tokio::test]
    async fn show_names_the_targets_ttl() {
        let store = seeded().await;
        let show = run_on(&store, &["show", "vm"], false).await.unwrap();
        assert!(show.starts_with("vm (host, facts stale after 90 days)"), "{show}");
        run_on(&store, &["add", "vm", "--kind", "host", "--ttl-days", "30"], false).await.unwrap();
        let show = run_on(&store, &["show", "vm"], false).await.unwrap();
        assert!(show.starts_with("vm (host, facts stale after 30 days)"), "{show}");
    }

    #[tokio::test]
    async fn list_and_show() {
        let store = seeded().await;
        propose(&store, "address", "10.0.0.5").await;
        let list = run_on(&store, &["list"], false).await.unwrap();
        assert!(list.contains("vm (host): 1 fact"), "{list}");
        assert!(list.contains("1 proposal waiting"), "{list}");
        let show = run_on(&store, &["show", "vm"], false).await.unwrap();
        assert!(show.contains("test VM") && show.contains("ssh_user = ubuntu  [operator"), "{show}");
        assert!(run_on(&store, &["show", "nope"], false).await.is_err());
    }

    #[tokio::test]
    async fn queue_approve_and_reject() {
        let store = seeded().await;
        propose(&store, "address", "10.0.0.5").await;
        propose(&store, "port", "22").await;
        let q = run_on(&store, &["queue"], false).await.unwrap();
        assert!(q.contains("#1 vm.address = 10.0.0.5") && q.contains("uncited"), "{q}");
        assert!(run_on(&store, &["approve", "1"], false).await.unwrap().contains("Approved #1"));
        assert!(run_on(&store, &["reject", "2"], false).await.unwrap().contains("Rejected #2"));
        let nb = store.load().await.unwrap();
        assert_eq!(nb.targets["vm"].facts["address"].value, "10.0.0.5");
        assert!(nb.queue.is_empty());
    }

    #[tokio::test]
    async fn a_conflict_asks_and_declining_is_an_error() {
        let store = seeded().await;
        propose(&store, "ssh_user", "root").await;
        run_on(&store, &["set", "vm", "ssh_user", "admin"], false).await.unwrap();
        let err = run_on(&store, &["approve", "1"], false).await.unwrap_err();
        assert!(err.contains("left in the queue") && err.contains("--force"), "{err}");
        assert_eq!(store.load().await.unwrap().targets["vm"].facts["ssh_user"].value, "admin");
        // Saying yes forces it.
        run_on(&store, &["approve", "1"], true).await.unwrap();
        assert_eq!(store.load().await.unwrap().targets["vm"].facts["ssh_user"].value, "root");
    }

    #[tokio::test]
    async fn a_removed_fact_conflict_asks_too() {
        let store = seeded().await;
        propose(&store, "ssh_user", "root").await;
        run_on(&store, &["rm", "vm", "ssh_user"], false).await.unwrap();
        let mut asked = String::new();
        let mut confirm = |q: &str| {
            asked = q.to_string();
            false
        };
        let out = execute(
            &store,
            &none(),
            parse(&["approve", "1"]).unwrap(),
            &mut confirm,
            &|_| Err("no files".into()),
        )
        .await;
        assert!(out.is_err());
        assert!(asked.contains("was removed"), "{asked}");
        assert!(run_on(&store, &["approve", "1", "--force"], false).await.is_ok());
    }

    #[tokio::test]
    async fn removing_a_target_asks_unless_yes() {
        let store = seeded().await;
        assert!(run_on(&store, &["rm", "vm"], false).await.is_err());
        assert!(store.load().await.unwrap().targets.contains_key("vm"));
        run_on(&store, &["rm", "vm", "--yes"], false).await.unwrap();
        assert!(store.load().await.unwrap().targets.is_empty());
    }

    #[tokio::test]
    async fn expiry_days_and_never() {
        let store = seeded().await;
        let out = run_on(&store, &["expiry", "vm", "ssh_user", "--never"], false).await.unwrap();
        assert!(out.contains("never"), "{out}");
        assert_eq!(store.load().await.unwrap().targets["vm"].facts["ssh_user"].expires_at, None);
        run_on(&store, &["expiry", "vm", "ssh_user", "--days", "2"], false).await.unwrap();
        let e = store.load().await.unwrap().targets["vm"].facts["ssh_user"].expires_at.unwrap();
        assert!(e > now_secs() + DAY_SECS && e <= now_secs() + 2 * DAY_SECS + 5);
    }

    #[tokio::test]
    async fn a_secret_value_is_refused_without_echo() {
        let store = seeded().await;
        let secrets = Scrubber::new(&[("pw", "hunter2-secret")]);
        let mut no = |_: &str| false;
        let err = execute(
            &store,
            &secrets,
            parse(&["set", "vm", "password", "hunter2-secret"]).unwrap(),
            &mut no,
            &|_| Err("no files".into()),
        )
        .await
        .unwrap_err();
        assert!(!err.contains("hunter2"), "{err}");
    }

    #[tokio::test]
    async fn export_then_import_shows_the_diff_and_asks() {
        let store = seeded().await;
        let text = run_on(&store, &["export"], false).await.unwrap();
        assert!(run_on(&store, &["export", "--target", "ghost"], false).await.is_err());
        let fresh = MemoryStore::default();
        let mut asked = String::new();
        let mut confirm = |q: &str| {
            asked = q.to_string();
            true
        };
        let read = |_: &Path| Ok(text.clone());
        let out = execute(
            &fresh,
            &none(),
            parse(&["import", "/some/dir/notes.toml"]).unwrap(),
            &mut confirm,
            &read,
        )
        .await
        .unwrap();
        assert!(asked.contains("+ target vm (host): test VM"), "{asked}");
        assert!(asked.contains("+ vm.ssh_user = ubuntu"), "{asked}");
        assert!(out.contains("1 added"), "{out}");
        let nb = fresh.load().await.unwrap();
        assert_eq!(
            nb.targets["vm"].facts["ssh_user"].source,
            Source::Import { file: "notes.toml".into() }
        );
        // Declining imports nothing.
        let other = MemoryStore::default();
        let mut no = |_: &str| false;
        assert!(execute(&other, &none(), parse(&["import", "x.toml"]).unwrap(), &mut no, &read)
            .await
            .is_err());
        assert!(other.load().await.unwrap().targets.is_empty());
    }

    #[test]
    fn only_writing_actions_need_the_secret_store() {
        assert!(!NotesAction::List.writes_text());
        assert!(!NotesAction::Queue.writes_text());
        assert!(!NotesAction::Reject { id: 1 }.writes_text());
        assert!(NotesAction::Set { target: "a".into(), key: "b".into(), value: "c".into() }.writes_text());
    }
}
