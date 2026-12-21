# Playbooks

Some jobs are the same few tool calls every time: write a config file, run
the deploy command, check the service answers. A **playbook** freezes those
calls into a file, with a check on every step, so they run again exactly as
written — with no model deciding what to do next.

You make one by **freezing** calls a session already made, then editing the
draft: add a real check to each step, and turn the values that change into
params. You can also write one by hand. The same format works in Aivyx PA.

## Where playbooks live

One file per playbook, `<name>.toml`, in `~/.config/aivyx-coder/playbooks/`
(`$XDG_CONFIG_HOME/aivyx-coder/playbooks` if you set it). They are yours,
shared by every project on this machine; there are no project-level
playbooks. The directory is inside coder's config directory, which is in the
built-in `deny_paths`, so the agent's own file tools can't write a playbook.
Files are read every time, so an edit takes effect at once.

## The format

```toml
name = "deploy-web"              # must match the file name
description = "Build and deploy the web app"
unattended = false               # true: --auto runs may use it

[[param]]
name = "tag"
pattern = "v[0-9]+\\.[0-9]+\\.[0-9]+"   # optional; the whole value must match

[[step]]
tool = "run_command"
input = { command = "build" }
check = { exit = 0 }

[[step]]
tool = "run_shell"
input = { command = "git rev-parse --short HEAD" }
check = { exit = 0 }
capture = { rev = "regex:^([0-9a-f]{7,12})$" }

[[step]]
tool = "write_file"
input = { path = "deploy/VERSION", content = "{{param:tag}} {{var:rev}}" }
check = "none"

[[step]]
tool = "run_shell"
input = { command = "curl -fsS http://localhost:8080/health" }
check = { exit = 0, output_contains = "ok" }
retries = 3
retry_delay_secs = 5
```

- **Steps** (1 to 50) name a tool and its input, exactly as the model would
  call it. Any tool your session has works, except the playbook tools
  themselves: a playbook can't start another.
- **Every step has a `check`.** `exit`, `output_contains`, `output_matches`
  (a regex) and `json = { path = "a.b", equals = … }` can be combined;
  `check = "none"` opts out explicitly. For `run_command` and `run_shell`
  the checks read the command's stdout (stderr shows in the report when the
  step fails), and `exit` is its exit status.
- **`retries`** (at most 10) and **`retry_delay_secs`** (at most 600 s of
  waiting in all) repeat a step whose check failed. `on_fail = "continue"`
  goes on to the next step instead of stopping.
- **Placeholders** in inputs: `{{param:NAME}}` (given when you run it),
  `{{var:NAME}}` (captured by an earlier step), `{{note:TARGET.key}}` (a
  [field note](18-field-notes.md) of a target this project is granted), and
  `{{secret:NAME}}` (a [secret](17-secrets.md), substituted at dispatch like
  any tool call, never shown).
- **Captures** take a value from a step's output: `"regex:…"` (group 1, or
  the whole match) or `"json:a.b"`. A captured value must be one line, at
  most 256 characters, with no `{{` and no secret's value in it, or the step
  fails.

The file is at most 64 KB.

## Running one

In a session:

```text
/playbook                          list your playbooks
/playbook run deploy-web tag=v1.4.0
```

From a terminal, with no model:

```sh
aivyx-coder playbook run deploy-web tag=v1.4.0
```

Or the agent runs one with its `playbook_run` tool (`playbook_list` lists
them).

Either way you are asked **once**, for the whole run: the prompt shows the
plan — every step's tool and input, with params filled in, secrets as
handles, and each `{{var:…}}` with the pattern it must match. A playbook run
is never "always allowed". Then each step goes through coder's normal
path: `deny_paths`, read-only paths, the `.git` guard, plan mode, the
sandbox, checkpoints, secret substitution and scrubbing all apply to every
step. The approval only skips the per-step prompt — and not always:

- after a tool output (in this run or earlier in the session) looked like a
  prompt injection, every network step and every command step asks again;
- a step whose input holds a captured value asks when it writes a file that
  runs code later (a shell profile, a git hook, …);
- a command step asks when a captured value in it is anything but a plain
  token (letters, digits and `._@:+/=,-`, not starting with `-`).

The report says, for each step, its input (handles, never values), the end
of its output (the last 2 KB, scrubbed), the check result, captures, retries
and time, and where and why the run stopped. Ctrl+C stops the run before the
next step starts (a step already in its retry wait finishes that wait
first). After `/playbook run`, the model is told the outcome with your next
message, and `/undo` can take the run's changes back like a turn's.

`aivyx-coder playbook run` builds this project's session (the same tools,
`allowed_commands`, sandbox and checkpoints) and asks at the terminal. With
no terminal it can't ask, so the run is refused; `--yes` approves the plan
without asking (for scripts), but a step that must ask on its own is still
refused there. It exits non-zero unless the run succeeded.

### Plan mode, `--auto`, and who gets the tools

- Plan mode refuses a run, and doesn't offer `playbook_run`.
- An `--auto` run may only run a playbook marked `unattended = true`. Its
  steps still follow `--auto`'s rules: a command runs only if it is exactly
  one of your `[[permissions.allowed_commands]]`, and a step that would ask
  fails (no one is there to answer). An `--auto` run that has read flagged
  content starts no playbook.
- Delegated sub-agents, specialist teams and the MCP server get no playbook
  tools.

## Freezing a session

```text
/playbook freeze 3                 the last 3 tool calls, as frozen-<date>-<time>
/playbook freeze 3 deploy-web      … named deploy-web
```

```sh
aivyx-coder playbook freeze --session 1 --last 3 --out deploy-web
aivyx-coder playbook freeze --session 1 --from 4 --to 9 --out deploy-web
```

`--session` is the conversation's number in `/sessions` (1 = newest) or its
id; calls are numbered from 1, oldest first.

The draft holds the calls **as the model wrote them**: `{{secret:…}}`
handles stay handles, and any secret value typed out literally is replaced
by its handle (if your secrets can't be read, nothing is frozen). Only calls
that ran are frozen — not refused ones, not the enforced verification
command, and never a playbook run. The draft is saved owner-only (`0600`),
never over an existing playbook, with `check = "TODO"` on every step and
`unattended = false`. It can't run until you replace every `TODO` with a
real check (or `"none"`).

## Checking a playbook

```sh
aivyx-coder playbook list           every playbook, with its problems
aivyx-coder playbook show NAME      the file
aivyx-coder playbook check NAME     problems and warnings
```

**Problems** stop a playbook running (and `check` exits non-zero): a `TODO`
or empty check, an unknown tool, a param or capture that isn't declared, a
bad regex, too many steps or retries. **Warnings** don't:

- an `unattended` command step whose exact command isn't in
  `[[permissions.allowed_commands]]` — `--auto` will deny it;
- a captured value written into a file that a later command step runs
  (`write_file deploy.sh` with `{{var:…}}`, then `sh deploy.sh`) — that text
  runs **without a prompt**, since the write itself is an ordinary write;
- a capture whose regex can hold spaces or shell syntax (`\S+`, `.+`, `.*`,
  any `json:` capture) feeding a command — the step will ask, and fail under
  `--auto`.

Keep captures tight: `"regex:^([0-9a-f]{12})$"`, not `"regex:(\\S+)"`. Even a
plain token can be a whole command or host name, so capture only what the
next step needs. MCP tool names and field-note targets are checked when the
playbook runs.
