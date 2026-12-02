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
(`0600`), shared by every project on this machine.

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
  approval — and it works in `--auto` runs.

Delegated sub-agents can read the granted targets but not propose; the MCP
server and specialist teams get neither tool.

## Reviewing proposals

Each proposal shows the target, key and value, the agent's reason, and
whether it is **cited**: the value appeared, as a word of its own, in the
output of a tool the agent ran in that session (the last 50 outputs). The
field-notes tools' own output never counts. Uncited means the agent didn't
show where the value came from.

Cited does not mean true. A file or web page can contain a value someone
planted, and the agent may have read it there. A proposal is **flagged**
when its value or reason looks like a prompt injection, or when the tool
output it was cited from did. An `--auto` run that has read flagged content
can't propose at all for the rest of the run. You decide.

In the terminal UI, the status line shows how many proposals are waiting;
`/notes` opens them: `a` approves, `e` edits the value then approves, `r`
rejects, `Esc` closes. From the shell:

```sh
aivyx-coder notes queue
aivyx-coder notes approve 3
aivyx-coder notes approve 4 --value 192.0.2.11
aivyx-coder notes reject 5
```

If you changed or removed the fact after the agent proposed it, approving
shows both values and asks; `--force` approves anyway. In `--auto` runs,
proposals wait in the queue; the closing notice says how many, and the
`--report` file lists them (`field_note_proposals`: target, key and whether
cited, never the value). In an editor (ACP) session, `/notes` asks through
the editor's permission prompt.

If the agent proposes a fact's current value and a tool output in the
session shows it, the fact's check date moves forward without asking you —
nothing changes, the fact was just confirmed.

## Going stale

A fact goes stale 90 days after it was last checked (or after the target's
`--ttl-days`). A stale fact is still shown to the agent, marked as stale, so
it checks before relying on it. `aivyx-coder notes expiry docker-vm address
--days 30` or `--never` changes one fact.

## Moving notes to and from Aivyx PA

`aivyx-coder notes export > notes.toml` writes the targets and facts as TOML;
`aivyx-coder notes import notes.toml` shows what would change and asks. Aivyx
PA reads and writes the same format (`aivyx-pa notes export|import`).
Imported facts keep their check and expiry dates; an existing target keeps
its kind and description.
