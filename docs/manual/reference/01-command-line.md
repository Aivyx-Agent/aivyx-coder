# Command-line reference

```
aivyx-coder [FLAGS]
aivyx-coder pack <install|use|off|list|remove|check|inspect> …
aivyx-coder secret <set|list|bind|remove> …
aivyx-coder notes <list|show|add|set|rm|expiry|queue|approve|reject|export|import> …
```

Run it from the project you want to work on: the current directory is the
project. With no flags it opens the terminal UI. `aivyx-coder --help` prints
this list; `aivyx-coder --version` the version.

## Modes at a glance

| You want | Run |
|---|---|
| The terminal UI | `aivyx-coder` |
| To read and plan before any change | `aivyx-coder --plan` |
| To pick up where you left off | `aivyx-coder --resume` |
| To work unattended toward a goal | `aivyx-coder --auto "<goal>"` |
| To use it inside your editor | `aivyx-coder --acp` (your editor launches this) |
| To let another tool delegate coding to it | `aivyx-coder --mcp-server` |
| To set up, or change, the model | `aivyx-coder --setup` |

Combinations that aren't allowed are refused with a message: `--acp` and
`--mcp-server` each work alone (no `--plan`, `--auto` or `--resume`, and not
with each other), and `--auto` can't be combined with `--plan` or
`--resume`.

## Flags

### `--setup`

Run the setup wizard instead of the agent: it finds the local model server
that's running, lists its models, checks the one you pick really answers,
and writes `~/.config/aivyx-coder/config.toml`. If a config already exists
it asks before replacing it, keeping the old one as `config.toml.bak`. The
old one stays in use until you have answered everything.
Editors that use aivyx-coder over ACP also launch this for their
"terminal" sign-in step. See
[Install and first run](../guide/02-install-and-first-run.md).

### `--base-url`

Use this server address for this session instead of `[backend] base_url`,
e.g. `--base-url http://localhost:11434/v1`.

### `--model`

Use this model for this session instead of `[backend] model`, e.g.
`--model qwen3-coder:30b`. `[backend] model_entry` belongs to the configured
model, so another model ignores it.

### `--edit-format`

`native` or `prompted` — how the model writes file edits, for this session
only (overrides `[backend] edit_format`). `native` uses tool calls;
`prompted` teaches SEARCH/REPLACE text blocks, which small models often
manage better. Mainly for comparing the two on a given model. See
[A working session](../guide/03-a-working-session.md).

### `--resume`

Reopen a saved conversation for this project: the latest with `--resume`,
or number N from `/sessions` with `--resume=N` (note the `=`). See
[Sessions](../guide/06-sessions.md).

### `--plan`

Start in plan mode: the model can only read, search and build a task list
until you approve the plan with **Ctrl+P**. See [Plan mode](../guide/04-plan-mode.md).

### `--auto`

```
aivyx-coder --auto "make the parser handle trailing commas"
```

Work unattended toward the goal: no approval prompts, file edits and
pre-approved commands go ahead on their own, and the loop keeps going until
every task is done or the `[autonomous]` budget runs out. It needs a way to
check its work — a `[verification] command`, or a test command it can
detect in the project — and refuses to start without one. Not with `--plan`
or `--resume`. See [Autonomous and advanced modes](../guide/10-autonomous-and-advanced-modes.md).

### `--report`

```
aivyx-coder --auto "build the app in BRIEF.md" --report run.json
```

With `--auto` only. When the run stops, for any reason, write what
aivyx-coder checked itself to this file as JSON:
- the outcome and the stop notice;
- iterations and duration;
- the last verification result, and `edited_after_verification`: whether
  files were edited after that run (a run cut off mid-turn), so the result
  doesn't cover them;
- `verification_error`: why the last verification couldn't run (its command
  is refused, unknown or doesn't start), otherwise `null`;
- the `[verification] final_checks` results with their warning counts;
- every file the run changed, marking any in `read_only_paths`, and
  `read_only_touched`, the read-only files that changed anyway;
- the `[backend]` model, address (any `user:password@` part removed) and `reasoning_effort`;
- `model_requests`, `prompt_tokens`, `completion_tokens` and
  `peak_context_tokens` over the main loop's model requests (as the server
  reported them; sub-agents aren't counted);
- `checkpoints` and `checkpoint_failures` during the run;
- `sandboxed`: whether this build confined the commands it ran (`false` on
  macOS);
- `report_version` (2) and `coder_version`. The version goes up only when a
  field changes meaning or is removed, not when one is added.

The file is private to you (mode 600).

### `--headless`

```
aivyx-coder --auto "build the app in BRIEF.md" --headless --report run.json
```

With `--auto` only. Run without the terminal UI: for scripts, CI and
benchmarks. It's the default when stdout isn't a terminal, so piping or
redirecting the output is enough.

- **Progress** goes to stderr, one line per step, with the time since the
  run started: `[0:04:12] tool run_command test`, then
  `[0:04:31]   exit status: 101 (failed)`. Warnings and notices are printed
  in full; the model's own text only with `--verbose`.
- **The stop notice** and its facts go to stdout when the run ends.
- **The exit code** says how it ended:

  | Code | Meaning |
  |---|---|
  | 0 | goal achieved, the last verification passed (or never ran), and every final check passed |
  | 1 | goal achieved, but the last verification failed or couldn't run, or a final check failed |
  | 2 | the `[autonomous]` budget ran out |
  | 3 | turns kept failing (for example, the model server is down), or an error stopped the run from starting (for example, a config error) |
  | 4 | possible prompt injection detected |
  | 130 | stopped by `SIGINT` or `SIGTERM`, including during the final checks |

- **Stopping it:** `SIGINT` or `SIGTERM` ends the run the way Ctrl+C does in
  the TUI: running commands are killed and `--report` is still written. A
  signal during the final checks counts as cancelled (130). A second signal
  exits at once with 128 plus the signal (130 for `SIGINT`, 143 for
  `SIGTERM`) and writes no report. `SIGHUP` exits at once with 129 and
  writes no report.
- **Permissions:** nothing can be asked without a terminal, so anything that
  would need a person is refused. `--auto`'s gate already works this way.

### `--verbose`

```
aivyx-coder --auto "fix the failing test" --headless --verbose
```

With `--auto` in headless mode: also print the model's text to stderr as it
streams. `-v` for short.

### `--acp`

Run as an Agent Client Protocol server over standard input and output, so
an editor (Zed, or VS Code with an ACP client extension) can embed
aivyx-coder in its agent panel. You don't normally run this yourself — the
editor does. See [Editor integration](../guide/12-editor-integration.md).

### `--mcp-server`

Run as an MCP server over standard input and output, so another local MCP
client (such as Aivyx PA) can hand it coding tasks through its `code` and
`code_reply` tools. Refuses to start until `[mcp_server] max_access_level`
is set in the config. See [MCP](../guide/13-mcp.md).

### `--help`

Print the flags and exit.

### `--version`

Print the version and exit.

## Subcommands

`aivyx-coder pack …` manages config packs — see [Packs](../guide/16-packs.md).
`aivyx-coder secret …` manages secret handles — see
[Secrets](../guide/17-secrets.md). `aivyx-coder notes …` manages field
notes — see [Field notes](../guide/18-field-notes.md). `aivyx-coder playbook …`
manages playbooks — see [Playbooks](../guide/19-playbooks.md). None of them
starts a model, and none creates `config.toml`; only `playbook run` builds a
session (its tools, gate and sandbox), and it never asks the model anything.

### `pack install`

`aivyx-coder pack install <file>` — verifies the pack's signature against
`[pack] trusted_publishers` and the built-in keys, checks its aivyx-coder
part, and keeps it under `~/.config/aivyx-coder/packs/<name>/<version>/`,
replacing an older version.

### `pack use`

`aivyx-coder pack use <name> [--global] [--yes]` — use an installed pack in
this project, or with `--global` in every project. Asks before allowing each
of the pack's MCP servers, and then its verification commands (no terminal:
none allowed). `--yes` approves them all without asking, printing each with
`approved:` in front — for scripted setups. See
[Packs](../guide/16-packs.md#commands-a-pack-can-run).

### `pack off`

`aivyx-coder pack off [--global]` — stop using the pack in this project, or
the one used everywhere.

### `pack list`

`aivyx-coder pack list` — installed packs, their versions and where each is
in use.

### `pack remove`

`aivyx-coder pack remove <name>` — delete an installed pack and switch it
off everywhere.

### `pack check`

`aivyx-coder pack check <folder>` — for pack authors: checks a pack
folder's aivyx-coder part (its `AGENTS.md`, skills, roster and MCP servers)
and lists every problem. It also flags any backticked name in the skills or `AGENTS.md` that looks like a
misspelt aivyx-coder tool (an error in `pack check`, which exits non-zero; `pack
install` prints it as a `warning:` and installs anyway), and checks that
`AGENTS.md` names each of the pack's skills (an error everywhere).

### `pack inspect`

`aivyx-coder pack inspect <file> [--allow-untrusted]` — verifies a pack and
shows what it contains, including the exact commands its MCP servers would
run, and whether it passes its checks. `--allow-untrusted` shows a pack
signed by a key you haven't trusted yet.

### `secret set`

`aivyx-coder secret set <name> --tools <t>[,<t>…] [--host <h>]…
[--url-prefix <u>]… [--path <p>]… [--command <c>]…` — stores a secret and
says where it may be used. The value is asked for with a hidden prompt on a
terminal, or read from standard input to the end (one trailing newline is
dropped); it is never an argument or an environment variable, and is never
shown. `--tools` is required; `--host`, `--url-prefix`, `--path` and
`--command` narrow it and may be repeated. A value must be at least 6
characters. Setting an existing name replaces its value and binding. See
[Secrets](../guide/17-secrets.md).

### `secret list`

`aivyx-coder secret list` — one line per secret: its name, tools, any
narrowing lists, and when it was last used (`never` or a date). Never shows
a value, and doesn't open the keyring.

### `secret bind`

`aivyx-coder secret bind <name> --tools <t>[,<t>…] [--host <h>]…
[--url-prefix <u>]… [--path <p>]… [--command <c>]…` — replaces where a
secret may be used, keeping its value. An unknown name is an error.

### `secret remove`

`aivyx-coder secret remove <name>` — deletes a secret and its value. An
unknown name is an error (exit status non-zero).

### `notes list`

(Every `notes` command that changes the notebook — `add`, `set`, `rm`,
`expiry`, `approve`, `reject`, `import` — is refused when
`AIVYX_CODER_NO_FIELD_NOTES` is set, as it is for a worker another program
started and for every command coder's agent runs; reading still works. A
guard against accidental use, not a boundary: see the security model.)

`aivyx-coder notes list` — one line per target: its name, kind, how many
facts it has and how many are stale, then how many proposals are waiting.

### `notes show`

`aivyx-coder notes show <target>` — the target's kind, how many days new
facts stay fresh, its description and each fact
with its value, where it came from (you, the agent with the tool it was
cited from, or an import), the date it was last checked and when it goes
stale.

### `notes add`

`aivyx-coder notes add <target> [--kind <kind>] [--description <text>]
[--ttl-days <n>]` — adds a target, or changes an existing one's kind,
description and default expiry (facts kept). Kinds: `host`, `service`,
`repo`, `api`, `device`, `other` (the default). New facts go stale after 90
days unless `--ttl-days` says otherwise (1 to 3650; anything else is
refused before the notebook is touched).

### `notes set`

`aivyx-coder notes set <target> <key> <value>` — sets a fact on an existing
target. A value that contains one of your secrets is refused; store a
`{{secret:NAME}}` handle instead.

### `notes rm`

`aivyx-coder notes rm <target> <key>` removes one fact.
`aivyx-coder notes rm <target> [--yes]` removes a whole target with its facts
and pending proposals; it asks first unless `--yes` (with no terminal to
ask, it doesn't remove).

### `notes expiry`

`aivyx-coder notes expiry <target> <key> (--days <n> | --never)` — when the
fact goes stale. A stale fact is still shown to the agent, marked as stale.

### `notes queue`

`aivyx-coder notes queue` — the agent's proposals waiting for you: number,
`target.key = value`, whether the value was **cited** (seen in a recent
tool output in that session, with the tool) or uncited, any injection
flags, the agent's reason and the current value if the fact exists.

### `notes approve`

`aivyx-coder notes approve <id> [--value <v>] [--force]` — makes the
proposal a fact (with `--value`, your edited value). If the fact changed or
was removed since the proposal, it shows the proposed and current values and
asks; `--force` approves without asking. Declining, or no terminal to ask,
leaves the proposal in the queue and exits non-zero.

### `notes reject`

`aivyx-coder notes reject <id>` — drops the proposal.

A new proposal for a target and key that already has one waiting replaces
it under a new id, so what you approve is what you last saw. Approving or
rejecting an id that isn't waiting says "No proposal #N here: it doesn't
exist, was replaced by a newer proposal for the same fact, or was already
reviewed"; run `notes queue` for the current ids.

### `notes export`

`aivyx-coder notes export [--target <t>]…` — prints the targets and facts
(all, or the named ones) as TOML. Proposals are not exported.

### `notes import`

`aivyx-coder notes import <file> [--yes]` — imports an export from
aivyx-coder or Aivyx PA (at most 1 MiB). It prints what would change (new
targets with their kind, description and expiry; added and changed facts)
and asks unless `--yes`. Existing targets keep their kind and description;
imported facts keep their check and expiry dates.

### `playbook list`

`aivyx-coder playbook list` — every playbook in
`~/.config/aivyx-coder/playbooks`: its name, `(unattended)` if marked so, the
first line of its description, and each problem that stops it running (a
file that doesn't parse shows the parse error).

### `playbook show`

`aivyx-coder playbook show <name>` — prints the file. Control and invisible
characters are shown as escapes, line by line, as everywhere a playbook or
its report is printed.

### `playbook check`

`aivyx-coder playbook check <name>` — lists the playbook's problems (a
`TODO` or empty check, an unknown or playbook tool, an undeclared param or
capture, a bad regex, too many steps or retries) and exits non-zero if there
are any. Then its warnings, which don't stop it: an `unattended` command
step whose exact command isn't in `[[permissions.allowed_commands]]`, or an
`unattended` MCP tool step (`--auto` will deny either), a captured value
written into a file a later command step runs (it runs without a prompt),
and a loose capture (`\S+`, `.+`, `.*`, any `json:`) feeding a command or
MCP tool step (the step will ask). Warnings are heuristics: a step may
still ask when none fired. MCP tool names and field-note targets are
checked when it runs.

### `playbook run`

`aivyx-coder playbook run <name> [<param>=<value>...] [--yes]` — runs the
playbook with no model: builds this project's session (tools,
`allowed_commands`, deny paths, sandbox, checkpoints), shows the plan on
stderr and asks once; every step still goes through the deny rules, and a
step that must ask on its own (a network or command step after a flagged
tool output, a captured value aimed at a file that runs code later, or a
captured value that isn't a plain token in a command) asks again. With no
terminal the answer is no. `--yes` approves the plan without asking; a run
started this way, from a script, is not under `--auto`'s limits (any
playbook, any command its steps name), which is intended. The report goes
to stdout; the exit status is non-zero unless the run succeeded. Needs a
`config.toml`.

### `playbook freeze`

`aivyx-coder playbook freeze --session <n|id> (--last <n> | --from <i> --to
<j>) --out <name>` — saves tool calls from one of this project's saved
conversations (its number in `/sessions`, 1 = newest, or its id) as a draft
playbook `<name>`: the calls that ran, as the model wrote them, with any
secret value replaced by its handle (refused if your secrets can't be read),
every check `TODO` and `unattended = false`. Calls are numbered from 1,
oldest first. Saved owner-only (`0600`), never over an existing playbook.
