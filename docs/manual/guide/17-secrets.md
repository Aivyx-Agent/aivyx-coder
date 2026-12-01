# Secrets

Sometimes the agent needs a password, a token or a key to do its job: an
API call, a deploy script, a file that holds a credential. You don't want it
in the conversation, in the model's context or in a file in the project.
**Secret handles** let the agent use a secret without ever seeing it.

## How it works

You store a secret under a name. The agent writes its **handle**,
`{{secret:NAME}}`, where the value belongs, in a tool call's arguments. When
the tool runs, aivyx-coder swaps the handle for the real value; the model,
the transcript, the session file and the approval prompt only ever show the
handle. Whatever the tool prints is scrubbed of the value before the model
reads it.

Only you create, change, list or remove secrets, with `aivyx-coder secret`.
No tool can.

```sh
aivyx-coder secret set deploy-token --tools run_command --command deploy
# Value: (typed, hidden)

aivyx-coder secret list
aivyx-coder secret bind deploy-token --tools run_command --command deploy --command release
aivyx-coder secret remove deploy-token
```

The value is asked for with a hidden prompt, or, with no terminal, read from
standard input:

```sh
printf '%s' "$TOKEN" | aivyx-coder secret set deploy-token --tools run_command
```

It is never an argument or an environment variable, so it doesn't end up in
your shell history or a process list. A value must be at least 6 characters.
Inside a session, `/secrets` shows the names and bindings (never values), and
the agent is told which handles exist and where each may go. The agent's list
is fixed when the session starts (`/secrets` is always current): restart to
pick up changes.

## Bindings: where a secret may be used

A secret works only where its **binding** allows:

- `--tools` (required): the tools it may be used with, as exact names or a
  name ending in `*` (`run_command`, `git_*`).
- `--host`, `--url-prefix`, `--path`, `--command` (each optional, repeatable)
  narrow it further. Repeat the flag for several entries (`--host a --host b`);
  a comma inside one of them is refused. Only `--tools` takes a comma list.

With `--tools` alone, the secret works with those tools for any target. Once
you add a narrowing list, a call must match **at least one entry of every
list you gave**. A tool call with no target that a list could apply to (a
`--host` list on a call that names no host, say) is refused: a narrowed
secret never works "by default". A refused call tells the agent which
secret and why, never the value.

`--command` applies to the `allowed_commands` entry that runs: bind a secret
only to commands that don't run project code (a deploy script, not
a build or test command, which could send the value anywhere).

## In an allowed command's environment

A command in `[[permissions.allowed_commands]]` may set a handle in its `env`:

```toml
[[permissions.allowed_commands]]
name = "deploy"
program = "./deploy.sh"
env = { DEPLOY_TOKEN = "{{secret:deploy-token}}" }
```

The secret must be bound to `run_command` (and, if it lists `commands`, to
`deploy`). The value is filled in each time the command runs.

## Where values live

Values go in the OS keyring (service `aivyx-coder`); names and bindings go in
`secrets.toml` in the config directory. The keyring is first opened when a
call actually needs a value, so a session that never uses a secret never
asks you to unlock it.

With no usable keyring (a server, a container), or with
`AIVYX_CODER_SECRETS=file`, values go in an owner-only file, `secrets.vault`
in the state directory. The file is not encrypted; its protection is the
file mode. aivyx-coder says so, once, naming the cause, when it uses the file.

## What is refused

- **Secrets in file paths.** A handle in the `path` of a read, write or edit
  is refused: the value would end up in a file name and in listings.
- **Paths are checked as written.** A `--path` binding is matched against the
  path in the call after `~` is expanded, not after symbolic links are
  resolved. Don't rely on a path binding to guard a symlinked location.
- **Unknown or unbound handles.** A handle with no such secret, or used
  outside its binding, refuses the whole call.

## What scrubbing can and can't do

The output of a call is scrubbed of each value that was filled in (its plain
text, base64 and percent-encoded forms) before the model reads it, and before
any tool cuts a long output down, so a value split by the cut leaves no
fragment. This is best effort. It does not catch a
value that has been **transformed** (encoded, hashed, split or reformatted),
one inside an **image**, or one in **JSON-escaped** text. A command that
runs project code can re-encode a value and print it: that is why a
secret should only be bound to commands and tools you trust with it.

Only the call that used a secret is scrubbed. A later call can read what an
earlier one left behind (a file it wrote, a REPL buffer, a checkpoint of a file
that held the value), and a value base64-encoded inside a larger blob (Basic
auth) isn't recognised. So never bind a secret to `write_file`, `edit_file` or
`repl_*`. Prefer an `allowed_commands` `env` handle over one inside a shell
command line, where quoting changes what runs. The `/test` command and scoped
verification run a command without its `env`.

## Not yet: delegates and specialists

Delegated sub-agents, specialists, team members and `--mcp-server` sessions
have no secret store. A handle in their calls, or in an allowed command's
`env`, fails closed (the call is refused), and they are not told which
secrets exist. Secrets work in the main agent's session,
including `--auto` and `--acp`.
