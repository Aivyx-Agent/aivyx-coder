# Security model

aivyx-coder assumes the model may be wrong — or deliberately manipulated by
something it read. Protection is layered, and no single layer is the whole
story:

1. **`deny_paths`** — files and folders that are never accessible.
2. **The confirmation gate** — every tool call is checked, and anything
   with an effect asks you.
3. **Landlock + seccomp** — on Linux, every program the model runs is
   confined by the kernel.

Model traffic stays on your machine or network: requests to the model
server, to `mold serve` and to `aivyx-broker` never go through a proxy, even
when `HTTP_PROXY` or `ALL_PROXY` is set. Only `web_fetch` and `web_search`,
which reach the internet, use a configured proxy.

Plus checkpoints, so a turn can be taken back (`/undo`), and a
prompt-injection scan on everything that re-enters the model's context. What
this does **not** protect against is in
[Troubleshooting → Known limitations](../guide/15-troubleshooting.md#known-limitations).

## The default deny list

Built in, and always merged with any `deny_paths` you add:

`~/.ssh`, `~/.aws`, `~/.config/aivyx-coder`, `~/.local/state/aivyx-coder`,
`~/.config/aivyx-pa`, `~/.local/share/aivyx-pa`,
`~/.config/aivyx-wardcorn`, `~/.local/state/aivyx-wardcorn`,
`~/.gnupg`, `~/.netrc`, `~/.docker/config.json`, `~/.kube/config`,
`~/.npmrc`, `~/.pypirc`, `~/.config/gcloud`, `~/.azure`,
`~/.cargo/credentials.toml`, `~/.cargo/credentials`, `~/.config/gh`,
`~/.config/hub`, `~/.git-credentials`, `~/.config/git/credentials`,
`~/.config/rclone`, `~/.config/containers/auth.json`, `~/.pgpass`,
`~/.my.cnf`, `~/.gem/credentials`, `~/.vault-token`,
`~/.terraform.d/credentials.tfrc.json`; keyrings and password stores
(`~/.local/share/keyrings`, `~/.local/share/kwalletd`, `~/.password-store`);
browser, mail and messenger profiles (`~/.mozilla`, `~/.thunderbird`,
`~/.config/google-chrome`, `~/.config/chromium`, `~/.config/BraveSoftware`,
`~/.config/Signal`, `~/.local/share/signal-cli`); `/run/secrets` (container
secrets); and anywhere in a project:
`.env`, `.env.*`, `id_rsa`, `id_ed25519`, `id_ecdsa`, `id_dsa`,
`id_ed25519_sk`, `id_ecdsa_sk`, `*.pem`, `*.key`, `*.p12`, `*.pfx`, `*.kdbx`.
The file `[backend] api_key_file` names is denied too, and so are Aivyx
Wardcorn's folders where `XDG_CONFIG_HOME` or `XDG_STATE_HOME` moves them: an
agent that knows Wardcorn's decoys could step around them.

## 1. `deny_paths` — a hard block

`permissions.deny_paths` (default `~/.ssh`, `~/.aws`, plus several more —
see the [configuration reference](03-configuration.md)) are paths that are never accessible,
checked before any prompt or cache. An entry containing a `/` (or a bare
`~`) is `~`-expanded and **symlink-canonicalized**, and the check matches
any path *at or under* that denied entry — unchanged from before. An
entry with **no path separator** (e.g. `.env`, `*.pem`) is instead a
**basename-glob pattern**: it matches any file with that name anywhere,
not just one fixed absolute location — useful for a project-local secret
file that recurs across every project directory the agent might be
pointed at, which a fixed absolute path can't express.

A relative entry with a `/` (`secrets/prod`) is under the folder aivyx-coder
runs in, whether it exists yet or not. A pattern can't have a folder in it:
`config/*.key` protects nothing, and a note at the start says so for this
and any other `deny_paths` or `read_only_paths` entry that can't match.

A `deny_paths` list in `config.toml` is **merged** with the built-in
defaults, never a replacement for them: the deserializer unions your
entries with the current build's defaults (de-duplicated by exact string
match) before anything else sees the list. This is deliberate — silently
losing a security-critical default (e.g. `~/.local/state/aivyx-coder`,
which stops the model from planting a fake memory-topic file or
self-approving its own pending permission gate) just because you set your
own `deny_paths` for a project-local secret would be a much worse failure
mode than "you can't remove a default via config." There is currently no
way to *remove* a built-in default through config. This covers:

- **File tools** (`read_file`/`write_file`/`edit_file` and the others): the
  resolved target is checked directly, also before an edit that doesn't fit
  reports what the file says instead.
- **Search tools** (`grep`/`glob`): every walked entry is checked, so a search
  rooted *above* a denied directory still can't descend into it.
- **Command tools** (`run_command`/`run_shell`): for a path-separator entry,
  `deny_paths` is enforced at the **kernel** level on the Linux binary — the
  Landlock sandbox (below) simply never grants access to a denied path, so a
  shell command physically cannot read or write it regardless of how the
  command is phrased (redirection, env vars, etc.). On the macOS binary there
  is no Landlock, so this reduces to the same gate-only enforcement as reads
  below — see [Install and first run](../guide/02-install-and-first-run.md#platform-support). Basename-glob entries (no separator, e.g.
  `.env`, `*.pem`) are enforced too: `LandlockConfiner` resolves them to
  concrete file paths on **every** spawn by scanning the working directory
  and any configured `extra_read_paths` (the roots a project's own secrets
  could plausibly live under), then excludes those resolved paths — and any
  hard-link alias of them under those roots — from *every* grant, including
  the fixed system paths (`/usr`, `/lib`, etc.), in case the working
  directory happens to be nested inside one of them. A denied file created
  after startup is therefore denied to the next command too. What's *not*
  scanned is the system paths' own contents for unrelated matches
  (recursively walking `/usr` for a project-local pattern would be
  substantial, pointless work) — only files nested under the working
  directory or `extra_read_paths` are ever discovered.
  `~/.cargo/credentials(.toml)`, `~/.config/git/credentials` and
  `~/.git-credentials` are always
  unreadable to commands, even with no `deny_paths` configured.

What was committed before is not covered: a command such as
`git show HEAD:.env` reads the repository's history, not the file. Keep
secrets out of the repository, and change one that got in.

### `read_only_paths` — fixed inputs

`permissions.read_only_paths` lists files the model may **read but not
change**: the task's own inputs, such as a brief and its data.

- **What's refused:** a write, delete or move (either end) of a matching
  path, or a move of a directory that contains one, at the same tier as
  `deny_paths`, in every mode, without a prompt.
  The denial tells the model to fix its test or code instead.
- **How entries match:**
  - a relative entry is resolved against the project root, and covers
    everything under it;
  - an entry with `*`, `?` or `[` matches any file of that name.
- **Who it applies to:** the main agent, `delegate_task` sub-agents (which
  share its gate) and every specialist's scoped gate.

This is a guard against the model's mistakes, not a security boundary.
Commands are not covered: Landlock grants write access to the whole project,
so an approved command can still change these files. An autonomous run's
stop notice and `--report` mark any read-only file that changed anyway. Empty
by default.

## 2. `ConfirmationGate` — human-in-the-loop, tiered trust

Every tool call passes through the gate before it runs:

1. **Denied** (`deny_paths`) → blocked, no prompt.
2. **`.git` write block**: any `Write`/`Delete`/`Move` whose target has a
   `.git` path component (a repo's own metadata directory, at any depth —
   `touches_git_metadata`), or targets the global `~/.gitconfig`/
   `~/.config/git` (`touches_global_git_config`), is hard-denied here too —
   same tier as `deny_paths`, before any prompt, in every mode. A file
   written there (a hooks script, `core.fsmonitor`/`filter.<x>.clean` in
   `.git/config`, or a tracked `.gitattributes` line) makes a *later*,
   unconfined git invocation — the pre-write checkpoint's `git add -A`,
   `git_read`, `git_commit` — run an attacker-chosen program, turning "may
   edit files" into "may run any program." Deliberately **not** folded into
   `deny_paths` itself for the global-config case: that list is also
   consumed by the Landlock read-grant builder below, which grants exactly
   `~/.gitconfig`/`~/.config/git` so a *confined* `git` child process can
   still read the user's own identity (an existing-but-unreadable git
   config is fatal to git) — a `deny_paths` entry there would strip that
   grant instead of just blocking the model's own write. Read actions are
   unaffected (`read_file .git/HEAD` stays allowed). `git_read`'s own
   invocations additionally prefix every argv with `-c core.fsmonitor=false`
   (plus `--no-ext-diff --no-textconv` for `diff`, `log.showSignature=false`
   and `--no-show-signature` for `log`), and `git_commit`'s `add`/`commit`
   calls get the same `-c core.fsmonitor=false` prefix, as defense in depth
   against a config entry that predates this block or was written by the
   user themselves — the user's own hooks still run intentionally either way.
   The user-typed `/diff` and `/commit` commands also run some git
   unconfined (reading diffs; staging and unstaging), as do the pre-write
   checkpoint, `/undo`'s restore, and the `git_commit`/`git_push`/
   `git_branch` approval previews. The gate's block stops *tools* writing
   `.git`, but a confined, approved command may still write anything under
   the project — `.git/config`, `.git/hooks` and `.gitattributes`
   included. So every unconfined git call switches off fsmonitor, hooks
   (`core.hooksPath=/dev/null` — plumbing like `update-ref` would otherwise
   run `reference-transaction`) and commit signing, and turns off every
   filter driver defined in the repository's *own* config (filters from
   your global config, such as git-lfs, still apply); every unconfined diff
   adds `--no-ext-diff --no-textconv`. The commit itself runs confined, like
   `git_commit`, so your own hooks still run there.
3. **Reads** (`read_file`/`grep`/`glob`) → auto-allowed, no prompt. A read has
   no side effect on its own, so prompting on every read would make the tool
   unusable. This auto-allow is **not** scoped to the project's working
   directory — any path the model asks to read is served unless it falls
   under a `deny_paths` entry, since there is no Landlock-style kernel
   enforcement on in-process file reads (Landlock only confines spawned
   child processes, see "Landlock + seccomp" below). `deny_paths` is
   therefore the *only* boundary on what the model can read; keep it
   current for anything sensitive outside the default list. (But note: read
   output re-enters the model's context — see [Known limitations](../guide/15-troubleshooting.md#known-limitations).)
   `Internal` actions (`set_tasks`, which mutates only
   the agent's own session state, and `load_skill`, which only reads from the
   skill library and returns its content) are auto-allowed on the same basis,
   but are a distinct action kind so audit logs never record a state change as
   a "read" — and so a tool that touches the outside world can't honestly
   describe itself as internal.
4. **Plan mode** (when active) → every remaining action is denied outright,
   with a reason the model can read. This check deliberately sits *before*
   the Always-Allow cache and the pre-approved command tier below: an
   approval you granted before entering plan mode cannot execute during it.
   Only the user can toggle the mode (Ctrl+P / `--plan`) — the model has no
   way to exit it. Belt-and-braces: in plan mode the mutating tools aren't
   even offered to the model in the request, so this gate tier is the
   backstop for a hallucinated call, not the primary UX.
5. **Everything else** → a held strip that asks for a signature, showing the exact
   target/command and (for edits) a diff. Choosing **Always Allow** caches that
   *exact* target `(program, args)` or path for the rest of the session —
   except for a target flagged by `runs_code_later` (below), where Always
   Allow isn't offered at all. Input to a live session (`repl_send`) asks
   nothing at first, since starting the session was approved. Once the session
   is flagged for prompt injection, each input asks. A command or diff longer than the
   strip's page is wrapped and scrolls (Down/Up, PgDn/PgUp, Home/End); a row
   says which lines are on screen and how many there are, `y` does nothing in
   a window too small to show any of it, and Always Allow (`A`) is offered only once the end of the
   text has been on screen; `a` jumps to the end. Enter denies.
6. **Pre-approved commands**: entries in `permissions.allowed_commands` are
   seeded into the Always-Allow cache at startup, so a command you already
   trusted by writing it into config runs without a prompt. This is the
   command-level allowlist tier. Under `--auto` with no `[verification]
   command` configured, a detected test command is seeded the same way, as
   a synthetic `detected-tests` entry (see [Autonomous and advanced modes](../guide/10-autonomous-and-advanced-modes.md)) — this
   lets the model run that one command via `run_command` too, but grants no
   new capability, since auto-verify already runs it unconditionally after
   every batch of edits.

**Files that run code later** (`runs_code_later`, audit finding M1,
2026-10-02): a shell startup or logout file (`~/.bashrc`, `~/.bash_aliases`,
`~/.zshrc`, `~/.profile`, `~/.zshenv`,
`~/.bash_profile`/`.bash_login`/`.zprofile`/`.zlogin`,
`~/.bash_logout`/`.zlogout`, `~/.config/fish/config.fish` or anything under
`~/.config/fish/conf.d/` or `functions/`), an X session file (`~/.xprofile`,
`~/.xinitrc`, `~/.xsession`, `~/.xsessionrc`), an XDG autostart entry
(`~/.config/autostart/`), a login environment file
(`~/.config/environment.d/`, `~/.config/plasma-workspace/env/`), a systemd
user unit (`~/.config/systemd/user/`, `~/.local/share/systemd/user/`) or a
macOS launch agent (`~/Library/LaunchAgents/`) counts under its real path
too, when it is a link into a dotfiles folder, and under `$XDG_CONFIG_HOME`
when that is set. The same goes for the global git config in tier 2. Such a
file runs outside Landlock's confinement scope
every time it's triggered — a new shell, a login, a service start — not
just within this session, and Landlock only ever scopes *this* process's
spawned children. These aren't blocked (editing your own dotfiles is a
legitimate, common request), but tier 5's request shows an
extra warning line (in the terminal: "runs later: this file runs every time
you open a shell, outside the sandbox") and doesn't offer
**Always Allow** at all for such a target, in both the TUI and ACP's
`session/request_permission` — one approval must not silently bless every
future edit to a file with this kind of reach.

Denials carry their reason through to the model (`plan mode is active…`,
`target is under a configured deny_paths entry…`, `the user denied this
action`), so it can adapt instead of blindly retrying.

All gate decisions (allow / deny / always-allow) are logged to `aivyx.log` in
the config directory (`~/.config/aivyx-coder/aivyx.log` on Linux), so a session's permission history is auditable after the
fact.

## 3. Landlock + seccomp — kernel-enforced process confinement

This tier is Linux-only — see [Install and first run](../guide/02-install-and-first-run.md#platform-support). On the macOS
binary, process execution stops after tier 2 (`ConfirmationGate`); no
OS-level confinement applies. aivyx-coder shows a warning at start-up, and `--report`
records `"sandboxed": false`.

Confinement isn't limited to `run_command`/`run_shell` — it applies to every
tool that spawns a child process: `git_commit`/`git_push`/`git_branch`/
`git_pr`/`git_read`'s `git` invocations (and `gh`), `/test`, `/commit`,
`repl_start`, `find_references`/`go_to_definition`'s `rust-analyzer` spawn,
and MCP servers at startup. Each such child process is confined via Linux
**Landlock** (filesystem scoping) and a **seccomp-bpf** syscall denylist,
applied in the forked child before `exec`:

- **Write** access: the working directory + a **private temp directory**
  (exported to commands as `TMPDIR`, one per confiner: the lead agent's
  lives until aivyx-coder exits normally, each specialist session and each
  `delegate_to_specialist` call gets its own, deleted when that session or
  delegation ends — so a specialist's commands see a different `$TMPDIR` than yours), minus any `deny_paths` nested inside them (carved out
  precisely, since Landlock has no "deny" rule — the working directory is
  granted child-by-child around a denied subpath rather than wholesale). The
  shared `/tmp` is **not** writable, so a command can't read or tamper with
  other programs' temp files; tools that honour `TMPDIR` (`mktemp`, rustc,
  Python's `tempfile`, ...) just work. `[sandbox] share_system_tmp = true`
  restores the old shared-`/tmp` grant for tools that hard-code `/tmp`.
  Every confined command gets `AIVYX_CODER_SANDBOX=landlock` in its
  environment; every failed confined `run_command`/`run_shell`/`/test` run
  tells the model the sandbox may be the cause and not to change the code
  to work around it (in more detail when the output shows a permission
  error).
- **Read** access: the working directory + a bounded list of common
  system/toolchain paths (`/usr`, `/lib`, `/bin`, `/etc`, `~/.cargo`,
  `~/.rustup`) + any `sandbox.extra_read_paths` you configure — again minus
  `deny_paths`. Deliberately *not* "read everything," so credentials outside
  the granted set are unreadable by a shell command even after you approve it.
- **Blocked syscalls**: `ptrace`, `process_vm_readv/writev`, `io_uring_*`,
  `mount`/`umount2`, `reboot`, `kexec_*`, module loading, `pivot_root`,
  `swapon/off`, `bpf`, `perf_event_open`, the keyring calls (`keyctl`/`add_key`/
  `request_key`), `userfaultfd`, `unshare`/`setns`, `clone` with any
  `CLONE_NEW*` flag (so no rootless containers, `bwrap` or Chromium's
  sandbox), `personality`, and a few more — confinement-escape and
  privilege-escalation primitives a coding agent's commands never
  legitimately need.
- **No local daemons**: `socket(AF_UNIX)` fails with `EPERM`, and
  `SSH_AUTH_SOCK`, `GPG_AGENT_INFO`, `DBUS_SESSION_BUS_ADDRESS`,
  `XDG_RUNTIME_DIR`, `WAYLAND_DISPLAY` and `DISPLAY` are removed from the
  command's environment. Landlock doesn't gate `connect()` to an existing
  Unix socket, so without this a command could ask the D-Bus session bus
  (`systemd-run --user ...`) to run anything **outside** the sandbox. The
  cost: ssh-agent (`git push` over ssh with an agent), gpg/ssh commit
  signing, `docker`, `psql`/`mysql` over their default sockets, git
  credential-cache/libsecret helpers and `systemctl --user` don't work in
  confined commands. MCP servers are confined the same way: their stdio
  transport is a pair of pipes and needs no Unix socket, so a stdio MCP
  server works unchanged, but one that itself talks to a local daemon
  (docker, a database socket) needs the opt-out. `[sandbox]
  allow_unix_sockets = true` lifts the block for every confined command
  and hands those variables back — at the price of the sandbox no longer
  containing code execution.
- **Process groups**: every confined command leads its own process group,
  `setsid`/`setpgid` fail with `EPERM` (unless `[sandbox]
  allow_leaving_process_group = true`), and the whole group is killed with
  `SIGKILL` when the call **finishes**, times out or is cancelled — so a
  `cargo run &` or a daemonising grandchild never outlives the tool call,
  and a background job holding the output pipe doesn't stall it either.
  If aivyx-coder itself is stopped by `SIGTERM`, or by `SIGHUP` when its
  terminal closes, it kills every group still running before it exits (in
  headless `--auto` the first `SIGTERM` cancels the run first, which kills
  them the same way).
  `SIGKILL` can't be caught, so it still leaves them running.
  Commands also can't signal processes outside their own sandbox (Landlock
  ABI 6+), including aivyx-coder and servers an earlier command started.

`sandbox.require_enforcement` (default **true** on Linux, **false** on every
other platform — non-Linux builds have no Landlock/seccomp backend compiled
in to enforce with in the first place): if real Landlock confinement
can't actually be established at all — the kernel lacks Landlock or it's
disabled — command tools **refuse to run** rather than silently executing
unconfined. A kernel that only *partially* enforces the requested ruleset
(Landlock's own designed graceful degradation when it doesn't support every
requested restriction at the running `LANDLOCK_ABI` level) is not treated as
a failure here — it still gets real, meaningful restriction, just not
literally every requested one, so the command runs confined rather than being
refused. Set `require_enforcement` to `false` to allow unconfined execution
when even partial enforcement isn't available (you'll get a warning logged
either way).

Process execution also: races each command against a timeout (default 300s)
and Ctrl+C cancellation, killing the whole **process group** on either and
when the command exits (so backgrounded grandchildren don't survive); bounds
captured output to the last 50 KiB per
stream during collection (so a runaway `yes`-style command can't exhaust
memory); and reports a non-zero exit as normal output, not a tool failure.


## Secret handles

A secret never needs to appear in the model's context. The model writes a
handle, `{{secret:NAME}}`, in any tool input; aivyx-coder substitutes the value
only when the call runs. Setup and day-to-day use are in
[Secrets](../guide/17-secrets.md); this section is the security contract.

**Storage.** Values live in the OS keyring (service `aivyx-coder`), or in a
`secrets.vault` file with mode 0600 when `AIVYX_CODER_SECRETS=file` is set or
the keyring can't be reached. The backend is probed lazily, on first use.

**Binding.** Each secret carries a binding saying where it may be used:

- `tools` — tool names, exact or with a trailing `*`.
- `hosts` and `url_prefixes` — for network tools; prefixes are origin-aware
  (scheme, host and port must match, not just the string prefix).
- `paths` — segment globs, checked against the path as written after `~`
  expansion. They are **not** resolved through symlinks, and `.`/`..`
  segments are refused.
- `commands` — for command tools.

A narrowed binding (one that sets hosts, URL prefixes, paths or commands)
refuses any tool that reports no target of that kind, rather than skipping the
check.

**Dispatch order.** For each call: the handle is parsed, the binding is
checked, the value is resolved, and only then does the permission prompt run.
The prompt, errors, gate reasons and the tool output are all
scrubbed. The scrubber matches the plain value, its base64 forms (standard
and URL-safe alphabets, padded and unpadded) and its percent-encoded forms.
A value base64-encoded *inside a larger blob* (HTTP Basic auth, `user:value`)
is not caught. A secret in a file path is refused outright: by the secrets
library when the tool reports the path, and again by the executor for what
the library cannot see (the other side of a move, tools that report no
target).

**Output caps.** Every tool that caps its output (`run_command`, `run_shell`,
the git tools, `web_fetch`, the REPL) scrubs it *before* it cuts it, so a value
split by the cap is replaced whole and leaves no fragment.

**Command environment.** `allowed_commands` entries may hold handles in their
env; their output is scrubbed before truncation. Only `run_command` resolves
them (the `/test` command and scoped verification run a command without its
env, so a command that needs a secret fails there rather than getting it).
Bind such a secret with
`commands` only to commands that don't run project code, since project code
could read its own environment.

**Fail closed.** Delegates, specialists, team members and MCP-server sessions
have no secret store: a handle in their tool input is refused, not passed
through, and their `run_command` is a copy with no store, so a handle in an
allowed command's env is refused there too. The same goes
for an unknown name, a binding mismatch, an unreadable backend, or a handle in
a path. The system-prompt block listing secret names is fixed at session
start. Packs may declare `requires_secrets` (names only); `pack use` notes any
that are missing and never ships values.

**Limits.** Scrubbing is best-effort. A tool can transform a value (hash it,
reverse it, split it, JSON-escape it, draw it into an image) so the scrubber
no longer recognises it. And a secret bound to a file-writing tool lands in
that file as plain text: never bind a secret to `write_file`, `edit_file`,
`patch_file` or `repl_*`. Bind narrowly, and prefer secrets that can be
revoked. Also not covered:

- **Read-back across calls.** Only the call that used a secret is scrubbed. A
  later call can read what an earlier one left behind: a file the command
  wrote, shell history, a REPL buffer still holding an echo, a checkpoint
  (git ref) that snapshotted a file after it was written.
- **Stateful MCP servers** that remember what they were sent.
- **Shell quoting.** A handle inside `run_shell` quoting is substituted as
  text before the shell parses it; a value with quotes or `$` changes what
  runs. Prefer an `allowed_commands` `env` handle over a handle in a command
  line.
- **Memory.** Values are zeroized where they are stored (`SecretValue`), but
  the resolved tool input and the scrubber's patterns are plain strings that
  are dropped, not wiped, after the call. Wiping them is a follow-up.

## Field notes

Field notes are facts about the hosts and services you work on that the
agent may read. Day-to-day use is in [Field notes](../guide/18-field-notes.md);
this section is the security contract.

**Only you write facts.** The agent has two tools: `field_notes_read` and
`field_notes_propose`. A proposal waits in a queue (at most 50) until you
approve it with `aivyx-coder notes approve` or `/notes`; it is never shown to
the model as a fact, and the reply to a proposal says only "queued",
"refreshed" or why it was refused. Only you add, change, remove or expire
facts and targets, import, export, approve or reject. The propose call asks
no permission (`ActionKind::Internal`): the queue is the approval, and it
changes nothing in the project, so it is also offered in plan mode. The one
exception: once an `--auto` run has ingested injection-flagged content, the
gate refuses `field_notes_propose` like a write, for the rest of the run.

**Only an operator approves.** `/notes approve` and `/notes reject` are
refused in autonomous mode and in any session with no command prompter
(nobody to ask), and `/notes` there only lists the queue: an `--auto` goal (or a spawned
worker's model-written brief) of `/notes approve 3` approves nothing.

**Approval binds to what you saw.** A new proposal for a target and key
with one already waiting replaces it under a new id; the old id is refused
(`UnknownProposal`, shown as "No proposal #N here: it doesn't exist, was
replaced by a newer proposal for the same fact, or was already reviewed"), so a model
can't swap the value under a review the operator has already opened.

**The queue is global.** At most 50 proposals wait, across every project on
the machine (the notebook is one file). A full queue refuses every
project's proposals until the operator clears some — a session flooding it
blocks the others, never their facts.

**Spawned workers.** With `AIVYX_CODER_NO_FIELD_NOTES` set (non-empty, not
`0`), as Aivyx PA sets it for the aivyx-coder workers it starts, the run
wires no field notes: no tools, no index, no citation log, and `/notes`
says they are unavailable. The `aivyx-coder notes` commands that change the
notebook (`add`, `set`, `rm`, `expiry`, `approve`, `reject`, `import`)
refuse with it set. `build_confiner` sets it to `1` on every command it
confines — everything the model or the project runs, in every mode — after
the command's own `env`, so neither an `allowed_commands` `env` entry nor a
secret handle can override it.

Beside it, `AIVYX_AGENT_COMMAND=1` tells other programs that an agent started
them. The `wardcorn` command of Aivyx Wardcorn refuses to run then.

Each of the two is a guard against accidental or naive use (a model that runs
`aivyx-coder notes approve 3`), not a boundary: a process can unset it
(`env -u`). The boundary is OS confinement: Landlock grants commands write
access only to the project and a temp dir (a private one, or the shared
`/tmp` with `[sandbox] share_system_tmp = true`), never coder's state
directory, so no command can write `field-notes.json`. On macOS, with the
sandbox compiled out, or on Linux with `require_enforcement = false` on a
kernel without Landlock (commands then run unconfined), there is no such
barrier and an approved command could change the notebook.

**Reports to Aivyx Wardcorn (Linux).** When the gate refuses a path on the deny
list or a change to Git's own files, or `git_commit`, `move_file` or a picture
tool refuses a denied path, aivyx-coder sends one message to
`~/.local/state/aivyx-wardcorn/report/socket` (`XDG_STATE_HOME` moves it): read
or write, the path, and the tool's name. It goes one way and never waits; the
refusal doesn't depend on it, and without Wardcorn nothing is sent. Files that a
search leaves out, your own "no", and what the sandbox refuses inside a
command aren't reported. Sandboxed commands can't send reports: they can't
open Unix sockets.

**Grants are yours.** A session sees only the targets that
`[[field_notes.projects]]` in your user config grants to its working
directory or a directory above it (absolute paths only). Nothing in a
repository can grant targets. With no grant there are no tools and no list
of targets. Delegated sub-agents may read but not propose; the MCP server and
specialist teams get neither tool.

**Citations are a hint.** A proposal is labelled cited when its value appears,
as a word of its own (parts around a secret handle in order), in the output
of a successful tool call in the same session (the last 50, 64 KiB each,
after secret scrubbing). Errors, denials and model-authored output are
never recorded: the field-notes tools, `delegate_task`, the specialist tools
(`delegate_to_specialist`, `spawn_specialist`, `query_specialist`,
`close_specialist`), the memory tools (`memory_*`, `remember_preference`),
`set_tasks` and the mission tools (`decompose_task`, `verify_output`,
`synthesize_results`), the file-edit tools (`write_file`, `edit_file`,
`patch_file`, `delete_file`, `move_file`), `git_commit`, `git_pr`, and the
generation tools (`generate_svg`, `generate_image`, `generate_3d`,
`upscale_image`) — `NOT_CITABLE` and `NOT_CITABLE_PREFIXES` in
`aivyx-tools` (a test checks every name is a real coder tool). A cited value can still be wrong: a file or
web page can plant one, and the model can produce one itself (read back a
file it wrote, run a command that echoes it). A value or reason that trips
the injection scan is flagged, and so is a value cited from output that
tripped it (each recorded output is scanned). An `evidence` that isn't a
tool name is dropped, not refused.

**Refresh is best effort.** A cited proposal of a fact's current value
refreshes its check date without asking, unless the citation is suspicious
(the output tripped the injection scan): that one queues, flagged. Any
other change waits for you.
Because "cited" can be self-produced, a refresh says only that the model
claims to have seen the value again. It changes no value, shows in the
conversation as the propose call's `refreshed: …` result, and moves the
`checked` date `aivyx-coder notes show` prints. coder keeps no separate
audit log of refreshes (Aivyx PA's audit log records them).

**No secret values.** A value, target name, key or description that contains
one of your secrets (in any form the scrubber recognises) is refused, and the
refusal never repeats it. Handles are stored as written: `field_notes_propose`
receives `{{secret:NAME}}` unresolved.

**Storage.** One JSON file, `field-notes.json` in coder's state directory,
mode 0600, written through a temp file and rename under a cross-process
lock. A damaged file is an error and is never overwritten. The file tools
can't reach it: the effective `deny_paths` include coder's config and state
directories where the platform and environment actually put them
(`aivyx_config::app_dirs`: `$XDG_STATE_HOME/aivyx-coder`, or
`~/Library/Application Support/aivyx-coder` on macOS), not only the
`~/.config/aivyx-coder` and `~/.local/state/aivyx-coder` defaults. Commands
are confined by Landlock on Linux (writes only under the project); on macOS
there is no OS confinement, so an approved command could still write it.

## Playbooks

A playbook is a fixed, checked sequence of tool calls that runs with no
model deciding the next step. Day-to-day use is in
[Playbooks](../guide/19-playbooks.md); this section is the security
contract.

**One approval per run.** Starting a run (`playbook_run`, `/playbook run`,
`aivyx-coder playbook run`) is one permission request whose text is the
whole plan: every step's tool and input with params filled in, secrets as
handles, and each `{{var:…}}` with the pattern it must match. The approval
is bound to that plan: the plan that runs is the one object that was shown,
never re-read from the file. A run is never "always allowed" (an
always-allow answer is forgotten at once). Plan mode refuses a run and
doesn't offer `playbook_run`. Delegated sub-agents, specialist teams and the
MCP server get no playbook tools, and a playbook can't start another.

**Every step goes through the gate's deny tiers.** Each step is an ordinary
dispatch through `PermissionGate::check_preapproved`: `deny_paths`, the
`.git` metadata guard, `read_only_paths`, plan mode, the autonomous-mode
tiers (allowed commands only, no MCP tools, the worktree boundary, the
injection pause) all deny exactly as they would for a model's call. Then
the sandbox, checkpoints, secret substitution and output scrubbing apply.
The approval only skips the per-step prompt, and never adds to the
always-allow cache.

**When a step asks anyway.** A step uses the normal per-step check
(`PermissionGate::check`, exactly as for a model's call) when:

- the session is flagged for prompt injection (by an earlier tool output,
  including an earlier step of this run) and the step is a network request
  or a command (`run_command`, `run_shell`, an MCP tool call);
- the step's input holds a captured value and its target runs code later
  (`runs_code_later`, above: a shell startup file, an XDG autostart entry
  or a systemd user unit, as a `Write`/`Delete`/`Move` target; `.git`
  writes, hooks included, are hard-denied for every call anyway);
- the step is a command fed a captured value that isn't a plain token
  (`^[A-Za-z0-9._@:+/=,-]+$`, not starting with `-`).

Interactively that check prompts unless the exact call is already allowed:
a command step that is exactly one of your `allowed_commands`, or a call in
the session's Always-Allow cache (a runs-code-later target never is). Under
`--auto` it never prompts: a flagged session's network and command steps
hit the injection pause, a capture-fed command runs only if it is exactly
one of your `allowed_commands`, and a capture-fed write to a runs-code-later
file is denied outside the worktree but allowed inside it (the autonomous
tier allows worktree writes) — the same as the model's own call. The gate
also enforces the network case itself: `check_preapproved` still prompts
for a `Network` request once the session is flagged.

**Unattended runs.** Under `--auto` only a playbook marked
`unattended = true` runs. Its command steps must still be exactly one of
your `[[permissions.allowed_commands]]`: the run's approval is no
exemption. An `--auto` session that has read injection-flagged content
starts no run.

**`--yes` is for scripts.** `aivyx-coder playbook run --yes` approves the
plan without a terminal, so a script can run a playbook. That run is not
under `--auto`'s limits: any playbook runs (not only `unattended` ones),
and its command steps need not be in `allowed_commands`. This is intended:
the person who writes the script approves the plan. A step that must ask on
its own (the list above) is still refused when there is no terminal.

**Reports.** A command step's checks and captures read its stdout; when the
step fails, the report adds the end of its stderr. Every output tail is the
last 2 KB after scrubbing; inputs show secret handles, never values.
Captured values must be one line, at most 256 characters, unchanged by the
secret scrubber and free of `{{`, or the step fails.

**Freezing.** A frozen draft holds the calls as the model wrote them, with
any literal secret value replaced by its handle; if the secrets can't be
read, nothing is frozen. Drafts are owner-only (`0600`), every check is
`TODO` (the draft can't run until each is replaced), and a draft is never
`unattended`. Playbook runs themselves are never frozen.

**`playbook check` warnings are heuristics.** They point at an unattended
command or MCP step `--auto` will deny, a capture written into a file that
a later command step runs (that content runs **without a prompt**, since
the write is an ordinary write — keep capture regexes tight), and a loose
capture regex feeding a command. A step may still ask when no warning
fired, and a plain token can still be a whole command or a host name.

**Storage.** Playbooks live in `~/.config/aivyx-coder/playbooks`, inside
coder's config directory, which is always in the effective `deny_paths`:
the agent's file tools can't write one.

**A run's edits in the agent loop.** `playbook_run` itself is not
checkpointed, but each of its steps is dispatched (and checkpointed) on its
own, and the executor reports what they did (`take_playbook_effects`).
The loop counts a successful edit step (`write_file`, `edit_file`,
`patch_file`, `delete_file`, `move_file`) as an edit: enforced
verification runs before the model can finish, and under `--auto` the
rewind target is the worktree before the run's first checkpointed step. A
successful run with checkpointed steps joins its response's batch (and
anchors it when first): a later failing call rolls the run back with the
rest, and the rollback notice names it (`playbook <name>`). A run that
fails itself keeps its partial changes unless a rollback anchored before it
undoes them, which then names it too.
