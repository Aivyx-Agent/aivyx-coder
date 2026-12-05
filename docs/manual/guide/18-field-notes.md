# Field notes

Some facts keep coming up: the address of the box you deploy to, the user you
SSH in as, where its compose files live. **Field notes** keep those facts in
one place, per named **target**, so the agent can read them instead of
guessing or asking again. You decide what goes in: the agent can only
*propose* a fact, and it isn't a fact until you approve it.

## Targets and facts

A target is anything you work on: a host, a service, a repo, an API, a
device. It holds short `key = value` facts:

```sh
aivyx-coder notes add docker-vm --kind host --description "Ubuntu VM on Proxmox"
aivyx-coder notes set docker-vm address 192.0.2.10
aivyx-coder notes set docker-vm ssh_user ubuntu
aivyx-coder notes set docker-vm ssh_key '{{secret:docker_vm_key}}'
aivyx-coder notes show docker-vm
```

A value is one line, at most 512 characters. Never put a secret's value in a
note: a value (or a target name or key) that contains one of your
[secrets](17-secrets.md) is refused. Store its `{{secret:NAME}}` handle
instead.

The notes live in one file, `field-notes.json` in coder's state directory
(`0600`), shared by every project on this machine. That directory is in the
built-in `deny_paths` wherever it actually is (`~/.local/state/aivyx-coder`,
`$XDG_STATE_HOME/aivyx-coder`, or `~/Library/Application Support/aivyx-coder`
on macOS), so the agent's file tools can't edit the notebook directly.

## Which projects see which targets

A project sees **no** targets until you grant them, in
`~/.config/aivyx-coder/config.toml`:

```toml
[[field_notes.projects]]
path = "~/homelab"
targets = ["docker-vm", "nas"]
```

A session sees the targets of every entry whose `path` is its working
directory or a directory above it. The path must be absolute (or start with
`~`). Nothing in a repository can grant itself targets. A session with no
grant gets no field-notes tools and no list of targets.

With a grant, the agent's instructions list the granted targets (name, kind,
how many facts, how many stale), and it gets two tools:

- `field_notes_read` returns a target's facts, each with where it came from
  and when it was last checked.
- `field_notes_propose` queues a new or changed fact for you to review. It
  asks you nothing when it's called — your review of the queue is the
  approval — and it works in `--auto` runs and in plan mode (it changes
  nothing; it only adds to your queue).

The queue holds at most 50 proposals, across **all** projects on this
machine: once it is full, every project's proposals are refused until you
approve or reject some.

Delegated sub-agents can read the granted targets but not propose; the MCP
server and specialist teams get neither tool.

## Reviewing proposals

Each proposal shows the target, key and value, the agent's reason, and
whether it is **cited**: the value appeared, as a word of its own, in the
output of a tool the agent ran in that session (the last 50 outputs). Output
the model wrote itself never counts: the field-notes tools' own output,
delegate and specialist answers, memory, the task list and mission plan,
file edits' echoes, commit messages and PR bodies, generated images and
SVGs. Uncited means the agent didn't show where the value came from.

Cited does not mean true. A file or web page can contain a value someone
planted, and the agent may have read it there — or written it there itself
first (a file it wrote, a command that echoes its argument). A proposal is **flagged**
when its value or reason looks like a prompt injection, or when the tool
output it was cited from did. An `--auto` run that has read flagged content
can't propose at all for the rest of the run. You decide.

In the terminal UI, the status line shows how many proposals are waiting;
`/notes` opens them one at a time: `y` approves, `r` rejects, `e` stops the
review and puts `/notes approve N <value>` in the input box for you to edit
and send, and `n`, `Esc` or `Enter` leaves the proposal queued and moves to
the next. `a` shows all of a long proposal, `j`/`k` scroll it, and `Ctrl+C`
leaves it queued and cancels. `/notes approve N [value]` and `/notes reject
N` act on one proposal. From the shell:

```sh
aivyx-coder notes queue
aivyx-coder notes approve 3
aivyx-coder notes approve 4 --value 192.0.2.11
aivyx-coder notes reject 5
```

If the agent proposes the same target and key again before you review it,
the new proposal replaces the old one under a **new number**: approving the
old number is refused ("No proposal #N here: it doesn't exist, was
replaced …"), so you never approve
a value you didn't see. A `/notes` review that hits a replaced proposal says
so and moves on; run `/notes` again to see the new one.

If you changed or removed the fact after the agent proposed it, approving
shows both values and asks; `--force` approves anyway. In `--auto` runs,
proposals wait in the queue; the closing notice says how many, and the
`--report` file lists them (`field_note_proposals`: target, key and whether
cited, never the value). Only you approve or reject: in autonomous mode
(`--auto`), or a session with no way to ask you, `/notes approve` and
`/notes reject` are refused and `/notes`
only lists the queue, so a goal or brief that says `/notes approve 3`
approves nothing. The same goes for `aivyx-coder notes approve` run as a
command the agent runs (see the next section). In an editor (ACP) session, `/notes`
asks through the editor's permission prompt.

If the agent proposes a fact's current value and a tool output in the
session shows it, the fact's check date moves forward without asking you —
nothing changes, the fact was just confirmed. Not when that output looked
like a prompt injection: then the proposal waits in the queue, flagged. This is best effort: the
output may be one the agent produced itself (see "Cited does not mean true"
above). A refresh shows in the transcript as the `field_notes_propose`
call's result (`refreshed: target.key is checked as of now`) and moves the
`checked` date `aivyx-coder notes show` prints; coder keeps no separate log
of refreshes.

## Workers started by another program

A program that starts aivyx-coder as a worker (Aivyx PA's board does) sets
`AIVYX_CODER_NO_FIELD_NOTES=1`. Any value other than empty or `0` turns
field notes off for that run: no tools, no list of targets, no citations,
and `/notes` says field notes are not available in this run. The worker's
brief is written by a model, and the operator reviewing proposals is the
one who started the other program, not this run.

With the variable set, `aivyx-coder notes` can read the notes but not
change them (no `approve`, `reject`, `add`, `set`, `rm`, `expiry` or
`import`). coder also sets it on **every** command the agent or the project
runs, in every mode — `run_command`, `run_shell`, the REPL, git tools and
their hooks, MCP and LSP servers, tests and checks — after the command's
own `env`, so an `allowed_commands` entry or a secret can't turn it off. An
agent that runs `aivyx-coder notes approve 3` is refused.

This is a guard against accidental or naive use, not a security boundary:
a command can unset the variable (`env -u AIVYX_CODER_NO_FIELD_NOTES …`).
The real barrier is the OS sandbox: on Linux, Landlock lets commands write
only inside the project, so they can't change the notebook in coder's state
directory however they're run. On macOS, a build without the sandbox, or
Linux with `[sandbox] require_enforcement = false` on a kernel without
Landlock, there is no such barrier, and an approved command could change
the notes.

## Going stale

A fact goes stale 90 days after it was last checked (or after the target's
`--ttl-days`, 1 to 3650 days). A stale fact is still shown to the agent, marked as stale, so
it checks before relying on it. `aivyx-coder notes expiry docker-vm address
--days 30` or `--never` changes one fact.

## Moving notes to and from Aivyx PA

`aivyx-coder notes export > notes.toml` writes the targets and facts as TOML;
`aivyx-coder notes import notes.toml` shows what would change and asks. Aivyx
PA reads and writes the same format (`aivyx-pa notes export|import`).
Imported facts keep their check and expiry dates; an existing target keeps
its kind and description.
