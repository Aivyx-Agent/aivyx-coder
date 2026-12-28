# A working session

## The screen

Everything is a **strip**: one line that says what kind of work it is, what
it is about, how big it is and how it stands. A red **now line** runs across
the screen with the time on it.

- **Above the line** is what hasn't happened: the model's task list, a
  mission's steps, messages you have queued.
- **On the line**, pulled out and yellow, is a strip that waits for you to
  sign it ([Approving what it does](#approving-what-it-does)).
- **Below the line** is what is running and what is done, newest first.

Each message you send is a strip of kind *ask*. The model's reply is that
strip's page, open while it is written. Every tool call is a strip of its
own under it: *edit src/main.rs, +8 -1*, *run cargo test, exit 1*. Opening
one shows the change or the output, with what the model said just before it
in the margin. Runs of small steps fold into one strip.

A reasoning model's thinking shows as one *thinking:* line on the page; it's
display-only and never saved.

The row above the input box has hints and notices on the left and, on the
right, how full the model's context is (`ctx 6.1k/8.2k (74%)`, marked
*nearly full* from 85%), the model, any open specialist sessions and
waiting field-note proposals.

Type at the bottom and press Enter. While you type a `/` command, matching
commands are suggested. Before your first message the screen shows a few
example requests and the test command it found for this project.

The window needs to be at least 60 columns by 14 rows for the strips. In a
smaller one you see only a strip that waits for you.

### Colours

```toml
[ui]
theme = "dark"   # or "light", or "terminal"
```

`terminal` keeps your terminal's own background and text colours. Setting
`NO_COLOR` in the environment turns colour off; every state is also a word
on its strip, so nothing is lost.

## Keys

| Key | What it does |
|---|---|
| Enter | Send. With a folded strip open and nothing typed: put its strips back on the line |
| Tab | Complete a `/command` (Enter on a part that fits one command completes it too; a second Enter runs it) |
| Alt+Enter | New line in the message (Shift+Enter too, where the terminal tells them apart) |
| Up / Down | Scroll the open strip a few rows, and at its end open the next one. In most terminals the mouse wheel does the same. In a message of several lines they move the cursor |
| Ctrl+Up / Ctrl+Down | Open the strip above or below at once |
| PgUp / PgDn | Scroll the open strip a page |
| Esc | Back to the newest strip. When already there, with nothing typed: take back the last queued message |
| Ctrl+C | Stop the reply in progress; when idle, quit. If stopping takes long, `/quit` leaves at once |
| Ctrl+P | Plan mode on or off ([Plan mode](04-plan-mode.md)) |
| Ctrl+T | Show the model's reasoning in full, or fold it again (by default each block of reasoning is one line: how it starts and how many lines follow) |
| `y` / `n` | On a yellow strip: sign it / send it back (Enter and Esc send it back too) |
| `d` | On a yellow strip: send it back and say why. Type a short note; Enter sends it to the model |
| `a` / `A` | On a yellow strip: show the end of a long one / sign it for the whole session (`A` is Shift+a) |

When you quit (Ctrl+C when idle, or `/quit`), aivyx-coder prints how to
continue the conversation (`aivyx-coder --resume`) and the files its own
file tools changed; commands it ran may have changed others, so
`git status` is the full picture.

A message you send while a reply is still running becomes a *queued* strip
above the line and goes out when the reply ends, in order. Esc (with an
empty box) takes the last one back to edit; Ctrl+C, which stops the reply,
also puts queued messages back in the box instead of sending them.

A paste goes into the message box as it is, line breaks included; it is
not sent until you press Enter.

While you read an older strip, or an earlier part of the newest one, new
output doesn't move what you are reading. Esc, or sending a message, takes
you back. A strip that needs your signature always comes to the front.
Selecting and copying text with the mouse works as usual.
`/help` lists every command. A message that starts with a slash but isn't
a command (`/frobnicate`) stays in the box with a note instead of going to
the model; a path such as `/etc/hosts is wrong` is sent as usual.

## Approving what it does

Reading and searching happen without asking. Anything that changes
something — writing, editing, moving or deleting a file, running a
command, committing — waits on the now line as a yellow strip that shows
exactly what will happen: a diff for a file change, the full command for a
command, with the model's reason in the margin and any warnings above the
keys: *runs later*, *outside the project*, *leaves this machine*, or
*follows untrusted text* when something that looked like a prompt injection
was read earlier in the session.
A strip that turns yellow while you are typing doesn't take those keys as
an answer: it waits until you have stopped typing for a moment, and what
you typed stays in the message box.

- **`y`** signs it: allowed once.
- **`a`** goes to the end of a command or diff that doesn't fit; a row says which lines you are looking at. It never grants anything.
- **`A`** (Shift+a), offered once the end has been on screen, signs it and remembers that exact target for the rest of the
  session — that file, or that exact command with those arguments. It never
  blesses a different file or different arguments.
- **`n`** sends it back (so do Esc and Enter); the model is told and can try another way.
- **`d`** sends it back and lets you say why in a line ("use the test database",
  "don't touch the lockfile"); the model gets your note with the refusal
  instead of having to guess.

A few things are never allowed for the session: edits to files that run code later
(your shell start-up files, autostart entries, systemd user units) show an
extra warning and must be approved each time, as must changes to your
personal `AGENTS.md`.

Some things are refused outright, with no prompt: your secrets (SSH keys,
cloud credentials, `.env` and key files — the full list is in the
[security model](../reference/05-security-model.md)), and anything inside a
`.git` folder or your global git config.

If you also run Aivyx Wardcorn, an alarm for computers with AI tools, the model
can't reach its settings or the list of its decoys either. On Linux,
aivyx-coder tells Wardcorn about such a refusal too: the path and the tool,
never what is in the file. Nothing leaves your computer.

### Commands you trust

The model can run two kinds of command. `run_shell` runs anything and always
asks. `run_command` runs only commands you've named in your config — and
those run without asking:

```toml
[[permissions.allowed_commands]]
name = "test"
program = "cargo"
args = ["test"]
```

The model asks for `test` by name; it can't change the program or add
arguments.

## What the model knows about your project

- **A repository map.** Each turn it gets a compact map of the project's
  most important files and symbols (Rust, Python, JavaScript and
  TypeScript), so it knows where to look. `[repo_map]` sets its size.
- **`AGENTS.md`.** Instructions in `AGENTS.md` at the project root, and in
  your personal one, are included in every turn — see
  [Memory and learning](07-memory-and-learning.md).
- **Your editor**, if you connect one — see
  [Editor integration](12-editor-integration.md).

It reads files itself when it needs them.

## Long conversations

When the conversation nears the model's context window
(`[backend] context_tokens`), aivyx-coder makes room: long tool results are
trimmed to their start and end first, then the oldest turns are dropped —
always with a notice. Set `context_tokens` to the window your server
actually serves; see [Local model servers](09-local-model-servers.md).

## Edit formats

How the model writes edits can matter on small models:

- **`native`** (default) — edits arrive as tool calls.
- **`prompted`** — the model writes SEARCH/REPLACE blocks as plain text,
  which some small models get right more often than JSON-escaped code.

Both go through the same approval, diff, deny list and checkpoints. Set
`[backend] edit_format`, or try one for a session with
`aivyx-coder --edit-format prompted`.

## When a turn goes wrong

If one reply makes several changes and a later one fails, the earlier
changes from that same reply are rolled back automatically, and the model
is told. A read or search that fails doesn't undo anything, and neither
does Ctrl+C: what was changed before it stays. To take back a whole turn yourself, use `/undo` — see
[Undo, diff, commit and test](05-undo-diff-commit-test.md).
